#![allow(clippy::unwrap_used)]

#[path = "common/migration_archive.rs"]
mod migration_archive;

use lore_memory::vault::Vault;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, os::unix::fs::symlink, path::Path, process::Command};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

#[test]
fn migration_baselines_complete_records_and_restores_v1_after_an_actual_learner_write() {
    let fixture = tempfile::tempdir().unwrap();
    let dir = fixture.path();
    let vault = dir.join("vault");
    let archive = dir.join("archive");
    let repo = dir.join("repository");
    let projects = dir.join("claude/projects/test");
    for path in [
        &archive,
        &repo,
        &projects,
        &dir.join("codex/sessions"),
        &dir.join("bin"),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    Vault::init(&vault).unwrap();
    let git = |args: &[&str]| {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://example.invalid/test/migration.git",
    ]);
    let old = b"v1 hand edit\n";
    fs::write(vault.join("draft.txt"), old).unwrap();
    let source = projects.join("session.jsonl");
    let row = |text, time: &str| {
        json!({"type":"user","userType":"external","sessionId":"migration-fixture",
        "timestamp":time,"cwd":repo,"message":{"role":"user","content":text}})
        .to_string()
    };
    let first = row("An old correction.", "2025-10-01T01:00:00Z") + "\n";
    let partial = row("A pre-migration partial record.", "2025-10-01T01:00:01Z");
    fs::write(&source, format!("{first}{partial}")).unwrap();
    let bin = dir.join("bin");
    symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/learner/fake-provider.py"),
        bin.join("claude"),
    )
    .unwrap();
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .args(args)
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env(
                "PATH",
                std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                    .unwrap(),
            )
            .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
            .env("CODEX_HOME", dir.join("codex"))
            .env("LORE_ARCHIVE_DIR", &archive)
            .env("LORE_VAULT_DIR", &vault)
            .env("LORE_LEARN_PROVIDER", "claude")
            .env("LORE_TEST_MODEL_DIR", dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&repo)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let out = command(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let migrate = [
        "migrate-v1",
        "--vault",
        vault.to_str().unwrap(),
        "--archive",
        archive.to_str().unwrap(),
    ];
    let db = archive.join("lore.db");
    fs::write(&db, b"invalid SQLite archive").unwrap();
    let refused = command(&migrate);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("not a Lore archive"),
        "{:?}",
        refused.stderr
    );
    assert_eq!(fs::read(&db).unwrap(), b"invalid SQLite archive");
    assert_eq!(fs::read(vault.join("draft.txt")).unwrap(), old);
    assert!(!vault.join(".lore/seen.json").exists());
    migration_archive::write_archive(&archive).unwrap();
    run(&migrate);
    let state = || fs::read(vault.join(".lore/seen.json")).unwrap();
    let before = state();
    let seen: Value = serde_json::from_slice(&before).unwrap();
    let key = source.canonicalize().unwrap();
    let cursor = &seen["files"][key.to_str().unwrap()];
    assert_eq!(cursor["offset"], first.len());
    assert_eq!(
        cursor["hash"],
        format!("{:x}", Sha256::digest(first.as_bytes()))
    );
    run(&migrate);
    assert_eq!(state(), before);

    let quote = "Keep the publication draft in Markdown.";
    let now = OffsetDateTime::now_utc().format(&Rfc3339).unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(&source).unwrap(),
        "\n{}",
        row(quote, &now)
    )
    .unwrap();
    fs::write(
        dir.join("answer"),
        json!([{"op":"add","title":"Publication draft","body":quote,"receipt":quote}]).to_string(),
    )
    .unwrap();
    run(&["learn", "--catch-up"]);
    assert_eq!(Vault::open(&vault).unwrap().notes().unwrap().len(), 1);
    fs::write(vault.join("draft.txt"), "later v2 draft\n").unwrap();
    run(&[
        "migrate-v1",
        "--rollback",
        "--vault",
        vault.to_str().unwrap(),
    ]);
    assert_eq!(fs::read(vault.join("draft.txt")).unwrap(), old);
    assert!(Vault::open(&vault).unwrap().notes().unwrap().is_empty());
    assert!(!vault.join(".lore/seen.json").exists());
    let retained = dir.join("vault.lore-migration/alternate");
    assert_eq!(
        fs::read(retained.join("draft.txt")).unwrap(),
        b"later v2 draft\n"
    );
    assert_eq!(Vault::open(&retained).unwrap().notes().unwrap().len(), 1);
}
