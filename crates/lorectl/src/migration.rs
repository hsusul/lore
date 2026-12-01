mod apply;
mod legacy;
mod staging;

use crate::{
    cli::Invocation,
    exit::{self, CliError},
    learn,
};
use lore_memory::vault::{resolve_dir, Vault};
use std::error::Error;
use std::path::Path;
use time::OffsetDateTime;

pub(crate) const USAGE: &str = "Usage: lorectl migrate-v1 --vault DIR --archive DIR\n       lorectl migrate-v1 --rollback --vault DIR\nBefore migration or rollback, stop all agents and other writers to the vault and archive. Keep them stopped until the command finishes.\nMigrate existing notes and proposals and retain the original vault beside the migrated one. Rollback restores the original and retains later v2 edits separately.\n";

fn migrate(vault: &Path, archive: &Path) -> Result<(), Box<dyn Error>> {
    let started = OffsetDateTime::now_utc();
    staging::publish(vault, |stage| {
        let (claude, codex, scan) = learn::catch_up::sources()?;
        if let Some(path) = scan.unavailable.first() {
            return Err(format!(
                "cannot baseline unavailable transcript source {}",
                path.display()
            )
            .into());
        }
        let original = vault.canonicalize()?;
        let preview = legacy::preview(stage, archive, &claude, &codex, &original)?;
        let staged = Vault::open(stage)?;
        learn::migration_baseline::initialize(&staged, &scan.files, started)?;
        apply::apply(&staged, &preview)?;
        Ok(())
    })?;
    Ok(())
}

pub(crate) fn run(inv: &Invocation) -> Result<u8, CliError> {
    let vault = resolve_dir(inv.vault.as_deref())?;
    if inv.rest.is_empty() {
        let archive = inv.archive_dir()?;
        migrate(&vault, &archive).map_err(|e| CliError::Learner(e.to_string()))?;
        println!("Migrated vault at {}", vault.display());
    } else {
        let retained = staging::rollback(&vault).map_err(|e| CliError::Learner(e.to_string()))?;
        println!(
            "Restored v1 vault at {}. Later v2 work is in {}.",
            vault.display(),
            retained.display()
        );
    }
    Ok(exit::OK)
}
