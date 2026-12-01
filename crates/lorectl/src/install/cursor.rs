use std::{env, fs, io::ErrorKind, path::PathBuf, process::Command};

use serde_json::json;

pub(super) fn install(exe: &str) -> Result<bool, String> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("Set HOME to an absolute path")?;
    let dir = home.join(".cursor");
    let config = dir.join("mcp.json");
    let version = Command::new("cursor").arg("--version").output();
    match version {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let version = stdout.lines().next().unwrap_or_default().trim();
            if !out.status.success() || !supports_global_mcp(version) {
                return Err(format!("Global MCP requires Cursor 0.47 or later. Check cursor --version (reported {version:?})."));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if !dir.is_dir() {
                return Ok(false);
            }
            // An existing global server table identifies the capability without a CLI launcher.
            if !super::snapshot(&config)?.is_some_and(|(s, _)| {
                super::object(Some(&s)).is_ok_and(|v| v["mcpServers"].is_object())
            }) {
                return Err("Install the Cursor shell command on PATH so Lore can check its version, then rerun lore install.".into());
            }
        }
        Err(e) => return Err(format!("Could not check cursor --version: {e}")),
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    super::update_config(&config, |source| {
        let mut root = super::object(source)?;
        if super::super::mcp_entry(root.get("mcpServers"), "mcpServers").is_some() {
            return Ok(None);
        }
        let servers = super::table(&mut root, "mcpServers")?;
        if servers.contains_key("lore") {
            return Err("mcpServers.lore already points to another server".into());
        }
        servers.insert("lore".into(), json!({"command": exe, "args": ["mcp"]}));
        super::render(&root, true)
    })?;
    println!("Cursor MCP configured for this machine. Cursor transcript learning is unavailable.");
    Ok(true)
}

fn supports_global_mcp(version: &str) -> bool {
    let release = version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = release.split('.').map(str::parse::<u32>);
    matches!((parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(_)), None) if (major, minor) >= (0, 47))
}
