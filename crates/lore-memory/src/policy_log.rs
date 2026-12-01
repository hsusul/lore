//! Durable policy events. The human-labelled decision log and the rebuildable
//! note index have separate lifetimes and consumers.

use crate::inbox::Proposal;
use crate::review::ReviewError;
use crate::vault::{Vault, VaultError, WriteLock};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};

mod filing;
pub use filing::{file, recover, reinstate, suppression, undo};

pub(crate) type Result<T> = std::result::Result<T, ReviewError>;
const STORE: &str = "policy-history.db";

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
    let path = vault.lore_dir().join(STORE);
    if !path.try_exists().map_err(error)? {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(error)?;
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
    let db = Connection::open(vault.lore_dir().join(STORE)).map_err(error)?;
    db.execute_batch("PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS event(seq INTEGER PRIMARY KEY, unique_key TEXT UNIQUE, body TEXT NOT NULL);").map_err(error)?;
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

/// A receipt set and scope preserve the first hold across retries and renamed proposals.
pub fn hold(
    vault: &Vault,
    proposal: &Proposal,
    evidence: &FilingEvidence,
    now: OffsetDateTime,
) -> Result<()> {
    let _lock = vault.lock()?;
    let scope = proposal.scope.as_str();
    let id = proposal.id.as_str();
    let mut receipts = evidence.receipts.clone();
    receipts.sort();
    receipts.dedup();
    let identity = if receipts.is_empty() {
        json!([scope.as_ref(), id])
    } else {
        json!([scope.as_ref(), receipts])
    };
    let group = blake3::hash(identity.to_string().as_bytes())
        .to_hex()
        .to_string();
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
        if crate::review::decisions(vault)?
            .keys()
            .any(|p| p.as_str() == id)
        {
            continue;
        }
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
    if !vault.lore_dir().join(STORE).try_exists().map_err(error)? {
        return Ok(Vec::new());
    }
    let scope = context.key().map_or_else(
        || "global".to_string(),
        |key| format!("repo:{}", key.as_str()),
    );
    let index = vault.index()?;
    let db = Connection::open(vault.lore_dir().join(STORE)).map_err(error)?;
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
