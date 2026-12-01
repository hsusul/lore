//! The owner authorizes one frozen policy and one scope in the vault's audit
//! log. The same lock orders activation, disablement and filing decisions.
use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use crate::{
    cli::Invocation,
    exit::{self, CliError},
};
use lexopt::prelude::*;
use lore_core::paths::ARCHIVE_DB_FILENAME;
use lore_memory::note::Scope;
use lore_memory::{
    eval,
    inbox::{self, Proposal},
    own_words,
    policy_log::{self, FilingEvidence},
    shadow,
    vault::{self, Vault},
};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

type Error = Box<dyn std::error::Error>;
type Result<T> = std::result::Result<T, Error>;
pub const USAGE: &str = "lorectl mem auto status|enable|disable --scope global|repo:<key> \
    [--replay <bundle.json>] [--json]";

pub fn command(inv: &Invocation) -> std::result::Result<u8, CliError> {
    let mut parser = lexopt::Parser::from_args(&inv.rest);
    let mut action = None;
    let mut scope = None;
    let mut replay = None;
    let mut vault_dir = inv.vault.clone();
    let mut archive_dir = inv.archive.clone();
    let mut machine = inv.json;
    let usage = |e: lexopt::Error| CliError::Usage(format!("{USAGE}\n{e}"));
    while let Some(arg) = parser.next().map_err(usage)? {
        match arg {
            Value(v) if action.is_none() => action = Some(v.to_string_lossy().into_owned()),
            Long("scope") => {
                scope = Some(
                    Scope::parse(&parser.value().map_err(usage)?.to_string_lossy())
                        .map_err(|e| CliError::Usage(e.to_string()))?,
                )
            }
            Long("replay") => replay = Some(PathBuf::from(parser.value().map_err(usage)?)),
            Long("archive") => archive_dir = Some(PathBuf::from(parser.value().map_err(usage)?)),
            Long("vault") => vault_dir = Some(PathBuf::from(parser.value().map_err(usage)?)),
            Long("json") => machine = true,
            Long("help") | Short('h') => {
                println!("{USAGE}");
                return Ok(exit::OK);
            }
            other => return Err(usage(other.unexpected())),
        }
    }
    let scope = scope.ok_or_else(|| CliError::Usage(USAGE.into()))?;
    let action = action.as_deref().unwrap_or("status");
    if !matches!(action, "enable" | "disable" | "status")
        || (action == "enable") != replay.is_some()
    {
        return Err(CliError::Usage(USAGE.into()));
    }
    if action != "status" && !std::io::stdin().is_terminal() {
        return Err(CliError::NotATerminal("mem auto enable/disable"));
    }
    let vault = Vault::open(&vault::resolve_dir(vault_dir.as_deref())?)?;
    let archive = lore_core::paths::archive_dir(archive_dir.as_deref())?;
    let status = change(&vault, &archive, &scope, action, replay.as_deref())
        .map_err(|e| CliError::Lesson(e.to_string()))?;
    if machine {
        println!("{status}");
    } else {
        println!(
            "{} {}",
            scope.as_str(),
            status["mode"].as_str().unwrap_or("shadow")
        );
    }
    Ok(exit::OK)
}

fn active<'a>(events: &'a [Value], scope: &Scope) -> Option<&'a Value> {
    let event = events.iter().rev().find(|e| {
        e["scope"] == scope.as_str().as_ref()
            && matches!(e["outcome"].as_str(), Some("enabled" | "disabled"))
    })?;
    (event["outcome"] == "enabled" && event["policy_version"] == own_words::VERSION)
        .then_some(event)
}

fn change(
    vault: &Vault,
    archive: &Path,
    scope: &Scope,
    action: &str,
    replay: Option<&Path>,
) -> Result<Value> {
    let key = scope.as_str();
    if action == "status" {
        let configured = lore_memory::policy_store::configured(vault)?;
        let events = policy_log::events(vault)?;
        let state = active(&events, scope).filter(|_| configured);
        let mode = if state.is_some() { "enabled" } else { "shadow" };
        return Ok(json!({
            "scope": key, "mode": mode, "activation": state, "policy_version": own_words::VERSION,
        }));
    }
    let lock = vault.lock()?;
    let mut proof = FilingEvidence {
        version: own_words::VERSION.into(),
        receipts: Vec::new(),
        reason: "disabled by the owner".into(),
    };
    if action == "enable" {
        if !lore_memory::policy_store::configured(vault)? {
            return Err("configure the mounted decision store with lorectl mem policy-store before enabling automatic filing".into());
        }
        let conn = lore_core::storage::open_read_only(&archive.join(ARCHIVE_DB_FILENAME))?;
        let snapshot = conn.unchecked_transaction()?;
        let evaluation = shadow::evaluate(vault, Some(&snapshot))?;
        if !evaluation.eligible_scopes().contains(key.as_ref()) {
            return Err(format!("historical or prospective gate has not passed for {key}").into());
        }
        let bundle = std::fs::read(replay.ok_or("missing replay evidence")?)?;
        let (cases, exceptions) = check_replay(
            &serde_json::from_slice(&bundle)?,
            scope,
            &evaluation,
            vault,
            &snapshot,
        )?;
        let historical = &evaluation.report;
        proof.reason = format!(
            "owner enabled {key} after {} historical decisions, {} predicted accepts, \
             prospective gate {}, and improved held-out replay on {cases} cases including \
             {exceptions} exceptions",
            historical.cases,
            historical.auto_accepted,
            evaluation.scopes[key.as_ref()]
        );
        proof
            .receipts
            .push(format!("replay-sha256:{:x}", Sha256::digest(&bundle)));
        let labels = serde_json::to_vec(&evaluation.predictions)?;
        proof
            .receipts
            .push(format!("historical-sha256:{:x}", Sha256::digest(&labels)));
    }
    policy_log::record_locked(
        vault,
        &lock,
        if action == "enable" {
            "enabled"
        } else {
            "disabled"
        },
        &key,
        None,
        &proof,
        OffsetDateTime::now_utc(),
    )?;
    Ok(
        json!({"scope":key,"mode":if action=="enable"{"enabled"}else{"shadow"},"policy_version":own_words::VERSION}),
    )
}

/// A bundle contains the unmodified JSON output of lore-replay report plus
/// the case IDs labelled as exception controls. Validate paired behaviors,
/// scope and holdout membership before recording its digest.
fn check_replay(
    bundle: &Value,
    scope: &Scope,
    evaluation: &shadow::Evaluation,
    vault: &Vault,
    db: &Connection,
) -> Result<(usize, usize)> {
    if bundle["scope"] != scope.as_str().as_ref() || bundle["policy_version"] != own_words::VERSION
    {
        return Err("replay evidence is for another scope or policy".into());
    }
    let report = &bundle["report"];
    if report["data"] != "real"
        || report["stop"]["can_measure"] != true
        || report["runs_excluded_unknown"] != 0
    {
        return Err("replay needs real, measurable trials with graded outcomes".into());
    }
    let controls: BTreeSet<&str> = bundle["exception_cases"]
        .as_array()
        .ok_or("missing exception case IDs")?
        .iter()
        .map(|v| v.as_str().ok_or("invalid exception case ID"))
        .collect::<std::result::Result<_, _>>()?;
    if controls.is_empty() {
        return Err("replay has no exception controls".into());
    }
    let mut trained = shadow::Shadow::read(vault)?.observed_sessions();
    for (c, _) in shadow::human_cases(vault, eval::cases(vault)?)? {
        trained.insert(c.proposal.session.as_str().to_owned());
    }
    for p in &evaluation.predictions {
        if let Some(receipts) = p["receipts"].as_array() {
            trained.extend(
                receipts
                    .iter()
                    .filter_map(|r| r["session"].as_str())
                    .map(str::to_owned),
            );
        }
    }
    let rows = report["per_case"]
        .as_array()
        .ok_or("missing per-case replay outcomes")?;
    let mut seen = BTreeSet::new();
    let mut change = 0.;
    let mut measured = 0;
    for row in rows {
        let id = row["case"].as_str().ok_or("empty case ID")?;
        let (session, line) = id.rsplit_once(':').ok_or("invalid held-out case ID")?;
        if line.parse::<usize>().is_err() || !seen.insert(id) {
            return Err("invalid or duplicate held-out case".into());
        }
        let native: String = db.query_row(
            "SELECT coalesce(native_session_id,id) FROM agent_session
             WHERE id=?1 AND parse_status='ok'
               AND coalesce(json_extract(metadata_json,'$.automated'),0)=0",
            [session],
            |r| r.get(0),
        )?;
        if trained.contains(session) || trained.contains(&native) {
            return Err("replay overlaps human decision data".into());
        }
        if let Scope::Repo(expected) = scope {
            let mut query = db.prepare(
                "SELECT DISTINCT CASE WHEN g.resolution_confidence IN ('high','confirmed')
                   THEN e.display_value END
                 FROM session_segment g LEFT JOIN repository_identity_evidence e
                 ON e.repository_id=g.repository_id AND e.kind='remote'
                 WHERE g.session_id=?1",
            )?;
            let origins = query
                .query_map([session], |r| r.get::<_, Option<String>>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if origins.is_empty()
                || !origins.iter().all(|o| {
                    o.as_deref().and_then(lore_memory::repo::repo_key).as_ref() == Some(expected)
                })
            {
                return Err("replay case origin does not resolve to this scope".into());
            }
        }
        let cells = row["cells"].as_array().ok_or("missing paired arms")?;
        let rate = |name: &str| -> Result<f64> {
            let mut matches = cells.iter().filter(|cell| cell["arm"] == name);
            let cell = matches.next().ok_or("missing paired arm")?;
            let n = cell["trials"]
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or("empty replay arm")?;
            let repeats = cell["repeats"]
                .as_u64()
                .filter(|r| *r <= n)
                .ok_or("invalid repeat count")?;
            if matches.next().is_some() || cell["same_as_none"] != false {
                return Err("replay needs directly measured trial arms".into());
            }
            Ok(repeats as f64 / n as f64)
        };
        let delta = rate("none")? - rate("lore")?;
        if controls.contains(id) {
            if delta < 0. {
                return Err("replay regresses on an exception case".into());
            }
        } else {
            change += delta;
            measured += 1;
        }
    }
    if !controls.is_subset(&seen) || measured == 0 || change <= 0. {
        return Err(
            "held-out trials need a behavioral improvement and all exception controls".into(),
        );
    }
    Ok((rows.len(), controls.len()))
}

fn prediction(
    vault: &Vault,
    db: &Connection,
    p: &Proposal,
) -> Result<(String, FilingEvidence, Value)> {
    let notes = vault
        .notes()?
        .into_iter()
        .map(|(_, n)| n)
        .collect::<Vec<_>>();
    let decision = own_words::predict(Some(db), p, lore_core::now_ms(), &notes);
    let raw = decision.json(p);
    let receipts = raw["receipts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["correction_id"].as_str().map(str::to_owned))
        .collect();
    let evidence = FilingEvidence {
        version: own_words::VERSION.into(),
        receipts,
        reason: decision.reason.into(),
    };
    Ok((decision.verdict.into(), evidence, raw))
}

fn current(vault: &Vault, p: &Proposal) -> Result<bool> {
    if !lore_memory::policy_store::configured(vault)? {
        return Ok(false);
    }
    let log = policy_log::events(vault)?;
    Ok(active(&log, &p.scope)
        .and_then(|e| e["at"].as_str())
        .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
        .is_some_and(|since| p.proposed_at > since))
}

/// Called only for a successful published batch. Rechecking the frozen
/// prediction and current archive under the vault lock closes the race with
/// owner disablement, edits, resumed sessions and undo.
pub fn apply_batch(vault: &Vault, archive: &Path, id: &str) -> Result<()> {
    if !lore_memory::policy_store::configured(vault)? {
        return Ok(());
    }
    let now = OffsetDateTime::now_utc();
    policy_log::recover(vault, now)?;
    policy_log::expire(vault, now)?;
    let (mut proposals, skipped) = inbox::proposals_in(
        &vault
            .root()
            .join(inbox::INBOX_DIR)
            .join(format!("lessons-{id}")),
    )?;
    if !skipped.is_empty() {
        return Err("published batch contains invalid proposal lines".into());
    }
    // Re-evaluate actual holds when new committed evidence arrives. Prior
    // shadow predictions alone never enter this set on activation.
    let history = policy_log::events(vault)?;
    let held: BTreeSet<&str> = history
        .iter()
        .filter(|e| e["outcome"] == "held")
        .filter_map(|e| e["proposal_id"].as_str())
        .collect();
    if !held.is_empty() {
        let present: BTreeSet<_> = proposals.iter().map(|p| p.id.clone()).collect();
        proposals.extend(
            lore_memory::review::inbox(vault)?
                .proposals
                .into_iter()
                .filter(|p| held.contains(p.id.as_str()) && !present.contains(&p.id)),
        );
    }
    if proposals.is_empty() {
        return Ok(());
    }
    let pins = lore_memory::considered::pin_sources(
        &archive
            .join("lesson-runs")
            .join(id)
            .join("find-lessons.candidates.txt"),
    )?;
    let conn = lore_core::storage::open_read_only(&archive.join(ARCHIVE_DB_FILENAME))?;
    for p in proposals {
        let lock = vault.lock()?;
        if closed(vault, &p)? {
            continue;
        }
        let db = conn.unchecked_transaction()?;
        let (verdict, mut proof, raw) = prediction(vault, &db, &p)?;
        // A narrative or enforcement proposal can be held before the policy
        // checks its wording. Preserve the verified source of that hold so a
        // new title cannot restart the expiration clock for the same receipts.
        if verdict == "hold" && proof.receipts.is_empty() && p.source_verified {
            proof.receipts = p
                .receipt_ids
                .iter()
                .filter(|id| {
                    pins.get(id)
                        .is_some_and(|session| session == p.session.as_str())
                })
                .map(|id| id.as_str().to_owned())
                .collect();
        }
        let mut observations = shadow::Shadow::read(vault)?;
        let now = OffsetDateTime::now_utc();
        if observations.observe(&p, raw, now) {
            observations.save_locked(vault, &lock)?;
        }
        let forecast = FilingEvidence {
            version: proof.version.clone(),
            receipts: proof.receipts.clone(),
            reason: format!("{verdict}: {}", proof.reason),
        };
        policy_log::record_locked(
            vault,
            &lock,
            "shadow",
            p.scope.as_str().as_ref(),
            Some(p.id.as_str()),
            &forecast,
            now,
        )?;
        if !current(vault, &p)? {
            continue;
        }
        if !shadow::evaluate(vault, Some(&db))?
            .eligible_scopes()
            .contains(p.scope.as_str().as_ref())
        {
            let why = FilingEvidence {
                version: own_words::VERSION.into(),
                receipts: vec![],
                reason: "current historical or prospective evidence no longer passes".into(),
            };
            policy_log::record_locked(
                vault,
                &lock,
                "disabled",
                p.scope.as_str().as_ref(),
                None,
                &why,
                now,
            )?;
            continue;
        }
        let suppressed = policy_log::suppression(vault, &p, &proof)?;
        db.commit()?;
        drop(lock);
        if let Some(reason) = suppressed {
            let blocked = FilingEvidence { reason, ..proof };
            policy_log::hold(vault, &p, &blocked, now)?;
            continue;
        }
        match verdict.as_str() {
            "accept" => file_current(vault, archive, &p, now)?,
            "drop" => {
                policy_log::record(
                    vault,
                    "dropped",
                    p.scope.as_str().as_ref(),
                    Some(p.id.as_str()),
                    &proof,
                    now,
                )?;
            }
            _ => {
                policy_log::hold(vault, &p, &proof, now)?;
            }
        }
    }
    Ok(())
}

fn closed(vault: &Vault, p: &Proposal) -> Result<bool> {
    Ok(policy_log::events(vault)?.iter().any(|e| {
        e["proposal_id"] == p.id.as_str()
            && matches!(
                e["outcome"].as_str(),
                Some("filed" | "dropped" | "duplicate" | "expired")
            )
    }) || lore_memory::review::decisions(vault)?.contains_key(&p.id))
}

/// Fence just the final decision against a new ingest commit. Shadow
/// evaluation and external provider execution leave the archive writer free.
fn file_current(vault: &Vault, archive: &Path, p: &Proposal, now: OffsetDateTime) -> Result<()> {
    let _writer = lore_core::lock::ScanLock::acquire(archive)?;
    let conn = lore_core::storage::open_read_only(&archive.join(ARCHIVE_DB_FILENAME))?;
    // A session may have withdrawn a rule while the provider was running.
    // Reconcile that commit before reading the note state used for filing.
    lore_memory::contest::apply_verified(vault, &conn)?;
    let mut deferred = false;
    let mut held = None;
    let result = policy_log::file(vault, p.id.as_str(), now, |candidate| {
        let mut check = || -> Result<FilingEvidence> {
            let snapshot = conn.unchecked_transaction()?;
            if !current(vault, candidate)?
                || !shadow::evaluate(vault, Some(&snapshot))?
                    .eligible_scopes()
                    .contains(candidate.scope.as_str().as_ref())
            {
                deferred = true;
                return Err("scope returned to shadow".into());
            }
            let (verdict, mut evidence, _) = prediction(vault, &snapshot, candidate)?;
            if let Some(reason) = policy_log::suppression(vault, candidate, &evidence)? {
                evidence.reason = reason;
                held = Some(evidence);
                return Err("suppressed rule".into());
            }
            if verdict != "accept" {
                held = Some(evidence);
                return Err("evidence changed".into());
            }
            Ok(evidence)
        };
        check().map_err(|e| e.to_string())
    });
    if let Some(why) = held {
        policy_log::hold(vault, p, &why, now)?;
        return Ok(());
    }
    if deferred || (result.is_err() && closed(vault, p)?) {
        return Ok(());
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod tests;
