//! Correction points, from the corrections Lore mines out of the archive.
//!
//! The archive says which session a correction came from and what it said;
//! only the agent's own session file (a Claude Code session or a Codex
//! rollout) holds the exact lines a replay needs, so each correction is
//! located again in its file. A correction that cannot be
//! located is counted under its reason, never dropped silently: the skip
//! counts are part of what a reader must see to trust the case set.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

use lore_memory::mine::{self, Candidate};
use lore_transcripts::{owner_blocks, Agent as SourceAgent, OwnerBlock};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use crate::codex;
use crate::error::Result;
use crate::session;
use crate::types::{Action, Agent, Case, CorrectionSpan};

/// How many characters of the mined text must appear in the session line.
/// The miner stores text redacted and cut short, so the head is what survives.
const MATCH_CHARS: usize = 60;

/// Why a mined correction did not become a case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Skip {
    UnsupportedAgent,
    NotInArchive,
    SessionFileGone,
    CodexSubagent,
    EmptyCorrection,
    CorrectionLineNotFound,
    NoPromptBeforeCorrection,
    PromptUndated,
    CorrectionUndated,
    Duplicate,
}

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedAgent => "not claude-code or codex",
            Self::NotInArchive => "session not in archive",
            Self::SessionFileGone => "session file gone",
            Self::CodexSubagent => "sub-agent rollout, resumable only through its parent",
            Self::EmptyCorrection => "empty correction text",
            Self::CorrectionLineNotFound => "correction line not found",
            Self::NoPromptBeforeCorrection => "no prompt turn before correction",
            Self::PromptUndated => "prompt has no timestamp",
            Self::CorrectionUndated => "correction has no timestamp",
            Self::Duplicate => "duplicate case",
        })
    }
}

/// The cases found, and how many corrections each reason turned away, by
/// agent (the archive's `agent_id` for one replay does not run).
#[derive(Debug, Default)]
pub struct Extraction {
    pub cases: Vec<Case>,
    pub skipped: BTreeMap<(String, Skip), usize>,
}

impl Extraction {
    /// `cases N (claude-code a, codex b); skipped reason: n, ...`, the line
    /// the command prints. Skips are counted per agent.
    #[must_use]
    pub fn summary(&self) -> String {
        let skipped: Vec<String> = self
            .skipped
            .iter()
            .map(|((agent, reason), n)| format!("{agent} {reason}: {n}"))
            .collect();
        let per_agent = [Agent::ClaudeCode, Agent::Codex]
            .map(|agent| {
                let n = self.cases.iter().filter(|c| c.agent == agent).count();
                format!("{agent} {n}")
            })
            .join(", ");
        format!(
            "cases {} ({per_agent}); skipped {}",
            self.cases.len(),
            if skipped.is_empty() {
                "none".to_owned()
            } else {
                skipped.join(", ")
            }
        )
    }
}

/// Where the agents' session files are.
#[derive(Debug, Clone, Default)]
pub struct Roots {
    /// Claude Code's `projects` folder.
    pub claude_projects: Option<PathBuf>,
    /// Codex's home folder (`$CODEX_HOME`), whose `sessions` and
    /// `archived_sessions` hold the rollouts.
    pub codex_home: Option<PathBuf>,
}

/// Every mined correction as a case, with session files looked up under
/// `roots`. `conn` and the session files are only read.
pub fn extract(conn: &Connection, roots: &Roots) -> Result<Extraction> {
    let limits = mine::Limits::default();
    let turns = mine::read_turns(conn)?;
    let lessons = mine::lessons_within(mine::corrections_in(&turns, &limits), &limits);
    let mut out = Extraction::default();
    let mut seen = BTreeSet::new();
    let rollouts = roots
        .codex_home
        .as_deref()
        .map(codex::rollout_index)
        .unwrap_or_default();
    let files = Files {
        projects: roots.claude_projects.as_deref(),
        rollouts: &rollouts,
    };
    for lesson in &lessons {
        for receipt in &lesson.receipts {
            let mut skip = |skip| {
                *out.skipped
                    .entry((receipt.agent.clone(), skip))
                    .or_default() += 1;
            };
            match case_for(conn, &files, &lesson.id, receipt)? {
                Ok(case) if !seen.insert(case.id.clone()) => skip(Skip::Duplicate),
                Ok(case) => out.cases.push(case),
                Err(reason) => skip(reason),
            }
        }
    }
    Ok(out)
}

struct Files<'a> {
    projects: Option<&'a Path>,
    rollouts: &'a HashMap<String, PathBuf>,
}

/// How one agent's session file reads: which lines a person typed, and the
/// text, place, and actions around them.
struct Format {
    source: SourceAgent,
    is_human: fn(&Value) -> bool,
    text: fn(&Value) -> String,
    actions: fn(&[Value]) -> Vec<Action>,
}

const CLAUDE: Format = Format {
    source: SourceAgent::Claude,
    is_human: session::is_human,
    text: session::content_text,
    actions: session::assistant_actions,
};

const CODEX: Format = Format {
    source: SourceAgent::Codex,
    is_human: codex::is_human,
    text: codex::content_text,
    actions: codex::assistant_actions,
};

/// Claude Code's session root: `$CLAUDE_CONFIG_DIR/projects`, or
/// `~/.claude/projects`.
#[must_use]
pub fn claude_projects_dir() -> Option<PathBuf> {
    claude_config_dir().map(|dir| dir.join("projects"))
}

/// Claude Code's config folder: `$CLAUDE_CONFIG_DIR`, or `~/.claude`.
#[must_use]
pub fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))
}

fn case_for(
    conn: &Connection,
    files: &Files<'_>,
    lesson: &str,
    receipt: &Candidate,
) -> Result<std::result::Result<Case, Skip>> {
    let Some(agent) = Agent::from_archive(&receipt.agent) else {
        return Ok(Err(Skip::UnsupportedAgent));
    };
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT native_session_id, primary_model FROM agent_session WHERE id = ?1",
            [&receipt.session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((Some(native), model)) = row else {
        return Ok(Err(Skip::NotInArchive));
    };
    let (file, format) = match agent {
        Agent::ClaudeCode => (
            files.projects.and_then(|p| session_file(p, &native)),
            &CLAUDE,
        ),
        Agent::Codex => (files.rollouts.get(&native).cloned(), &CODEX),
    };
    let Some(file) = file else {
        return Ok(Err(Skip::SessionFileGone));
    };
    let Ok(entries) = session::read_lines(&file) else {
        return Ok(Err(Skip::SessionFileGone));
    };
    if agent == Agent::Codex && codex::is_subagent(&entries) {
        return Ok(Err(Skip::CodexSubagent));
    }
    let codex_branch = match agent {
        Agent::ClaudeCode => None,
        Agent::Codex => codex::branch(&entries),
    };
    let location = locate(&entries, receipt, format, &native);
    Ok(location.map(|found| Case {
        id: format!("{}:{}", receipt.session, found.correction_line),
        agent,
        lesson: lesson.to_owned(),
        session: receipt.session.clone(),
        native,
        model,
        file,
        prompt_line: found.prompt_line,
        correction_line: found.correction_line,
        correction_span: found.correction_span,
        correction_ms: found.correction_ms,
        cwd: match agent {
            Agent::ClaudeCode => session::cwd(found.prompt).map(PathBuf::from),
            Agent::Codex => codex::cwd_at(&entries, found.prompt_line).map(PathBuf::from),
        },
        branch: match agent {
            Agent::ClaudeCode => session::branch(found.prompt).map(str::to_owned),
            Agent::Codex => codex_branch.clone(),
        },
        prompt_ms: found.prompt_ms,
        prompt: found.prompt_text,
        actions: (format.actions)(
            entries
                .get(found.prompt_line + 1..found.correction_line)
                .unwrap_or_default(),
        ),
        correction: found.correction_text,
        repo: receipt.repo.clone(),
        signal: receipt.signal.into(),
    }))
}

/// `<projects>/<any project>/<native>.jsonl`, the first in name order.
fn session_file(projects: &Path, native: &str) -> Option<PathBuf> {
    let name = format!("{native}.jsonl");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
}

struct Located<'a> {
    prompt_line: usize,
    correction_line: usize,
    prompt: &'a Value,
    prompt_text: String,
    correction_text: String,
    correction_span: Option<CorrectionSpan>,
    prompt_ms: i64,
    correction_ms: i64,
}

/// The correction's line and the human turn before it. When the text matches
/// several human lines (a person repeating themselves), the one closest in
/// time to the mined turn wins, then the earliest.
fn locate<'a>(
    entries: &'a [Value],
    receipt: &Candidate,
    format: &Format,
    native: &str,
) -> std::result::Result<Located<'a>, Skip> {
    let needle: String = squash(&receipt.text).chars().take(MATCH_CHARS).collect();
    if needle.is_empty() {
        return Err(Skip::EmptyCorrection);
    }
    // A session path can be replaced after archival. Only the original record
    // identity can bind an exact quote to this archived session.
    let blocks = match format.source {
        SourceAgent::Claude if !native.is_empty() => {
            let mut blocks = owner_blocks(format.source, entries);
            blocks.retain(|b| entries[b.line]["sessionId"].as_str() == Some(native));
            blocks
        }
        SourceAgent::Codex
            if entries.first().and_then(|e| e["payload"]["id"].as_str()) == Some(native) =>
        {
            owner_blocks(format.source, entries)
        }
        _ => Vec::new(),
    };
    let distance = |i: usize| match (receipt.at_ms, session::timestamp_ms(&entries[i])) {
        (Some(want), Some(at)) => want.abs_diff(at),
        _ => u64::MAX,
    };
    let (correction_line, correction_span) = match sourced_hit(&blocks, &receipt.text, distance) {
        Some(hit) => hit,
        None => {
            let line = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    (format.is_human)(e) && squash(&(format.text)(e)).contains(&needle)
                })
                .map(|(i, _)| i)
                .min_by_key(|i| (distance(*i), *i))
                .ok_or(Skip::CorrectionLineNotFound)?;
            (line, None)
        }
    };
    let ordinary_prompt = entries[..correction_line].iter().rposition(format.is_human);
    // A human message submitted while Claude was busy is delivered as an attachment.
    let queued_prompt = blocks
        .iter()
        .filter(|b| b.line < correction_line && entries[b.line]["type"] == "attachment")
        .map(|b| b.line)
        .max();
    let prompt_line = ordinary_prompt
        .max(queued_prompt)
        .ok_or(Skip::NoPromptBeforeCorrection)?;
    let prompt_text = if Some(prompt_line) == queued_prompt {
        blocks
            .iter()
            .filter(|b| b.line == prompt_line)
            .map(|b| b.text)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        (format.text)(&entries[prompt_line])
    };
    let mut correction_text = (format.text)(&entries[correction_line]);
    // The legacy display reader has no text for Claude's queued human delivery.
    if correction_text.is_empty() {
        correction_text.clone_from(&receipt.text);
    }
    Ok(Located {
        prompt_line,
        correction_line,
        prompt: &entries[prompt_line],
        prompt_text,
        correction_text,
        correction_span,
        prompt_ms: session::timestamp_ms(&entries[prompt_line]).ok_or(Skip::PromptUndated)?,
        correction_ms: session::timestamp_ms(&entries[correction_line])
            .ok_or(Skip::CorrectionUndated)?,
    })
}

/// A full literal match takes priority over prefix matches. Whitespace-equivalent
/// repetitions of the full quote retain their timestamp order but carry no byte proof.
fn sourced_hit(
    blocks: &[OwnerBlock<'_>],
    quote: &str,
    distance: impl Fn(usize) -> u64,
) -> Option<(usize, Option<CorrectionSpan>)> {
    let hits = blocks.iter().filter_map(|b| {
        b.exact_range(quote).map(|r| {
            (
                b.line,
                CorrectionSpan {
                    block: b.block,
                    start: r.start,
                    end: r.end,
                },
            )
        })
    });
    let (line, span) = hits.min_by_key(|(i, span)| (distance(*i), *i, span.block))?;
    let best = (distance(line), line);
    let words: Vec<_> = quote.split_whitespace().map(regex::escape).collect();
    let equivalent = regex::Regex::new(&words.join(r"\s+")).ok();
    let earlier = equivalent.and_then(|pattern| {
        blocks
            .iter()
            .filter(|b| {
                if (distance(b.line), b.line) >= best {
                    return false;
                }
                let mut checked = BTreeSet::new();
                pattern
                    .find_iter(b.text)
                    .map(|m| m.as_str())
                    .any(|variant| {
                        variant != quote
                            && checked.insert(variant)
                            && b.exact_range(variant).is_some()
                    })
            })
            .map(|b| b.line)
            .min_by_key(|i| (distance(*i), *i))
    });
    Some(match earlier {
        Some(i) => (i, None),
        None => (line, Some(span)),
    })
}

/// Runs of whitespace as one space, trimmed: the miner keeps a turn on one
/// line, and the session file does not.
fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use lore_memory::mine::Signal;
    use serde_json::json;

    fn receipt(text: &str, at_ms: Option<i64>) -> Candidate {
        Candidate {
            session: "s_1".into(),
            agent: "claude-code".into(),
            repo: None,
            repo_path: None,
            at_ms,
            text: text.into(),
            preceding: None,
            following: None,
            signal: Signal::Correction,
        }
    }

    fn human(text: &str, ts: &str) -> Value {
        json!({"type": "user", "timestamp": ts, "message": {"content": text}})
    }

    #[test]
    fn a_repeated_correction_matches_the_line_nearest_in_time() {
        let entries = vec![
            human("do the thing", "2026-01-01T00:00:00Z"),
            human("no, not\nlike that", "2026-01-01T00:01:00Z"),
            human("again", "2026-01-01T00:02:00Z"),
            human("no, not like that", "2026-01-01T00:03:00Z"),
        ];
        let late = 1_767_225_780_000; // 00:03:00
        let found = locate(
            &entries,
            &receipt("no, not like that", Some(late)),
            &CLAUDE,
            "r",
        )
        .ok()
        .unwrap();
        assert_eq!((found.prompt_line, found.correction_line), (2, 3));
        let early = locate(&entries, &receipt("no, not like that", None), &CLAUDE, "r")
            .ok()
            .unwrap();
        assert_eq!((early.prompt_line, early.correction_line), (0, 1));
    }

    fn owner(text: &str, ts: &str) -> Value {
        json!({"type":"user","sessionId":"r","timestamp":ts,"userType":"external",
               "message":{"role":"user","content":text}})
    }

    #[test]
    fn normalized_owner_repetitions_keep_their_tie_break_without_claiming_exactness() {
        let entries = vec![
            owner("Draft a heading", "2026-01-01T00:00:00Z"),
            owner("Use sentence\ncase.", "2026-01-01T00:01:00Z"),
            owner("Use sentence case.", "2026-01-01T00:02:00Z"),
        ];
        let earlier = locate(&entries, &receipt("Use sentence case.", None), &CLAUDE, "r").unwrap();
        assert_eq!(earlier.correction_line, 1);
        assert_eq!(earlier.correction_span, None);
        let later = locate(
            &entries,
            &receipt("Use sentence case.", Some(1_767_225_720_000)),
            &CLAUDE,
            "r",
        )
        .unwrap();
        assert_eq!(later.correction_line, 2);
        assert!(later.correction_span.is_some());
    }

    #[test]
    fn approximate_quotes_and_unattributed_turns_never_gain_an_exact_span() {
        let entries = vec![
            owner("Draft a heading", "2026-01-01T00:00:00Z"),
            owner(
                "The guide says “Use sentence case.”",
                "2026-01-01T00:01:00Z",
            ),
            human("Use sentence case.", "2026-01-01T00:02:00Z"),
        ];
        for (when, line) in [(None, 1), (Some(1_767_225_720_000), 2)] {
            let found =
                locate(&entries, &receipt("Use sentence case.", when), &CLAUDE, "r").unwrap();
            assert_eq!(found.correction_line, line);
            assert_eq!(found.correction_span, None);
        }
    }

    #[test]
    fn a_truncated_or_redacted_legacy_receipt_still_locates_its_prefix_without_proof() {
        let prefix = "Keep a consistent tone in every public heading and use a single form of ";
        let entries = [
            human("Draft a heading", "2026-01-01T00:00:00Z"),
            human(&format!("{prefix}punctuation."), "2026-01-01T00:01:00Z"),
        ];
        let candidate = receipt(&format!("{prefix}[redacted]"), None);
        let found = locate(&entries, &candidate, &CLAUDE, "r").unwrap();
        assert_eq!(found.correction_line, 1);
        assert_eq!(found.correction_span, None);
    }

    #[test]
    fn a_queued_claude_correction_displays_its_mined_text() {
        let quote = "Use sentence case.";
        let entries = [
            owner("Draft a heading", "2026-01-01T00:00:00Z"),
            json!({"type":"attachment","sessionId":"r","timestamp":"2026-01-01T00:01:00Z",
                   "attachment":{"type":"queued_command","origin":{"kind":"human"},
                                 "delivery_id":"q1","prompt":quote}}),
        ];
        let found = locate(&entries, &receipt(quote, None), &CLAUDE, "r").unwrap();
        assert_eq!(found.correction_text, quote);
        assert_eq!(
            found.correction_span,
            Some(CorrectionSpan {
                block: 0,
                start: 0,
                end: quote.len()
            })
        );
    }

    #[test]
    fn a_queued_correction_replays_from_the_latest_queued_human_prompt() {
        let queued = |id: &str, origin: &str, prompt: Value, ts: &str| {
            json!({"type":"attachment","sessionId":"r","timestamp":ts,"attachment":{
                "type":"queued_command","delivery_id":id,"origin":{"kind":origin},"prompt":prompt}})
        };
        let quote = "Use sentence case.";
        let entries = [
            owner("Draft release notes", "2026-01-01T00:00:00Z"),
            queued(
                "item-1",
                "human",
                json!([
                {"type":"text","text":"Edit the style guide."},
                {"type":"image", "source":{}},
                {"type":"text","text":"Check the headings."}]),
                "2026-01-01T00:00:01Z",
            ),
            queued(
                "item-2",
                "peer",
                json!("Feedback from another agent."),
                "2026-01-01T00:00:02Z",
            ),
            queued("item-3", "human", json!(quote), "2026-01-01T00:00:03Z"),
        ];
        let found = locate(&entries, &receipt(quote, None), &CLAUDE, "r").unwrap();
        assert_eq!(found.prompt_line, 1);
        assert_eq!(found.prompt_ms, 1_767_225_601_000);
        assert_eq!(
            found.prompt_text,
            "Edit the style guide.\nCheck the headings."
        );
        assert_eq!(found.correction_line, 3);
    }

    #[test]
    fn a_codex_correction_becomes_a_codex_case() {
        let home = tempfile::tempdir().unwrap();
        let native = "01a1a371-ecbd-7873-9451-a0afb83c99a1";
        let dir = home.path().join("sessions/2026/01/01");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("rollout-2026-01-01T00-00-00-{native}.jsonl"));
        let item = |ts: &str, payload: Value| json!({"timestamp": ts, "type": "response_item", "payload": payload});
        let user = |ts: &str, text: &str| {
            item(
                ts,
                json!({"type": "message", "role": "user",
                            "content": [{"type": "input_text", "text": text}]}),
            )
        };
        let lines = [
            json!({"timestamp": "2026-01-01T00:00:00Z", "type": "session_meta",
                   "payload": {"id": native, "cwd": "/r", "git": {"branch": "feat"}}}),
            user(
                "2026-01-01T00:00:00Z",
                "<environment_context>x</environment_context>",
            ),
            user("2026-01-01T00:00:01Z", "ship it"),
            item(
                "2026-01-01T00:00:02Z",
                json!({"type": "function_call", "name": "exec_command",
                                               "arguments": "{\"cmd\":\"git push\"}"}),
            ),
            item(
                "2026-01-01T00:00:03Z",
                json!({"type": "function_call_output", "output": "ok"}),
            ),
            user("2026-01-01T00:01:00Z", "no, never push without asking"),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&file, text).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_session (id TEXT, native_session_id TEXT, primary_model TEXT);
             INSERT INTO agent_session VALUES ('s_1', '01a1a371-ecbd-7873-9451-a0afb83c99a1', 'gpt-x');",
        )
        .unwrap();
        let rollouts = codex::rollout_index(home.path());
        let files = Files {
            projects: None,
            rollouts: &rollouts,
        };
        let mut mined = receipt("no, never push without asking", None);
        mined.agent = "codex".into();
        let case = case_for(&conn, &files, "l", &mined).unwrap().unwrap();
        assert_eq!(case.agent, Agent::Codex);
        assert_eq!(case.id, "s_1:5");
        assert_eq!(case.native, native);
        assert_eq!(case.file, file);
        assert_eq!((case.prompt_line, case.correction_line), (2, 5));
        assert_eq!(case.prompt, "ship it");
        assert_eq!(case.cwd, Some(PathBuf::from("/r")));
        assert_eq!(case.branch.as_deref(), Some("feat"));
        assert_eq!(case.model.as_deref(), Some("gpt-x"));
        assert_eq!(
            case.actions,
            vec![Action::Tool {
                name: "exec_command".into(),
                input: json!({"cmd": "git push"})
            }]
        );
        let json = serde_json::to_value(&case).unwrap();
        assert_eq!(json["agent"], "codex");
        assert!(!json.as_object().unwrap().contains_key("correction_span"));
        assert!(serde_json::from_value::<Case>(json)
            .unwrap()
            .correction_span
            .is_none());

        let mut modern = lines;
        modern[0]["payload"]["source"] = json!("cli");
        modern[5]["payload"]["internal_chat_message_metadata_passthrough"] =
            json!({"content_item_metadata":[{"provenance":{"type":"user"}}]});
        for id in [Some(native), Some("replacement"), None] {
            modern[0]["payload"]["id"] = json!(id);
            let body: String = modern.iter().map(|row| format!("{row}\n")).collect();
            std::fs::write(&case.file, body).unwrap();
            let reopened = case_for(&conn, &files, "l", &mined).unwrap().unwrap();
            assert_eq!(reopened.native, native);
            assert_eq!(reopened.correction_span.is_some(), id == Some(native));
        }

        mined.agent = "gemini".into();
        assert!(matches!(
            case_for(&conn, &files, "l", &mined).unwrap(),
            Err(Skip::UnsupportedAgent)
        ));
    }

    #[test]
    fn codex_uses_only_the_attributed_input_block_of_a_modern_message() {
        let entries = [
            json!({"type":"session_meta","payload":{"id":"r","source":"cli"}}),
            json!({"type":"response_item","timestamp":"2026-01-01T00:00:00Z","payload":{
                "type":"message","role":"user","content":[{"type":"input_text","text":"Draft notes"}]}}),
            json!({"type":"response_item","timestamp":"2026-01-01T00:00:01Z","payload":{
                "type":"message","role":"user","content":[
                    {"type":"input_text","text":"Use sentence case."},
                    {"type":"input_text","text":"Résumé. Use sentence case."}],
                "internal_chat_message_metadata_passthrough":{
                    "content_item_metadata":[{"provenance":{"type":"injected"}},{"provenance":{"type":"user"}}],
                    "content_item_kinds":["harness.context","user.text"]}}}),
        ];
        let found = locate(&entries, &receipt("Use sentence case.", None), &CODEX, "r").unwrap();
        assert_eq!(found.correction_line, 2);
        assert_eq!(
            found.correction_span,
            Some(CorrectionSpan {
                block: 1,
                start: "Résumé. ".len(),
                end: "Résumé. Use sentence case.".len()
            })
        );
    }

    #[test]
    fn a_codex_sub_agent_rollout_is_skipped_by_reason() {
        let home = tempfile::tempdir().unwrap();
        let native = "01a1a220-7433-7310-95b5-72920ec9b737";
        let dir = home.path().join("sessions/2026/01/01");
        std::fs::create_dir_all(&dir).unwrap();
        let user = |ts: &str, text: &str| {
            json!({"timestamp": ts, "type": "response_item", "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": text}]}})
        };
        // What a sub-agent's rollout opens with: the parent spawned it.
        let meta = json!({"timestamp": "2026-01-01T00:00:00Z", "type": "session_meta",
            "payload": {"id": native, "cwd": "/r", "thread_source": "subagent",
                "multi_agent_version": "v2",
                "parent_thread_id": "01a19d41-05b4-7612-96d3-3c2ab1feba5e",
                "source": {"subagent": {"thread_spawn": {
                    "parent_thread_id": "01a19d41-05b4-7612-96d3-3c2ab1feba5e",
                    "depth": 1, "agent_role": "worker"}}}}});
        let lines = [
            meta,
            user("2026-01-01T00:00:01Z", "review the change"),
            user("2026-01-01T00:01:00Z", "no, never push without asking"),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(
            dir.join(format!("rollout-2026-01-01T00-00-00-{native}.jsonl")),
            text,
        )
        .unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE agent_session (id TEXT, native_session_id TEXT, primary_model TEXT);
             INSERT INTO agent_session VALUES ('s_1', '{native}', NULL);"
        ))
        .unwrap();
        let rollouts = codex::rollout_index(home.path());
        let files = Files {
            projects: None,
            rollouts: &rollouts,
        };
        let mut mined = receipt("no, never push without asking", None);
        mined.agent = "codex".into();
        let skip = case_for(&conn, &files, "l", &mined).unwrap().unwrap_err();
        assert_eq!(skip, Skip::CodexSubagent);

        let mut found = Extraction::default();
        found.skipped.insert(("codex".into(), skip), 1);
        assert_eq!(
            found.summary(),
            "cases 0 (claude-code 0, codex 0); skipped \
             codex sub-agent rollout, resumable only through its parent: 1"
        );
    }

    #[test]
    fn misses_carry_their_reason() {
        let entries = vec![human("only turn", "2026-01-01T00:00:00Z")];
        assert!(matches!(
            locate(&entries, &receipt("absent", None), &CLAUDE, "r"),
            Err(Skip::CorrectionLineNotFound)
        ));
        assert!(matches!(
            locate(&entries, &receipt("only turn", None), &CLAUDE, "r"),
            Err(Skip::NoPromptBeforeCorrection)
        ));
        assert!(matches!(
            locate(&entries, &receipt("   ", None), &CLAUDE, "r"),
            Err(Skip::EmptyCorrection)
        ));
    }

    #[test]
    fn locating_claude_prompt_skips_array_wrappers_and_blank_turns() {
        let entries = vec![
            human("fix the bug", "2026-01-01T00:00:00Z"),
            json!({"type": "user", "timestamp": "2026-01-01T00:00:01Z", "message": {
                "content": [{"type": "text", "text": "<command-name>/review</command-name>"}]}}),
            human("", "2026-01-01T00:00:02Z"),
            human("no, fix the test first", "2026-01-01T00:00:03Z"),
        ];
        let found = locate(
            &entries,
            &receipt("no, fix the test first", None),
            &CLAUDE,
            "r",
        )
        .ok()
        .unwrap();
        assert_eq!((found.prompt_line, found.correction_line), (0, 3));
        assert_eq!(found.prompt["message"]["content"], "fix the bug");
    }
}
