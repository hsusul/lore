use std::fs::OpenOptions;
use std::io::Write;

use lore_memory::vault::Vault;
use serde_json::json;

use super::{disk, provider, Operation, Seen};

#[derive(Default)]
pub(super) struct Usage {
    pub provider: Option<&'static str>,
    pub cost_usd: Option<f64>,
}

// The caller holds the vault's learner lock across reservation, dispatch and settlement.
pub(super) fn ask(seen: &mut Seen, vault: &Vault, prompt: &str) -> Result<Vec<Operation>, String> {
    seen.charge(vault)?;
    let mut usage = Usage::default();
    let result = provider::ask(prompt, &mut usage);
    if let Some(provider) = usage.provider {
        let row = json!({
            "day": seen.day,
            "call": seen.calls,
            "provider": provider,
            "cost_usd": usage.cost_usd,
            "response_ok": result.is_ok(),
        });
        let mut file = disk(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(vault.lore_dir().join("usage.jsonl")),
        )?;
        disk(writeln!(file, "{row}"))?;
        disk(file.sync_data())?;
    } else {
        // No child was launched. Keep the session eligible for another attempt.
        seen.calls -= 1;
        seen.save(vault)?;
    }
    result
}
