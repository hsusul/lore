//! Generates the 129,024-byte v21 fixture using the Lore 0.2.6 writer at
//! 081283417b25ecf2d1b14119a7bcc7841195d0fa.
//! Frozen SHA-256: 90ff55e2fabe55d18e4da025aa5538e703a2e7bd11cf9049dfadc85bfe192c94.
//!
//! Copy this file to `crates/lorectl/tests/` in a disposable checkout of that
//! revision. Use a disposable home and temporary directory, then run:
//! ```sh
//! export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
//! export GIT_AUTHOR_DATE=2026-09-01T00:00:00Z
//! export GIT_COMMITTER_DATE=2026-09-01T00:00:00Z
//! export LORE_FIXTURE_OUTPUT=/absolute/scratch/v1-archive.db
//! cargo test --locked -p lorectl --test generate_v1_archive
//! ```
//! Regeneration preserves receipt input rows. Writer timestamps and opaque
//! repository IDs can differ. All source names and words are synthetic.
#![allow(clippy::unwrap_used)]

use lore_core::{
    adapters::claude_code::ClaudeCodeAdapter,
    enrich::enrich_session,
    ingest::ingest_file,
    storage::{self, blob::BlobStore},
};
use serde_json::json;
use std::{env, fs, path::Path, process::Command};

#[test]
fn generate_v1_archive() {
    let output = env::var_os("LORE_FIXTURE_OUTPUT").unwrap();
    let root = tempfile::tempdir().unwrap();
    env::set_current_dir(root.path()).unwrap();
    fs::create_dir("repo").unwrap();
    fs::create_dir("sources").unwrap();
    let git = |args: &[&str]| {
        assert!(Command::new("git")
            .args(args)
            .current_dir("repo")
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://example.invalid/migration/fixture.git",
    ]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "--allow-empty",
        "-qm",
        "Synthetic migration fixture",
    ]);
    let repo = env::current_dir().unwrap().join("repo");
    let archive = Path::new("archive.db");
    let conn = storage::open(archive).unwrap();
    let blobs = BlobStore::open("blobs").unwrap();
    for (index, (entrypoint, text)) in [
        ("cli", "Use pnpm."),
        ("cli", "What is the weather?"),
        ("cli", "Copied from a report:\n> Use pnpm."),
        ("cli", "Another Claude session sent a message: Use pnpm."),
        ("cli", "This is bad advice: Use pnpm."),
        ("sdk-cli", "Use pnpm."),
        ("cli", "Use npm."),
        ("cli", "Always use numbered headings for fixture reports."),
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("cccccccc-0000-4000-8000-{:012x}", index + 1);
        let file = Path::new("sources").join(format!("{session}.jsonl"));
        let row = json!({"type":"user","userType":"external","entrypoint":entrypoint,
            "uuid":"fixture-1","sessionId":session,"cwd":"repo","timestamp":"2026-10-01T10:00:00Z",
            "message":{"role":"user","content":text}});
        fs::write(&file, format!("\n{row}\n")).unwrap();
        ingest_file(&conn, &ClaudeCodeAdapter::new(), &file, &blobs).unwrap();
        let session_id: String = conn
            .query_row(
                "SELECT id FROM agent_session WHERE native_session_id = ?1",
                [&session],
                |row| row.get(0),
            )
            .unwrap();
        // The v1 enrich pass resolves absolute checkouts. Keep the native
        // source prefix portable and bind its relative cwd only for that pass.
        conn.execute(
            "UPDATE session_segment SET cwd = ?1 WHERE session_id = ?2",
            [repo.to_str().unwrap(), &session_id],
        )
        .unwrap();
        assert_eq!(enrich_session(&conn, &session_id).unwrap(), 1);
    }
    // Remove the generator's machine metadata. The receipt inputs above are
    // untouched, including the remote evidence, native prefix and byte offset.
    conn.execute_batch(
        "UPDATE repository SET primary_path = '/fixture/repo';
         UPDATE worktree SET path = '/fixture/repo';
         UPDATE session_segment SET cwd = 'repo';
         UPDATE repository_identity_evidence SET display_value =
           CASE kind
             WHEN 'git_common_dir' THEN '/fixture/repo/.git'
             WHEN 'path' THEN '/fixture/repo'
           END
           WHERE kind IN ('git_common_dir', 'path');
         UPDATE source_artifact SET native_file_id = NULL, mtime = NULL;",
    )
    .unwrap();
    drop(conn);
    let conn = rusqlite::Connection::open(archive).unwrap();
    conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA page_size=512; VACUUM;")
        .unwrap();
    drop(conn);
    fs::copy(archive, output).unwrap();
}
