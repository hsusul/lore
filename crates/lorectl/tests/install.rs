//! Install into disposable host profiles without starting either agent.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn install(home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .arg("install")
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CODEX_HOME", home.join("codex"))
        .env("PATH", "/usr/bin:/bin")
        .env("LORE_VAULT_DIR", home.join("vault"))
        .env("LORE_ARCHIVE_DIR", home.join("missing-archive"))
        .output()
        .unwrap()
}
fn backup(path: &Path) -> Vec<Vec<u8>> {
    let prefix = format!("{}.lore-", path.file_name().unwrap().to_string_lossy());
    fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|p| p.file_name().to_string_lossy().starts_with(&prefix))
        .map(|p| fs::read(p.path()).unwrap())
        .collect()
}

#[test]
fn both_hosts_merge_once_and_keep_originals_and_approval() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    for host in ["claude", "codex"] {
        fs::create_dir(home.join(host)).unwrap();
    }
    let settings = home.join("claude/settings.json");
    let mcp = home.join("claude/.claude.json");
    let codex = home.join("codex/config.toml");
    let settings_before = r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"my-tool"}]}]},"theme":"dark"}"#;
    let mcp_before = r#"{"mcpServers":{"other":{"command":"other"}}}"#;
    let toml_before = "# keep me\nmodel = \"synthetic\"\n";
    for (path, initial) in [
        (&settings, settings_before),
        (&mcp, mcp_before),
        (&codex, toml_before),
    ] {
        fs::write(path, initial).unwrap();
    }
    let out = install(home);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("/hooks"));
    let json: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(json["theme"], "dark");
    assert_eq!(json["hooks"].as_object().unwrap().len(), 4);
    assert_eq!(
        json["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "my-tool"
    );
    assert_eq!(json["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
    assert!(json["hooks"]["SessionStart"][1]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .starts_with("LORE_HOOK_HOST=claude "));
    let cfg: Value = serde_json::from_slice(&fs::read(&mcp).unwrap()).unwrap();
    assert_eq!(cfg["mcpServers"].as_object().unwrap().len(), 2);
    assert_eq!(cfg["mcpServers"]["lore"]["args"], json!(["mcp"]));
    let text = fs::read_to_string(&codex).unwrap();
    let doc: Value = toml::from_str(&text).unwrap();
    assert!(text.contains(toml_before));
    assert_eq!(doc["hooks"].as_object().unwrap().len(), 4);
    assert!(doc["hooks"].get("state").is_none());
    let files = [
        (&settings, settings_before),
        (&mcp, mcp_before),
        (&codex, toml_before),
    ];
    let installed = files.map(|(p, _)| fs::read(p).unwrap());
    assert!(install(home).status.success());
    for ((p, prior), after) in files.into_iter().zip(installed) {
        assert_eq!(fs::read(p).unwrap(), after);
        assert_eq!(backup(p), vec![prior.as_bytes()]);
    }
}

#[test]
fn claude_stamps_only_the_previous_managed_session_start_group() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dir = home.join("claude");
    fs::create_dir(&dir).unwrap();
    assert!(install(home).status.success());
    let settings = dir.join("settings.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    let groups = config["hooks"]["SessionStart"].as_array_mut().unwrap();
    let stamped = groups[0].clone();
    let bare = stamped["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .strip_prefix("LORE_HOOK_HOST=claude ")
        .unwrap();
    let legacy = json!({"hooks":[{"type":"command","command":bare}]});
    let custom =
        json!({"matcher":"resume", "hooks":[{"type":"command","command":bare,"timeout":7}]});
    *groups = vec![custom.clone(), legacy];
    let before = serde_json::to_vec(&config).unwrap();
    fs::write(&settings, &before).unwrap();
    assert!(install(home).status.success());
    let after = fs::read(&settings).unwrap();
    let upgraded: Value = serde_json::from_slice(&after).unwrap();
    assert_eq!(upgraded["hooks"]["SessionStart"], json!([custom, stamped]));
    assert!(install(home).status.success());
    assert_eq!(fs::read(&settings).unwrap(), after);
    assert_eq!(backup(&settings), vec![before]);
}

#[test]
fn claude_upgrades_the_old_tool_hook_without_expanding_user_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dir = home.join("claude");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    let settings = dir.join("settings.json");
    let legacy = json!({"matcher":"Bash|Write|Edit|MultiEdit|NotebookEdit","hooks":[
        {"type":"command","command":"lorectl hook pre-tool","timeout":5},
        {"type":"command","command":"my-edit-hook"}
    ]});
    let before = json!({"hooks":{"PreToolUse":[legacy]},"theme":"dark"}).to_string();
    fs::write(&settings, &before).unwrap();
    assert!(install(home).status.success());
    let after = fs::read(&settings).unwrap();
    assert!(install(home).status.success());
    assert_eq!(fs::read(&settings).unwrap(), after);
    assert_eq!(backup(&settings), vec![before.as_bytes()]);

    let mut doc: Value = serde_json::from_slice(&after).unwrap();
    assert_eq!(doc["theme"], "dark");
    let groups = doc["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0], legacy);
    for (group, tool) in groups[1..]
        .iter()
        .zip(["mcp__lore__remember", "mcp__plugin_lore_lore__remember"])
    {
        assert_eq!(group["matcher"], tool);
        let hooks = group["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 1);
        assert!(hooks[0]["command"]
            .as_str()
            .unwrap()
            .ends_with(" hook pre-tool"));
    }

    // An enabled marketplace plugin now owns both remember registrations.
    let tracked = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/claude-code");
    fs::write(
        dir.join("plugins/installed_plugins.json"),
        json!({"version":2,"plugins":{"lore@lore":[{"scope":"user","installPath":tracked}]}})
            .to_string(),
    )
    .unwrap();
    doc["enabledPlugins"] = json!({"lore@lore":true});
    fs::write(&settings, doc.to_string()).unwrap();
    assert!(install(home).status.success());
    let upgraded = fs::read(&settings).unwrap();
    let doc: Value = serde_json::from_slice(&upgraded).unwrap();
    assert_eq!(doc["hooks"]["PreToolUse"], json!([legacy]));
    assert!(install(home).status.success());
    assert_eq!(fs::read(&settings).unwrap(), upgraded);
}

#[test]
fn missing_hosts_and_unsafe_claude_config_remain_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert!(install(root).status.success());
    assert!(!root.join("vault").exists());
    assert!(!root.join("claude").exists());
    assert!(!root.join("codex").exists());
    let dir = root.join("claude");
    fs::create_dir(&dir).unwrap();
    for (name, wrong) in [
        ("settings.json", "{malformed"),
        (
            ".claude.json",
            r#"{"mcpServers":{"lore":{"command":"different"}}}"#,
        ),
        ("settings.json", r#"{"disableAllHooks":true}"#),
    ] {
        let path = dir.join(name);
        fs::write(&path, wrong).unwrap();
        let out = install(root);
        assert!(!out.status.success());
        assert_eq!(fs::read_to_string(&path).unwrap(), wrong);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn located_agent_binary_creates_its_default_config_only() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let path = home.join("bin");
    fs::create_dir(&path).unwrap();
    let host = path.join("claude");
    fs::write(&host, "never run").unwrap();
    fs::set_permissions(&host, fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .arg("install")
        .env("HOME", home)
        .env(
            "PATH",
            std::env::join_paths([path.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap(),
        )
        .env_remove("LORE_VAULT_DIR")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(home.join("Lore/.git").is_dir());
    assert!(home.join(".claude/settings.json").is_file());
    assert!(home.join(".claude.json").is_file());
    assert!(!home.join(".codex").exists());
}

#[test]
fn occupied_nonvault_is_refused_before_the_hosts_change() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("codex")).unwrap();
    let vault = root.join("vault");
    fs::create_dir(&vault).unwrap();
    fs::create_dir(vault.join(".git")).unwrap();
    fs::write(vault.join("owner-file"), "preserve this").unwrap();
    let out = install(root);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already in use"));
    assert!(!root.join("codex/config.toml").exists());
    assert_eq!(
        fs::read_to_string(vault.join("owner-file")).unwrap(),
        "preserve this"
    );
    assert!(!vault.join(".lore").exists());
}

#[test]
fn previously_enabled_claude_plugin_satisfies_all_five_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dir = home.join("claude");
    fs::create_dir_all(dir.join("plugins")).unwrap();
    let tracked = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/claude-code")
        .canonicalize()
        .unwrap();
    fs::write(
        dir.join("plugins/installed_plugins.json"),
        json!({"version":2,"plugins":{"lore@lore":[{"scope":"user","installPath":tracked}]}})
            .to_string(),
    )
    .unwrap();
    let before = r#"{"enabledPlugins":{"lore@lore":true}}"#;
    fs::write(dir.join("settings.json"), before).unwrap();
    let out = install(home);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir.join("settings.json")).unwrap(),
        before
    );
    assert!(!dir.join(".claude.json").exists());
    assert!(backup(&dir.join("settings.json")).is_empty());
}

#[test]
fn install_sets_cutoff_before_the_first_catch_up_and_preserves_existing_progress() {
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join("claude")).unwrap();
    let before = OffsetDateTime::now_utc();
    let out = install(home);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = home.join("vault/.lore/seen.json");
    let bytes = fs::read(&state).unwrap();
    let initial: Value = serde_json::from_slice(&bytes).unwrap();
    let cutoff = OffsetDateTime::parse(initial["started_at"].as_str().unwrap(), &Rfc3339).unwrap();
    assert!((before..=OffsetDateTime::now_utc()).contains(&cutoff));
    assert!(install(home).status.success());
    assert_eq!(fs::read(&state).unwrap(), bytes);

    // Upgrade the cursor written by a session-end learner predating activation timestamps.
    let legacy = json!({"day":"2026-06-01","calls":3,"files":{"/synthetic/session.jsonl":{"offset":73,"hash":"saved-prefix","stamp":"saved-stamp"}}});
    fs::write(&state, legacy.to_string()).unwrap();
    assert!(install(home).status.success());
    let mut upgraded: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    let timestamp = upgraded
        .as_object_mut()
        .unwrap()
        .remove("started_at")
        .unwrap();
    assert!(OffsetDateTime::parse(timestamp.as_str().unwrap(), &Rfc3339).is_ok());
    assert_eq!(upgraded, legacy);
}

#[test]
fn first_catch_up_includes_a_session_that_ended_after_install() {
    use std::os::unix::fs::PermissionsExt;
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let projects = home.join("claude/projects/synthetic");
    fs::create_dir_all(&projects).unwrap();
    let out = install(home);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let repo = home.join("project");
    assert!(Command::new("git")
        .args(["init", "-q"])
        .arg(&repo)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .current_dir(&repo)
        .args([
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git"
        ])
        .status()
        .unwrap()
        .success());
    let id = "03000000-0000-4000-8000-000000000001";
    let rule = "Use stable release tags.";
    let date = OffsetDateTime::now_utc().format(&Rfc3339).unwrap();
    let row = json!({"type":"user","userType":"external","sessionId":id,"timestamp":date,"cwd":repo,"message":{"role":"user","content":rule}});
    fs::write(projects.join(format!("{id}.jsonl")), format!("{row}\n")).unwrap();
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let provider = bin.join("claude");
    fs::write(&provider, "#!/bin/sh\ncat > \"$HOME/prompt\"\nprintf '%s\\n' '{\"result\":\"[{\\\"op\\\":\\\"none\\\"}]\"}'\n").unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o755)).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .args(["learn", "--catch-up"])
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("LORE_VAULT_DIR", home.join("vault"))
        .env(
            "PATH",
            std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap(),
        )
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(fs::read_to_string(home.join("prompt"))
        .unwrap()
        .contains(rule));
}
