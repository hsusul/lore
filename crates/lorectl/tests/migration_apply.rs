//! A standalone exercise of the staged materializer, including its public journal.
#![allow(clippy::unwrap_used)]

#[path = "../src/migration/apply.rs"]
mod apply;

use lore_memory::{
    inbox::Proposal,
    note::{NoteDate, NoteId},
    review,
    vault::Vault,
};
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
    let p = Proposal::from_line(
        &proposal(NOTE, "Headings", "Always use numbered headings.").to_string(),
    )
    .unwrap();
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
    let mut first = preview["active"][0].clone();
    first["unresolved_sources"] = json!([]);
    preview["active"].as_array_mut().unwrap().insert(0, first);
    let err = apply::apply(&vault, &preview).unwrap_err().to_string();
    assert_eq!(vault.read(&path).unwrap(), before);
    preview["active"].as_array_mut().unwrap().remove(0);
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

#[path = "../src/migration/legacy.rs"]
mod legacy;

#[test]
fn migrated_receipts_require_eligible_words_from_the_cited_source() {
    use lore_core::{
        adapters::claude_code::ClaudeCodeAdapter,
        enrich::enrich_session,
        ingest::ingest_file,
        storage::{self, blob::BlobStore},
    };
    const WORDS: &str = "Use pnpm.";
    const PASTED: &str = "Copied from a report:\n> Use pnpm.";
    const NOTICE: &str = "Another Claude session sent a message: Use pnpm.";
    for (archived, statement, entrypoint, keep_native, expected) in [
        (WORDS, WORDS, "cli", true, Some("native_owner_span")),
        (WORDS, WORDS, "cli", false, Some("archive_user_projection")),
        ("What is the weather?", WORDS, "cli", false, None),
        (PASTED, WORDS, "cli", false, None),
        (PASTED, WORDS, "cli", true, None),
        (PASTED, PASTED, "cli", false, None),
        (NOTICE, NOTICE, "cli", false, None),
        ("This is bad advice: Use pnpm.", WORDS, "cli", true, None),
        (WORDS, WORDS, "sdk-cli", false, None),
        ("Use npm.", WORDS, "cli", false, None),
        ("Use npm.", WORDS, "cli", true, None),
        (
            "Always use numbered headings for fixture reports.",
            "Use numbered headings.",
            "cli",
            false,
            None,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let archive = dir.path().join("archive");
        let claude = dir.path().join("claude");
        let codex = dir.path().join("codex");
        let project = claude.join("projects/project");
        for path in [&repo, &archive, &project, &codex.join("sessions")] {
            fs::create_dir_all(path).unwrap();
        }
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/migration/fixture.git",
            ],
        );
        git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
        );
        let session = "cccccccc-0000-4000-8000-000000000001";
        let file = project.join(format!("{session}.jsonl"));
        let row = json!({"type":"user","userType":"external","entrypoint": entrypoint,
            "uuid":"fixture-1","sessionId":session,"cwd":repo,"timestamp":"2026-10-01T10:00:00Z",
            "message":{"role":"user","content":archived}});
        fs::write(&file, format!("{row}\n")).unwrap();
        let conn = storage::open(&archive.join("lore.db")).unwrap();
        let blobs = BlobStore::open(archive.join("blobs")).unwrap();
        ingest_file(&conn, &ClaudeCodeAdapter::new(), &file, &blobs).unwrap();
        let session_id: String = conn
            .query_row(
                "SELECT id FROM agent_session WHERE native_session_id = ?1",
                [session],
                |row| row.get(0),
            )
            .unwrap();
        enrich_session(&conn, &session_id).unwrap();
        drop(conn);
        if !keep_native {
            fs::remove_file(file).unwrap();
        }
        let (vault, _) = Vault::init(&dir.path().join("staged-vault")).unwrap();
        let mut value = proposal(NOTE, "Package manager", statement);
        value["session"] = json!(session);
        let p = Proposal::from_line(&value.to_string()).unwrap();
        let note = p.note(p.id.clone(), NoteDate::today());
        let path = note.rel_path();
        vault.add(&note.render()).unwrap();
        // Captured from the v1 CLI's synthetic inbox. Substitute only the
        // fields that tie the archived proposal to this matrix case.
        let mut pending: Value =
            serde_json::from_str(include_str!("fixtures/migration/v1-pending.jsonl")).unwrap();
        pending["id"] = json!(DUP);
        pending["session"] = json!(session);
        pending["title"] = json!("Package manager");
        pending["body"] = json!(archived);
        pending["proposed_at"] = json!("2026-10-01T00:00:00Z");
        let inbox = vault.root().join("_inbox");
        fs::create_dir_all(&inbox).unwrap();
        let pending_path = inbox.join(format!("claude-code-{session}.jsonl"));
        let pending_bytes = format!("{pending}\n");
        fs::write(&pending_path, &pending_bytes).unwrap();
        let before = vault.read(&path).unwrap();
        let head = git(vault.root(), &["rev-parse", "HEAD"]);
        let preview =
            legacy::preview(vault.root(), &archive, &claude, &codex, vault.root()).unwrap();
        let pending_preview = &preview["pending"][0];
        assert_eq!(pending_preview["proposal"], pending);
        if expected == Some("native_owner_span") {
            assert_eq!(pending_preview["has_native_receipt"], true);
            assert_eq!(
                pending_preview["receipts"][0]["provenance"],
                "native_owner_span"
            );
            assert_eq!(pending_preview["receipts"][0]["quote"], WORDS);
        } else if expected == Some("archive_user_projection") {
            assert_eq!(pending_preview["has_native_receipt"], false);
            assert_eq!(pending_preview["receipts"], json!([]));
        }
        let item = &preview["active"][0];
        if let Some(provenance) = expected {
            assert_eq!(item["receipts"][0]["provenance"], provenance);
            assert_eq!(item["receipts"][0]["quote"], WORDS);
            apply::apply(&vault, &preview).unwrap();
            assert!(vault.read(&path).unwrap().starts_with(&before));
            assert_eq!(
                review::decisions(&vault)
                    .unwrap()
                    .get(&NoteId::parse(DUP).unwrap()),
                Some(&review::Decision::Accepted {
                    note: path.clone(),
                    id: note.id.clone()
                })
            );
        } else {
            assert_eq!(item["receipts"], json!([]), "{archived}");
            assert_eq!(
                item["unresolved_sources"],
                json!([format!("claude-code:{session}")])
            );
            assert!(apply::apply(&vault, &preview).is_err());
            assert!(review::decisions(&vault).unwrap().is_empty());
            assert_eq!(vault.read(&path).unwrap(), before);
            assert_eq!(git(vault.root(), &["rev-parse", "HEAD"]), head);
        }
        assert_eq!(fs::read(pending_path).unwrap(), pending_bytes.as_bytes());
    }
}
