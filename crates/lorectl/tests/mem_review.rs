//! Terminal guard and retirement for an existing note.
#![allow(clippy::unwrap_used)]

mod common;

use std::process::Command;

#[test]
fn retire_requires_a_terminal_and_marks_the_note_retired() {
    let home = tempfile::tempdir().unwrap();
    let (vault, _) = lore_memory::vault::Vault::init(&home.path().join("vault")).unwrap();
    vault
        .add("---\ntype: howto\ntitle: Prune worktrees\n---\nRun `git worktree prune`.\n")
        .unwrap();
    let note = vault.root().join("global/prune-worktrees.md");
    let before = std::fs::read(&note).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_lorectl"));
    command
        .args([
            "mem",
            "retire",
            "prune-worktrees",
            "--reason",
            "Git prunes them now",
            "--vault",
        ])
        .arg(vault.root())
        .env("HOME", home.path())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");

    let refused = command.output().unwrap();
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("`lorectl mem retire` needs a person at a terminal"),
        "{stderr}"
    );
    assert_eq!(std::fs::read(&note).unwrap(), before);

    let retired = common::on_a_terminal(&mut command, "");
    assert!(retired.status.success(), "{retired:?}");
    assert_eq!(retired.stdout, b"retired global/prune-worktrees.md\n");
    assert!(std::fs::read_to_string(&note)
        .unwrap()
        .contains("status: retired\n"));
}
