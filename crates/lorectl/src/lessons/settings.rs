//! Read and update the desktop-compatible scheduler record in the archive.
use crate::cli::Invocation;
use crate::exit::{self, CliError};
use lore_core::{lock::ScanLock, paths::ARCHIVE_DB_FILENAME, settings, storage};
use lore_lessons::Agent;
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{json, Map, Value};

const KEY: &str = "lessons.auto";

fn stored(conn: &Connection) -> super::Result<Map<String, Value>> {
    match settings::get(conn, KEY)? {
        None => Ok(Map::new()),
        Some(raw) => Ok(serde_json::from_str(&raw)?),
    }
}

fn effective(raw: &Map<String, Value>) -> super::Result<(bool, &str)> {
    let enabled = match raw.get("enabled") {
        None => true,
        Some(Value::Bool(enabled)) => *enabled,
        _ => return Err("lessons.auto enabled must be a boolean".into()),
    };
    let agent = match raw.get("agent") {
        None | Some(Value::Null) => "auto",
        Some(Value::String(id)) if Agent::parse(id).is_some() => id,
        _ => return Err("lessons.auto agent must be claude-code, codex, or null".into()),
    };
    Ok((enabled, agent))
}

pub(super) fn load(conn: &Connection) -> super::Result<Value> {
    let raw = stored(conn)?;
    effective(&raw)?;
    Ok(Value::Object(raw))
}

pub(super) fn run(invocation: &Invocation) -> Result<u8, CliError> {
    let mut options = invocation.rest.iter();
    let mut enabled = None;
    let mut agent = None;
    while let Some(flag) = options.next() {
        match flag.as_str() {
            "--enable" | "--disable" if enabled.is_none() => enabled = Some(flag == "--enable"),
            "--agent" if agent.is_none() => {
                let name = options.next().map(String::as_str);
                match name {
                    Some("auto") => agent = Some(Value::Null),
                    Some(id) if Agent::parse(id).is_some() => agent = Some(json!(id)),
                    _ => {
                        return Err(CliError::Usage(
                            "--agent takes auto, claude-code, or codex".into(),
                        ))
                    }
                }
            }
            _ => return Err(CliError::Usage("specify each lesson setting once".into())),
        }
    }
    let archive = invocation.archive_dir()?;
    let path = archive.join(ARCHIVE_DB_FILENAME);
    let reader = storage::open_read_only(&path)?;
    let error = |e: Box<dyn std::error::Error>| CliError::Lesson(e.to_string());
    let raw = if agent.is_none() && enabled.is_none() {
        stored(&reader).map_err(error)?
    } else {
        drop(reader);
        let _writer = ScanLock::acquire(&archive)?;
        // The archive was already validated. An unplug or removal between
        // opens must never initialize a replacement database.
        let mut write =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(lore_core::storage::StorageError::from)?;
        let tx = write
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| error(e.into()))?;
        let mut raw = stored(&tx).map_err(error)?;
        if let Some(enabled) = enabled {
            raw.insert("enabled".into(), json!(enabled));
        }
        if let Some(agent) = agent {
            raw.insert("agent".into(), agent);
        }
        effective(&raw).map_err(error)?;
        settings::set(&tx, KEY, &json!(raw).to_string())?;
        tx.commit().map_err(|e| error(e.into()))?;
        raw
    };
    let (enabled, agent) = effective(&raw).map_err(error)?;
    if invocation.json {
        println!("{}", json!({"enabled":enabled,"agent":agent}));
    } else {
        println!(
            "Automatic lessons {}\nPreferred agent {agent}",
            if enabled { "enabled" } else { "disabled" }
        );
    }
    Ok(exit::OK)
}

pub(super) fn agents(json: bool) -> Result<u8, CliError> {
    let available = lore_lessons::lesson_agents().map_err(CliError::Lesson)?;
    if json {
        println!("{}", json!(available));
    } else {
        for agent in available {
            let state = if !agent.installed {
                "not installed".to_owned()
            } else if agent.signed_in {
                "signed in".to_owned()
            } else {
                format!("sign in with `{}`", agent.sign_in)
            };
            println!("{} ({})  {state}", agent.label, agent.id);
        }
    }
    Ok(exit::OK)
}
