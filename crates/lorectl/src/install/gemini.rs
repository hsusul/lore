//! Gemini CLI's user settings use the same stdio MCP definition across its flat
//! and nested settings schemas. Its session-end transcript is a different format.
use serde_json::{json, Value};

use super::{detected_profile, object, render, table, update_config};

pub(super) fn install(exe: &str) -> Result<bool, String> {
    let home = crate::connect::env_dir("GEMINI_CLI_HOME")
        .or_else(|| crate::connect::env_dir("HOME"))
        .filter(|dir| dir.is_absolute())
        .ok_or("Set GEMINI_CLI_HOME or HOME to an absolute path")?;
    let Some(dir) = detected_profile(home.join(".gemini"), "gemini")? else {
        return Ok(false);
    };
    update_config(&dir.join("settings.json"), |source| merge(source, exe))?;
    println!(
        "Gemini CLI uses Lore through MCP. Automatic learning from Gemini sessions is unavailable."
    );
    Ok(true)
}

fn merge(source: Option<&str>, exe: &str) -> Result<Option<String>, String> {
    let mut root = object(source)?;
    let existing = crate::connect::mcp_entry(root.get("mcpServers"), "mcpServers");
    let name = existing
        .as_deref()
        .and_then(|entry| entry.strip_prefix("mcpServers."))
        .unwrap_or("lore");

    if root.pointer("/admin/mcp/enabled") == Some(&Value::Bool(false)) {
        return Err("MCP is disabled in the Gemini CLI settings".into());
    }
    for (key, allowed) in [("allowed", true), ("excluded", false)] {
        if let Some(value) = root["mcp"].get(key) {
            let list = value
                .as_array()
                .ok_or_else(|| format!("Expected an array at mcp.{key}"))?;
            if !list.is_empty() && list.iter().any(|item| item.as_str() == Some(name)) != allowed {
                return Err(format!("mcp.{key} prevents loading the {name} server"));
            }
        }
    }
    if existing.is_some() {
        return Ok(None);
    }
    let servers = table(&mut root, "mcpServers")?;
    if servers.contains_key("lore") {
        return Err("mcpServers.lore already belongs to another server".into());
    }
    servers.insert("lore".into(), json!({"command":exe,"args":["mcp"]}));
    render(&root, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_equivalent_server_policy_and_byte_formatting() {
        let source = r#"{"mcp":{"allowed":["notes"]},"mcpServers":{"notes":{"command":"lore","args":["mcp"],"trust":false}}}"#;
        assert_eq!(merge(Some(source), "/bin/lore"), Ok(None));
        assert!(merge(Some(r#"{"mcp":{"allowed":[]}}"#), "/bin/lore").is_ok());
        for source in [
            r#"{"mcpServers":[]}"#,
            r#"{"mcpServers":{"lore":{"url":"https://example.invalid"}}}"#,
            r#"{"admin":{"mcp":{"enabled":false}}}"#,
            r#"{"mcp":{"allowed":["other"]}}"#,
            r#"{"mcp":{"excluded":["lore"]}}"#,
        ] {
            assert!(merge(Some(source), "/bin/lore").is_err(), "{source}");
        }
    }
}
