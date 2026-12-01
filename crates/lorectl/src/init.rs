//! Set up the Markdown vault.

use lore_memory::vault::{self, Init, Vault};

use crate::cli::Invocation;
use crate::exit::{self, CliError};

/// Create the vault, or reuse it on subsequent runs.
pub fn run(invocation: &Invocation) -> Result<u8, CliError> {
    let dir = vault::resolve_dir(invocation.vault.as_deref())?;
    let (_, init) = Vault::init(&dir)?;
    let status = match init {
        Init::Created => "created",
        Init::AlreadyInitialized => "already initialized",
    };
    println!(
        "Lore\nVault      {status} {}\n\nNext\n  Agent setup    lorectl install\n  Learned notes  lorectl log",
        dir.display()
    );
    Ok(exit::OK)
}
