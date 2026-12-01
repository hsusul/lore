//! Recover an interrupted audit append from the committed withdrawal itself.
use super::{error, Result};
use crate::note::{Note, Status};
use crate::vault::Vault;
use serde_json::Value;

struct CommittedNote {
    path: String,
    text: String,
    status: Status,
}

fn notes_in_tree(vault: &Vault, revision: &str, id: &str) -> Result<Vec<CommittedNote>> {
    // Every supported representation of a ULID contains its literal ASCII
    // characters. Only parse Markdown containing those characters, using the
    // ordinary note parser to distinguish frontmatter from a body reference.
    let matches = vault.grep_tree(revision, id)?;
    let prefix = format!("{revision}:");
    let mut found = Vec::new();
    for name in matches.split('\0').filter(|n| !n.is_empty()) {
        let path = name
            .strip_prefix(&prefix)
            .ok_or_else(|| error("unexpected Git tree path"))?;
        if !path.ends_with(".md")
            || path.starts_with("_inbox/")
            || path.split('/').any(|part| part.starts_with('.'))
        {
            continue;
        }
        let raw = vault.git(&["show", name])?;
        if let Ok(note) = Note::parse(&raw) {
            if note.id.as_str() == id {
                found.push(CommittedNote {
                    path: path.to_owned(),
                    text: raw,
                    status: note.status,
                });
            }
        }
    }
    Ok(found)
}

/// Check the whole committed tree. A deletion at the original path may be a
/// rename which kept the note active elsewhere. Only scan trees for a candidate
/// carrying the actual trailer, after the start of this withdrawal.
pub(super) fn recovered(vault: &Vault, pending: &Value, id: &str) -> Result<Option<Value>> {
    let base = pending["undo_base"]
        .as_str()
        .or_else(|| pending["filed_revision"].as_str())
        .ok_or_else(|| error("missing filed revision"))?;
    let range = format!("{base}..HEAD");
    let grep = format!("--grep=Lore-Policy-Undo: {id}");
    const FORMAT: &str = concat!(
        "--format=%H%x09%cI%x09",
        "%(trailers:key=Lore-Policy-Undo,valueonly,unfold,separator=%x2c)%x09",
        "%(trailers:key=Lore-Policy-Overlap,valueonly,unfold,separator=%x2c)"
    );
    let candidates = vault.git(&[
        "log",
        "--reverse",
        "--ancestry-path",
        "--no-merges",
        "--fixed-strings",
        &grep,
        FORMAT,
        &range,
    ])?;
    for line in candidates.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [sha, at, withdrawal, overlap] = fields.as_slice() else {
            continue;
        };
        if *withdrawal != id {
            continue;
        }
        let after = notes_in_tree(vault, sha, id)?;
        if after.iter().any(|n| n.status == Status::Active) {
            continue;
        }
        let before = notes_in_tree(vault, &format!("{sha}^"), id)?;
        let mut row = pending.clone();
        match (before.as_slice(), after.as_slice()) {
            ([], [retired]) | ([_], [retired]) => {
                if before
                    .first()
                    .is_some_and(|old| old.path == retired.path && old.text == retired.text)
                {
                    continue;
                }
                row["current_path"] = retired.path.as_str().into();
                if let Ok(value) = overlap.parse::<bool>() {
                    row["overlap"] = value.into();
                }
            }
            ([old], []) if old.status == Status::Active => {
                if !vault
                    .git(&["ls-tree", "-z", sha, "--", &old.path])?
                    .is_empty()
                {
                    continue;
                }
                row["current_path"] = old.path.as_str().into();
                row["reason"] = "recorded the pending deletion of the policy note".into();
            }
            _ => continue,
        }
        row["undo_commit"] = (*sha).into();
        row["at"] = (*at).into();
        return Ok(Some(row));
    }
    Ok(None)
}
