use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use jsonc_parser::cst::CstRootNode;
use jsonc_parser::{json, ParseOptions};

pub(super) fn install(exe: &str) -> Result<bool, String> {
    // Both majors advertise the same schema URL but place server definitions differently.
    let output = match Command::new("opencode")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("Could not run opencode --version: {e}")),
    };
    let version = String::from_utf8_lossy(&output.stdout);
    let major = version
        .trim()
        .trim_start_matches('v')
        .split_once('.')
        .map(|v| v.0);
    let nested = match (output.status.success(), major) {
        (true, Some("1")) => false,
        (true, Some("2")) => true,
        _ => return Err("Expected opencode --version to report OpenCode 1.x or 2.x; check your OpenCode installation".into()),
    };

    let path = config_path()?;
    let dir = path.parent().ok_or("Expected a configuration directory")?;
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    super::update_config(&path, |s| merge(s, exe, nested))?;
    Ok(true)
}

fn config_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("OPENCODE_CONFIG").filter(|s| !s.is_empty()) {
        let path = PathBuf::from(path);
        return path
            .is_absolute()
            .then_some(path)
            .ok_or_else(|| "Set OPENCODE_CONFIG to an absolute path".into());
    }
    let config = super::super::env_dir("XDG_CONFIG_HOME")
        .or_else(|| super::super::env_dir("HOME").map(|p| p.join(".config")))
        .filter(|p| p.is_absolute())
        .ok_or("Set HOME or XDG_CONFIG_HOME to an absolute path")?
        .join("opencode");
    let json = config.join("opencode.json");
    let jsonc = config.join("opencode.jsonc");
    if json.try_exists().map_err(|e| e.to_string())? {
        if jsonc.try_exists().map_err(|e| e.to_string())? {
            return Err("Both opencode.json and opencode.jsonc exist; set OPENCODE_CONFIG to the file to update".into());
        }
        Ok(json)
    } else {
        Ok(jsonc)
    }
}

fn merge(source: Option<&str>, exe: &str, nested: bool) -> Result<Option<String>, String> {
    let options = ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    };
    let doc = CstRootNode::parse(source.unwrap_or("{}\n"), &options).map_err(|e| e.to_string())?;
    let root = doc
        .object_value()
        .ok_or("Expected an OpenCode configuration object")?;
    let mcp = root
        .object_value_or_create("mcp")
        .ok_or("Expected an object at mcp")?;
    let servers = if nested {
        if mcp.get("lore").is_some() {
            return Err("Migrate the existing OpenCode v1 mcp.lore entry before installing".into());
        }
        mcp.object_value_or_create("servers")
            .ok_or("Expected an object at mcp.servers")?
    } else {
        mcp
    };
    if servers.get("lore").is_some() {
        let server = servers
            .object_value("lore")
            .and_then(|s| s.to_serde_value())
            .ok_or("Invalid Lore MCP server definition")?;
        if server["disabled"] == true || server["enabled"] == false {
            return Err("The Lore MCP server is disabled in OpenCode".into());
        }
        if server["type"] == "local" && server["command"] == serde_json::json!([exe, "mcp"]) {
            return Ok(None);
        }
        return Err("The lore MCP server name is already in use".into());
    }
    servers.append("lore", json!({ "type": "local", "command": [exe, "mcp"] }));
    Ok(Some(doc.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_both_layouts_without_losing_jsonc_trivia() -> Result<(), String> {
        let source = "{\n // My comment\n \"model\": \"example\",\n}\n";
        let exe = "/path with spaces/lore";
        for nested in [true, false] {
            let updated = merge(Some(source), exe, nested)?.ok_or("missing edit")?;
            assert!(updated.contains("// My comment"));
            assert!(updated.trim_end().ends_with(",\n}"));
            let doc =
                CstRootNode::parse(&updated, &Default::default()).map_err(|e| e.to_string())?;
            let config = doc
                .object_value()
                .and_then(|o| o.to_serde_value())
                .ok_or("missing object")?;
            let servers = if nested {
                &config["mcp"]["servers"]
            } else {
                &config["mcp"]
            };
            assert_eq!(servers["lore"]["command"], serde_json::json!([exe, "mcp"]));
            assert_eq!(merge(Some(&updated), exe, nested)?, None);
        }
        Ok(())
    }

    #[test]
    fn conflicts_and_disabled_servers_are_preserved() {
        for source in [
            r#"{"mcp":{"servers":{"lore":{"disabled":true}}}}"#,
            r#"{"mcp":{"servers":{"lore":{"type":"remote"}}}}"#,
            r#"{"mcp":{"lore":{}}}"#,
            r#"{"model":"old" "mcp":{}}"#,
        ] {
            assert!(merge(Some(source), "/opt/lore", true).is_err());
        }
    }
}
