//! A copied v1 vault can still have absolute journal and policy-store pointers.
#![allow(clippy::unwrap_used)]

#[path = "../src/migration/legacy.rs"]
mod legacy;
#[path = "common/migration_archive.rs"]
mod migration_archive;

use lore_memory::vault::Vault;
use rusqlite::Connection;
use serde_json::json;
use std::fs;

#[test]
fn relocated_snapshot_filters_closed_work_and_counts_a_published_batch_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let archive = dir.path().join("archive");
    let claude = dir.path().join("claude");
    let codex = dir.path().join("codex");
    fs::create_dir_all(claude.join("projects")).unwrap();
    fs::create_dir_all(codex.join("sessions")).unwrap();
    fs::create_dir(&archive).unwrap();
    Vault::init(&root).unwrap();
    migration_archive::write_archive(&archive).unwrap();
    let batch = "01JC9V6Q4M8K2T7X3N5R0B1H08";
    let original = dir.path().join("missing-original").join("vault");
    let journal = Connection::open(archive.join("lesson-runs.db")).unwrap();
    journal
        .execute_batch("CREATE TABLE run(id TEXT, candidates INTEGER, status TEXT, vault TEXT)")
        .unwrap();
    journal
        .execute(
            "INSERT INTO run VALUES(?1,1,'ready',?2)",
            [batch, original.to_str().unwrap()],
        )
        .unwrap();
    drop(journal);
    let scratch = archive.join("lesson-runs").join(batch);
    fs::create_dir_all(scratch.join("staged")).unwrap();
    fs::write(
        scratch.join("find-lessons.candidates.txt"),
        "cr-1234567890abcdef\n",
    )
    .unwrap();
    let closed = "01JC9V6Q4M8K2T7X3N5R0B1H06";
    let pending = "01JC9V6Q4M8K2T7X3N5R0B1H07";
    let rows: String = [closed,pending].into_iter().map(|id| format!("{}\n",json!({
        "id":id,"title":"Fixture title","body":"Use project fixtures.","agent":"claude-code",
        "session":"fixture","type":"convention","scope":"global","proposed_at":"2026-10-01T10:00:00Z"
    }))).collect();
    let filename = "claude-code-fixture.jsonl";
    fs::write(scratch.join("staged").join(filename), &rows).unwrap();
    let store = archive.join("lore-policy-snapshot");
    fs::create_dir(&store).unwrap();
    fs::write(store.join("vault-id"), batch).unwrap();
    fs::write(
        root.join(".lore/policy-store.json"),
        json!({"version":1,"id":batch,"path":original.join("lore-policy-snapshot")}).to_string(),
    )
    .unwrap();
    let policy = Connection::open(store.join("policy-history.db")).unwrap();
    policy
        .execute_batch("CREATE TABLE event(body TEXT)")
        .unwrap();
    policy
        .execute(
            "INSERT INTO event VALUES(?1)",
            [json!({"outcome":"dropped","proposal_id":closed}).to_string()],
        )
        .unwrap();
    drop(policy);

    let read = || legacy::preview(&root, &archive, &claude, &codex, &original).unwrap();
    let before = read();
    assert_eq!(before["ready_batches"].as_array().unwrap().len(), 1);
    assert_eq!(before["pending"].as_array().unwrap().len(), 1);
    assert_eq!(before["pending"][0]["proposal"]["id"], pending);
    assert_eq!(before["pending"][0]["receipts"], json!([]));
    let published = root.join("_inbox").join(format!("lessons-{batch}"));
    fs::create_dir_all(&published).unwrap();
    fs::write(published.join(filename), rows).unwrap();
    assert_eq!(before, read());
    assert_eq!(
        before["ready_batches"][0]["pins"],
        json!(["cr-1234567890abcdef"])
    );
    fs::write(scratch.join("find-lessons.candidates.txt"), "").unwrap();
    let error = legacy::preview(&root, &archive, &claude, &codex, &original).unwrap_err();
    assert!(error.to_string().contains("incomplete pinned corrections"));
    assert!(!original.exists());
}
