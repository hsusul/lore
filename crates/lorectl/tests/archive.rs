//! Exercise headless maintenance against a disposable archive.
#![allow(clippy::unwrap_used)]
use std::path::Path;
use std::process::{Command, Output};

use lore_core::{backup, lock::ScanLock, storage};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .arg("--archive")
        .arg(dir)
        .arg("archive")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn source_roots_survive_database_backup_and_restore() {
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("archive");
    storage::create_private_dir(&archive).unwrap();
    let conn = storage::open(&archive.join("lore.db")).unwrap();
    let root = temp.path().join("transcripts");
    std::fs::create_dir(&root).unwrap();
    let root = root.to_str().unwrap();
    assert!(run(&archive, &["add-root", "codex", root]).status.success());
    let listed = run(&archive, &["roots", "codex"]);
    assert!(listed.status.success());
    let expected = std::fs::canonicalize(root).unwrap();
    assert_eq!(
        String::from_utf8(listed.stdout).unwrap().trim(),
        expected.to_str().unwrap()
    );

    let guard = ScanLock::acquire(&archive).unwrap();
    assert_eq!(run(&archive, &["backup"]).status.code(), Some(5));
    drop(guard);
    let out = run(&archive, &["backup"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let saved = String::from_utf8(out.stdout).unwrap();
    let restored = temp.path().join("restored.db");
    backup::restore_backup(Path::new(saved.trim()), &restored).unwrap();
    let restored = storage::open_read_only(&restored).unwrap();
    assert_eq!(
        lore_core::source_roots::custom_roots(&restored, "codex").unwrap(),
        [expected]
    );
    assert!(run(&archive, &["remove-root", "codex", root])
        .status
        .success());
    assert!(lore_core::source_roots::custom_roots(&conn, "codex")
        .unwrap()
        .is_empty());
    assert!(run(&archive, &["maintain"]).status.success());
}

#[test]
fn refusal_paths_never_initialize_an_archive() {
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("absent");
    assert_eq!(run(&archive, &["backup"]).status.code(), Some(2));
    assert_eq!(run(&archive, &["forget", "session"]).status.code(), Some(1));
    assert!(!archive.exists());
}

#[test]
fn headless_schedule_preserves_retention_and_drives_maintenance() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let conn = storage::open(&dir.join("lore.db")).unwrap();
    let schedule = |args: &[&str]| {
        let mut cmd = vec!["backup-schedule"];
        cmd.extend(args);
        run(dir, &cmd)
    };
    assert_eq!(schedule(&[]).stdout, b"off (keep 7)\n");
    assert!(schedule(&["weekly", "12"]).status.success());
    let json = schedule(&["--json"]);
    assert!(json.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json.stdout).unwrap(),
        serde_json::json!({"interval": "weekly", "keep": 12})
    );
    let guard = ScanLock::acquire(dir).unwrap();
    assert_eq!(schedule(&[]).stdout, b"weekly (keep 12)\n");
    assert_eq!(schedule(&["daily"]).status.code(), Some(5));
    drop(guard);
    for bad in [
        vec!["hourly"],
        vec!["daily", "0"],
        vec!["off", "101"],
        vec!["weekly", "x"],
    ] {
        assert_eq!(schedule(&bad).status.code(), Some(1));
    }
    assert_eq!(
        backup::read_schedule(&conn).unwrap().interval,
        backup::BackupInterval::Weekly
    );
    assert_eq!(schedule(&["daily"]).stdout, b"daily (keep 12)\n");
    assert!(run(dir, &["maintain"]).status.success());
    assert!(run(dir, &["maintain"]).status.success());
    assert_eq!(backup::list_backups(&dir.join("backups")).unwrap().len(), 1);
    assert_eq!(schedule(&["off"]).stdout, b"off (keep 12)\n");
}
