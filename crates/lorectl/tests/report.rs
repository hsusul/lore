//! Public report contract for the v2 learner journal.
#![allow(clippy::unwrap_used)]

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn report(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .arg("report")
        .args(args)
        .env("HOME", home)
        .env("LORE_VAULT_DIR", home.join("vault"))
        .env("LORE_ARCHIVE_DIR", home.join("missing archive"))
        .output()
        .unwrap()
}

fn json_result(out: Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn counts_dated_changes_and_repeated_receipts_across_sessions() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("vault/.lore");
    fs::create_dir_all(&dir).unwrap();
    let id = "01JD0000000000000000000001";
    let event = |op, date, session, key, repo| {
        json!({
            "op":op, "id":id, "date":date, "agent":"codex", "session":session,
            "key":key, "repo":repo, "receipt":"Use pnpm for this project."
        })
    };
    let mut other_words = event("update", "2024-09-01", "s0", "k8", "r1");
    other_words["receipt"] = json!("Keep generated docs.");
    let rows = [
        event("add", "2024-08-01", "s0", "k0", "r1"),
        event("update", "2024-09-01", "s0", "k1", "r1"),
        other_words,
        event("update", "2024-09-02", "s1", "k2", "r1"),
        event("update", "2024-09-02", "s1", "k2", "r1"),
        event("update", "2024-09-03", "s2", "k3", "r2"),
        event("add", "2024-09-07", "s4", "k4", "r2"),
        event("retire", "2024-10-11", "s5", "k5", "r1"),
        event("undo", "2024-10-12", "s6", "k6", "r1"),
        event("update", "2024-10-13", "s7", "k7", "r1"),
        json!({"op":"update","id":id}),
    ];
    let contents = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let path = dir.join("log.jsonl");
    fs::write(&path, &contents).unwrap();
    let data = json_result(report(home.path(), &["--since", "2024-09-01", "--json"]));
    assert_eq!(
        data["totals"],
        json!({"added":1,"updated":5,"undone":0,"undo_conflicts":0,"undo_outcome_unknown":1,"retired":1,"repeated_receipts":1})
    );
    assert_eq!(data["by_month"]["2024-09"]["updated"], 4);
    assert_eq!(data["by_month"]["2024-10"]["repeated_receipts"], 0);
    assert_eq!(data["undated_events"], 1);
    assert!(data["repeat_mistake_rate"].is_null());
    assert!(data.get("repeat_mistake_opportunities").unwrap().is_null());
    let out = report(home.path(), &["--since", "2024-09-01"]);
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("Repeat-mistake rate unavailable"));
    assert_eq!(fs::read_to_string(path).unwrap(), contents);
    assert!(!home.path().join("missing archive").exists());
}

#[test]
fn empty_missing_or_malformed_journal() {
    let home = tempfile::tempdir().unwrap();
    let data = json_result(report(home.path(), &["--json"]));
    assert_eq!(data["totals"]["added"], 0);
    assert!(!home.path().join("vault").exists());
    let dir = home.path().join("vault/.lore");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("log.jsonl"), "\nBAD\n").unwrap();
    let out = report(home.path(), &["--json"]);
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr).unwrap().contains("line 2"));
    assert!(out.stdout.is_empty());
}

#[test]
fn repository_filter_uses_normalized_origin_key() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .arg(home)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .current_dir(home)
        .args(["remote", "add", "origin", "https://example.org/org/lore"])
        .status()
        .unwrap()
        .success());
    let key = lore_memory::repo::repo_key("https://example.org/org/lore").unwrap();
    let dir = home.join("vault/.lore");
    fs::create_dir_all(&dir).unwrap();
    let mut lines = String::new();
    for repo in [key.as_str(), "synthetic-other"] {
        lines.push_str(&format!(
            "{}\n",
            json!({"op":"add","id":"01JD0000000000000000000001","repo":repo,"date":"2024-09-01"})
        ));
    }
    fs::write(dir.join("log.jsonl"), lines).unwrap();
    let data = json_result(report(
        home,
        &[
            "--cwd",
            home.to_str().unwrap(),
            "--json",
            "--since",
            "2024-01-01",
        ],
    ));
    assert_eq!(data["repository"], key.as_str());
    assert_eq!(data["totals"]["added"], 1);
    assert!(!report(home, &["--cwd", ".", "--all-repos"])
        .status
        .success());
    assert!(!report(home, &["--since", "bad"]).status.success());
    assert!(!report(home, &["--archive", "unused"]).status.success());
}

#[test]
fn undo_outcomes_follow_public_events_and_conflicts_keep_receipt_history() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("vault/.lore");
    fs::create_dir_all(&dir).unwrap();
    let id = "01JD0000000000000000000001";
    let repo = "owner/project";
    let receipt = "Use pnpm for this project.";
    let learned = |op, date, session, key| {
        json!({
            "op":op, "id":id, "repo":repo, "key":key, "date":date,
            "agent":"codex", "session":session, "receipt":receipt
        })
    };
    let undo = |key, target, outcome, commit: Option<&str>| {
        json!({
            "op":"undo", "id":id, "repo":repo, "key":key, "undo_of":target,
            "date":"2024-10-03", "source_date":"2024-10-01", "outcome":outcome,
            "receipt_key":"receipt-key", "commit":commit, "receipt":receipt,
            "agent":"codex", "session":"s1"
        })
    };
    let conflict = undo("u1", "a", "conflict", None);
    let reverted = undo("u2", "b", "reverted", Some("git-commit"));
    let rows = [
        learned("add", "2024-10-01", "s1", "a"),
        conflict.clone(),
        conflict,
        learned("update", "2024-10-03", "s2", "b"),
        reverted.clone(),
        reverted,
        learned("update", "2024-10-04", "s3", "c"),
        json!({"op":"undo","key":"old","id":id,"repo":repo,"date":"2024-11-01"}),
        learned("update", "2024-11-02", "s4", "d"),
    ];
    fs::write(
        dir.join("log.jsonl"),
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let summary = json_result(report(temp.path(), &["--since", "2024-10-01", "--json"]));
    let october = &summary["by_month"]["2024-10"];
    assert_eq!(october["undone"], 1);
    assert_eq!(october["undo_conflicts"], 1);
    assert_eq!(october["repeated_receipts"], 1);
    assert_eq!(summary["by_month"]["2024-11"]["repeated_receipts"], 0);
    assert_eq!(summary["totals"]["undo_outcome_unknown"], 1);
    assert_eq!(summary["totals"]["undone"], 1);
    let text = String::from_utf8(report(temp.path(), &["--since", "2024-10-01"]).stdout).unwrap();
    assert!(text.contains("Undo conflicts") && text.contains("Unknown undo outcomes"));
}
