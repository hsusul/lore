#![allow(clippy::unwrap_used)]
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;

fn install(home: &Path, override_home: Option<&Path>) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lorectl"));
    cmd.env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("PATH", "/usr/bin:/bin")
        .env("LORE_VAULT_DIR", home.join("vault"));
    if let Some(dir) = override_home {
        cmd.env("GEMINI_CLI_HOME", dir);
    }
    cmd.arg("install").output().unwrap()
}

#[test]
fn installs_mcp_once_in_default_and_overridden_user_profiles() {
    for overridden in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let other = home.join("alternate");
        let override_home = overridden.then_some(other.as_path());
        let dir = override_home.unwrap_or(home).join(".gemini");
        fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        let original = r#"{"ui":{"theme":"Default"},"mcpServers":{"other":{"command":"keep"}}}"#;
        fs::write(&settings, original).unwrap();
        let output = install(home, override_home);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("Gemini CLI uses Lore through MCP")
        );
        let installed = fs::read(&settings).unwrap();
        let root: Value = serde_json::from_slice(&installed).unwrap();
        assert_eq!(
            root["mcpServers"]["lore"]["command"],
            env!("CARGO_BIN_EXE_lorectl")
        );
        assert_eq!(root["mcpServers"]["lore"]["args"], json!(["mcp"]));
        assert_eq!(root["mcpServers"]["other"]["command"], "keep");
        assert_eq!(root["ui"]["theme"], "Default");
        assert!(root.get("hooks").is_none());
        assert!(install(home, override_home).status.success());
        assert_eq!(fs::read(&settings).unwrap(), installed);
        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path != &settings)
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read_to_string(&backups[0]).unwrap(), original);
        if overridden {
            assert!(!home.join(".gemini").exists());
        }
    }
}

#[test]
fn unsupported_server_schema_preserves_the_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dir = home.join(".gemini");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("settings.json");
    let original = r#"{"mcpServers":[]}"#;
    fs::write(&path, original).unwrap();
    let result = install(home, None);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("mcpServers"));
    assert_eq!(fs::read_to_string(path).unwrap(), original);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    assert!(!home.join("vault").exists());
}
