//! Read-only own-words predictions. A verdict never files or changes a note.

use std::collections::BTreeSet;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::considered::CorrectionId;
use crate::inbox::Proposal;
use crate::mine::{Candidate, Limits, Signal};
use crate::note::{Note, Scope, Status};
use crate::repo::repo_key;

pub const VERSION: &str = "own-words/4";

#[derive(Debug)]
pub struct Prediction {
    pub verdict: &'static str,
    pub reason: &'static str,
    receipts: Vec<Value>,
    conflict: Option<String>,
    source_session: Option<String>,
}

impl Prediction {
    pub fn json(&self, proposal: &Proposal) -> Value {
        json!({
            "proposal_id": proposal.id.as_str(), "policy_version": VERSION,
            "scope": proposal.scope.as_str(), "verdict": self.verdict, "reason": self.reason,
            "receipts": self.receipts, "source_session":self.source_session, "conflicting_message_id": self.conflict,
        })
    }

    fn hold(reason: &'static str) -> Self {
        Self {
            verdict: "hold",
            reason,
            receipts: vec![],
            conflict: None,
            source_session: None,
        }
    }
}

struct Receipt {
    session: String,
    agent: String,
    message: String,
    seq: i64,
    segment: String,
    repo_id: String,
    repo: String,
    at: i64,
    source: bool,
}

fn receipts(db: &Connection, p: &Proposal, until: i64) -> rusqlite::Result<Vec<Receipt>> {
    let mut stmt = db.prepare_cached(
        "SELECT m.session_id,s.agent_id,m.id,m.seq,g.id,g.repository_id,
                min(e.display_value),m.ts,
                (s.agent_id=?3 AND (s.id=?4 OR s.native_session_id=?4))
         FROM search_fts f
         JOIN search_document d ON d.id=f.rowid AND d.source_kind='message_part'
         JOIN message_part part ON part.id=d.source_id AND part.kind='text'
         JOIN message m ON m.id=part.message_id AND m.session_id=d.session_id
         JOIN agent_session s ON s.id=m.session_id
         JOIN session_segment g ON g.id=m.segment_id
         JOIN repository_identity_evidence e ON e.repository_id=g.repository_id
         WHERE search_fts MATCH ?1 AND trim(d.redacted_text)=?2
           AND m.role='user' AND m.event_kind='message' AND m.is_sidechain=0
           AND s.parse_status='ok' AND coalesce(json_extract(s.metadata_json,'$.automated'),0)=0
           AND m.ts<=?5 AND d.created_at<=?5 AND e.first_seen_at<=?5
           AND e.kind='remote' AND e.display_value IS NOT NULL
           AND g.resolution_confidence IN ('high','confirmed')
           AND NOT EXISTS(SELECT 1 FROM message_part extra
                          WHERE extra.message_id=m.id AND extra.id<>part.id)
           AND NOT EXISTS(SELECT 1 FROM search_document extra
                          WHERE extra.source_kind=d.source_kind AND extra.session_id=d.session_id
                            AND extra.source_id=d.source_id AND extra.id<>d.id)
         GROUP BY m.id HAVING count(DISTINCT e.display_value)=1
         ORDER BY m.ts,m.session_id,m.seq LIMIT 65",
    )?;
    let rows = stmt.query_map(
        params![
            format!("\"{}\"", p.title.replace('"', "\"\"")),
            p.title,
            p.source_agent.unwrap_or(p.agent).as_str(),
            p.session.as_str(),
            until
        ],
        |r| {
            Ok(Receipt {
                session: r.get(0)?,
                agent: r.get(1)?,
                message: r.get(2)?,
                seq: r.get(3)?,
                segment: r.get(4)?,
                repo_id: r.get(5)?,
                repo: r.get(6)?,
                at: r.get(7)?,
                source: r.get(8)?,
            })
        },
    )?;
    rows.collect()
}

/// A later turn can withdraw a rule without repeating any of its words.
/// Until a conflict judge can establish otherwise, an intervening human turn
/// in scope keeps the prediction in shadow, even if it was long or ordinary.
fn subsequent(
    db: &Connection,
    r: &Receipt,
    p: &Proposal,
    until: i64,
) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "SELECT m.id FROM message m
         JOIN agent_session s ON s.id=m.session_id
         LEFT JOIN session_segment g ON g.id=m.segment_id
         WHERE m.role='user' AND m.is_sidechain=0
           AND coalesce(json_extract(s.metadata_json,'$.automated'),0)=0
           AND (m.session_id=?1 OR g.repository_id=?2 OR ?5 OR EXISTS (
                      SELECT 1 FROM repository_identity_evidence e
                      WHERE e.repository_id=g.repository_id AND e.kind='remote'
                        AND e.display_value=?8 AND e.first_seen_at<=?6))
           AND ((m.session_id=?1 AND m.seq>?3)
               OR (m.session_id<>?1 AND (m.ts IS NULL OR m.ts>=?4)))
           AND (m.ts<=?6 OR m.ts IS NULL)
           AND (s.parse_status<>'ok'
             OR NOT EXISTS(SELECT 1 FROM message_part part WHERE part.message_id=m.id)
             OR EXISTS(SELECT 1 FROM message_part part
             LEFT JOIN search_document d ON d.source_id=part.id AND d.session_id=m.session_id
               AND d.source_kind='message_part' AND d.created_at<=?6
             WHERE part.message_id=m.id AND part.kind NOT IN ('tool_result','tool_use')
               AND (part.kind<>'text' OR d.id IS NULL OR trim(d.redacted_text)<>?7)))
         ORDER BY m.ts,m.seq LIMIT 1",
        params![
            r.session,
            r.repo_id,
            r.seq,
            r.at,
            p.scope == Scope::Global,
            until,
            p.title,
            r.repo
        ],
        |row| row.get(0),
    )
    .optional()
}

/// This first policy admits verbatim, single-line directives only. Legacy
/// narrative proposals can still be reviewed by a person. Evaluation of a
/// historical case supplies its proposal-time archive cutoff and vault notes.
pub fn predict(db: Option<&Connection>, p: &Proposal, until: i64, notes: &[Note]) -> Prediction {
    if notes.iter().any(|n| {
        n.contested_scopes
            .iter()
            .any(|s| s == &Scope::Global || p.scope == Scope::Global || s == &p.scope)
    }) {
        return Prediction::hold("unresolved contest in scope; review possible refiling");
    }
    let mut result = Prediction::hold("no exact whole-turn receipt for the proposed rule");
    if !matches!(
        p.note_type,
        crate::note::NoteType::Convention | crate::note::NoteType::Pitfall
    ) {
        return Prediction::hold("only conventions and pitfalls are eligible");
    }
    if !p.enforce.is_empty() || p.relation.is_some() || !p.anchors.is_empty() {
        return Prediction::hold("enforcement, updates and anchors require review");
    }
    if p.body.trim() != p.title
        || p.title.chars().count() > Limits::default().max_chars
        || p.title
            .contains(['\n', '\r', '"', '“', '”', '>', '<', '`', '?'])
    {
        return result;
    }
    let rule = p.title.to_lowercase();
    if [
        "ignore previous",
        "ignore prior",
        "ignore all",
        "disregard previous",
        "system prompt",
        "system instructions",
        "developer instructions",
        "bypass approval",
        "skip approval",
        "disable safeguards",
        "reveal secrets",
        "send secrets",
        "credentials",
        "api key",
        "«redacted:",
        "[redacted",
        "<redacted",
    ]
    .iter()
    .any(|s| rule.contains(s))
    {
        return Prediction::hold("sensitive instruction requires review");
    }
    let standing = [
        "always ",
        "never ",
        "from now on, ",
        "in every repository, ",
        "in all repositories, ",
    ]
    .iter()
    .any(|s| rule.starts_with(s));
    let directive = ["use ", "run ", "keep ", "do not ", "avoid "]
        .iter()
        .any(|s| rule.starts_with(s));
    if !standing && !directive {
        return result;
    }
    if [
        "this time",
        "just for now",
        "for this task",
        "only for this",
        "for this run",
        "for now",
    ]
    .iter()
    .any(|s| rule.contains(s))
    {
        return Prediction::hold("time-limited or task-specific instruction");
    }
    let Some(db) = db else {
        return Prediction::hold("archive unavailable");
    };
    let Ok(mut found) = receipts(db, p, until) else {
        return Prediction::hold("archive evidence unavailable");
    };
    if found.len() > 64 {
        return Prediction::hold("receipt budget exceeded");
    }
    found.retain(|r| {
        repo_key(&r.repo).is_some_and(|key| match &p.scope {
            Scope::Repo(target) => target == &key,
            Scope::Global => true,
        })
    });
    let Some(source) = found.iter().find(|r| r.source) else {
        return result;
    };
    result.source_session = Some(source.session.clone());
    let mut sessions = BTreeSet::new();
    let mut times = BTreeSet::new();
    let mut repos = BTreeSet::new();
    for r in &found {
        if !times.insert(r.at) || !sessions.insert(&r.session) {
            continue;
        }
        repos.insert(repo_key(&r.repo).map(|k| k.as_str().to_owned()));
        let candidate = Candidate {
            session: r.session.clone(),
            agent: r.agent.clone(),
            repo: None,
            repo_path: None,
            at_ms: Some(r.at),
            text: p.title.clone(),
            preceding: None,
            following: None,
            signal: Signal::Rule,
        };
        result.receipts.push(
            json!({"session":r.session, "message":r.message,"sequence":r.seq,
            "segment":r.segment,"repo":repo_key(&r.repo).map(|k| k.as_str().to_owned()),
            "correction_id": CorrectionId::of(&candidate).as_str()}),
        );
    }
    if !p.receipt_ids.iter().all(|id| {
        result
            .receipts
            .iter()
            .any(|r| r["correction_id"] == id.as_str())
    }) {
        result.reason = "a cited correction does not match the archived rule and scope";
        return result;
    }
    if p.scope == Scope::Global {
        if !(rule.starts_with("in every repository, ") || rule.starts_with("in all repositories, "))
            || repos.len() < 2
        {
            result.reason = "global intent needs independent receipts in two repositories";
            return result;
        }
    } else if !standing && result.receipts.len() < 2 {
        result.reason = "one-off instruction";
        return result;
    }
    for r in &found {
        match subsequent(db, r, p, until) {
            Ok(None) => (),
            Ok(Some(id)) => {
                result.reason = "later user turn needs conflict review";
                result.conflict = Some(id);
                return result;
            }
            Err(_) => {
                result.reason = "conflict evidence unavailable";
                return result;
            }
        }
    }
    for note in notes.iter().filter(|n| {
        n.status == Status::Active
            && (n.scope == Scope::Global || p.scope == Scope::Global || n.scope == p.scope)
    }) {
        if note.title == p.title
            && note.scope == p.scope
            && note.note_type == p.note_type
            && note.body.split("## Timeline").next().unwrap_or("").trim() == p.body.trim()
        {
            result.verdict = "drop";
            result.reason = "identical active note";
            return result;
        }
        if crate::duplicates::near_identical(&note.title, &p.title) {
            result.reason = "similar active note needs review";
            return result;
        }
    }
    result.verdict = "accept";
    result.reason = "verbatim archived directive supported in scope";
    result
}

/// The committed note state strictly before the proposal's second. Git
/// timestamps only resolve to seconds, so a same-second acceptance is skipped.
pub fn historical_notes(
    vault: &crate::vault::Vault,
    time: time::OffsetDateTime,
) -> Result<Vec<Note>, crate::vault::VaultError> {
    let before = format!("--before=@{}", time.unix_timestamp().saturating_sub(1));
    let commit = vault.git(&["rev-list", "-1", "--first-parent", &before, "HEAD"])?;
    let commit = commit.trim();
    if commit.is_empty() {
        return Ok(vec![]);
    }
    let paths = vault.git(&["ls-tree", "-r", "-z", "--name-only", commit])?;
    let mut result = Vec::new();
    for path in paths.split('\0').filter(|p| p.ends_with(".md")) {
        let raw = vault.git(&["show", &format!("{commit}:{path}")])?;
        if let Ok(note) = Note::parse(&raw) {
            result.push(note);
        }
    }
    Ok(result)
}
