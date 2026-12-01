#![allow(clippy::unwrap_used)]
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;

fn doctor(root: &Path, transcript: bool) -> (bool, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lorectl"));
    cmd.arg("doctor")
        .env("HOME", root)
        .env("CODEX_HOME", root.join("codex"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"));
    if transcript {
        cmd.arg("--file").arg(root.join("session.jsonl"));
    }
    let out = cmd.output().unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

#[test]
fn reports_missing_malformed_and_unapproved_integrations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (ok, text) = doctor(root, false);
    assert!(!ok && text.contains("Install one"));
    fs::create_dir(root.join("codex")).unwrap();
    let config = root.join("codex/config.toml");
    fs::write(&config, "[").unwrap();
    let (ok, text) = doctor(root, false);
    assert!(!ok && text.contains("unreadable") && text.contains("config.toml"));
    let original =
        "[[hooks.SessionEnd]]\nhooks=[{type='command',command='lorectl hook session-end'}]\n";
    fs::write(&config, original).unwrap();
    let (ok, text) = doctor(root, false);
    assert!(!ok && text.contains("configured but not approved") && text.contains("/hooks"));
    assert_eq!(fs::read_to_string(config).unwrap(), original);
}

#[test]
fn enabled_codex_plugin_does_not_prove_hook_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let codex = tmp.path().join("codex");
    let hooks = codex.join("plugins/cache/fixture/lore/1/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(
        codex.join("config.toml"),
        "[plugins.'lore@fixture']\nenabled=true\n",
    )
    .unwrap();
    fs::write(hooks.join("hooks.json"), r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"lorectl hook session-start"}]}]}}"#).unwrap();
    let (ok, text) = doctor(tmp.path(), false);
    assert!(
        !ok && text.contains("approval unverified") && text.contains("/hooks"),
        "{text}"
    );
}

#[test]
fn checks_a_configured_agent_and_validates_only_the_selected_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let claude = root.join("claude");
    fs::create_dir(&claude).unwrap();
    let mut hooks = json!({});
    for (event, kind) in [
        ("SessionStart", "session-start"),
        ("SessionEnd", "session-end"),
        ("UserPromptSubmit", "prompt"),
        ("PreToolUse", "pre-tool"),
    ] {
        hooks[event] =
            json!([{"hooks":[{"type":"command","command":format!("lorectl hook {kind}")}]}]);
    }
    fs::write(
        claude.join("settings.json"),
        json!({"hooks":hooks}).to_string(),
    )
    .unwrap();
    fs::write(
        claude.join(".claude.json"),
        r#"{"mcpServers":{"lore":{"command":"lorectl","args":["mcp"]}}}"#,
    )
    .unwrap();
    let path = root.join("session.jsonl");
    for (input, healthy, expected) in [
        (
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"fixture\"}}\n",
            true,
            "Codex session identity",
        ),
        (
            "{\"sessionId\":\"fixture\"}\n",
            true,
            "Claude Code session identity",
        ),
        ("{}\n", false, "no recognized session identity"),
        ("{}\nprivate text\n", false, "record 2 is invalid JSON"),
        (
            "{\"sessionId\":\"fixture\"}\n{",
            false,
            "record 2 is incomplete",
        ),
    ] {
        fs::write(&path, input).unwrap();
        let (ok, text) = doctor(root, true);
        assert_eq!(ok, healthy, "{text}");
        assert!(
            text.contains(expected) && !text.contains("private text"),
            "{text}"
        );
    }
}
