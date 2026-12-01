#![allow(clippy::unwrap_used)]
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn install(home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .arg("install")
        .env("HOME", home)
        .env("PATH", format!("{}:/usr/bin:/bin", home.display()))
        .env("CLAUDE_CONFIG_DIR", home.join("missing-claude"))
        .env("CODEX_HOME", home.join("missing-codex"))
        .env("LORE_VAULT_DIR", home.join("vault"))
        .output()
        .unwrap()
}

fn launcher(home: &Path, version: &str) {
    let script = home.join("cursor");
    fs::write(&script, format!("#!/bin/sh\n[ \"$1\" = --version ] || exit 1\nprintf '%s\\n' '{version}' 'revision' 'arm64'\n")).unwrap();
    fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn cli_install_merges_once_and_backs_up_the_existing_servers() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    launcher(home, "0.47.0");
    let dir = home.join(".cursor");
    fs::create_dir(&dir).unwrap();
    let mcp = dir.join("mcp.json");
    let old = r#"{"mcpServers":{"calendar":{"url":"https://example.org/calendar"}}}"#;
    fs::write(&mcp, old).unwrap();
    assert!(install(home).status.success());
    let first = fs::read(&mcp).unwrap();
    let v: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(
        v["mcpServers"]["calendar"]["url"],
        "https://example.org/calendar"
    );
    assert_eq!(
        v["mcpServers"]["lore"],
        json!({"command": env!("CARGO_BIN_EXE_lorectl"), "args":["mcp"]})
    );
    fs::remove_file(home.join("cursor")).unwrap();
    assert!(install(home).status.success());
    assert_eq!(fs::read(&mcp).unwrap(), first);
    let backup: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|p| p.path() != mcp)
        .collect();
    assert_eq!(backup.len(), 1);
    assert_eq!(fs::read_to_string(backup[0].path()).unwrap(), old);
}

#[test]
fn unsupported_cursor_versions_preserve_the_config_and_leave_the_vault_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dir = home.join(".cursor");
    fs::create_dir(&dir).unwrap();
    let config = dir.join("mcp.json");
    fs::write(&config, "{}").unwrap();
    for version in ["0.46.11", "unknown"] {
        launcher(home, version);
        let out = install(home);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("0.47"));
        assert_eq!(fs::read_to_string(&config).unwrap(), "{}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert!(!home.join("vault").exists());
    }
}
