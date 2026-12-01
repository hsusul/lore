#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use lore_memory::vault::Vault;
use serde_json::{json, Value};

fn rows(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn daily_budget_counts_launched_calls_and_preserves_pending_transcripts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("project");
    fs::create_dir(&repo).unwrap();
    for args in [
        vec!["init", "-q"],
        vec![
            "remote",
            "add",
            "origin",
            "https://example.invalid/fixtures/budget.git",
        ],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    }
    let (vault, _) = Vault::init(&root.join("vault")).unwrap();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let file = |session: &str, role: &str| {
        let path = root.join(format!("{session}.jsonl"));
        let row = json!({"type":role,"sessionId":session,"cwd":repo,"userType":"external",
            "timestamp":"2026-01-10T10:30:00Z","message":{"role":role,"content":"Always test the release."}});
        fs::write(&path, format!("{row}\n")).unwrap();
        path
    };
    let learn = |path: &Path, limit: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lorectl"));
        cmd.current_dir(&repo)
            .arg("learn")
            .arg(path)
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("LORE_VAULT_DIR", vault.root())
            .env("LORE_LEARN_PROVIDER", "claude")
            .env("LORE_LEARN_DAILY_LIMIT", limit)
            .env(
                "PATH",
                std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                    .unwrap(),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        cmd
    };
    let ledger = vault.lore_dir().join("usage.jsonl");
    assert!(learn(&file("empty", "assistant"), "0")
        .status()
        .unwrap()
        .success());
    let first = file("first", "user");
    let second = file("second", "user");
    let unstarted = learn(&first, "1")
        .env("LORE_LEARN_PROVIDER", "codex")
        .env("PATH", &bin)
        .output()
        .unwrap();
    assert!(!unstarted.status.success());
    assert!(String::from_utf8_lossy(&unstarted.stderr).contains("could not start learner provider"));
    assert!(rows(&ledger).is_empty());

    let fake = bin.join("claude");
    fs::write(
        &fake,
        r#"#!/bin/sh
echo call >> "$HOME/launched"
printf '%s\n' "$ANSWER"
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let answer = r#"{"result":"[]","total_cost_usd":0.0125}"#;
    let run = |p: &Path| learn(p, "1").env("ANSWER", answer).spawn().unwrap();
    let a = run(&first);
    let b = run(&second);
    let a_ok = a.wait_with_output().unwrap().status.success();
    let b_ok = b.wait_with_output().unwrap().status.success();
    assert_ne!(a_ok, b_ok);
    let (done, pending) = if a_ok {
        (&first, &second)
    } else {
        (&second, &first)
    };
    let mut calls = rows(&ledger);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["cost_usd"], 0.0125);
    assert_eq!(calls[0]["call"], 1);
    assert_eq!(calls[0]["provider"], "claude");
    assert!(learn(done, "1").status().unwrap().success());
    assert!(learn(pending, "2")
        .env("ANSWER", r#"{"result":"[]"}"#)
        .status()
        .unwrap()
        .success());
    calls = rows(&ledger);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["cost_usd"], Value::Null);
    assert_eq!(calls[1]["call"], 2);
    assert_eq!(
        fs::read_to_string(root.join("launched"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    // A failed provider can still report a charge. The input must remain pending.
    let third = file("third", "user");
    assert!(!learn(&third, "3")
        .env("ANSWER", r#"{"is_error":true,"total_cost_usd":0.0}"#)
        .status()
        .unwrap()
        .success());
    assert_eq!(rows(&ledger)[2]["cost_usd"], 0.0);
    assert_eq!(rows(&ledger)[2]["response_ok"], false);
    assert!(!learn(&third, "3").status().unwrap().success());

    let state = vault.lore_dir().join("seen.json");
    let mut seen: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    seen["day"] = json!("2000-01-01");
    fs::write(&state, seen.to_string()).unwrap();
    assert!(learn(&third, "1")
        .env("ANSWER", answer)
        .status()
        .unwrap()
        .success());
    let calls = rows(&ledger);
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[3]["call"], 1);
}
