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
    eval, own_words,
    policy_log::{self, FilingEvidence},
    shadow,
    vault::{self, Vault},
};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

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

#[cfg(test)]
mod tests;
