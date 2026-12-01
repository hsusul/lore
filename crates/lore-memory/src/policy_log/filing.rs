use super::{append, error, event, events, expire_locked, instant, stamp, FilingEvidence, Result};
use crate::inbox::{append_timeline, Proposal, TIMELINE_HEADING};
use crate::note::{Note, NoteDate, NoteId, Status};
use crate::review::{self, Accepted};
use crate::vault::{write_atomically, Added, Vault, VaultError};
use serde_json::Value;
use time::{Duration, OffsetDateTime};

fn commit_for(vault: &Vault, trailer: &str, id: &str) -> Result<Option<String>> {
    let key = format!("--grep={trailer}: {id}");
    let sha = vault.git(&["log", "-1", "--fixed-strings", &key, "--format=%H"])?;
    Ok((!sha.trim().is_empty()).then(|| sha.trim().to_owned()))
}

fn note_at(vault: &Vault, sha: &str, rel: &str) -> Result<Note> {
    Ok(Note::parse(&vault.git(&["show", &format!("{sha}:{rel}")])?).map_err(VaultError::from)?)
}

fn accepted(row: &Value, outcome: Added) -> Result<Accepted> {
    Ok(Accepted {
        rel: row["path"]
            .as_str()
            .ok_or_else(|| error("invalid filing path"))?
            .into(),
        id: NoteId::parse(
            row["note_id"]
                .as_str()
                .ok_or_else(|| error("invalid note ID"))?,
        )
        .map_err(error)?,
        updated: false,
        outcome,
    })
}

fn finish(vault: &Vault, prepared: &Value, sha: &str, now: OffsetDateTime) -> Result<Value> {
    let mut row = prepared.clone();
    let id = row["proposal_id"]
        .as_str()
        .ok_or_else(|| error("invalid filing"))?
        .to_owned();
    let names = vault.git(&["show", "--name-only", "--format=", sha])?;
    let rel = names
        .lines()
        .next()
        .ok_or_else(|| error("empty policy commit"))?;
    let filed = note_at(vault, sha, rel)?;
    row["path"] = rel.into();
    if filed.id.as_str() != id {
        return Err(error("policy commit contains a different note"));
    }
    row["outcome"] = "filed".into();
    row["note_id"] = filed.id.as_str().into();
    row["commit"] = sha.into();
    row["filed_revision"] = sha.into();
    // Keep the original decision time for the noninteractive undo deadline,
    // even if recovery publishes the journal weeks after the note commit.
    row["recorded_at"] = stamp(now)?.into();
    append(vault, Some(&format!("filed:{id}")), &row)?;
    vault.refresh_locked()?;
    Ok(row)
}

/// Validate fresh evidence under the same lock used by scope activation and note writes.
pub fn file(
    vault: &Vault,
    proposal_id: &str,
    now: OffsetDateTime,
    recheck: impl FnOnce(&Proposal) -> std::result::Result<FilingEvidence, String>,
) -> Result<Accepted> {
    let _lock = vault.lock()?;
    expire_locked(vault, now)?;
    let p = review::find_proposal(vault, proposal_id)?;
    let history = events(vault)?;
    if let Some(row) = history
        .iter()
        .find(|e| e["proposal_id"] == proposal_id && e["outcome"] == "filed")
    {
        vault.refresh_locked()?;
        return accepted(row, Added::Unchanged);
    }
    if let Some(prepared) = history
        .iter()
        .rev()
        .find(|e| e["proposal_id"] == proposal_id && e["outcome"] == "filing")
    {
        if let Some(sha) = commit_for(vault, "Lore-Policy-Filing", proposal_id)? {
            return accepted(&finish(vault, prepared, &sha, now)?, Added::Unchanged);
        }
    }
    if history.iter().any(|e| {
        e["proposal_id"] == proposal_id
            && matches!(
                e["outcome"].as_str(),
                Some("expired" | "duplicate" | "dropped")
            )
    }) || review::decisions(vault)?.contains_key(&p.id)
        || !review::proposal_commits(vault, Some(&p.id))?.is_empty()
    {
        return Err(error("proposal already has a decision"));
    }
    if !p.enforce.is_empty() || p.relation.is_some() {
        return Err(error("automatic filing requires a new advisory note"));
    }
    let proof = recheck(&p).map_err(error)?;
    if proof.receipts.is_empty() || proof.version.trim().is_empty() {
        return Err(error("verified receipt IDs and policy version required"));
    }
    let group = super::hold_group(proposal_id, &proof.receipts);
    if history
        .iter()
        .any(|e| e["outcome"] == "expired" && e["group"] == group)
    {
        return Err(error(
            "the same held receipts already expired; new evidence is required",
        ));
    }
    if let Some(reason) = suppression(vault, &p, &proof)? {
        return Err(error(reason));
    }
    let began = history
        .iter()
        .find(|r| r["proposal_id"] == proposal_id && r["outcome"] == "filing")
        .map(|r| instant(r, "at"))
        .transpose()?
        .unwrap_or(now);
    let date = NoteDate::parse(&began.date().to_string()).map_err(error)?;
    let note = p.note(p.id.clone(), date);
    let rel = note.rel_path();
    if let Some((other, _)) = vault
        .notes()?
        .into_iter()
        .find(|(path, n)| n.id == p.id && *path != rel)
    {
        return Err(VaultError::DuplicateId {
            id: proposal_id.into(),
            existing: other,
        }
        .into());
    }
    let mut row = event("filing", &p.scope.as_str(), Some(proposal_id), &proof, now)?;
    row["path"] = rel.clone().into();
    row["note_id"] = p.id.as_str().into();
    row["rule"] = p.title.clone().into();
    // Persist the decision and evidence before a working-tree or index write.
    let key = blake3::hash(
        serde_json::json!([
            proposal_id,
            rel,
            proof.version,
            proof.receipts,
            p.title,
            p.body
        ])
        .to_string()
        .as_bytes(),
    );
    append(vault, Some(&format!("filing:{key}")), &row)?;
    let (accepted_note, _) = review::create_locked(vault, &p, None, date, true)?;
    let sha = commit_for(vault, "Lore-Policy-Filing", proposal_id)?
        .ok_or_else(|| error("missing policy filing commit"))?;
    finish(vault, &row, &sha, now)?;
    Ok(accepted_note)
}

/// Complete the journal for commits left between Git and audit/index publication.
pub fn recover(vault: &Vault, now: OffsetDateTime) -> Result<()> {
    let _lock = vault.lock()?;
    let history = events(vault)?;
    let mut seen = std::collections::BTreeSet::new();
    for e in history.iter().rev() {
        let Some(id) = e["proposal_id"].as_str() else {
            continue;
        };
        if e["outcome"] == "filing"
            && seen.insert(id)
            && !history
                .iter()
                .any(|r| r["outcome"] == "filed" && r["proposal_id"] == id)
        {
            if let Some(sha) = commit_for(vault, "Lore-Policy-Filing", id)? {
                finish(vault, e, &sha, now)?;
            }
        } else if e["outcome"] == "undoing"
            && !history
                .iter()
                .any(|r| r["outcome"] == "undone" && r["proposal_id"] == id)
        {
            undo_locked(vault, e, now)?;
        }
    }
    expire_locked(vault, now)?;
    Ok(())
}

// Only an explicit operation permits an automatic distinction. A bare
// reference to a tool (e.g. npm in a test instruction) does not establish it.
fn action(rule: &str) -> Option<&'static str> {
    let text = rule.trim().to_ascii_lowercase();
    let words = text.trim_end_matches(['.', '!']);
    let mut found = None;
    for (kind, prefixes) in [
        (
            "install",
            &[
                "install dependencies with ",
                "install packages with ",
                "use pnpm install",
                "use npm install",
            ][..],
        ),
        (
            "test",
            &[
                "run the test suite with ",
                "run unit tests with ",
                "run pytest",
                "run cargo test",
            ][..],
        ),
        (
            "commit authorship",
            &[
                "omit author attribution from commit",
                "never add ai attribution to commit",
                "do not add co-authored-by to commit",
            ][..],
        ),
    ] {
        if prefixes.iter().any(|p| words.starts_with(p)) {
            if found.is_some() {
                return None;
            }
            found = Some(kind);
        }
    }
    // An added condition, exception or second operation needs owner review.
    if [
        " if ", " unless ", " except ", " and ", " before ", " after ", ";",
    ]
    .iter()
    .any(|word| words.contains(word))
    {
        None
    } else {
        found
    }
}

/// Unresolved meaning fails closed. Different explicit action families may proceed.
pub fn suppression(
    vault: &Vault,
    p: &Proposal,
    evidence: &FilingEvidence,
) -> Result<Option<String>> {
    let history = events(vault)?;
    let scope = p.scope.as_str();
    for (i, e) in history
        .iter()
        .enumerate()
        .filter(|(_, e)| e["outcome"] == "undoing")
    {
        let id = &e["decision_id"];
        if history[i + 1..]
            .iter()
            .any(|r| r["outcome"] == "reinstated" && r["decision_id"] == *id)
        {
            continue;
        }
        if scope != "global" && e["scope"] != "global" && e["scope"] != scope.as_ref() {
            continue;
        }
        let same_receipt = e["receipts"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|a| evidence.receipts.iter().any(|b| a == b));
        let old = e["rule"].as_str().unwrap_or_default();
        let clearly_different =
            matches!((action(old),action(&p.title)),(Some(a), Some(b)) if a != b);
        if same_receipt || crate::duplicates::near_identical(old, &p.title) || !clearly_different {
            return Ok(Some(format!(
                "prior undo {} requires owner resolution",
                id.as_str().unwrap_or_default()
            )));
        }
    }
    Ok(None)
}

/// Withdraw a policy filing by decision or note ID, or the newest in this scope.
pub fn undo(
    vault: &Vault,
    id: Option<&str>,
    scope: &str,
    owner_terminal: bool,
    now: OffsetDateTime,
) -> Result<Value> {
    let _lock = vault.lock()?;
    let history = events(vault)?;
    let active = if id.is_none() {
        vault
            .notes()?
            .into_iter()
            .filter(|(_, n)| n.status == Status::Active && n.scope.as_str() == scope)
            .map(|(_, n)| n.id.as_str().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    } else {
        Default::default()
    };
    let row = history
        .iter()
        .rev()
        .find(|e| {
            e["outcome"] == "filed"
                && id.map_or_else(
                    || {
                        e["scope"] == scope
                            && e["note_id"]
                                .as_str()
                                .is_some_and(|note| active.contains(note))
                            && !history.iter().any(|r| {
                                r["outcome"] == "undone" && r["decision_id"] == e["decision_id"]
                            })
                    },
                    |id| e["note_id"] == id || e["decision_id"] == id,
                )
        })
        .ok_or_else(|| error("no matching active policy filing"))?;
    let decision = row["decision_id"]
        .as_str()
        .ok_or_else(|| error("invalid filing"))?;
    if let Some(done) = history
        .iter()
        .find(|e| e["outcome"] == "undone" && e["decision_id"] == decision)
    {
        return Ok(done.clone());
    }
    let filed = instant(row, "at")?;
    if !owner_terminal && (now < filed || now >= filed + Duration::days(14)) {
        return Err(error("this filing requires the owner at a terminal"));
    }
    if let Some(pending) = history
        .iter()
        .find(|e| e["outcome"] == "undoing" && e["decision_id"] == decision)
    {
        return undo_locked(vault, pending, now);
    }
    let mut withdrawing = row.clone();
    withdrawing["undo_base"] = vault.git(&["rev-parse", "HEAD"])?.trim().into();
    withdrawing["outcome"] = "undoing".into();
    withdrawing["at"] = stamp(now)?.into();
    withdrawing["reason"] = "withdrew policy filing".into();
    append(vault, Some(&format!("undoing:{decision}")), &withdrawing)?;
    undo_locked(vault, &withdrawing, now)
}

/// Find the tracked source of a rename, or a pending deletion of an active note.
fn pending_source(vault: &Vault, id: &str, destination: Option<&str>) -> Result<Option<String>> {
    let changes = vault.git(&[
        "diff",
        "--no-renames",
        "--name-only",
        "-z",
        "--diff-filter=DMT",
        "HEAD",
        "--",
    ])?;
    let mut source = None;
    for path in changes
        .split('\0')
        .filter(|p| p.ends_with(".md") && Some(*p) != destination)
    {
        let text = vault.git(&["show", &format!("HEAD:{path}")])?;
        if !Note::parse(&text).is_ok_and(|n| {
            n.id.as_str() == id && (destination.is_some() || n.status == Status::Active)
        }) {
            continue;
        }
        match std::fs::symlink_metadata(vault.root().join(path)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Ok(_) => return Err(review::ReviewError::Dirty(path.to_owned())),
            Err(e) => return Err(VaultError::Io(format!("inspect {path}"), e).into()),
        }
        // An index-only edit to the missing file is still the owner's work.
        // Only an unchanged index entry or a staged deletion can be withdrawn.
        let staged = vault.git(&[
            "diff",
            "--cached",
            "--no-renames",
            "--name-only",
            "--diff-filter=d",
            "HEAD",
            "--",
            path,
        ])?;
        if !staged.is_empty() {
            return Err(review::ReviewError::Dirty(path.to_owned()));
        }
        if source.replace(path.to_owned()).is_some() {
            return Err(error("duplicate committed note ID in vault"));
        }
    }
    Ok(source)
}

/// A staged rename can still contain the original blob and mode, with the
/// owner's later edits confined to the working copy.
fn index_matches_original(vault: &Vault, source: &str, destination: &str) -> Result<bool> {
    let head = vault.git(&["ls-tree", "HEAD", "--", source])?;
    let index = vault.git(&["ls-files", "--stage", "--", destination])?;
    let mut original = head.split_whitespace();
    let mut staged = index.split_whitespace();
    let same_mode = original.next() == staged.next();
    // ls-tree emits mode, type, object ID. ls-files emits mode, object ID, stage.
    Ok(same_mode && original.nth(1) == staged.next() && staged.next() == Some("0"))
}

/// Partial staging can leave a different version of the note, or even its
/// only active copy, in the index. An undo must preserve that version.
fn check_staged_note(
    vault: &Vault,
    id: &str,
    source: Option<&str>,
    destination: Option<&str>,
) -> Result<()> {
    let staged = vault.git(&[
        "diff",
        "--cached",
        "--no-renames",
        "--name-status",
        "-z",
        "HEAD",
    ])?;
    let mut fields = staged.split_terminator('\0');
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        if !path.ends_with(".md") {
            continue;
        }
        let conflict = if Some(path) == destination {
            if status == "D" {
                true
            } else if vault.git(&["diff", "--name-only", "--", path])?.is_empty() {
                false
            } else if let Some(original) = source {
                !index_matches_original(vault, original, path)?
            } else {
                true
            }
        } else {
            matches!(status, "A" | "M" | "T")
                && Note::parse(&vault.git(&["show", &format!(":{path}")])?)
                    .is_ok_and(|note| note.id.as_str() == id && note.status == Status::Active)
        };
        if conflict {
            return Err(review::ReviewError::Dirty(path.to_owned()));
        }
    }
    Ok(())
}

fn undo_locked(vault: &Vault, entry: &Value, now: OffsetDateTime) -> Result<Value> {
    let mut row = entry.clone();
    let id = entry["note_id"]
        .as_str()
        .ok_or_else(|| error("invalid policy note"))?;
    if let Some(mut committed) = super::committed_undo::recovered(vault, entry, id)? {
        committed["recorded_at"] = stamp(now)?.into();
        return finish_undo(vault, id, committed);
    }
    let mut message = format!("mem: withdraw policy filing {id}\n\nLore-Policy-Undo: {id}");
    let mut matches = vault
        .notes()?
        .into_iter()
        .filter(|(_, note)| note.id.as_str() == id);
    let found = matches.next();
    if matches.next().is_some() {
        return Err(error("duplicate note ID in vault"));
    }
    let destination = found.as_ref().map(|(rel, _)| rel.as_str());
    let old = pending_source(vault, id, destination)?;
    check_staged_note(vault, id, old.as_deref(), destination)?;
    if let Some((rel, mut current)) = found {
        review::check_inside(vault, &rel)?;
        let filed = note_at(
            vault,
            entry["filed_revision"]
                .as_str()
                .ok_or_else(|| error("missing filed revision"))?,
            entry["path"]
                .as_str()
                .ok_or_else(|| error("missing filed path"))?,
        )?;
        if current.status != Status::Retired {
            let statement = filed
                .body
                .split(TIMELINE_HEADING)
                .next()
                .unwrap_or("")
                .trim_end();
            let clear_prefix = current
                .body
                .strip_prefix(statement)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('\n'));
            let overlap = current.title != filed.title || !clear_prefix;
            if !overlap && current.body != filed.body && !statement.is_empty() {
                current.body = current
                    .body
                    .strip_prefix(statement)
                    .unwrap_or(&current.body)
                    .trim_start_matches('\n')
                    .to_owned();
            }
            current.status = Status::Retired;
            current.body = append_timeline(
                &current.body,
                &format!("- {} withdrew policy filing {id}", now.date()),
            );
            row["overlap"] = overlap.into();
            write_atomically(&vault.root().join(&rel), &current.render())?;
        }
        if old.is_some() || !vault.is_committed(&rel)? {
            if let Some(overlap) = row["overlap"].as_bool() {
                message.push_str(&format!("\nLore-Policy-Overlap: {overlap}"));
            }
            review::commit_renamed(vault, &rel, old.as_deref(), &message)?;
            row["undo_commit"] = verified_undo_revision(vault, entry, id)?;
        }
        row["current_path"] = rel.into();
    } else if let Some(deleted) = old {
        vault.git(&["commit", "-q", "-m", &message, "--", &deleted])?;
        row["undo_commit"] = vault.git(&["rev-parse", "HEAD"])?.trim().into();
        row["current_path"] = deleted.into();
        row["reason"] = "recorded the pending deletion of the policy note".into();
    } else {
        row["reason"] = "policy note already absent".into();
    }
    row["at"] = stamp(now)?.into();
    finish_undo(vault, id, row)
}

fn verified_undo_revision(vault: &Vault, entry: &Value, id: &str) -> Result<Value> {
    let committed = super::committed_undo::recovered(vault, entry, id)?
        .ok_or_else(|| error("cannot verify committed withdrawal"))?;
    Ok(committed["undo_commit"].clone())
}

fn finish_undo(vault: &Vault, id: &str, mut row: Value) -> Result<Value> {
    row["outcome"] = "undone".into();
    append(vault, Some(&format!("undone:{id}")), &row)?;
    vault.refresh_locked()?;
    Ok(row)
}

/// Remove suppression only on a deliberate owner command. A retired note
/// stays retired; a future proposal must qualify against current evidence.
pub fn reinstate(vault: &Vault, id: &str, owner_terminal: bool, now: OffsetDateTime) -> Result<()> {
    if !owner_terminal {
        return Err(error("reinstatement requires the owner at a terminal"));
    }
    let _lock = vault.lock()?;
    let mut row = events(vault)?
        .into_iter()
        .find(|r| r["decision_id"] == id && r["outcome"] == "undone")
        .ok_or_else(|| error("no such undo"))?;
    row["outcome"] = "reinstated".into();
    row["at"] = stamp(now)?.into();
    row["reason"] = "owner lifted suppression".into();
    append(vault, Some(&format!("reinstated:{id}")), &row)
}
