#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use lore_memory::vault::Vault;
use serde_json::{json, Value};

#[test]
fn a_budget_limited_retry_finishes_every_byte_on_one_native_line() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for args in [
        vec!["init", "-q"],
        vec![
            "remote",
            "add",
            "origin",
            "https://example.invalid/fixture/large.git",
        ],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .unwrap()
            .success());
    }
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let provider = bin.join("claude");
    fs::write(
        &provider,
        r#"#!/bin/sh
cat >> "$TRACE"
echo >> "$TRACE"
printf '%s\n' '{"result":"[{\"op\":\"none\"}]"}'
"#,
    )
    .unwrap();
    fs::set_permissions(provider, fs::Permissions::from_mode(0o755)).unwrap();
    let (vault, _) = Vault::init(&root.join("vault")).unwrap();
    let transcript = root.join("source.jsonl");
    let mut texts = vec!["é界🦀".repeat(10_000)];
    texts.extend((0..70).map(|i| format!("{i} {}", "tiny ".repeat(50))));
    let blocks: Vec<_> = texts
        .iter()
        .map(|text| json!({"type":"text","text":text}))
        .collect();
    let assistant = json!({"type":"assistant","timestamp":"2026-11-01T10:00:00Z","message":{"role":"assistant","content":"🦀".repeat(800)}});
    let row = json!({"type":"user","userType":"external","sessionId":"fixture","cwd":root,
        "timestamp":"2026-11-01T10:00:00Z","message":{"role":"user","content":blocks}});
    fs::write(&transcript, format!("{assistant}\n{row}\n{assistant}\n")).unwrap();
    let trace = root.join("trace");
    let learn = |limit: &str| {
        Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .arg("learn")
            .arg(&transcript)
            .arg("--vault")
            .arg(vault.root())
            .current_dir(root)
            .env("HOME", root)
            .env("TMPDIR", root)
            .env(
                "PATH",
                std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                    .unwrap(),
            )
            .env("TRACE", &trace)
            .env("LORE_LEARN_PROVIDER", "claude")
            .env("LORE_LEARN_DAILY_LIMIT", limit)
            .output()
            .unwrap()
    };
    let first = learn("1");
    assert!(!first.status.success(), "{first:?}");
    assert!(
        String::from_utf8_lossy(&first.stderr).contains("limit"),
        "{first:?}"
    );
    let state: Value =
        serde_json::from_slice(&fs::read(vault.lore_dir().join("seen.json")).unwrap()).unwrap();
    let partial = state["files"].as_object().unwrap().values().next().unwrap();
    assert_eq!(partial["part"]["block"], 0);
    assert!(partial["part"]["byte"].as_u64().unwrap() > 0);
    let retry = learn("100");
    assert!(retry.status.success(), "{retry:?}");
    let calls = fs::read_to_string(&trace).unwrap();
    let mut observed = vec![String::new(); texts.len()];
    let mut n = 0;
    for line in calls.lines().filter(|s| s.starts_with('{')) {
        let input: Value = serde_json::from_str(line).unwrap();
        let turns = &input["owner_turns"];
        assert!(turns.to_string().len() <= 48_000);
        for turn in turns.as_array().unwrap() {
            let part = &mut observed[turn["block"].as_u64().unwrap() as usize];
            let text = turn["text"].as_str().unwrap();
            let from = turn["new_from"].as_u64().unwrap() as usize;
            assert_eq!(
                part.len(),
                turn["byte_start"].as_u64().unwrap() as usize + from
            );
            assert!(part.ends_with(&text[..from]));
            part.push_str(&text[from..]);
            for key in ["assistant_before", "assistant_after"] {
                assert_eq!(turn[key].as_str().unwrap().chars().count(), 500);
            }
        }
        n += 1;
    }
    assert!(n > 2);
    assert_eq!(observed, texts);
    assert!(learn("100").status.success());
    assert_eq!(fs::read_to_string(trace).unwrap(), calls);
}
