//! Inspect a stationary v1 snapshot. ORIGINAL_VAULT is the journal identity
//! recorded before a snapshot was relocated; it is never opened.
#[path = "../src/migration/legacy.rs"]
mod legacy;

use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [vault, archive, claude, codex, rest @ ..] = args.as_slice() else {
        return Err(
            "usage: migration-preview VAULT ARCHIVE CLAUDE_CONFIG_DIR CODEX_HOME [ORIGINAL_VAULT]"
                .into(),
        );
    };
    if rest.len() > 1 || !args.iter().all(|path| path.is_absolute()) {
        return Err(
            "supply four absolute snapshot paths and at most one original vault path".into(),
        );
    }
    let original = rest.first().unwrap_or(vault);
    let result = legacy::preview(vault, archive, claude, codex, original)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
