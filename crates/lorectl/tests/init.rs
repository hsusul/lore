//! First and repeated Markdown vault initialization through the public CLI.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::process::{Command, Output};

fn lorectl(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .args(args)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("LORE_VAULT_DIR", home.join("vault"))
        .env("LORE_ARCHIVE_DIR", home.join("archive"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CODEX_HOME", home.join("codex"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

const NEXT: &str = "\
Next
  Agent setup    lorectl install
  Learned notes  lorectl log
";

#[test]
fn init_creates_then_reuses_the_vault_without_touching_v1_data() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let vault = home.join("vault");
    let archive = home.join("archive");
    let transcript = home.join("claude/projects/-fixture/session.jsonl");
    let codex = home.join("codex/sessions");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();
    std::fs::create_dir_all(&codex).unwrap();

    let first = stdout(&lorectl(home, &["init"]));
    assert_eq!(
        first,
        format!("Lore\nVault      created {}\n\n{NEXT}", vault.display())
    );
    assert!(vault.join(".git").is_dir());
    assert!(!archive.exists());

    std::fs::create_dir(&archive).unwrap();
    let archive_data = b"legacy archive sentinel";
    std::fs::write(archive.join("lore.db"), archive_data).unwrap();
    let note = vault.join("global/hand-written.md");
    std::fs::create_dir_all(note.parent().unwrap()).unwrap();
    let markdown = b"---\ntype: fact\ntitle: Manual note\n---\nKeep my exact wording.\n";
    std::fs::write(&note, markdown).unwrap();

    let second = stdout(&lorectl(home, &["init"]));
    assert_eq!(
        second,
        format!(
            "Lore\nVault      already initialized {}\n\n{NEXT}",
            vault.display()
        )
    );
    assert_eq!(std::fs::read(note).unwrap(), markdown);
    assert_eq!(
        std::fs::read(archive.join("lore.db")).unwrap(),
        archive_data
    );
    assert_eq!(std::fs::read_dir(archive).unwrap().count(), 1);
    assert_eq!(std::fs::read(transcript).unwrap(), b"{\"type\":\"user\"}\n");
    assert_eq!(std::fs::read_dir(codex).unwrap().count(), 0);
}

#[test]
fn init_rejects_retired_options_and_stray_operands_before_creating_a_vault() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("archive");
    let archive_path = archive.to_str().unwrap();
    for args in [
        &["init", "--limit", "1"][..],
        &["init", "--scan-seconds", "1"],
        &["init", "--since", "7d"],
        &["--since", "7d", "init"],
        &["init", "--archive", archive_path],
        &["--archive", archive_path, "init"],
        &["init", "stray"],
        &["init", "--review"],
        &["init", "--no-review"],
    ] {
        let out = lorectl(dir.path(), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
    }
    assert!(!dir.path().join("vault").exists());
    assert!(!archive.exists());
}

#[test]
fn init_accepts_vault_flag_on_either_side_of_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let custom_vault = home.join("custom-日本語-vault");
    let path = custom_vault.to_str().unwrap();
    let first = stdout(&lorectl(home, &["--vault", path, "init"]));
    assert!(first.contains(&format!("Vault      created {path}")));
    let second = stdout(&lorectl(home, &["init", "--vault", path]));
    assert!(second.contains(&format!("Vault      already initialized {path}")));
    assert!(!home.join("vault").exists());
}

#[test]
fn vault_flag_is_refused_for_commands_that_do_not_take_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let o = lorectl(home, &["--vault", "/tmp/v", "status"]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("--vault works only with `lorectl init`, `lorectl mem`, `lorectl learn`, `lorectl report`, `lorectl log`, `lorectl pause`, `lorectl resume`, `lorectl undo`, `lorectl sync`"),
        "{err}"
    );
}

#[test]
fn init_accepts_json_flag_on_either_side_of_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let before_help = lorectl(home, &["--json", "init", "--help"]);
    assert_eq!(before_help.status.code(), Some(0));
    let after_help = lorectl(home, &["init", "--json", "--help"]);
    assert_eq!(after_help.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&before_help.stdout),
        String::from_utf8_lossy(&after_help.stdout)
    );

    assert!(!String::from_utf8_lossy(&before_help.stdout).contains("--review"));
    assert!(!String::from_utf8_lossy(&before_help.stdout).contains("--no-review"));

    let out = stdout(&lorectl(home, &["init", "--json"]));
    assert!(out.contains("Lore\nVault      created"), "{out}");
}
