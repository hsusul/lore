//! The prompt can serve a current note while detached refresh handles Markdown edits.
#![allow(clippy::unwrap_used)]

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lore_memory::index::{Index, INDEX_FILE};
use lore_memory::vault::Vault;

fn prompt(vault: &Vault, home: &Path, session: &str, query: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lorectl"))
        .args(["hook", "prompt"])
        .env("HOME", home)
        .env("LORE_VAULT_DIR", vault.root())
        .env("LORE_ARCHIVE_DIR", home.join("archive"))
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = serde_json::json!({"cwd":home, "session_id":session, "prompt":query});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn await_cached(vault: &Vault, query: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(Some(index)) = Index::try_open(&vault.lore_dir()) {
            if index
                .search_active_related(query, None, 1)
                .is_ok_and(|hits| !hits.is_empty())
            {
                return;
            }
        }
        assert!(Instant::now() < deadline, "detached refresh missed {query}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn missing_then_edited_index_converges_after_the_prompt_exits() {
    let home = tempfile::tempdir().unwrap();
    let (vault, _) = Vault::init(&home.path().join("vault")).unwrap();
    let (note, _) = vault
        .add("---\ntype: fact\ntitle: Retry migrations\n---\nRetry migrations once.\n")
        .unwrap();
    fs::remove_file(vault.lore_dir().join(INDEX_FILE)).unwrap();

    let lock = vault.lock().unwrap();
    assert!(prompt(&vault, home.path(), "shown", "retry migrations").is_empty());
    assert!(!vault.lore_dir().join(INDEX_FILE).exists());
    let gap = vault.lore_dir().join("usage-gap");
    assert!(gap.is_file());
    drop(lock);
    await_cached(&vault, "retry migrations");
    assert!(prompt(&vault, home.path(), "shown", "retry migrations").contains("Retry migrations"));

    let lock = vault.lock().unwrap();
    let path = vault.root().join(note.rel_path());
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("Retry migrations", "Vacuum checkpoints");
    fs::write(&path, text).unwrap();
    fs::remove_file(&gap).unwrap();
    assert!(prompt(&vault, home.path(), "waiting", "retry migrations").is_empty());
    assert!(gap.is_file());
    assert!(prompt(&vault, home.path(), "waiting", "vacuum checkpoints").is_empty());
    drop(lock);
    await_cached(&vault, "vacuum checkpoints");
    assert!(
        prompt(&vault, home.path(), "waiting", "vacuum checkpoints").contains("Vacuum checkpoints")
    );
    assert!(prompt(&vault, home.path(), "shown", "vacuum checkpoints").is_empty());
}

#[test]
fn a_reindex_between_the_query_and_worker_preserves_the_coverage_gap() {
    let home = tempfile::tempdir().unwrap();
    let (vault, _) = Vault::init(&home.path().join("vault")).unwrap();
    let (note, _) = vault
        .add("---\ntype: fact\ntitle: Retry migrations\n---\nRetry migrations once.\n")
        .unwrap();
    let before = vault.index().unwrap().fingerprint().unwrap().unwrap();
    let path = vault.root().join(note.rel_path());
    let old = fs::read_to_string(&path).unwrap();
    fs::write(path, old.replace("Retry migrations", "Celadon zephyr")).unwrap();

    let dir = vault.lore_dir();
    let lease_path = dir.join(lore_memory::usage::PROMPT_REFRESH_LOCK);
    let lease = fs::File::create(&lease_path).unwrap();
    lease.lock().unwrap();
    assert!(prompt(&vault, home.path(), "filtered", "celadon zephyr").is_empty());
    let gap = dir.join("usage-gap");
    assert!(
        gap.is_file(),
        "a coalesced query cannot verify its own generation"
    );
    fs::remove_file(&gap).unwrap();
    drop(lease);

    vault.reindex().unwrap();
    let after = vault.index().unwrap().fingerprint().unwrap().unwrap();
    assert_ne!(before, after);
    for (fingerprint, expected_gap) in [(before, true), (after, false)] {
        let lease = fs::File::open(&lease_path).unwrap();
        lease.lock().unwrap();
        let worker = Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .args(["hook", "refresh-prompt-index"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("LORE_VAULT_DIR", vault.root())
            .env("LORE_PROMPT_REFRESH_WORKER", fingerprint)
            .stdin(lease)
            .status()
            .unwrap();
        assert!(worker.success());
        assert_eq!(gap.exists(), expected_gap);
        if expected_gap {
            fs::remove_file(&gap).unwrap();
        }
    }
}
