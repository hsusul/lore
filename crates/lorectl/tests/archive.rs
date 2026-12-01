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
