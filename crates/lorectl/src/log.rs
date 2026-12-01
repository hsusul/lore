//! Read the learner's committed events in journal order.
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use lore_memory::index::Index;
use lore_memory::note::NoteId;
use lore_memory::repo::RepoContext;
use lore_memory::vault::Vault;
use lore_memory::vault::{resolve_dir, VaultError, LORE_DIR};
use serde::{Deserialize, Serialize};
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
            if !matches!(action, "add" | "update" | "retire" | "undo" | "migration")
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

#[derive(Default, Deserialize, Serialize)]
struct Cursor {
    offset: u64,
    session: Option<String>,
}

#[derive(Deserialize)]
struct NoticeEvent<'a> {
    id: Option<&'a str>,
    key: Option<&'a str>,
    op: Option<&'a str>,
    undo_of: Option<&'a str>,
}

struct CursorLock(File);

impl CursorLock {
    fn try_acquire(file: File) -> Option<Self> {
        file.try_lock().ok()?;
        Some(Self(file))
    }
}

impl Drop for CursorLock {
    fn drop(&mut self) {
        // A fork can retain the same open file description after we close our handle.
        let _ = self.0.unlock();
    }
}

/// Deliver the unread journal suffix for one host and repo. A busy cursor or
/// index defers notices to the next session; ordinary recall is independent.
pub(crate) fn write_notices(
    vault: &Vault,
    context: &RepoContext,
    client: &str,
    session: Option<&str>,
    out: &mut impl Write,
) -> Option<()> {
    let mut journal = File::open(vault.lore_dir().join("log.jsonl")).ok()?;
    let end = journal.metadata().ok()?.len();
    let dir = vault.lore_dir().join("notices");
    fs::create_dir_all(&dir).ok()?;
    let repo = context.key().map_or("global", |key| key.as_str());
    let stem = format!("{client}-{repo}");
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{stem}.lock")))
        .ok()?;
    let _lock = CursorLock::try_acquire(lock)?;
    let path = dir.join(format!("{stem}.json"));
    let cursor = match File::open(&path) {
        Ok(file) => serde_json::from_reader(file).ok()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Cursor::default(),
        Err(_) => return None,
    };
    if cursor.offset == end || (session.is_some() && cursor.session.as_deref() == session) {
        return Some(());
    }
    let start = if cursor.offset <= end {
        cursor.offset
    } else {
        0
    };
    journal.seek(SeekFrom::Start(start)).ok()?;
    let mut latest = HashMap::new();
    let mut reader = BufReader::new(journal.take(end - start));
    let mut line = String::new();
    let mut sequence = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let row: NoticeEvent<'_> = serde_json::from_str(&line).ok()?;
        let Some(id) = row.id else { continue };
        sequence += 1;
        match row.op {
            Some("add" | "update") => {
                if let Some(key) = row
                    .key
                    .filter(|key| key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()))
                {
                    latest.insert(id.to_owned(), (sequence, key.to_owned()));
                }
            }
            Some("undo")
                if row
                    .undo_of
                    .is_none_or(|target| latest.get(id).is_some_and(|(_, key)| key == target)) =>
            {
                latest.remove(id);
            }
            Some("retire") => {
                latest.remove(id);
            }
            _ => {}
        }
    }
    if !latest.is_empty() {
        let index = Index::try_open(&vault.lore_dir()).ok()??;
        let scope = context.key().map(|key| format!("repo:{}", key.as_str()));
        let mut changes = Vec::new();
        let ids = latest.keys().map(String::as_str).collect::<Vec<_>>();
        let titles = index.active_titles_for_ids(scope.as_deref(), &ids).ok()?;
        for (id, title) in titles {
            if let Some((sequence, key)) = latest.remove(&id) {
                changes.push((sequence, lore_memory::session_start::title(&title), key));
            }
        }
        changes.sort_unstable_by_key(|(sequence, _, _)| std::cmp::Reverse(*sequence));
        let mut displayed = HashSet::new();
        changes.retain(|(_, title, _)| displayed.insert(title.clone()));
        for (_, title, key) in changes.iter().take(3) {
            writeln!(out, "Lore learned: {title} (undo: lore undo {key})").ok()?;
        }
        if changes.len() > 3 {
            writeln!(out, "and {} more", changes.len() - 3).ok()?;
        }
    }
    out.flush().ok()?;
    let mut file = tempfile::NamedTempFile::new_in(dir).ok()?;
    serde_json::to_writer(
        file.as_file_mut(),
        &Cursor {
            offset: end,
            session: session.map(str::to_owned),
        },
    )
    .ok()?;
    file.persist(path).ok()?;
    Some(())
}

#[cfg(test)]
mod notices_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn releasing_a_cursor_unlocks_outstanding_duplicate_handles() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let owner = file.reopen().unwrap();
        let duplicate = owner.try_clone().unwrap();
        let lock = CursorLock::try_acquire(owner).unwrap();
        assert!(matches!(
            file.as_file().try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(lock);
        file.as_file().try_lock().unwrap();
        drop(duplicate);
    }

    #[test]
    fn undo_only_suppresses_the_pending_notice_it_targets() {
        let temp = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(temp.path()).unwrap();
        let (note, _) = vault.add("---\ntype: fact\ntitle: Pin build images\nscope: global\n---\nUse immutable tags.\n").unwrap();
        let id = note.id.as_str();
        let older = "a".repeat(64);
        let newer = "b".repeat(64);
        let add = serde_json::json!({"op":"add","id":id,"key":older});
        let update = serde_json::json!({"op":"update","id":id,"key":newer});
        let journal = vault.lore_dir().join("log.jsonl");
        let notice = format!("Lore learned: Pin build images (undo: lore undo {newer})\n");
        for (client, target, outcome, expected) in [
            ("older-reverted", Some(&older), "reverted", notice.as_str()),
            ("older-conflict", Some(&older), "conflict", notice.as_str()),
            ("newer-reverted", Some(&newer), "reverted", ""),
            ("newer-conflict", Some(&newer), "conflict", ""),
            ("legacy", None, "", ""),
        ] {
            let undo = match target {
                Some(key) => {
                    serde_json::json!({"op":"undo","id":id,"undo_of":key,"outcome":outcome})
                }
                None => serde_json::json!({"op":"undo","id":id}),
            };
            fs::write(&journal, format!("{add}\n{update}\n{undo}\n")).unwrap();
            let mut out = Vec::new();
            write_notices(&vault, &RepoContext::NoRepo, client, Some("one"), &mut out).unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{client}");

            let mut out = Vec::new();
            write_notices(&vault, &RepoContext::NoRepo, client, Some("two"), &mut out).unwrap();
            assert!(out.is_empty(), "{client} replayed its notice");
        }
    }

    #[test]
    fn failed_delivery_keeps_the_notice_pending_and_a_busy_cursor_never_waits() {
        struct BrokenPipe;
        impl Write for BrokenPipe {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(temp.path()).unwrap();
        let (note, _) = vault.add("---\ntype: fact\ntitle: Pin build images\nscope: global\n---\nUse immutable tags.\n").unwrap();
        let key = "a".repeat(64);
        let event = serde_json::json!({"op":"add","id":note.id.as_str(),"key":key});
        fs::write(vault.lore_dir().join("log.jsonl"), format!("{event}\n")).unwrap();
        assert!(write_notices(
            &vault,
            &RepoContext::NoRepo,
            "codex",
            Some("one"),
            &mut BrokenPipe
        )
        .is_none());
        let lock = File::options()
            .write(true)
            .open(vault.lore_dir().join("notices/codex-global.lock"))
            .unwrap();
        let lock = CursorLock::try_acquire(lock).unwrap();
        let mut out = Vec::new();
        assert!(
            write_notices(&vault, &RepoContext::NoRepo, "codex", Some("one"), &mut out).is_none()
        );
        assert!(out.is_empty());
        drop(lock);
        write_notices(&vault, &RepoContext::NoRepo, "codex", Some("one"), &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Lore learned: Pin build images (undo: lore undo {key})\n")
        );
    }
}
