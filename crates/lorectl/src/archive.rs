//! Headless maintenance of an existing archive.
use std::io::IsTerminal;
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
