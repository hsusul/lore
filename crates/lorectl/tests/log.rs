//! The log command reads only the learner's recorded event file.
#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};
use tempfile::tempdir;

const ID: &str = "01J00000000000000000000000";

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .env_clear()
        .env("HOME", home)
        .env("LORE_VAULT_DIR", home.join("vault"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_missing_log_is_empty_and_creates_nothing() {
    let home = tempdir().unwrap();
    for (args, expected) in [
        (vec!["log"], "No learner events.\n"),
        (vec!["--json", "log"], "[]\n"),
    ] {
        let output = run(home.path(), &args);
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn shows_committed_events_in_log_order_and_retains_optional_json_fields() {
    let home = tempdir().unwrap();
    let vault = home.path().join("alternative");
    let dir = vault.join(".lore");
    fs::create_dir_all(&dir).unwrap();
    let note = vault.join("hand-edited.md");
    fs::write(&note, "owner draft").unwrap();
    let original = json!({"op":"add","key":"fixture-key","id":ID,"title":"Build notes",
        "scope":"repo:0123456789abcdef","repo":"0123456789abcdef","agent":"codex",
        "session":"706daa23-689c-4064-91b8-a00426a81dd7","date":"2026-08-10",
        "reason":"Keep builds local.","receipt":"Keep builds local.","after_hash":"fixture-hash"});
    let older =
        json!({"op":"update","id":ID,"title":"Local builds","receipt":"Use the local runner."});
    let retire = json!({"op":"retire","id":ID,"reason":"Superseded by owner."});
    let undo = json!({"op":"undo","id":ID});
    let events = [original, older, retire, undo];
    let bytes = events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.join("log.jsonl"), &bytes).unwrap();
    let path = vault.to_str().unwrap();
    let output = run(home.path(), &["log", "--vault", path]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        text.lines()
            .step_by(2)
            .map(|l| l.split_whitespace().next().unwrap())
            .collect::<Vec<_>>(),
        ["add", "update", "retire", "undo"]
    );
    assert_eq!(text.matches(ID).count(), 4);
    for value in [
        "Build notes",
        "Keep builds local.",
        "Use the local runner.",
        "Superseded by owner.",
        "(reason not recorded)",
    ] {
        assert!(text.contains(value), "{text}");
    }
    let output = run(home.path(), &["--vault", path, "log", "--json"]);
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Vec<Value>>(&output.stdout).unwrap(),
        events
    );
    assert_eq!(fs::read_to_string(&note).unwrap(), "owner draft");
    assert_eq!(fs::read_to_string(dir.join("log.jsonl")).unwrap(), bytes);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn malformed_records_fail_with_a_line_number_and_no_partial_output() {
    let home = tempdir().unwrap();
    let dir = home.path().join("vault/.lore");
    fs::create_dir_all(&dir).unwrap();
    let valid = json!({"op":"add","id":ID,"title":"Private fixture"});
    for bad in [
        "broken private row".to_string(),
        json!({"op":"add","title":"Private fixture"}).to_string(),
        json!({"op":"retire","id":ID,"reason":12}).to_string(),
    ] {
        fs::write(dir.join("log.jsonl"), format!("{valid}\n\n{bad}")).unwrap();
        for flags in [vec!["log"], vec!["log", "--json"]] {
            let output = run(home.path(), &flags);
            assert_eq!(output.status.code(), Some(4));
            assert!(output.stdout.is_empty());
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(error.contains("line 3"), "{error}");
            assert!(!error.to_lowercase().contains("private"), "{error}");
        }
    }
}

#[test]
fn reports_only_known_costs_and_keeps_note_events_separate() {
    let home = tempdir().unwrap();
    let dir = home.path().join("vault/.lore");
    fs::create_dir_all(&dir).unwrap();
    let ledger = dir.join("usage.jsonl");
    let unpriced = json!({"provider":"codex","call":1,"cost_usd":null,"response_ok":false});
    fs::write(&ledger, unpriced.to_string()).unwrap();
    let output = run(home.path(), &["log"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Calls with unknown cost: 1"));
    assert!(!text.contains("Reported cost"));

    let paid = json!({"provider":"claude","call":2,"cost_usd":0.0125,"response_ok":false});
    let free = json!({"provider":"claude","call":3,"cost_usd":0.0,"response_ok":true});
    fs::write(&ledger, format!("{unpriced}\n{paid}\n{free}\n")).unwrap();
    let output = run(home.path(), &["log"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Recorded learner calls: 3"));
    assert!(text.contains("Reported cost (USD): 0.012500\n    Calls with reported cost: 2"));
    assert!(text.contains("Calls with unknown cost: 1"));
    assert_eq!(run(home.path(), &["log", "--json"]).stdout, b"[]\n");
    fs::write(&ledger, format!("{paid}\ninvalid usage\n")).unwrap();
    let output = run(home.path(), &["log"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("invalid learner usage at line 2"));
}
