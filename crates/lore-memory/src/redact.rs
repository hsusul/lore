use lore_core::secrets;

/// Mask detected secrets, propagating any scanner failure.
pub fn redact(text: &str) -> secrets::Result<String> {
    let findings = secrets::scan(text)?;
    Ok(secrets::redact(text, &findings))
}
