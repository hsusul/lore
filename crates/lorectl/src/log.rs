//! Read the learner's committed events in journal order.
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use lore_memory::note::NoteId;
use lore_memory::vault::{resolve_dir, VaultError, LORE_DIR};
use serde_json::Value;

use crate::{cli::Invocation, exit, exit::CliError};

pub(crate) const USAGE: &str = "\
Learn log (lorectl log [--vault <DIR>] [--json]):
    Lists note changes in filing order, including the action, note ID, title,
    and reason, followed by recorded learner calls and their reported costs.
    --json prints the original note event objects in an array.
    Reads .lore/log.jsonl in --vault, LORE_VAULT_DIR, or ~/Lore.
    A missing log is empty. An invalid event reports its line on stderr.
";

fn unreadable(error: io::Error) -> VaultError {
    VaultError::Io("read learner log".into(), error)
}

fn invalid(line: usize) -> VaultError {
    unreadable(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid learner event at line {line}"),
    ))
}

pub(crate) fn read_events(
    path: &Path,
    mut visit: impl FnMut(&str, &str, &Value),
) -> Result<(), VaultError> {
    let file = match File::open(path) {
        Ok(file) => Some(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(unreadable(e)),
    };
    if let Some(file) = file {
        for (index, line) in BufReader::new(file).lines().enumerate() {
            let number = index + 1;
            let line =
                line.map_err(|e| VaultError::Io(format!("read learner log line {number}"), e))?;
            if line.trim().is_empty() {
                continue;
            }
            let event: Value = serde_json::from_str(&line).map_err(|_| invalid(number))?;
            let action = event["op"].as_str().ok_or_else(|| invalid(number))?;
            let id = event["id"].as_str().ok_or_else(|| invalid(number))?;
            if !matches!(action, "add" | "update" | "retire" | "undo")
                || NoteId::parse(id).is_err()
                || ["title", "reason", "receipt"].iter().any(|field| {
                    event
                        .get(field)
                        .is_some_and(|v| !v.is_string() && !v.is_null())
                })
            {
                return Err(invalid(number));
            }
            visit(action, id, &event);
        }
    }
    Ok(())
}

fn display(path: &Path, json: bool) -> Result<String, VaultError> {
    let mut text = String::new();
    let mut rows = Vec::new();
    read_events(path, |action, id, event| {
        if json {
            rows.push(event.clone());
        } else {
            let title = event["title"].as_str().unwrap_or("(title not recorded)");
            let reason = event["reason"]
                .as_str()
                .or_else(|| event["receipt"].as_str())
                .unwrap_or("(reason not recorded)");
            text.push_str(&format!("{action}  {id}  {title:?}\n    {reason:?}\n"));
        }
    })?;
    if json {
        Ok(format!("{}\n", Value::Array(rows)))
    } else if text.is_empty() {
        Ok("No learner events.\n".to_string())
    } else {
        Ok(text)
    }
}

fn usage_summary(path: &Path) -> Result<String, VaultError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(unreadable(e)),
    };
    let mut calls = 0_usize;
    let mut priced = 0_usize;
    let mut usd = 0.0;
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let line = line.map_err(unreadable)?;
        if line.trim().is_empty() {
            continue;
        }
        let invalid = || {
            unreadable(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid learner usage at line {}", index + 1),
            ))
        };
        let row: Value = serde_json::from_str(&line).map_err(|_| invalid())?;
        if row["call"].as_u64().is_none_or(|n| n == 0) || row["provider"].as_str().is_none() {
            return Err(invalid());
        }
        let cost = row.get("cost_usd").ok_or_else(invalid)?;
        if !cost.is_null() {
            usd += cost.as_f64().filter(|x| *x >= 0.0).ok_or_else(invalid)?;
            priced += 1;
        }
        calls += 1;
    }
    if calls == 0 {
        return Ok(String::new());
    }
    let mut text = format!("Recorded learner calls: {calls}\n");
    if priced > 0 {
        text.push_str(&format!(
            "    Reported cost (USD): {usd:.6}\n    Calls with reported cost: {priced}\n"
        ));
    }
    if priced < calls {
        text.push_str(&format!(
            "    Calls with unknown cost: {}\n",
            calls - priced
        ));
    }
    Ok(text)
}

pub(crate) fn run(invocation: &Invocation) -> Result<u8, CliError> {
    let dir = resolve_dir(invocation.vault.as_deref())?.join(LORE_DIR);
    let mut text = display(&dir.join("log.jsonl"), invocation.json)?;
    if !invocation.json {
        text.push_str(&usage_summary(&dir.join("usage.jsonl"))?);
    }
    print!("{text}");
    Ok(exit::OK)
}
