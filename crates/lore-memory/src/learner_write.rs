//! Path-scoped writes used by the session learner while it holds the vault lock.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::note::{Note, RelPath};
use crate::vault::{write_atomically, Vault, VaultError, WriteLock};

pub(crate) fn note_path(root: &Path, rel: &str) -> Result<PathBuf, VaultError> {
    RelPath::parse(rel).map_err(|e| VaultError::BadPath(rel.into(), e.to_string()))?;
    if !rel.ends_with(".md") || rel.split('/').any(|s| s.starts_with('.')) {
        return Err(VaultError::BadPath(
            rel.into(),
            "expected a note path".into(),
        ));
    }
    let mut path = root.to_owned();
    for part in rel.split('/') {
        path.push(part);
        match path.symlink_metadata() {
            Ok(m) if m.is_symlink() => return Err(VaultError::Conflict(rel.into())),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) => return Err(VaultError::Io(rel.into(), e)),
        }
    }
    Ok(root.join(rel))
}

fn contents(path: &Path) -> Result<Option<String>, VaultError> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(VaultError::Io(path.display().to_string(), e)),
    }
}

/// Refuse changed targets, including staged-only edits and an existing untracked file.
pub fn check(
    vault: &Vault,
    _lock: &WriteLock,
    rel: &str,
    before: Option<&str>,
) -> Result<(), VaultError> {
    let path = note_path(vault.root(), rel)?;
    if !vault.is_committed(rel)? || contents(&path)?.as_deref() != before {
        return Err(VaultError::Conflict(rel.into()));
    }
    Ok(())
}

/// Finish a journaled write. A completed commit may have since been edited by the owner.
pub fn publish(
    vault: &Vault,
    lock: &WriteLock,
    rel: &str,
    before: Option<&str>,
    after: &str,
    key: &str,
) -> Result<(), VaultError> {
    let path = note_path(vault.root(), rel)?;
    let note = Note::parse(after)?;
    let message = format!("learn: {} [{key}]", note.id.as_str());
    if !vault
        .git(&[
            "log",
            "-1",
            "--fixed-strings",
            &format!("--grep={message}"),
            "--format=%H",
            "--",
            rel,
        ])?
        .trim()
        .is_empty()
    {
        return Ok(());
    }
    // The intent was checked against HEAD before the journal was saved.
    // A new owner commit to this path takes precedence even when the current
    // working file happens to match the bytes in the pending journal.
    let tracked = !vault
        .git(&["ls-tree", "--name-only", "HEAD", "--", rel])?
        .is_empty();
    let head = if tracked {
        Some(vault.git(&["show", &format!("HEAD:{rel}")])?)
    } else {
        None
    };
    if head.as_deref() != before {
        return Err(VaultError::Conflict(rel.into()));
    }
    if contents(&path)?.as_deref() != Some(after) {
        check(vault, lock, rel, before)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| VaultError::Io(rel.into(), e))?;
        }
        write_atomically(&path, after)?;
    }
    if !vault
        .git(&["diff", "--cached", "--name-only", "--", rel])?
        .is_empty()
        && vault.git(&["show", &format!(":{rel}")])? != after
    {
        return Err(VaultError::Conflict(rel.into()));
    }
    vault.git(&["add", "--", rel])?;
    vault.git(&["commit", "-q", "-m", &message, "--", rel])?;
    vault.refresh_locked()?;
    Ok(())
}
