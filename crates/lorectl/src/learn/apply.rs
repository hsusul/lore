use super::{ExistingNote, Operation, VerifiedOp, MAX_BODY_BYTES};
use crate::pause::Pauses;
use lore_memory::note::{Note, NoteDate, NoteId, RepoKey, RepoName, Scope, SourceRef, Status};
use lore_memory::recall::hybrid_candidates;
use lore_memory::repo::RepoContext;
use lore_memory::vault::{Vault, WriteLock};
use lore_memory::{duplicates, learner_write};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

const PENDING: &str = "learn-pending.json";
pub(crate) const LOG: &str = "log.jsonl";
pub(crate) const RECEIPTS: &str = "\n\n## Learner receipts\n";

fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn repo(cwd: &Path) -> Result<(RepoKey, Option<RepoName>), String> {
    match RepoContext::discover(cwd) {
        RepoContext::Repo { key, name, .. } => Ok((key, name)),
        _ => Err("learning requires a repository with an origin".into()),
    }
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub(super) fn existing(
    vault: &Vault,
    cwd: &Path,
    query: &str,
    pauses: &Pauses,
) -> Result<Vec<ExistingNote>, String> {
    let (key, _) = repo(cwd)?;
    {
        let lock = vault.lock().map_err(err)?;
        pauses.check_current(vault)?;
        finish_pending(vault, &lock)?;
    }
    let index = vault.index().map_err(err)?;
    let scope = Scope::Repo(key.clone());
    if index.count_active(Some(&scope.as_str())).map_err(err)? == 0 {
        return Ok(Vec::new());
    }

    let candidates = hybrid_candidates(&index, query, Some(&key), 20, |_| false).map_err(err)?;
    let mut notes = Vec::with_capacity(candidates.len());
    for hit in candidates {
        let raw = vault.read(&hit.path).map_err(err)?;
        let note = Note::parse(&raw).map_err(err)?;
        if note.id.as_str() != hit.id
            || (note.scope != scope && note.scope != Scope::Global)
            || note.status != Status::Active
            || note.contested_in(Some(&key))
        {
            continue;
        }
        let statement = note
            .body
            .split_once(RECEIPTS)
            .map_or(note.body.as_str(), |(body, _)| body);
        let (statement, _) = lore_memory::index::split_timeline(statement);
        let statement = lore_memory::index::without_receipts(statement);
        let mut end = statement.len().min(MAX_BODY_BYTES);
        while !statement.is_char_boundary(end) {
            end -= 1;
        }
        notes.push(ExistingNote {
            fingerprint: hash(&raw),
            id: hit.id,
            title: note.title.chars().take(300).collect(),
            body: statement[..end].into(),
            scope: note.scope.as_str().into_owned(),
        });
    }
    Ok(notes)
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Change {
    pub(crate) path: String,
    pub(crate) before: Option<String>,
    pub(crate) after: String,
    pub(crate) key: String,
    pub(crate) event: Value,
}

pub(crate) fn optional_file(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() => Err(format!("expected a regular file at {}", path.display())),
        Ok(_) => fs::read_to_string(path).map(Some).map_err(err),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(e)),
    }
}

pub(crate) fn replace(vault: &Vault, name: &str, content: &str) -> Result<(), String> {
    let mut temp = tempfile::NamedTempFile::new_in(vault.lore_dir()).map_err(err)?;
    temp.write_all(content.as_bytes()).map_err(err)?;
    temp.as_file().sync_all().map_err(err)?;
    temp.persist(vault.lore_dir().join(name)).map_err(err)?;
    Ok(())
}

pub(crate) fn log(vault: &Vault) -> Result<(String, Vec<Value>), String> {
    let raw = optional_file(&vault.lore_dir().join(LOG))?.unwrap_or_default();
    let events = raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .map_err(err)?;
    Ok((raw, events))
}

// Persist each note commit before its log event. The journal retains the intended
// bytes so recovery never needs another model call to reconstruct a partial batch.
pub(crate) fn finish_pending(vault: &Vault, lock: &WriteLock) -> Result<(), String> {
    crate::undo::recover(vault, lock)?;
    let pending = vault.lore_dir().join(PENDING);
    let Some(raw) = optional_file(&pending)? else {
        return Ok(());
    };
    let changes: Vec<Change> = serde_json::from_str(&raw).map_err(err)?;
    let (mut text, events) = log(vault)?;
    let mut keys: HashSet<String> = events
        .iter()
        .filter_map(|e| e["key"].as_str().map(str::to_owned))
        .collect();
    let size = text.len();
    for change in changes {
        if keys.insert(change.key.clone()) {
            learner_write::publish(
                vault,
                lock,
                &change.path,
                change.before.as_deref(),
                &change.after,
                &change.key,
            )
            .map_err(err)?;
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&change.event.to_string());
            text.push('\n');
        }
    }
    if text.len() != size {
        replace(vault, LOG, &text)?;
    }
    fs::remove_file(pending).map_err(err)
}

/// Publish a consolidation change only while the learned image is still current.
pub(crate) fn consolidate(
    vault: &Vault,
    path: &str,
    expected: &str,
    note: &Note,
    op: &str,
    reason: &str,
) -> Result<bool, String> {
    let lock = vault.lock().map_err(err)?;
    consolidate_locked(vault, &lock, path, expected, note, op, reason)
}

pub(crate) fn consolidate_locked(
    vault: &Vault,
    lock: &WriteLock,
    path: &str,
    expected: &str,
    note: &Note,
    op: &str,
    reason: &str,
) -> Result<bool, String> {
    finish_pending(vault, lock)?;
    if Pauses::load(vault)?.paused() || vault.read(path).map_err(err)? != expected {
        return Ok(false);
    }
    let before_note = Note::parse(expected).map_err(err)?;
    if before_note.id != note.id
        || before_note.status != Status::Active
        || !before_note.enforce.is_empty()
        || !before_note.enforce_errors.is_empty()
        || !before_note.contested_scopes.is_empty()
        || before_note.extra.unknown_keys().contains(&"pinned")
        || vault
            .notes()
            .map_err(err)?
            .iter()
            .filter(|(_, n)| n.id == note.id)
            .count()
            != 1
    {
        return Ok(false);
    }
    let (_, events) = log(vault)?;
    let Some(parent) = events.iter().rev().find(|e| e["id"] == note.id.as_str()) else {
        return Ok(false);
    };
    let digest = hash(expected);
    if parent["after_hash"] != digest || !matches!(parent["op"].as_str(), Some("add" | "update")) {
        return Ok(false);
    }
    let after = note.render();
    if after == expected {
        return Ok(false);
    }
    match learner_write::check(vault, lock, path, Some(expected)) {
        Ok(()) => {}
        Err(lore_memory::vault::VaultError::Conflict(_)) => return Ok(false),
        Err(error) => return Err(err(error)),
    }
    let key = hash(
        &json!([
            "consolidation",
            parent["key"],
            digest,
            op,
            reason,
            hash(&after)
        ])
        .to_string(),
    );
    if events.iter().any(|event| event["key"] == key) {
        return Ok(false);
    }
    let date = NoteDate::today().to_string();
    let event = json!({"op":op,"key":key,"id":note.id.as_str(),"title":note.title,
        "scope":note.scope.as_str(),"repo":parent["repo"],"agent":"consolidation",
        "session":key,"date":date,"reason":reason,"after_hash":hash(&after),
        "parent_key":parent["key"]});
    let change = Change {
        path: path.into(),
        before: Some(expected.into()),
        after,
        key,
        event,
    };
    replace(
        vault,
        PENDING,
        &serde_json::to_string(&[change]).map_err(err)?,
    )?;
    finish_pending(vault, lock)?;
    Ok(true)
}

pub(super) fn write(
    vault: &Vault,
    cwd: &Path,
    agent: &str,
    session: &str,
    pauses: &Pauses,
    ops: &[VerifiedOp],
    expected: &[ExistingNote],
) -> Result<bool, String> {
    let (key, name) = repo(cwd)?;
    let scope = Scope::Repo(key.clone());
    let source = SourceRef::parse(&format!("{agent}:{session}")).map_err(err)?;
    let lock = vault.lock().map_err(err)?;
    pauses.check_current(vault)?;
    finish_pending(vault, &lock)?;
    let all = vault.notes().map_err(err)?;
    let (_, events) = log(vault)?;
    let reverted: HashSet<&str> = events
        .iter()
        .filter(|event| event["op"] == "undo" && event["outcome"] == "reverted")
        .filter_map(|event| event["undo_of"].as_str())
        .collect();
    let mut changes: Vec<Change> = Vec::new();
    let mut paths = HashSet::new();
    let mut batch_keys = HashSet::new();
    for v in ops {
        let (kind, target, receipt, reason) = match &v.op {
            Operation::Add { receipt, .. } => ("add", None, receipt, receipt),
            Operation::Update { id, receipt, .. } => ("update", Some(id), receipt, receipt),
            Operation::Retire {
                id,
                reason,
                receipt,
            } => ("retire", Some(id), receipt, reason),
            Operation::None {} => continue,
        };
        let date = NoteDate::parse(v.date.get(..10).unwrap_or("")).map_err(err)?;
        let legacy_key = hash(
            &json!([
                scope.as_str(),
                agent,
                session,
                v.date,
                receipt,
                kind,
                target
            ])
            .to_string(),
        );
        let receipt_key = v.source.key(key.as_str(), agent, session);
        if crate::undo::suppressed(
            &events,
            &receipt_key,
            key.as_str(),
            agent,
            session,
            &v.date,
            receipt,
        ) {
            continue;
        }
        let op_key = hash(&json!(["lore-operation-v2", receipt_key, kind, target]).to_string());
        if events.iter().any(|e| {
            e["key"] == op_key || (e.get("receipt_key").is_none() && e["key"] == legacy_key)
        }) {
            continue;
        }
        if !batch_keys.insert(op_key.clone()) {
            return Err("duplicate learner operation".into());
        }
        // A second add may corroborate a note this same batch has not committed yet.
        let pending = if let Operation::Add { title, body, .. } = &v.op {
            changes.iter().rev().find_map(|c| {
                let n = Note::parse(&c.after).ok()?;
                (n.status == Status::Active
                    && duplicates::near_identical(&n.title, title)
                    && duplicates::agrees_with_note(&n, body))
                .then_some((c, n))
            })
        } else {
            None
        };
        let duplicate = match (&v.op, &pending) {
            (Operation::Add { title, body, .. }, None) => {
                duplicates::learner_duplicate(vault, &lock, &key, &all, title, body, |note| {
                    events
                        .iter()
                        .rev()
                        .find(|e| e["id"] == note.id.as_str())
                        .is_some_and(|e| e["receipt"].as_str() == Some(receipt.as_str()))
                })
                .map_err(err)?
            }
            _ => None,
        };
        // Retain the original add key above, even when its recorded operation is an update.
        let target = duplicate
            .map(|note| note.id.as_str())
            .or_else(|| target.map(String::as_str));
        let chained = pending.is_some();
        let kind = if duplicate.is_some() || chained {
            "update"
        } else {
            kind
        };
        let (mut note, before, old_path) = if let Some((change, n)) = pending {
            (n, Some(change.after.clone()), Some(change.path.as_str()))
        } else if let Some(id) = target {
            let mut matches = all.iter().filter(|(_, n)| n.id.as_str() == id);
            let (path, note) = matches.next().ok_or("unknown learner target")?;
            if matches.next().is_some()
                || note.scope != scope
                || note.status != Status::Active
                || note.contested_in(Some(&key))
            {
                return Err(format!("ineligible learner target {id}"));
            }
            let raw = vault.read(path).map_err(err)?;
            if Note::parse(&raw).map_err(err)? != *note {
                return Err(format!("learner target {id} changed while reading"));
            }
            let digest = hash(&raw);
            if duplicate.is_none()
                && !expected
                    .iter()
                    .any(|e| e.id == id && e.fingerprint == digest)
            {
                return Err(format!("learner target {id} changed since selection"));
            }
            if kind == "update"
                && events
                    .iter()
                    .rev()
                    .find(|e| {
                        e["id"] == id
                            && e["after_hash"].is_string()
                            && !e["key"].as_str().is_some_and(|key| reverted.contains(key))
                    })
                    .is_none_or(|e| e["after_hash"] != digest)
            {
                if duplicate.is_some() {
                    // The owner already has this instruction. Keep the edited file intact.
                    continue;
                }
                return Err(format!("preserving owner edits to {id}"));
            }
            (note.clone(), Some(raw), Some(path.as_str()))
        } else {
            let id = NoteId::generate();
            let mut n = Note::parse(&format!("---\nid: {}\ntype: convention\ntitle: Learned note\nscope: {}\nstatus: active\ncreated: {date}\n---\n", id.as_str(), scope)).map_err(err)?;
            n.enforce.extend(v.enforcement.clone());
            n.scope = scope.clone();
            n.repo = name.clone();
            (n, None, None)
        };
        if let Operation::Add { title, body, .. } | Operation::Update { title, body, .. } = &v.op {
            if title.trim().is_empty()
                || title.chars().any(char::is_control)
                || body.trim().is_empty()
            {
                return Err("a learned note needs a single-line title and a body".into());
            }
            if duplicate.is_none() && !chained {
                let history = note
                    .body
                    .split_once(RECEIPTS)
                    .map(|(_, past)| past)
                    .unwrap_or("");
                note.body = format!("{}{RECEIPTS}{history}", body.trim_end());
                note.title.clone_from(title);
                if before.is_none() {
                    note.add_title_alias();
                } else {
                    // A changed instruction no longer supports the former blocking rule.
                    note.enforce.clear();
                }
            }
        } else {
            note.status = Status::Retired;
            if !note.body.contains(RECEIPTS) {
                note.body.push_str(RECEIPTS);
            }
        }
        if receipt.trim().is_empty() || reason.trim().is_empty() {
            return Err("empty learner receipt or reason".into());
        }
        if !note.sources.contains(&source) {
            note.sources.push(source.clone());
        }
        note.body.push_str(&format!(
            "\n{} · {} · {}\n\n{}\n",
            v.date, source, scope, receipt
        ));
        let path = old_path.map(str::to_owned).unwrap_or_else(|| {
            let slug = note.rel_path();
            if all.iter().any(|(path, _)| path == &slug) || paths.contains(&slug) {
                format!("{}/{}.md", note.dir(), note.id.as_str())
            } else {
                slug
            }
        });
        if !chained {
            if !paths.insert(path.clone()) {
                return Err(format!("multiple operations target {path}"));
            }
            learner_write::check(vault, &lock, &path, before.as_deref()).map_err(err)?;
        }
        let after = note.render();
        Note::parse(&after).map_err(err)?;
        let event = json!({"op":kind,"key":op_key,"id":note.id.as_str(),"title":note.title,
            "scope":scope.as_str(),"repo":key.as_str(),"agent":agent,"session":session,"date":v.date,
            "reason":reason,"receipt":receipt,"after_hash":hash(&after),
            "receipt_version":1,"receipt_key":receipt_key,"receipt_source":v.source});
        changes.push(Change {
            path,
            before,
            after,
            key: op_key,
            event,
        });
    }
    publish_changes(vault, &lock, &changes)?;
    Ok(!changes.is_empty())
}

pub(crate) fn publish_changes(
    vault: &Vault,
    lock: &WriteLock,
    changes: &[Change],
) -> Result<(), String> {
    if !changes.is_empty() {
        replace(
            vault,
            PENDING,
            &serde_json::to_string(changes).map_err(err)?,
        )?;
        finish_pending(vault, lock)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let result = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }

    fn verified(op: Operation) -> VerifiedOp {
        let receipt = match &op {
            Operation::Add { receipt, .. }
            | Operation::Update { receipt, .. }
            | Operation::Retire { receipt, .. } => receipt,
            Operation::None {} => unreachable!(),
        };
        let source = super::super::ReceiptSource {
            turn_id: Some("fixture-turn".into()),
            record_id: None,
            timestamp: "2026-01-02T00:00:00Z".into(),
            occurrence: Some(0),
            line: 0,
            block: 0,
            block_sha256: hash(receipt),
            start_byte: 0,
            end_byte: receipt.len(),
        };
        VerifiedOp {
            op,
            enforcement: None,
            date: "2026-01-02".into(),
            source,
        }
    }

    #[test]
    fn consolidation_requires_the_latest_learned_bytes_and_logs_one_reversible_change() {
        let temp = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(&temp.path().join("vault")).unwrap();
        let (note, _) = vault
            .add("---\ntype: convention\ntitle: Fixture\nscope: global\n---\nA synthetic rule.\n")
            .unwrap();
        let path = note.rel_path();
        let before = vault.read(&path).unwrap();
        let mut retired = note.clone();
        retired.status = Status::Retired;
        let retire = || consolidate(&vault, &path, &before, &retired, "retire", "Anchors gone");
        assert!(!retire().unwrap());
        let event =
            json!({"key":"seed", "op":"add", "id":note.id.as_str(), "after_hash":hash(&before)});
        replace(&vault, LOG, &format!("{event}\n")).unwrap();
        let file = vault.root().join(&path);
        fs::write(&file, format!("{before}\nOwner annotation\n")).unwrap();
        git(vault.root(), &["add", "--", &path]);
        fs::write(&file, &before).unwrap();
        assert!(!retire().unwrap());
        git(vault.root(), &["restore", "--staged", "--", &path]);
        assert!(retire().unwrap());
        assert!(!retire().unwrap());
        let events = log(&vault).unwrap().1;
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["parent_key"], "seed");
        assert_eq!(events[1]["after_hash"], hash(&vault.read(&path).unwrap()));
    }

    #[test]
    fn existing_notes_rank_the_older_matching_rule_and_bound_its_prompt_excerpt() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir(&cwd).unwrap();
        git(&cwd, &["init", "-q"]);
        git(
            &cwd,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/team/project.git",
            ],
        );
        let (key, _) = repo(&cwd).unwrap();
        let scope = Scope::Repo(key);
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        // Every distractor sorts ahead of the target by id.
        for i in 0..25 {
            let (scope, title, body) = match i {
                0 => (
                    scope.to_string(),
                    "Database migration rollbacks",
                    format!(
                        "Keep rollback migrations. {}{RECEIPTS}old receipt",
                        "é".repeat(4400)
                    ),
                ),
                1 => (
                    "global".into(),
                    "Database migration checklist",
                    format!("Document rollback procedures.{RECEIPTS}private backlog"),
                ),
                2 => (
                    "repo:2222222222222222".into(),
                    "Database migration rollback elsewhere",
                    "Foreign rule.".into(),
                ),
                _ => (
                    scope.to_string(),
                    "Compost the vegetable peelings",
                    "Rinse garden tools after planting.".into(),
                ),
            };
            let raw = format!("---\nid: {i:026}\ntype: convention\ntitle: {title}\nscope: {scope}\nstatus: active\ncreated: 2026-01-02\n---\n{body}\n");
            fs::write(vault.root().join(format!("{i}.md")), raw).unwrap();
        }
        let notes = existing(
            &vault,
            &cwd,
            "Include rollback procedures for every database migration.",
            &Pauses::default(),
        )
        .unwrap();
        assert_eq!(notes.len(), 20);
        let target = notes
            .iter()
            .position(|n| n.id == format!("{:026}", 0))
            .unwrap();
        assert!(target < 2);
        assert!((MAX_BODY_BYTES - 1..=MAX_BODY_BYTES).contains(&notes[target].body.len()));
        let global = notes.iter().find(|n| n.scope == "global").unwrap();
        assert_eq!(global.body.trim(), "Document rollback procedures.");
        assert!(!notes.iter().any(|n| n.id == format!("{:026}", 2)));
    }

    #[test]
    fn repeated_adds_attach_receipts_without_overwriting_or_crossing_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir(&cwd).unwrap();
        git(&cwd, &["init", "-q"]);
        git(
            &cwd,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/team/proj.git",
            ],
        );
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        let add = |title: &str, body: &str, quote: &str| {
            verified(Operation::Add {
                enforce: None,
                title: title.into(),
                body: body.into(),
                receipt: quote.into(),
            })
        };
        let run =
            |ops: &[VerifiedOp]| write(&vault, &cwd, "codex", "demo", &Pauses::default(), ops, &[]);
        let body = "use short labels for every synthetic fixture.";
        let first = add("Short fixture labels", body, "Keep fixture labels short.");
        let second = add("Short fixture labels", body, "Short labels again please.");
        run(&[first, second]).unwrap();
        let corroborate = || {
            add(
                "Short labels for fixtures",
                "Please use short labels for each synthetic fixture.",
                "Please use short labels.",
            )
        };
        run(&[corroborate()]).unwrap();
        run(&[corroborate()]).unwrap();
        let paraphrase = || {
            add(
                "Short labels for fixtures",
                "Keep labels short when creating synthetic fixtures.",
                "Please use short labels.",
            )
        };
        for _ in 0..2 {
            write(
                &vault,
                &cwd,
                "codex",
                "later",
                &Pauses::default(),
                &[paraphrase()],
                &[],
            )
            .unwrap();
        }
        let notes = vault.notes().unwrap();
        assert_eq!(notes.len(), 1);
        let (path, note) = &notes[0];
        assert_eq!(note.title, "Short fixture labels");
        assert!(note.body.contains("Please use short labels."));
        assert!(note.body.contains("Short labels again please."));
        let events = log(&vault).unwrap().1;
        assert_eq!(
            events
                .iter()
                .map(|e| e["op"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["add", "update", "update", "update"]
        );
        assert!(events.iter().all(|e| e["id"] == note.id.as_str()));

        let bytes = vault
            .read(path)
            .unwrap()
            .replace("Short fixture labels", "Short labels for fixtures");
        fs::write(vault.root().join(path), &bytes).unwrap();
        run(&[add(
            "Short labels for fixtures",
            body,
            "Use the same short labels.",
        )])
        .unwrap();
        assert_eq!(vault.read(path).unwrap(), bytes);
        assert_eq!(log(&vault).unwrap().1.len(), 4);
        run(&[add(
            "Short fixture labels",
            "Never use short labels for any synthetic fixture.",
            "Use full labels instead.",
        )])
        .unwrap();
        assert_eq!(vault.notes().unwrap().len(), 2);
        git(
            &cwd,
            &[
                "remote",
                "set-url",
                "origin",
                "https://example.invalid/team/other.git",
            ],
        );
        run(&[corroborate()]).unwrap();
        assert_eq!(vault.notes().unwrap().len(), 3);
    }

    #[test]
    fn writes_only_its_note_preserves_owner_edits_and_recovers_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir(&cwd).unwrap();
        git(&cwd, &["init", "-q"]);
        git(
            &cwd,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/team/project.git",
            ],
        );
        let (v, _) = Vault::init(&dir.path().join("vault")).unwrap();
        fs::write(v.root().join("unrelated"), "staged").unwrap();
        git(v.root(), &["add", "unrelated"]);
        fs::write(v.root().join("unrelated"), "unstaged").unwrap();
        let apply = |op, snapshot: &[ExistingNote]| {
            write(
                &v,
                &cwd,
                "codex",
                "demo",
                &Pauses::default(),
                &[verified(op)],
                snapshot,
            )
        };
        let add = || Operation::Add {
            enforce: None,
            title: "Fixture labels".into(),
            body: "Use short labels.".into(),
            receipt: "Use short labels.".into(),
        };
        apply(add(), &[]).unwrap();
        apply(add(), &[]).unwrap();
        let snaps = existing(
            &v,
            &cwd,
            "Fixture labels and handwritten notes",
            &Pauses::default(),
        )
        .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(log(&v).unwrap().1.len(), 1);
        let id = &snaps[0].id;
        let update = || Operation::Update {
            id: id.clone(),
            title: "Fixture labels".into(),
            body: "Use full labels.".into(),
            receipt: "Use full labels.".into(),
        };
        let (path, _) = &v.notes().unwrap()[0];
        // Replay the exact recovery image after Git committed the note but
        // before either the log event or cursor could be recorded.
        let head = git(v.root(), &["rev-parse", "HEAD"]);
        let event = log(&v).unwrap().1.remove(0);
        let pending = Change {
            path: path.clone(),
            before: None,
            after: v.read(path).unwrap(),
            key: event["key"].as_str().unwrap().into(),
            event,
        };
        fs::remove_file(v.lore_dir().join(LOG)).unwrap();
        replace(&v, PENDING, &serde_json::to_string(&[pending]).unwrap()).unwrap();
        assert_eq!(
            existing(
                &v,
                &cwd,
                "Fixture labels and handwritten notes",
                &Pauses::default()
            )
            .unwrap()
            .len(),
            1
        );
        assert_eq!(head, git(v.root(), &["rev-parse", "HEAD"]));
        let mut recovered = log(&v).unwrap().1.remove(0);
        assert_eq!(recovered["receipt_version"], 1);
        assert_ne!(recovered["key"], recovered["receipt_key"]);
        assert_eq!(
            recovered["receipt_source"]["end_byte"],
            "Use short labels.".len()
        );

        // A vault upgraded after the original learn commit must not replay that operation.
        recovered.as_object_mut().unwrap().remove("receipt_key");
        recovered.as_object_mut().unwrap().remove("receipt_source");
        recovered.as_object_mut().unwrap().remove("receipt_version");
        recovered["key"] = json!(hash(
            &json!([
                recovered["scope"],
                "codex",
                "demo",
                "2026-01-02",
                "Use short labels.",
                "add",
                null
            ])
            .to_string()
        ));
        replace(&v, LOG, &format!("{recovered}\n")).unwrap();
        apply(add(), &[]).unwrap();
        assert_eq!(head, git(v.root(), &["rev-parse", "HEAD"]));
        assert_eq!(log(&v).unwrap().1, [recovered]);

        apply(update(), &snaps).unwrap();
        let full = v.root().join(path);
        let mut hand = fs::read_to_string(&full).unwrap();
        hand.push_str("\nOwner annotation\n");
        fs::write(&full, &hand).unwrap();
        assert!(apply(
            Operation::Update {
                id: id.clone(),
                title: "Stale".into(),
                body: "Discard.".into(),
                receipt: "Discard.".into()
            },
            &snaps
        )
        .is_err());
        git(v.root(), &["add", "--", path]);
        git(v.root(), &["commit", "-qm", "owner edit", "--", path]);
        let changed = existing(
            &v,
            &cwd,
            "Fixture labels and handwritten notes",
            &Pauses::default(),
        )
        .unwrap();
        assert!(apply(
            Operation::Update {
                id: id.clone(),
                title: "Stale".into(),
                body: "Discard.".into(),
                receipt: "Discard.".into()
            },
            &changed
        )
        .is_err());
        apply(
            Operation::Retire {
                id: id.clone(),
                reason: "Convention withdrawn".into(),
                receipt: "Stop requiring full labels.".into(),
            },
            &changed,
        )
        .unwrap();
        assert!(existing(
            &v,
            &cwd,
            "Fixture labels and handwritten notes",
            &Pauses::default()
        )
        .unwrap()
        .is_empty());
        assert!(v.read(path).unwrap().contains("Owner annotation"));
        assert_eq!(git(v.root(), &["show", ":unrelated"]), "staged");
        assert_eq!(
            fs::read_to_string(v.root().join("unrelated")).unwrap(),
            "unstaged"
        );
        assert_eq!(
            log(&v)
                .unwrap()
                .1
                .iter()
                .map(|e| e["op"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["add", "update", "retire"]
        );
        let (repo_key, _) = repo(&cwd).unwrap();
        let (handwritten, _) = v.add(&format!("---\ntype: convention\ntitle: Handwritten\nscope: repo:{}\n---\nMy original text.\n", repo_key.as_str())).unwrap();
        let snapshot = existing(
            &v,
            &cwd,
            "Fixture labels and handwritten notes",
            &Pauses::default(),
        )
        .unwrap();
        let replace_owner_note = Operation::Update {
            id: handwritten.id.as_str().into(),
            title: "Replacement".into(),
            body: "Overwrite the owner".into(),
            receipt: "Use new wording".into(),
        };
        assert!(apply(replace_owner_note, &snapshot).is_err());
        assert_eq!(
            v.notes()
                .unwrap()
                .iter()
                .find(|(_, n)| n.id == handwritten.id)
                .unwrap()
                .1
                .body,
            handwritten.body
        );
    }
}
