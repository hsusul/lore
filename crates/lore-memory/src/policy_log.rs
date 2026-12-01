//! Durable policy events. The human-labelled decision log and the rebuildable
//! note index have separate lifetimes and consumers.

use crate::inbox::Proposal;
use crate::policy_store;
use crate::review::ReviewError;
use crate::vault::{Vault, VaultError, WriteLock};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};

mod committed_undo;
mod filing;
pub use filing::{file, recover, reinstate, suppression, undo};

pub(crate) type Result<T> = std::result::Result<T, ReviewError>;

#[derive(Debug, Clone)]
pub struct FilingEvidence {
    pub version: String,
    pub receipts: Vec<String>,
    pub reason: String,
}

fn error(reason: impl std::fmt::Display) -> ReviewError {
    VaultError::Io(
        "policy history".into(),
        io::Error::other(reason.to_string()),
    )
    .into()
}

fn stamp(now: OffsetDateTime) -> Result<String> {
    now.to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(error)
}

fn instant(event: &Value, field: &str) -> Result<OffsetDateTime> {
    OffsetDateTime::parse(
        event[field]
            .as_str()
            .ok_or_else(|| error("missing timestamp"))?,
        &Rfc3339,
    )
    .map_err(error)
}

/// Chronological events. A vault that predates policy filing has an empty history.
pub fn events(vault: &Vault) -> Result<Vec<Value>> {
    let Some(db) = policy_store::database(vault, false)? else {
        return Ok(Vec::new());
    };
    let mut statement = db
        .prepare("SELECT body FROM event ORDER BY seq")
        .map_err(error)?;
    let rows = statement
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(error)?;
    rows.map(|r| serde_json::from_str(&r.map_err(error)?).map_err(error))
        .collect()
}

fn append(vault: &Vault, key: Option<&str>, event: &Value) -> Result<()> {
    let db =
        policy_store::database(vault, true)?.ok_or_else(|| error("policy journal unavailable"))?;
    db.execute_batch(policy_store::SCHEMA).map_err(error)?;
    db.execute(
        "INSERT INTO event(unique_key,body) VALUES (?1,?2) ON CONFLICT(unique_key) DO NOTHING",
        rusqlite::params![key, event.to_string()],
    )
    .map_err(error)?;
    Ok(())
}

fn event(
    outcome: &str,
    scope: &str,
    id: Option<&str>,
    proof: &FilingEvidence,
    now: OffsetDateTime,
) -> Result<Value> {
    Ok(
        json!({"at":stamp(now)?,"outcome":outcome,"scope":scope,"proposed_scope":scope,"proposal_id":id,"decision_id":id,
              "policy_version":proof.version,"receipts":proof.receipts,"reason":proof.reason}),
    )
}

pub fn record(
    vault: &Vault,
    outcome: &str,
    scope: &str,
    id: Option<&str>,
    evidence: &FilingEvidence,
    now: OffsetDateTime,
) -> Result<()> {
    let lock = vault.lock()?;
    record_locked(vault, &lock, outcome, scope, id, evidence, now)
}

pub fn record_locked(
    vault: &Vault,
    _lock: &WriteLock,
    outcome: &str,
    scope: &str,
    id: Option<&str>,
    evidence: &FilingEvidence,
    now: OffsetDateTime,
) -> Result<()> {
    if matches!(
        outcome,
        "filing" | "filed" | "undoing" | "undone" | "expired" | "held" | "reinstated"
    ) {
        return Err(error("this outcome requires its own lifecycle operation"));
    }
    let row = event(outcome, scope, id, evidence, now)?;
    let key = id.map(|_| {
        let identity = json!([
            outcome,
            scope,
            id,
            evidence.version,
            evidence.receipts,
            evidence.reason
        ]);
        blake3::hash(identity.to_string().as_bytes())
            .to_hex()
            .to_string()
    });
    append(vault, key.as_deref(), &row)
}

pub(crate) fn closed_ids(vault: &Vault) -> Result<BTreeSet<String>> {
    Ok(events(vault)?
        .into_iter()
        .filter(|e| {
            matches!(
                e["outcome"].as_str(),
                Some("filed" | "expired" | "duplicate" | "dropped")
            )
        })
        .filter_map(|e| e["proposal_id"].as_str().map(str::to_owned))
        .collect())
}

pub(crate) fn claimed(vault: &Vault, id: &str) -> Result<bool> {
    Ok(events(vault)?.iter().any(|row| {
        row["proposal_id"] == id
            && matches!(
                row["outcome"].as_str(),
                Some("filing" | "filed" | "expired" | "duplicate" | "dropped")
            )
    }))
}

fn hold_group(id: &str, receipts: &[String]) -> String {
    let mut receipts = receipts.to_vec();
    receipts.sort();
    receipts.dedup();
    let identity = if receipts.is_empty() {
        json!([id])
    } else {
        json!(receipts)
    };
    blake3::hash(identity.to_string().as_bytes())
        .to_hex()
        .to_string()
}

/// Stable receipt IDs preserve the first hold across retries and renamed proposals.
pub fn hold(
    vault: &Vault,
    proposal: &Proposal,
    evidence: &FilingEvidence,
    now: OffsetDateTime,
) -> Result<()> {
    let _lock = vault.lock()?;
    let scope = proposal.scope.as_str();
    let id = proposal.id.as_str();
    let group = hold_group(id, &evidence.receipts);
    let history = events(vault)?;
    let earlier = history
        .iter()
        .find(|e| e["outcome"] == "held" && (e["group"] == group || e["proposal_id"] == id));
    let first = earlier.map_or(Ok(now), |e| instant(e, "first_held_at"))?;
    let mut row = event("held", &scope, Some(id), evidence, now)?;
    row["group"] = group.into();
    row["first_held_at"] = stamp(first)?.into();
    row["expires_at"] = stamp(first + Duration::days(30))?.into();
    append(vault, Some(&format!("hold:{id}")), &row)?;
    expire_locked(vault, now)
}

pub fn expire(vault: &Vault, now: OffsetDateTime) -> Result<()> {
    let _lock = vault.lock()?;
    expire_locked(vault, now)
}
fn expire_locked(vault: &Vault, now: OffsetDateTime) -> Result<()> {
    let history = events(vault)?;
    let mut due = Vec::new();
    for held in history.iter().filter(|e| e["outcome"] == "held") {
        let id = held["proposal_id"]
            .as_str()
            .ok_or_else(|| error("invalid hold"))?;
        if instant(held, "expires_at")? > now
            || history.iter().any(|e| {
                e["proposal_id"] == id
                    && matches!(
                        e["outcome"].as_str(),
                        Some("filing" | "filed" | "expired" | "duplicate" | "dropped")
                    )
            })
        {
            continue;
        }
        due.push((crate::note::NoteId::parse(id).map_err(error)?, held));
    }
    if due.is_empty() {
        return Ok(());
    }
    crate::review::retain_unreviewed(vault, &mut due, |(id, _)| id)?;
    for (id, held) in due {
        let id = id.as_str();
        let mut row = held.clone();
        row["outcome"] = "expired".into();
        row["at"] = stamp(now)?.into();
        row["reason"] = "30 days since first hold".into();
        append(vault, Some(&format!("expired:{id}")), &row)?;
    }
    Ok(())
}

/// Show newly filed, active notes once per scope, even outside the normal
/// session-start ranking. Check the current Markdown just before delivery.
pub fn learned(vault: &Vault, context: &crate::repo::RepoContext) -> Result<Vec<String>> {
    if policy_store::database(vault, false)?.is_none() {
        return Ok(Vec::new());
    }
    let scope = context.key().map_or_else(
        || "global".to_string(),
        |key| format!("repo:{}", key.as_str()),
    );
    let _lock = vault.lock()?;
    let index = vault.refresh_locked()?;
    let db =
        policy_store::database(vault, true)?.ok_or_else(|| error("policy journal unavailable"))?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS learned(scope TEXT NOT NULL, decision TEXT NOT NULL, PRIMARY KEY(scope,decision));").map_err(error)?;
    let history = events(vault)?;
    let tx = db.unchecked_transaction().map_err(error)?;
    let mut lines = Vec::new();
    for row in history
        .iter()
        .rev()
        .filter(|e| e["outcome"] == "filed" && (e["scope"] == scope || e["scope"] == "global"))
    {
        let Some(id) = row["note_id"].as_str() else {
            continue;
        };
        if history
            .iter()
            .any(|e| e["decision_id"] == row["decision_id"] && e["outcome"] == "undoing")
        {
            continue;
        }
        let already: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM learned WHERE scope=?1 AND decision=?2)",
                rusqlite::params![scope, id],
                |r| r.get(0),
            )
            .map_err(error)?;
        if already {
            continue;
        }
        let matches = index.lookup(id).map_err(VaultError::from)?;
        let [path] = matches.as_slice() else {
            continue;
        };
        let Ok(note) = crate::note::Note::parse(&vault.read(path)?) else {
            continue;
        };
        if note.id.as_str() != id
            || note.status != crate::note::Status::Active
            || (note.scope != crate::note::Scope::Global && note.scope.as_str() != scope)
            || note.contested_in(context.key())
            || (context.key().is_none() && !note.contested_scopes.is_empty())
        {
            continue;
        }
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO learned(scope,decision) VALUES (?1,?2)",
                rusqlite::params![scope, id],
            )
            .map_err(error)?;
        if inserted != 0 {
            lines.push(format!(
                "Learned: {} (undo with `lorectl mem undo {id}`)\n",
                crate::session_start::title(&note.title)
            ));
            if lines.len() == 3 {
                break;
            }
        }
    }
    tx.commit().map_err(error)?;
    Ok(lines)
}

/// Owner-facing history includes existing human labels and contest commits.
/// Activation uses `events`, so human labels never become policy verdicts.
pub fn history(vault: &Vault) -> Result<Vec<Value>> {
    let mut rows = events(vault)?;
    let (proposals, _) = crate::inbox::proposals(vault)?;
    let commits = crate::review::proposal_commits(vault, None)?;
    let mut decisions = crate::review::decisions_at(vault)?;
    // Reconstruct the owner's log entry without supplying a missing label
    // to shadow evaluation, which requires its independent decision record.
    for (id, sha) in &commits {
        if let std::collections::hash_map::Entry::Vacant(entry) = decisions.entry(id.clone()) {
            let (note, id) = crate::review::accepted_note_at(vault, sha)?;
            let date = vault.git(&["show", "-s", "--format=%cI", sha])?;
            let at = OffsetDateTime::parse(date.trim(), &Rfc3339).map_err(error)?;
            entry.insert((crate::review::Decision::Accepted { note, id }, Some(at)));
        }
    }
    for (id, (decision, at)) in decisions {
        let proposal = proposals.iter().find(|p| p.id == id);
        let mut row = json!({"at":at.map(stamp).transpose()?,"actor":"owner","proposal_id":id.as_str(),
            "decision_id":id.as_str(),"scope":proposal.map(|p|p.scope.as_str()),"receipts":proposal.map(|p|vec![p.source() .to_string()]).unwrap_or_default()});
        match decision {
            crate::review::Decision::Accepted { note, id: note_id } => {
                row["outcome"] = "accepted".into();
                row["reason"] = "owner accepted the proposal".into();
                row["path"] = note.into();
                row["note_id"] = note_id.as_str().into();
                row["filed_revision"] = commits
                    .iter()
                    .find(|(p, _)| p == &id)
                    .map(|(_, sha)| sha.clone())
                    .into();
            }
            crate::review::Decision::Rejected { reason } => {
                row["outcome"] = "rejected".into();
                row["reason"] = reason.into();
            }
        }
        rows.push(row);
    }
    let changes = vault.git(&[
        "log",
        "--fixed-strings",
        "--grep=mem: contested ",
        "--grep=mem: resolved contest ",
        "--format=%H%x09%cI%x09%s",
    ])?;
    for change in changes.lines() {
        let mut parts = change.splitn(3, '\t');
        let (Some(sha), Some(at), Some(subject)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let outcome = if subject.starts_with("mem: contested ") {
            "contested"
        } else if subject.starts_with("mem: resolved contest ") {
            "resolved contest"
        } else {
            continue;
        };
        let Some((_, scope)) = subject.rsplit_once(" in ") else {
            continue;
        };
        let paths = vault.git(&["show", "--name-only", "--format=", "-z", sha])?;
        let Some(path) = paths
            .trim_start_matches('\n')
            .split('\0')
            .next()
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(note) = crate::note::Note::parse(&vault.git(&["show", &format!("{sha}:{path}")])?)
        else {
            continue;
        };
        let tag = format!(" {outcome} in {scope} at ");
        let reason = note
            .body
            .lines()
            .rev()
            .find(|l| l.starts_with("- ") && l.contains(&tag))
            .and_then(|l| l.split_once(&tag))
            .and_then(|(_, r)| r.split_once(": "))
            .map(|(_, r)| r);
        rows.push(json!({"at":at,"outcome":outcome,"scope":scope,"decision_id":note.id.as_str(),"note_id":note.id.as_str(),
            "path":path,"commit":sha,"filed_revision":sha,"reason":reason}));
    }
    rows.sort_by_key(|row| {
        row["at"]
            .as_str()
            .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
    });
    Ok(rows)
}
