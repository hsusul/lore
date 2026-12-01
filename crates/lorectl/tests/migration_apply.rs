//! A standalone exercise of the staged materializer, including its public journal.
#![allow(clippy::unwrap_used)]

#[path = "../src/migration/apply.rs"]
mod apply;

use lore_memory::{inbox::Proposal, note::NoteDate, review, vault::Vault};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

const SCOPE: &str = "repo:29b3d3f9779857d7";
const NOTE: &str = "01JC9V6Q4M8K2T7X3N5R0B1H06";
const DUP: &str = "01JC9V6Q4M8K2T7X3N5R0B1H07";
const FILE: &str = "01JC9V6Q4M8K2T7X3N5R0B1H08";
const DROP: &str = "01JC9V6Q4M8K2T7X3N5R0B1H09";

fn proposal(id: &str, title: &str, body: &str) -> Value {
    json!({"id":id,"title":title,"body":body,"type":"convention","scope":SCOPE,
        "session":"native","agent":"claude-code","proposed_at":"2026-10-01T00:00:00Z"})
}
fn receipt(quote: &str, provenance: &str) -> Value {
    json!({"quote":quote,"agent":"claude-code","session":"native","scope":SCOPE,"date":"2026-10-01","provenance":provenance,"offset":7,"block":0})
}
fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out.stderr);
    out.stdout
}

#[test]
fn materializes_and_reports_each_outcome_once_without_staging_owner_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
    let p = Proposal::from_line(&proposal(NOTE, "Headings", "Use headings.").to_string()).unwrap();
    let note = p.note(p.id.clone(), NoteDate::today());
    let path = note.rel_path();
    vault.add(&note.render()).unwrap();
    let before = vault.read(&path).unwrap();
    fs::write(vault.root().join("owner-index.txt"), "owner staged bytes").unwrap();
    git(vault.root(), &["add", "--", "owner-index.txt"]);
    fs::write(vault.root().join("owner-index.txt"), "owner working bytes").unwrap();
    let index = git(vault.root(), &["diff", "--cached"]);
    let key = "a".repeat(64);
    let old = Proposal::from_line(
        &proposal(
            "01JC9V6Q4M8K2T7X3N5R0B1H10",
            "Old learner note",
            "Learned before migration.",
        )
        .to_string(),
    )
    .unwrap();
    let old_note = old.note(old.id.clone(), NoteDate::today());
    lore_memory::learner_write::publish(
        &vault,
        &vault.lock().unwrap(),
        &old_note.rel_path(),
        None,
        &old_note.render(),
        &key,
    )
    .unwrap();
    let original = json!({"op":"add","id":old.id.as_str(),"key":key,"title":old.title});
    fs::write(vault.lore_dir().join("log.jsonl"), original.to_string()).unwrap();
    let existing = receipt("Always use numbered headings.", "archive_user_projection");
    let native = receipt("Keep tags.", "native_owner_span");
    let mut preview = json!({"active":[{"id":NOTE,"path":path,"receipts":[existing],"unresolved_sources":["codex:missing-source"]}],
        "pending":[{"proposal":proposal(DUP,"Headings","Always use numbered headings."),"has_native_receipt":false,"receipts":[]},
        {"proposal":proposal(FILE,"Release tags","Keep tags. Unverified extra words."),"has_native_receipt":true,"receipts":[native]},
        {"proposal":proposal(DROP,"Missing instruction","Invent a release rule."),"has_native_receipt":false,"receipts":[]}]});
    let err = apply::apply(&vault, &preview).unwrap_err().to_string();
    assert!(err.contains("codex:missing-source") && err.contains(&path));
    preview["active"][0]["unresolved_sources"] = json!([]);
    apply::apply(&vault, &preview).unwrap();
    let head = git(vault.root(), &["rev-parse", "HEAD"]);
    let log = vault.lore_dir().join("log.jsonl");
    let journal = fs::read(&log).unwrap();
    apply::apply(&vault, &preview).unwrap();
    assert_eq!(git(vault.root(), &["rev-parse", "HEAD"]), head);
    assert_eq!(git(vault.root(), &["diff", "--cached"]), index);
    assert_eq!(
        fs::read_to_string(vault.root().join("owner-index.txt")).unwrap(),
        "owner working bytes"
    );
    assert_eq!(vault.notes().unwrap().len(), 3);
    let updated = vault.read(&path).unwrap();
    assert!(updated.starts_with(&before) && updated.contains("archive_user_projection"));
    let (_, filed) = vault
        .notes()
        .unwrap()
        .into_iter()
        .find(|(_, n)| n.id.as_str() == FILE)
        .unwrap();
    assert!(filed.body.contains("Keep tags.") && !filed.body.contains("Unverified extra words"));
    assert_eq!(filed.scope.to_string(), SCOPE);
    assert_eq!(review::decisions(&vault).unwrap().len(), 3);
    assert_eq!(fs::read(log).unwrap(), journal);
    let cli = |cmd: &str| {
        Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .args([cmd, "--json"])
            .env("HOME", dir.path())
            .env("LORE_VAULT_DIR", vault.root())
            .output()
            .unwrap()
    };
    let log = cli("log");
    assert!(log.status.success(), "{:?}", log.stderr);
    let rows: Vec<Value> = serde_json::from_slice(&log.stdout).unwrap();
    assert_eq!(
        rows[1..]
            .iter()
            .map(|r| r["outcome"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["duplicate", "filed", "dropped"]
    );
    let report = cli("report");
    assert!(report.status.success(), "{:?}", report.stderr);
    let undo = cli("undo");
    assert!(undo.status.success(), "{:?}", undo.stderr);
    let undone: Value = serde_json::from_slice(&undo.stdout).unwrap();
    assert_eq!(undone["undo_of"], key);
    assert!(!vault.root().join(old_note.rel_path()).exists());
}
