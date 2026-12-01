use crate::cli::Invocation;
use crate::exit::{self, CliError};
use lexopt::prelude::*;
use lore_memory::{
    policy_log, policy_store,
    repo::RepoContext,
    vault::{self, Vault},
};
use std::io::IsTerminal;
use std::path::PathBuf;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};

pub fn run(sub: &str, invocation: &Invocation) -> Result<u8, CliError> {
    let mut parser = lexopt::Parser::from_args(&invocation.rest);
    let mut dir = invocation.vault.clone();
    let mut cwd = None;
    let mut json = invocation.json;
    let mut since = None;
    let mut id = None;
    let usage = |e: lexopt::Error| CliError::Usage(e.to_string());
    while let Some(arg) = parser.next().map_err(usage)? {
        match arg {
            Long("vault") => dir = Some(PathBuf::from(parser.value().map_err(usage)?)),
            Long("cwd") if sub == "undo" => {
                cwd = Some(PathBuf::from(parser.value().map_err(usage)?))
            }
            Long("json") => json = true,
            Long("since") if sub == "log" => {
                let raw = parser.value().map_err(usage)?;
                let days = raw
                    .to_str()
                    .and_then(|v| v.strip_suffix('d'))
                    .and_then(|v| v.parse::<i64>().ok())
                    .filter(|v| (0..=365_000).contains(v))
                    .ok_or_else(|| {
                        CliError::Usage("--since takes a duration in days, for example 7d".into())
                    })?;
                since = Some(Duration::days(days));
            }
            Value(v) if sub != "log" && id.is_none() => id = Some(v.to_string_lossy().into_owned()),
            Short('h') | Long("help") => {
                print!("{}", crate::mem::USAGE);
                return Ok(exit::OK);
            }
            other => return Err(usage(other.unexpected())),
        }
    }
    let vault = Vault::open(&vault::resolve_dir(dir.as_deref())?)?;
    let now = OffsetDateTime::now_utc();
    let terminal = std::io::stdin().is_terminal();
    match sub {
        "policy-store" => {
            let path = match id {
                None => policy_store::dir(&vault)?,
                Some(base) => policy_store::relocate(&vault, std::path::Path::new(&base))?,
            };
            if json {
                println!(
                    "{}",
                    serde_json::json!({"path":path,"configured":policy_store::configured(&vault)?})
                );
            } else {
                println!("{}", path.display());
            }
        }
        "log" => {
            let rows = policy_log::history(&vault)?;
            for row in rows {
                let recent = since.is_none_or(|since| {
                    row["at"]
                        .as_str()
                        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
                        .is_some_and(|at| at >= now - since)
                });
                if !recent {
                    continue;
                }
                if json {
                    println!("{row}");
                    continue;
                }
                let field = |name: &str| row[name].as_str().unwrap_or("-");
                println!(
                    "{}  {}  {}  {}  {}",
                    field("at"),
                    field("outcome"),
                    field("scope"),
                    field("decision_id"),
                    field("reason")
                );
                if let Some(path) = row["current_path"].as_str().or(row["path"].as_str()) {
                    println!("  {path}  revision {}", field("filed_revision"));
                }
                if field("outcome") == "filed" {
                    println!("  undo with lorectl mem undo {}", field("decision_id"));
                }
                if let Some(receipts) = row["receipts"].as_array() {
                    let ids: Vec<_> = receipts
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .collect();
                    if !ids.is_empty() {
                        println!("  receipts {}", ids.join(", "));
                    }
                }
            }
        }
        "undo" => {
            let cwd = cwd
                .or_else(|| std::env::current_dir().ok())
                .ok_or(CliError::NotARepository)?;
            let context = RepoContext::discover(&cwd);
            let scope = context
                .key()
                .map_or_else(|| "global".into(), |key| format!("repo:{}", key.as_str()));
            let row = policy_log::undo(&vault, id.as_deref(), &scope, terminal, now)?;
            if json {
                println!("{row}");
            } else {
                println!(
                    "Withdrew {} in {}",
                    row["note_id"].as_str().unwrap_or_default(),
                    row["scope"].as_str().unwrap_or_default()
                );
            }
        }
        _ => {
            let id =
                id.ok_or_else(|| CliError::Usage("allow-refiling requires a decision ID".into()))?;
            policy_log::reinstate(&vault, &id, terminal, now)?;
            println!("Lifted suppression for {id}");
        }
    }
    Ok(exit::OK)
}
