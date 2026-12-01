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
    let rel = row["path"]
        .as_str()
        .ok_or_else(|| error("missing filing path"))?;
    let filed = note_at(vault, sha, rel)?;
    if filed.id.as_str() != id {
        return Err(error("policy commit contains a different note"));
    }
    row["outcome"] = "filed".into();
    row["note_id"] = filed.id.as_str().into();
    row["commit"] = sha.into();
    row["filed_revision"] = sha.into();
    row["at"] = stamp(now)?.into();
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
    if let Some(reason) = suppression(vault, &p, &proof)? {
        return Err(error(reason));
    }
    let date = NoteDate::parse(&now.date().to_string()).map_err(error)?;
    let note = p.note(p.id.clone(), date);
    let rel = note.rel_path();
    let mut row = event("filing", &p.scope.as_str(), Some(proposal_id), &proof, now)?;
    row["path"] = rel.clone().into();
    row["note_id"] = p.id.as_str().into();
    row["rule"] = p.title.clone().into();
    // Persist the decision and evidence before a working-tree or index write.
    append(vault, Some(&format!("filing:{proposal_id}")), &row)?;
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
    for e in &history {
        let Some(id) = e["proposal_id"].as_str() else {
            continue;
        };
        if e["outcome"] == "filing"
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

fn topics(title: &str) -> std::collections::BTreeSet<&'static str> {
    let words = title.to_ascii_lowercase();
    let tokens: Vec<_> = words.split(|c: char| !c.is_alphanumeric()).collect();
    let mut keys = std::collections::BTreeSet::new();
    for (topic, terms) in [
        (
            "dependency installation",
            &["npm", "pnpm", "yarn", "bun", "pip", "uv"][..],
        ),
        (
            "commit metadata",
            &["commit", "commits", "attribution", "coauthor", "authorship"][..],
        ),
        (
            "testing",
            &["test", "tests", "pytest", "vitest", "testing"][..],
        ),
        ("schema migrations", &["migration", "migrations", "ddl"][..]),
    ] {
        if terms.iter().any(|t| tokens.contains(t)) {
            keys.insert(topic);
        }
    }
    keys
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
        let a = topics(old);
        let b = topics(&p.title);
        if same_receipt
            || crate::duplicates::near_identical(old, &p.title)
            || a.is_empty()
            || b.is_empty()
            || !a.is_disjoint(&b)
        {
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
    let row = history
        .iter()
        .rev()
        .find(|e| {
            e["outcome"] == "filed"
                && id.map_or_else(
                    || {
                        e["scope"] == scope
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
    let mut withdrawing = row.clone();
    withdrawing["outcome"] = "undoing".into();
    withdrawing["at"] = stamp(now)?.into();
    withdrawing["reason"] = "withdrew policy filing".into();
    append(vault, Some(&format!("undoing:{decision}")), &withdrawing)?;
    undo_locked(vault, &withdrawing, now)
}

fn undo_locked(vault: &Vault, entry: &Value, now: OffsetDateTime) -> Result<Value> {
    let mut row = entry.clone();
    let id = entry["note_id"]
        .as_str()
        .ok_or_else(|| error("invalid policy note"))?;
    let mut matches = vault
        .notes()?
        .into_iter()
        .filter(|(_, note)| note.id.as_str() == id);
    if let Some((rel, mut current)) = matches.next() {
        if matches.next().is_some() {
            return Err(error("duplicate note ID in vault"));
        }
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
            let overlap = current.title != filed.title || !current.body.starts_with(statement);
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
        if !vault.is_committed(&rel)? {
            review::commit(
                vault,
                &rel,
                &format!("mem: withdraw policy filing {id}\n\nLore-Policy-Undo: {id}"),
            )?;
        }
        row["current_path"] = rel.into();
        row["undo_commit"] = commit_for(vault, "Lore-Policy-Undo", id)?.into();
    } else {
        row["reason"] = "policy note already absent".into();
    }
    row["at"] = stamp(now)?.into();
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
