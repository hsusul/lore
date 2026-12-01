use lore_core::secrets;

pub(crate) fn redact(text: &str) -> secrets::Result<String> {
    let findings = secrets::scan(text)?;
    Ok(secrets::redact(text, &findings))
}
