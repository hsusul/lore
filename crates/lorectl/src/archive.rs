//! Headless maintenance of an existing archive.
use std::io::IsTerminal;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use lore_core::adapters::AdapterRegistry;
use lore_core::lock::ScanLock;
use lore_core::paths::{ARCHIVE_DB_FILENAME, BACKUPS_DIRNAME, BLOBS_DIRNAME};
use lore_core::storage::blob::BlobStore;
use lore_core::{backup, compact, forget, query, source_roots, storage};

use crate::cli::Invocation;
use crate::exit::{self, CliError};

pub const USAGE: &str = "\
Archive maintenance (lorectl archive <SUBCOMMAND> [--archive <DIR>]):
    roots AGENT                 List custom transcript roots
    add-root AGENT PATH         Add a custom transcript root
    remove-root AGENT PATH      Remove a custom transcript root
    backup                      Back up the database using the saved retention
    backup-schedule [INTERVAL [KEEP]]   Show or set off, daily, or weekly (keep 1–100)
    snapshot NEW_DIR            Copy database and referenced blobs to a new archive
    maintain                    Run a due backup and compact the archive
    forget SESSION_ID           Forget one session (terminal required)
Database backups require a separate copy of blobs/ for external attachments.
";

pub fn run(invocation: &Invocation) -> Result<u8, CliError> {
    let dir = invocation.archive_dir()?;
    let db = dir.join(ARCHIVE_DB_FILENAME);
    let command = invocation.operand.as_deref().unwrap_or_default();
    let args = &invocation.rest;
    if command == "backup-schedule" {
        return backup_schedule(&dir, args, invocation.json);
    }
    let registry = AdapterRegistry::v0();
    match (command, args.as_slice()) {
        ("roots" | "add-root" | "remove-root", [agent, ..]) if registry.get(agent).is_none() => {
            return Err(CliError::Usage("unknown agent adapter".into()));
        }
        ("roots", [agent]) => {
            let conn = storage::open_read_only(&db)?;
            for path in source_roots::custom_roots(&conn, agent)? {
                println!("{}", path.display());
            }
            return Ok(exit::OK);
        }
        ("forget", [_]) if !std::io::stdin().is_terminal() => {
            return Err(CliError::NotATerminal("archive forget"));
        }
        ("add-root" | "remove-root", [_, _])
        | ("backup" | "maintain", [])
        | ("snapshot" | "forget", [_]) => {}
        _ => return Err(CliError::Usage(USAGE.into())),
    }

    // Verify the archive exists and is readable before taking the lock
    // or opening a connection that could create or migrate a database.
    drop(storage::open_read_only(&db)?);
    let _writer = ScanLock::acquire(&dir)?;
    if let ("snapshot", [dest]) = (command, args.as_slice()) {
        let conn = storage::open_read_only(&db)?;
        lore_core::snapshot::create(&conn, &dir, std::path::Path::new(dest))?;
        return Ok(exit::OK);
    }
    let conn = storage::open(&db)?;
    match (command, args.as_slice()) {
        ("add-root", [agent, path]) => {
            let path = source_roots::add_custom_root(&conn, &registry, agent, path)?;
            println!("{}", path.display());
        }
        ("remove-root", [agent, path]) => {
            source_roots::remove_custom_root(&conn, &registry, agent, path)?;
        }
        ("backup", []) => {
            let schedule = backup::read_schedule(&conn)?;
            let saved = backup::create_backup(&conn, &dir.join(BACKUPS_DIRNAME), schedule.keep)?;
            println!("{}", saved.path.display());
        }
        ("maintain", []) => {
            backup::run_scheduled_backup(&conn, &dir.join(BACKUPS_DIRNAME), lore_core::now_ms())?;
            compact::compact(&conn, &AtomicBool::new(false))?;
        }
        ("forget", [session]) => {
            let owner = query::find_session(&conn, session)?
                .ok_or_else(|| CliError::Usage("unknown session id".into()))?;
            let blobs = BlobStore::open_existing(dir.join(BLOBS_DIRNAME))?;
            let report = forget::forget_session(&conn, &blobs, &owner.archive_id)?;
            println!(
                "Removed {} orphan blobs. Original source files remain.",
                report.blobs_removed
            );
        }
        _ => unreachable!(),
    }
    Ok(exit::OK)
}

fn backup_schedule(dir: &Path, args: &[String], json: bool) -> Result<u8, CliError> {
    let db = dir.join(ARCHIVE_DB_FILENAME);
    let schedule = if args.is_empty() {
        backup::read_schedule(&storage::open_read_only(&db)?)?
    } else {
        let interval = backup::BackupInterval::parse(&args[0]);
        if args.len() > 2 || args[0] != interval.as_str() {
            return Err(CliError::Usage(USAGE.into()));
        }
        let keep = args
            .get(1)
            .map(|value| {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=100).contains(n))
                    .ok_or_else(|| {
                        CliError::Usage("backup retention must be between 1 and 100".into())
                    })
            })
            .transpose()?;
        drop(storage::open_read_only(&db)?);
        let _writer = ScanLock::acquire(dir)?;
        let mut conn = storage::open(&db)?;
        let tx = conn.transaction().map_err(storage::StorageError::from)?;
        let mut schedule = backup::read_schedule(&tx)?;
        schedule.interval = interval;
        if let Some(keep) = keep {
            schedule.keep = keep;
        }
        backup::write_schedule(&tx, schedule)?;
        tx.commit().map_err(storage::StorageError::from)?;
        schedule
    };
    if json {
        println!(
            "{}",
            serde_json::json!({"interval": schedule.interval.as_str(), "keep": schedule.keep})
        );
    } else {
        println!("{} (keep {})", schedule.interval, schedule.keep);
    }
    Ok(exit::OK)
}
