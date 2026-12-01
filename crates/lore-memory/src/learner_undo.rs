//! Invert a single learner commit independently in HEAD, the index and the working note.
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::learner_write::note_path;
use crate::note::{Note, NoteId};
use crate::vault::{write_atomically, Vault, VaultError, WriteLock};

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Reverted(String),
    AlreadyReverted(String),
    Conflict,
}

type Result<T> = std::result::Result<T, VaultError>;
type Blob = Option<String>;

fn io(e: std::io::Error) -> VaultError {
    VaultError::Io("undo learner change".into(), e)
}

fn commit_for(v: &Vault, message: &str) -> Result<Option<String>> {
    let log = v.git(&[
        "log",
        "--fixed-strings",
        &format!("--grep={message}"),
        "--format=%H%x09%s",
    ])?;
    Ok(log
        .lines()
        .filter_map(|s| s.split_once('\t'))
        .find(|(_, subject)| *subject == message)
        .map(|(oid, _)| oid.to_owned()))
}

fn entry(v: &Vault, tree: Option<&str>, path: &str) -> Result<Blob> {
    let text = match tree {
        Some(tree) => v.git(&[
            "ls-tree",
            "--format=%(objectmode) %(objectname)",
            tree,
            "--",
            path,
        ])?,
        None => v.git(&[
            "ls-files",
            "--format=%(objectmode) %(objectname) %(stage)",
            "--",
            path,
        ])?,
    };
    let parts: Vec<_> = text.split_whitespace().collect();
    match parts.as_slice() {
        [] => Ok(None),
        ["100644", oid] | ["100644", oid, "0"] => Ok(Some((*oid).to_string())),
        _ => Err(VaultError::Conflict(path.into())),
    }
}

fn work_blob(v: &Vault, rel: &str) -> Result<Blob> {
    let path = note_path(v.root(), rel)?;
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(Some(
            v.git(&["hash-object", "-w", "--no-filters", "--", rel])?
                .trim()
                .into(),
        )),
        Ok(_) => Err(VaultError::Conflict(rel.into())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(e)),
    }
}

fn update_index(v: &Vault, index: Option<&Path>, rel: &str, oid: &Blob) -> Result<()> {
    match oid {
        Some(oid) => v.git_with_index(
            index,
            &["update-index", "--add", "--cacheinfo", "100644", oid, rel],
        )?,
        None => v.git_with_index(index, &["update-index", "--force-remove", "--", rel])?,
    };
    Ok(())
}

fn inverse(
    v: &Vault,
    scratch: &Path,
    id: &str,
    current: &Blob,
    after: &str,
    before: &Blob,
) -> Result<Blob> {
    let Some(current) = current else {
        return Ok(None);
    };
    if current == after {
        return Ok(before.clone());
    }
    let Some(before) = before else {
        return Err(VaultError::Conflict(id.into()));
    };
    let text = v.git(&["cat-file", "blob", current])?;
    if !Note::parse(&text).is_ok_and(|n| n.id.as_str() == id) {
        return Err(VaultError::Conflict(id.into()));
    }
    let paths = ["current", "after", "before"].map(|s| scratch.join(s));
    for (p, t) in paths.iter().zip([
        text,
        v.git(&["cat-file", "blob", after])?,
        v.git(&["cat-file", "blob", before])?,
    ]) {
        fs::write(p, t).map_err(io)?;
    }
    let arg = |i: usize| {
        paths[i]
            .to_str()
            .ok_or_else(|| VaultError::BadPath(id.into(), "non-UTF-8 scratch directory".into()))
    };
    // Git's text output must round-trip before it can replace owner-edited bytes.
    if v.git(&["hash-object", "--no-filters", "--", arg(0)?])?
        .trim()
        != current
    {
        return Err(VaultError::Conflict(id.into()));
    }
    let merged = v
        .git(&["merge-file", "-p", "--", arg(0)?, arg(1)?, arg(2)?])
        .map_err(|e| match e {
            VaultError::Git(_, ref msg) if msg.is_empty() => VaultError::Conflict(id.into()),
            other => other,
        })?;
    fs::write(&paths[0], merged).map_err(io)?;
    Ok(Some(
        v.git(&["hash-object", "-w", "--no-filters", "--", arg(0)?])?
            .trim()
            .into(),
    ))
}

#[derive(Serialize, Deserialize)]
struct Intent {
    rel: String,
    parent: String,
    commit: String,
    staged: [Blob; 2],
    working: [Blob; 2],
}

impl Intent {
    fn finish(&self, v: &Vault) -> Result<()> {
        let rel = &self.rel;
        let path = note_path(v.root(), rel)?;
        let head = v.git(&["rev-parse", "HEAD"])?;
        // HEAD moves last. A completed commit takes precedence over subsequent owner edits.
        if head.trim() == self.parent {
            let work = work_blob(v, rel)?;
            let stage = entry(v, None, rel)?;
            if !self.staged.contains(&stage) || !self.working.contains(&work) {
                return Err(VaultError::Conflict(rel.clone()));
            }
            if work != self.working[1] {
                match &self.working[1] {
                    Some(oid) => {
                        let mut tmp = tempfile::NamedTempFile::new_in(v.lore_dir()).map_err(io)?;
                        tmp.as_file()
                            .set_permissions(fs::metadata(&path).map_err(io)?.permissions())
                            .map_err(io)?;
                        tmp.write_all(v.git(&["cat-file", "blob", oid])?.as_bytes())
                            .map_err(io)?;
                        tmp.persist(&path).map_err(|e| io(e.error))?;
                    }
                    None => fs::remove_file(&path).map_err(io)?,
                }
            }
            if stage != self.staged[1] {
                update_index(v, None, rel, &self.staged[1])?;
            }
            v.git(&["update-ref", "HEAD", &self.commit, &self.parent])?;
        } else {
            v.git(&["merge-base", "--is-ancestor", &self.commit, "HEAD"])?;
        }
        v.refresh_locked()?;
        fs::remove_file(v.lore_dir().join("undo-pending.json")).map_err(io)
    }
}

/// Reverse the committed change identified by the learner's original event key.
pub fn undo(v: &Vault, _lock: &WriteLock, id: &str, key: &str) -> Result<Outcome> {
    let journal = v.lore_dir().join("undo-pending.json");
    match fs::read(&journal) {
        Ok(bytes) => serde_json::from_slice::<Intent>(&bytes)
            .map_err(|e| io(e.into()))?
            .finish(v)?,
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(io(e)),
    }
    match invert(v, id, key, &journal) {
        Err(VaultError::Conflict(_)) => Ok(Outcome::Conflict),
        other => other,
    }
}

fn invert(v: &Vault, id: &str, key: &str, journal: &Path) -> Result<Outcome> {
    if NoteId::parse(id).is_err()
        || key.is_empty()
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(VaultError::NotFound(id.into()));
    }
    let undo_message = format!("undo: {id} [{key}]");
    if let Some(commit) = commit_for(v, &undo_message)? {
        return Ok(Outcome::AlreadyReverted(commit));
    }
    let learned = commit_for(v, &format!("learn: {id} [{key}]"))?
        .ok_or_else(|| VaultError::NotFound(key.into()))?;
    let files = v.git(&[
        "diff-tree",
        "--no-commit-id",
        "--name-only",
        "-z",
        "-r",
        &learned,
    ])?;
    let paths: Vec<_> = files.split_terminator('\0').collect();
    let [original] = paths.as_slice() else {
        return Ok(Outcome::Conflict);
    };
    let Some(after) = entry(v, Some(&learned), original)? else {
        return Ok(Outcome::Conflict);
    };
    if Note::parse(&v.git(&["cat-file", "blob", &after])?)?
        .id
        .as_str()
        != id
    {
        return Ok(Outcome::Conflict);
    }
    let before = entry(v, Some(&format!("{learned}^")), original)?;
    let matching: Vec<_> = v
        .notes()?
        .into_iter()
        .filter(|(_, n)| n.id.as_str() == id)
        .collect();
    let [(rel, _)] = matching.as_slice() else {
        return Ok(Outcome::Conflict);
    };
    let scratch = tempfile::tempdir_in(v.lore_dir()).map_err(io)?;
    let parent = v.git(&["rev-parse", "HEAD"])?.trim().to_string();
    let head = entry(v, Some(&parent), rel)?;
    if head.is_none() {
        return Ok(Outcome::Conflict);
    }
    let stage = entry(v, None, rel)?;
    let work = work_blob(v, rel)?;
    let reverse = |current| inverse(v, scratch.path(), id, current, &after, &before);
    let head_after = reverse(&head)?;
    let stage_after = reverse(&stage)?;
    let work_after = reverse(&work)?;
    let index = scratch.path().join("index");
    v.git_with_index(Some(&index), &["read-tree", &parent])?;
    update_index(v, Some(&index), rel, &head_after)?;
    let tree = v.git_with_index(Some(&index), &["write-tree"])?;
    let commit = v
        .git(&[
            "commit-tree",
            tree.trim(),
            "-p",
            &parent,
            "-m",
            &undo_message,
        ])?
        .trim()
        .to_string();
    let intent = Intent {
        rel: rel.clone(),
        parent,
        commit: commit.clone(),
        staged: [stage, stage_after],
        working: [work, work_after],
    };
    write_atomically(
        journal,
        &serde_json::to_string(&intent).map_err(|e| io(e.into()))?,
    )?;
    intent.finish(v)?;
    Ok(Outcome::Reverted(commit))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::learner_write;
    const DRAFT: &str =
        "---\ntype: fact\ntitle: Fixture rule\n---\nold rule\n\none\ntwo\nthree\nfour\nfive\n";
    fn changed(v: &Vault) -> (String, String, String) {
        let (note, _) = v.add(DRAFT).unwrap();
        let rel = note.rel_path();
        let before = v.read(&rel).unwrap();
        let after = before.replace("old rule", "new rule");
        learner_write::publish(v, &v.lock().unwrap(), &rel, Some(&before), &after, "update")
            .unwrap();
        (rel, note.id.as_str().to_string(), after)
    }
    #[test]
    fn inverse_keeps_three_layers_after_a_rename_and_other_staging() {
        let dir = tempfile::tempdir().unwrap();
        let (v, _) = Vault::init(dir.path()).unwrap();
        let (original, id, after) = changed(&v);
        let rel = "global/renamed.md";
        v.git(&["mv", "--", &original, rel]).unwrap();
        let path = dir.path().join(rel);
        let committed = format!("{after}\nowner commit\n");
        fs::write(&path, &committed).unwrap();
        v.git(&["add", "--", rel]).unwrap();
        v.git(&["commit", "-qm", "rename and edit"]).unwrap();
        let staged = format!("{committed}owner stage\n");
        fs::write(&path, &staged).unwrap();
        v.git(&["add", "--", rel]).unwrap();
        let working = format!("{staged}owner work\n");
        fs::write(&path, &working).unwrap();
        fs::write(dir.path().join("unrelated"), "keep staged").unwrap();
        v.git(&["add", "unrelated"]).unwrap();
        let parent = v.git(&["rev-parse", "HEAD"]).unwrap();
        let lock = v.lock().unwrap();
        let first = undo(&v, &lock, &id, "update").unwrap();
        let head = v.git(&["rev-parse", "HEAD"]).unwrap().trim().to_string();
        assert_eq!(first, Outcome::Reverted(head.clone()));
        assert_eq!(
            undo(&v, &lock, &id, "update").unwrap(),
            Outcome::AlreadyReverted(head)
        );
        assert_eq!(v.git(&["rev-parse", "HEAD^"]).unwrap(), parent);
        assert_eq!(
            v.git(&["show", "HEAD:global/renamed.md"]).unwrap(),
            committed.replace("new rule", "old rule")
        );
        assert_eq!(
            v.git(&["show", ":global/renamed.md"]).unwrap(),
            staged.replace("new rule", "old rule")
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            working.replace("new rule", "old rule")
        );
        assert_eq!(
            v.git(&["diff", "--name-only", "HEAD^", "HEAD"])
                .unwrap()
                .trim(),
            rel
        );
        assert_eq!(v.git(&["show", ":unrelated"]).unwrap(), "keep staged");
    }

    #[test]
    fn retry_finishes_an_interrupted_retirement_inverse_once() {
        let dir = tempfile::tempdir().unwrap();
        let (v, _) = Vault::init(dir.path()).unwrap();
        let (rel, id, active) = changed(&v);
        let retired = active.replace("status: active", "status: retired");
        assert_ne!(active, retired);
        let lock = v.lock().unwrap();
        learner_write::publish(&v, &lock, &rel, Some(&active), &retired, "retire").unwrap();
        let head = v.git(&["rev-parse", "HEAD"]).unwrap();
        let busy = dir.path().join(".git/index.lock");
        fs::write(&busy, "").unwrap();
        assert!(undo(&v, &lock, &id, "retire").is_err());
        assert_eq!(v.git(&["rev-parse", "HEAD"]).unwrap(), head);
        fs::remove_file(busy).unwrap();
        let done = undo(&v, &lock, &id, "retire").unwrap();
        assert!(matches!(done, Outcome::AlreadyReverted(_)));
        assert_eq!(undo(&v, &lock, &id, "retire").unwrap(), done);
        assert_eq!(v.git(&["rev-parse", "HEAD^"]).unwrap(), head);
        assert_eq!(v.read(&rel).unwrap(), active);
        assert!(v.git(&["status", "--porcelain"]).unwrap().is_empty());
    }

    #[test]
    fn overlap_preserves_all_state_and_pristine_addition_can_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (v, _) = Vault::init(dir.path()).unwrap();
        let (rel, id, after) = changed(&v);
        let own = after.replace("new rule", "owner rule");
        fs::write(dir.path().join(&rel), &own).unwrap();
        let head = v.git(&["rev-parse", "HEAD"]).unwrap();
        let lock = v.lock().unwrap();
        assert_eq!(undo(&v, &lock, &id, "update").unwrap(), Outcome::Conflict);
        assert_eq!(v.git(&["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(v.read(&rel).unwrap(), own);
        assert_eq!(v.git(&["show", &format!(":{rel}")]).unwrap(), after);
        let text = after.replace(&id, NoteId::generate().as_str());
        let added = Note::parse(&text).unwrap();
        let add_path = "global/another.md";
        learner_write::publish(&v, &lock, add_path, None, &text, "addition").unwrap();
        fs::write(dir.path().join(add_path), format!("{text}owner addition\n")).unwrap();
        assert_eq!(
            undo(&v, &lock, added.id.as_str(), "addition").unwrap(),
            Outcome::Conflict
        );
        fs::write(dir.path().join(add_path), text).unwrap();
        assert!(matches!(
            undo(&v, &lock, added.id.as_str(), "addition").unwrap(),
            Outcome::Reverted(_)
        ));
        assert!(!dir.path().join(add_path).exists());
    }
}
