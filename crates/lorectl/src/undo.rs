//! Resolve immutable learned events and suppress their source when the owner undoes them.
use std::fs;

use lore_memory::learner_undo::{self, Outcome};
use lore_memory::vault::{resolve_dir, Vault, VaultError, WriteLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::{cli::Invocation, exit, exit::CliError, learn::apply};

pub(crate) const USAGE: &str = "\
Usage: lorectl undo [EVENT_KEY | NOTE_ID] [--vault DIR] [--json]
Reverse a learned change and suppress its receipt. With a note ID, use its
latest change. With no argument, use the vault's latest learned change.
If later edits overlap, Lore keeps the edits, suppresses the receipt, and exits 7.
";

const INTENT: &str = "undo-event-pending.json";

#[derive(Serialize, Deserialize)]
struct Request {
    target: String,
    date: String,
}

pub(crate) fn suppressed(
    events: &[Value],
    receipt_key: &str,
    repo: &str,
    agent: &str,
    session: &str,
    date: &str,
    receipt: &str,
) -> bool {
    events.iter().any(|row| {
        row["op"] == "undo"
            && match row["receipt_key"].as_str() {
                Some(source) => source == receipt_key,
                // Older logs retained a date and quote but no source block or byte range.
                None => {
                    row["repo"] == repo
                        && row["agent"] == agent
                        && row["session"] == session
                        && row["source_date"] == date
                        && row["receipt"] == receipt
                }
            }
    })
}

fn learned(row: &Value) -> bool {
    matches!(row["op"].as_str(), Some("add" | "update" | "retire"))
}

// The writer also finishes this request before publishing a subsequent learner batch.
// The vault primitive recognizes a Git inverse committed before its log row was durable.
pub(crate) fn recover(vault: &Vault, lock: &WriteLock) -> Result<(), String> {
    let path = vault.lore_dir().join(INTENT);
    if let Some(raw) = apply::optional_file(&path)? {
        let request: Request = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let (mut text, events) = apply::log(vault)?;
        if !events
            .iter()
            .any(|row| row["op"] == "undo" && row["undo_of"] == request.target)
        {
            let original = events
                .iter()
                .find(|row| learned(row) && row["key"] == request.target)
                .ok_or("the requested learner event is missing")?;
            let id = original["id"]
                .as_str()
                .ok_or("the learner event has no note ID")?;
            let outcome = match learner_undo::undo(vault, lock, id, &request.target) {
                Ok(result) => result,
                Err(e @ VaultError::NotFound(_)) => {
                    fs::remove_file(&path).map_err(|e| e.to_string())?;
                    return Err(e.to_string());
                }
                Err(e) => return Err(e.to_string()),
            };
            let (outcome, commit, reason) = match outcome {
                Outcome::Reverted(sha) | Outcome::AlreadyReverted(sha) => (
                    "reverted",
                    Some(sha),
                    "Reversed the learned change and suppressed its receipt.",
                ),
                Outcome::Conflict => (
                    "conflict",
                    None,
                    "Kept later edits that overlap the learned change and suppressed its receipt.",
                ),
            };
            let key = format!(
                "{:x}",
                Sha256::digest(format!("lore-undo-v1:{}", request.target))
            );
            let event = json!({"op":"undo","key":key,"undo_of":request.target,"id":id,
                "title":original["title"],"repo":original["repo"],"scope":original["scope"],
                "date":request.date,"agent":original["agent"],"session":original["session"],
                "source_date":original["date"],"receipt":original["receipt"],"receipt_key":original["receipt_key"],
                "reason":reason,"outcome":outcome,"commit":commit});
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&event.to_string());
            text.push('\n');
            apply::replace(vault, apply::LOG, &text)?;
        }
        fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn undo(vault: &Vault, target: Option<&str>) -> Result<Value, String> {
    let lock = vault.lock().map_err(|e| e.to_string())?;
    apply::finish_pending(vault, &lock)?;
    let (_, events) = apply::log(vault)?;
    let original = events
        .iter()
        .rev()
        .find(|row| {
            learned(row) && target.is_none_or(|target| row["key"] == target || row["id"] == target)
        })
        .ok_or("no matching learned change")?;
    let target = original["key"]
        .as_str()
        .ok_or("the learner event has no operation key")?;
    let prior = |row: &&Value| row["op"] == "undo" && row["undo_of"] == target;
    if let Some(previous) = events.iter().find(prior) {
        return Ok(previous.clone());
    }
    let request = Request {
        target: target.into(),
        date: OffsetDateTime::now_utc().date().to_string(),
    };
    apply::replace(
        vault,
        INTENT,
        &serde_json::to_string(&request).map_err(|e| e.to_string())?,
    )?;
    recover(vault, &lock)?;
    apply::log(vault)?
        .1
        .iter()
        .find(prior)
        .cloned()
        .ok_or_else(|| "undo event missing after recovery".into())
}

pub(crate) fn run(invocation: &Invocation) -> Result<u8, CliError> {
    let vault = Vault::open(&resolve_dir(invocation.vault.as_deref())?)?;
    let event = undo(&vault, invocation.operand.as_deref()).map_err(CliError::Learner)?;
    if invocation.json {
        println!("{event}");
    } else {
        println!(
            "{} {}",
            event["id"].as_str().unwrap_or_default(),
            event["reason"].as_str().unwrap_or_default()
        );
    }
    Ok(if event["outcome"] == "conflict" {
        exit::NOTE_REFUSED
    } else {
        exit::OK
    })
}
