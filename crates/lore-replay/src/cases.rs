//! Extract candidate correction points at their original native JSONL coordinates.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use lore_transcripts::hash::det_id;
use lore_transcripts::{discovery, owner_blocks, Agent as SourceAgent, OwnerBlock};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::types::{Agent, Case, CorrectionSpan, Signal};
use crate::{codex, session};

#[derive(Default)]
pub struct Extraction {
    pub cases: Vec<Case>,
    skipped: BTreeMap<&'static str, usize>,
}

impl Extraction {
    fn skip(&mut self, reason: &'static str) {
        *self.skipped.entry(reason).or_default() += 1;
    }

    #[must_use]
    pub fn summary(&self) -> String {
        let codex = self
            .cases
            .iter()
            .filter(|c| c.agent == Agent::Codex)
            .count();
        let skipped = self
            .skipped
            .iter()
            .map(|(why, n)| format!("{why}: {n}"))
            .collect::<Vec<_>>();
        format!(
            "cases {} (claude-code {}, codex {codex}); skipped {}",
            self.cases.len(),
            self.cases.len() - codex,
            if skipped.is_empty() {
                "none".into()
            } else {
                skipped.join(", ")
            }
        )
    }
}

#[must_use]
pub fn claude_projects_dir() -> Option<PathBuf> {
    claude_config_dir().map(|dir| dir.join("projects"))
}

#[must_use]
pub fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))
}

pub fn extract(mut files: Vec<PathBuf>) -> Result<Extraction> {
    let mut out = Extraction::default();
    if files.is_empty() {
        let claude = claude_config_dir().ok_or(Error::NoHome)?;
        let codex = codex::codex_home().ok_or(Error::NoHome)?;
        let scan = discovery::scan(&claude, &codex);
        for path in &scan.unavailable {
            eprintln!("source unavailable: {}", path.display());
        }
        files = scan.files;
    }
    files.sort();
    files.dedup();
    let mut seen = BTreeSet::new();
    for file in files {
        let file = file
            .canonicalize()
            .map_err(|e| Error::io("open transcript", &file, e))?;
        let rows = session::read_lines(&file)?;
        extract_session(&file, &rows, &mut out, &mut seen);
    }
    Ok(out)
}

fn text(blocks: &[OwnerBlock<'_>]) -> String {
    blocks.iter().map(|b| b.text).collect::<Vec<_>>().join("\n")
}

/// Explicit short corrections and standing rules are candidates for the label judge.
fn signal(text: &str) -> Option<Signal> {
    if text.chars().count() > 300 {
        return None;
    }
    let lower = text.to_lowercase();
    let mut words = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty());
    let first = words.next()?;
    if first == "no" && matches!(words.next(), Some("worries" | "problem")) {
        return None;
    }
    if matches!(
        first,
        "no" | "nope" | "stop" | "wrong" | "don't" | "dont" | "never" | "actually" | "instead"
    ) || [
        "i told you",
        "i said ",
        "not what i",
        "that's not",
        "you should have",
        "do not ",
        "don't ",
        " instead",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
    {
        Some(Signal::Correction)
    } else if [
        "make sure",
        "please always",
        "from now on",
        "going forward",
        "every time",
        "each time",
        "whenever",
    ]
    .iter()
    .any(|cue| lower.starts_with(cue))
    {
        Some(Signal::Rule)
    } else {
        None
    }
}

fn correction(blocks: &[OwnerBlock<'_>]) -> Option<(Signal, CorrectionSpan)> {
    for block in blocks {
        for line in block.text.lines().map(str::trim) {
            if let Some(signal) = signal(line) {
                if let Some(range) = block.exact_range(line) {
                    return Some((
                        signal,
                        CorrectionSpan {
                            block: block.block,
                            start: range.start,
                            end: range.end,
                        },
                    ));
                }
            }
        }
    }
    None
}

fn extract_session(file: &Path, rows: &[Value], out: &mut Extraction, seen: &mut BTreeSet<String>) {
    let codex = rows.first().is_some_and(|r| r["type"] == "session_meta");
    let (agent, source, native) = if codex {
        if codex::is_subagent(rows) {
            out.skip("Codex sub-agent rollout");
            return;
        }
        (
            Agent::Codex,
            SourceAgent::Codex,
            rows[0]["payload"]["id"].as_str(),
        )
    } else {
        (
            Agent::ClaudeCode,
            SourceAgent::Claude,
            rows.iter().find_map(|r| r["sessionId"].as_str()),
        )
    };
    let Some(native) = native.filter(|id| !id.is_empty()) else {
        out.skip("missing session identity");
        return;
    };
    let session = det_id("s", &[agent.as_str(), native]);
    let repo = rows
        .first()
        .and_then(|r| r.pointer("/payload/git/repository_url"))
        .and_then(Value::as_str)
        .and_then(lore_transcripts::git::normalize_remote_url)
        .and_then(|url| url.rsplit_once('/').map(|(_, name)| name.to_owned()));
    let blocks = owner_blocks(source, rows);
    let mut previous = None;
    for turn in blocks.chunk_by(|a, b| a.line == b.line) {
        let line = turn[0].line;
        if !codex && rows[line]["sessionId"].as_str() != Some(native) {
            continue;
        }
        let Some(prompt) = previous.replace(turn) else {
            continue;
        };
        let Some((signal, span)) = correction(turn) else {
            continue;
        };
        let prompt_line = prompt[0].line;
        let between = &rows[prompt_line + 1..line];
        let human = if codex {
            codex::is_human
        } else {
            session::is_human
        };
        if between.iter().any(human) {
            out.skip("intervening unattributed prompt");
            continue;
        }
        let actions = if codex {
            codex::assistant_actions(between)
        } else {
            session::assistant_actions(between)
        };
        if actions.is_empty() {
            continue;
        }
        let (Some(prompt_ms), Some(correction_ms)) = (
            session::timestamp_ms(&rows[prompt_line]),
            session::timestamp_ms(&rows[line]),
        ) else {
            out.skip("turn without timestamp");
            continue;
        };
        let id = format!("{session}:{line}");
        if !seen.insert(id.clone()) {
            out.skip("duplicate case");
            continue;
        }
        let cwd = if codex {
            codex::cwd_at(rows, prompt_line)
        } else {
            session::cwd(&rows[prompt_line]).map(str::to_owned)
        }
        .map(PathBuf::from);
        let branch = if codex {
            codex::branch(rows)
        } else {
            session::branch(&rows[prompt_line]).map(str::to_owned)
        };
        let model = if codex {
            rows[..=prompt_line]
                .iter()
                .rev()
                .filter(|r| r["type"] == "turn_context")
                .find_map(|r| r["payload"]["model"].as_str())
        } else {
            between
                .iter()
                .filter(|r| r["type"] == "assistant")
                .find_map(|r| r["message"]["model"].as_str())
        }
        .map(str::to_owned);
        out.cases.push(Case {
            id,
            agent,
            session: session.clone(),
            native: native.to_owned(),
            file: file.to_owned(),
            prompt_line,
            correction_line: line,
            correction_span: Some(span),
            correction_ms,
            prompt_ms,
            repo: repo.clone(),
            cwd,
            branch,
            model,
            prompt: text(prompt),
            actions,
            correction: text(turn),
            signal,
            lesson: String::new(),
        });
    }
}
