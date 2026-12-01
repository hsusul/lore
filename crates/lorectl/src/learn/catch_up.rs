//! Discover missed native sessions using the same vault lock and per-file cursor as session-end.
use super::{learner_lock, Seen};
use lore_memory::vault::Vault;
use std::path::{Path, PathBuf};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub(super) fn cutoff(seen: &Seen) -> Result<Option<OffsetDateTime>, String> {
    seen.started_at
        .as_deref()
        .map(|s| {
            OffsetDateTime::parse(s, &Rfc3339)
                .map_err(|_| "invalid learner activation timestamp".into())
        })
        .transpose()
}

pub(crate) fn initialize(vault: &Vault) -> Result<(), String> {
    let _lock = learner_lock(vault)?;
    let mut seen = Seen::load(&vault.lore_dir().join("seen.json"))?;
    if cutoff(&seen)?.is_none() {
        seen.started_at = Some(
            OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .map_err(|e| e.to_string())?,
        );
        seen.save(vault)?;
    }
    Ok(())
}

fn root(variable: &str, fallback: &str) -> Result<PathBuf, String> {
    std::env::var_os(variable)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(fallback)))
        .filter(|p| p.is_absolute())
        .ok_or_else(|| format!("{variable} needs an absolute source directory"))
}

pub(crate) fn run(path: &Path) -> Result<(), String> {
    let vault = Vault::open(path).map_err(|e| e.to_string())?;
    let _ = lore_memory::usage::collect(&vault, std::time::SystemTime::now());
    let mut wrote = false;
    let result = scan(&vault, &mut wrote);
    if wrote {
        crate::sync::after_learning(&vault);
    } else {
        crate::sync::at_session_start(&vault);
    }
    let consolidation = crate::consolidate::run_due(&vault);
    result.and(consolidation)
}

pub(crate) fn sources() -> Result<(PathBuf, PathBuf, lore_transcripts::discovery::Scan), String> {
    let claude = root("CLAUDE_CONFIG_DIR", ".claude")?;
    let codex = root("CODEX_HOME", ".codex")?;
    // An absent default profile belongs to an agent that may never have been installed.
    // An explicit root that goes away, including an unplugged volume, remains reportable.
    let absent: Vec<_> = [("CLAUDE_CONFIG_DIR", &claude), ("CODEX_HOME", &codex)]
        .into_iter()
        .filter(|(key, path)| {
            std::env::var_os(key).is_none() && path.try_exists().is_ok_and(|v| !v)
        })
        .map(|(_, path)| path)
        .collect();
    let mut scan = lore_transcripts::discovery::scan(&claude, &codex);
    scan.unavailable
        .retain(|path| !absent.iter().any(|root| path.starts_with(root)));
    Ok((claude, codex, scan))
}

fn scan(vault: &Vault, wrote: &mut bool) -> Result<(), String> {
    if crate::pause::Pauses::load(vault)?.paused() {
        return Ok(());
    }
    initialize(vault)?;
    let (_, _, scan) = sources()?;
    let active = std::env::var("LORE_LEARN_ACTIVE_SESSION").ok();
    let mut failures: Vec<_> = scan
        .unavailable
        .into_iter()
        .map(|path| format!("{}: source unavailable", path.display()))
        .collect();
    for file in scan.files {
        if let Err(e) = super::process(vault, &file, None, active.as_deref(), wrote) {
            failures.push(format!("{}: {e}", file.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}
