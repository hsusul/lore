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

    let reader = rusqlite::Connection::open(vault.lore_dir().join(INDEX_FILE)).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM files")
        .unwrap();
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
    // Keep the original snapshot open until the worker publishes the new
    // cache. An in-place rollback-journal commit cannot finish under this read.
    await_cached(&vault, "vacuum checkpoints");
    assert!(
        prompt(&vault, home.path(), "waiting", "vacuum checkpoints").contains("Vacuum checkpoints")
    );
    assert!(prompt(&vault, home.path(), "shown", "vacuum checkpoints").is_empty());
    reader.execute_batch("ROLLBACK").unwrap();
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
        dir.join(lore_memory::usage::PENDING_REFRESH).is_file(),
        "a coalesced query must durably register uncertainty"
    );
    lore_memory::usage::fold_pending_gap(&vault).unwrap();
    assert!(gap.is_file());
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

#[test]
fn one_cold_prompt_during_age_collection_wakes_a_refresh() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::SystemTime;

    // Pause the real collector's repository check after it has taken its lease.
    const VAULT: &str = "LORE_TEST_AGE_COLLECTOR_VAULT";
    if let Some(path) = std::env::var_os(VAULT) {
        let vault = Vault::open(Path::new(&path)).unwrap();
        lore_memory::usage::Observation::collect(&vault, SystemTime::now()).unwrap();
        return;
    }

    let home = tempfile::tempdir().unwrap();
    let (vault, _) = Vault::init(&home.path().join("vault")).unwrap();
    vault
        .add("---\ntype: fact\ntitle: Retry migrations\n---\nRetry migrations once.\n")
        .unwrap();
    fs::create_dir_all(vault.lore_dir().join(lore_memory::shown::DIR)).unwrap();
    let index = vault.lore_dir().join(INDEX_FILE);
    fs::remove_file(&index).unwrap();
    let git = home.path().join("git");
    fs::write(
        &git,
        r#"#!/bin/sh
touch "$HOME/entered"
i=0
while [ ! -f "$HOME/release" ] && [ "$i" -lt 1500 ]; do
    sleep 0.02
    i=$((i + 1))
done
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    let mut collector = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "one_cold_prompt_during_age_collection_wakes_a_refresh",
        ])
        .env(VAULT, vault.root())
        .env("HOME", home.path())
        .env(
            "PATH",
            std::env::join_paths([home.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap(),
        )
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !home.path().join("entered").is_file() {
        assert!(
            Instant::now() < deadline,
            "age collector did not enter the fold"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = prompt(&vault, home.path(), "cold", "retry migrations");
    let still_cold = !index.exists();
    fs::write(home.path().join("release"), "").unwrap();
    assert!(collector.wait().unwrap().success());
    assert!(output.is_empty() && still_cold);
    await_cached(&vault, "retry migrations");
}
