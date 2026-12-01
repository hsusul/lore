//! `lorectl hook session-end` and `lorectl ingest`, as real processes against
//! temporary archives and agent homes. No real `~/.claude` or `~/.codex` is
//! read, and no archive outside a temporary directory is written.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::listing;

fn lorectl(archive: &Path, homes: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lorectl"));
    command
        .arg("--archive")
        .arg(archive)
        .env("CLAUDE_CONFIG_DIR", homes.join("claude"))
        .env("CODEX_HOME", homes.join("codex"))
        .env("LORE_VAULT_DIR", homes.join("vault"))
        .env_remove("LORE_ARCHIVE_DIR")
        .env_remove("LORE_TEST_INGEST_FAULT");
    command
}

fn run(archive: &Path, homes: &Path, args: &[&str]) -> Output {
    lorectl(archive, homes).args(args).output().expect("spawn")
}

/// Run a hook with `payload` on stdin; returns how long it took.
fn hook(archive: &Path, homes: &Path, event: &str, payload: &serde_json::Value) -> Duration {
    let started = Instant::now();
    let mut child = lorectl(archive, homes)
        .args(["hook", event])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn hook");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    started.elapsed()
}

/// A fresh archive (built by an empty scan) and empty agent homes.
fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let homes = tmp.path().join("homes");
    for dir in [
        "claude/projects/-repo",
        "codex/sessions/2026/11/30",
        "vault",
    ] {
        std::fs::create_dir_all(homes.join(dir)).unwrap();
    }
    let archive = tmp.path().join("archive");
    let out = run(&archive, &homes, &["scan"]);
    assert!(out.status.success(), "{out:?}");
    (tmp, archive, homes)
}

/// A Claude Code transcript whose user turn says `token`.
fn claude_lines(session: &str, token: &str, n: usize) -> String {
    let mut text = String::new();
    for i in 0..n {
        let line = serde_json::json!({
            "type": if i % 2 == 0 { "user" } else { "assistant" },
            "uuid": format!("{session}-{i:04}"),
            "parentUuid": if i == 0 { serde_json::Value::Null } else { format!("{session}-{:04}", i - 1).into() },
            "sessionId": session,
            "timestamp": format!("2026-11-30T10:{:02}:{:02}.000Z", i / 60, i % 60),
            "cwd": "/repo",
            "message": if i % 2 == 0 {
                serde_json::json!({"role": "user", "content": format!("{token} turn {i}")})
            } else {
                serde_json::json!({"role": "assistant", "model": "claude-x",
                    "content": [{"type": "text", "text": format!("reply {i}")}]})
            },
        });
        text.push_str(&line.to_string());
        text.push('\n');
    }
    text
}

fn write_claude(homes: &Path, session: &str, token: &str, n: usize) -> PathBuf {
    let path = homes.join(format!("claude/projects/-repo/{session}.jsonl"));
    std::fs::write(&path, claude_lines(session, token, n)).unwrap();
    path
}

fn search(archive: &Path, homes: &Path, token: &str) -> usize {
    let out = run(archive, homes, &["search", token, "--json"]);
    String::from_utf8_lossy(&out.stdout).lines().count()
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    done()
}

fn queued(archive: &Path) -> usize {
    std::fs::read_dir(archive.join("ingest-queue"))
        .map(|dir| {
            dir.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
                .count()
        })
        .unwrap_or(0)
}

/// Sessions and messages in the archive, read only.
fn counts(archive: &Path) -> (i64, i64) {
    let conn = rusqlite::Connection::open_with_flags(
        common::db_path(archive),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    (
        count("SELECT count(*) FROM agent_session"),
        count("SELECT count(*) FROM message"),
    )
}

#[test]
fn an_ended_session_is_searchable_soon_after_its_hook_returns() {
    let (_tmp, archive, homes) = setup();
    let path = write_claude(
        &homes,
        "aaaaaaaa-0000-4000-8000-0000000000e1",
        "quokkafern",
        4,
    );
    let took = hook(
        &archive,
        &homes,
        "session-end",
        &serde_json::json!({"hook_event_name": "SessionEnd", "transcript_path": path}),
    );
    assert!(took < Duration::from_secs(2), "hook took {took:?}");
    assert!(
        wait_until(Duration::from_secs(10), || search(
            &archive,
            &homes,
            "quokkafern"
        ) == 1),
        "not ingested"
    );
    assert!(wait_until(Duration::from_secs(10), || queued(&archive) == 0));
}

#[test]
fn hooks_reconcile_same_size_rewrites_with_the_original_mtime() {
    let (_tmp, archive, homes) = setup();
    let session = "aaaaaaaa-0000-4000-8000-000000000012";
    let original = "rotationfirst";
    let path = write_claude(&homes, session, original, 1);
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let size = std::fs::metadata(&path).unwrap().len();
    let payload = serde_json::json!({"transcript_path": path, "cwd": homes});
    let expect = |token| {
        assert!(wait_until(Duration::from_secs(10), || search(
            &archive, &homes, token
        ) == 1));
        assert_eq!(counts(&archive), (1, 1));
    };
    hook(&archive, &homes, "session-end", &payload);
    expect(original);

    let staging = path.with_extension("tmp");
    for (target, event, old, new) in [
        (&staging, "session-start", original, "rotationother"),
        (&path, "session-end", "rotationother", "rotationthird"),
    ] {
        std::fs::write(target, claude_lines(session, new, 1)).unwrap();
        std::fs::File::open(target)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        if target != &path {
            std::fs::rename(target, &path).unwrap();
        }
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!((meta.len(), meta.modified().unwrap()), (size, modified));
        hook(&archive, &homes, event, &payload);
        expect(new);
        assert_eq!(search(&archive, &homes, old), 0);
    }
}

#[test]
fn without_an_archive_a_hook_writes_nothing_anywhere() {
    let tmp = tempfile::tempdir().unwrap();
    let homes = tmp.path().join("homes");
    std::fs::create_dir_all(homes.join("claude/projects/-repo")).unwrap();
    let path = write_claude(&homes, "aaaaaaaa-0000-4000-8000-0000000000e2", "tern", 2);
    // An archive on a volume that is not there: its directory is missing.
    let archive = tmp.path().join("volume/archive");
    let before = listing(tmp.path());
    let payload = serde_json::json!({"transcript_path": path});
    hook(&archive, &homes, "session-end", &payload);
    hook(&archive, &homes, "session-end", &serde_json::json!({}));
    hook(
        &archive,
        &homes,
        "session-start",
        &serde_json::json!({"cwd": "/"}),
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(listing(tmp.path()), before);
    let out = run(&archive, &homes, &["ingest", "--catch-up"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(listing(tmp.path()), before);
}

#[test]
fn a_held_lock_keeps_the_queue_for_a_later_wake() {
    let (_tmp, archive, homes) = setup();
    let path = write_claude(
        &homes,
        "aaaaaaaa-0000-4000-8000-0000000000e3",
        "lynxmoss",
        4,
    );
    let lock = lore_core::lock::ScanLock::acquire(&archive).unwrap();
    let out = run(
        &archive,
        &homes,
        &["ingest", "--file", path.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert_eq!(queued(&archive), 1);
    assert_eq!(search(&archive, &homes, "lynxmoss"), 0);
    drop(lock);
    let out = run(&archive, &homes, &["ingest", "--catch-up"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(queued(&archive), 0);
    assert_eq!(search(&archive, &homes, "lynxmoss"), 1);
}

#[test]
fn refused_sources_are_reported_and_leave_the_queue() {
    let (tmp, archive, homes) = setup();
    let missing = homes.join("claude/projects/-repo/gone.jsonl");
    let outside = tmp.path().join("elsewhere.jsonl");
    std::fs::write(
        &outside,
        claude_lines("aaaaaaaa-0000-4000-8000-0000000000e4", "x", 2),
    )
    .unwrap();
    let unreadable = write_claude(&homes, "aaaaaaaa-0000-4000-8000-0000000000e5", "y", 2);
    std::fs::set_permissions(
        &unreadable,
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    for path in [&missing, &outside, &unreadable] {
        let out = run(
            &archive,
            &homes,
            &["ingest", "--file", path.to_str().unwrap()],
        );
        assert!(out.status.success(), "{out:?}");
    }
    let out = run(&archive, &homes, &["ingest", "--catch-up", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let reason = |path: &Path| {
        status["failures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["transcript_path"] == path.to_str().unwrap())
            .map(|f| f["reason"].as_str().unwrap().to_owned())
    };
    assert_eq!(reason(&missing).as_deref(), Some("missing"));
    assert_eq!(
        reason(&outside).as_deref(),
        Some("outside the configured transcript roots")
    );
    assert_eq!(reason(&unreadable).as_deref(), Some("unreadable"));
    assert_eq!(queued(&archive), 0);
    // Readable again: a later reconciliation retries it without another end event.
    std::fs::set_permissions(
        &unreadable,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let out = run(&archive, &homes, &["ingest", "--catch-up"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(search(&archive, &homes, "y"), 1);
    let out = run(&archive, &homes, &["ingest", "--catch-up"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("not ingested, most recent first:"), "{text}");
    assert!(text.contains("(missing)"), "{text}");
    assert!(!text.contains("(unreadable)"), "{text}");
}

#[test]
fn a_crash_after_commit_replays_without_duplicates() {
    let (_tmp, archive, homes) = setup();
    let path = write_claude(
        &homes,
        "aaaaaaaa-0000-4000-8000-0000000000e6",
        "ibexreed",
        6,
    );
    let out = lorectl(&archive, &homes)
        .args(["ingest", "--file", path.to_str().unwrap()])
        .env("LORE_TEST_INGEST_FAULT", "after-commit")
        .output()
        .unwrap();
    assert!(!out.status.success(), "the fault did not fire: {out:?}");
    assert_eq!(
        queued(&archive),
        1,
        "the entry went before its removal point"
    );
    let committed = counts(&archive);
    assert_eq!(committed, (1, 6));
    // The same event again, then a wake.
    let out = run(
        &archive,
        &homes,
        &["ingest", "--file", path.to_str().unwrap()],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(queued(&archive), 0);
    assert_eq!(counts(&archive), committed);
}

#[test]
fn catch_up_finds_what_ended_while_the_archive_was_away() {
    let (tmp, archive, homes) = setup();
    let a = write_claude(
        &homes,
        "aaaaaaaa-0000-4000-8000-0000000000e7",
        "wrenalpha",
        4,
    );
    let out = run(&archive, &homes, &["ingest", "--file", a.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    let away = tmp.path().join("archive.away");
    std::fs::rename(&archive, &away).unwrap();

    let b = write_claude(
        &homes,
        "aaaaaaaa-0000-4000-8000-0000000000e8",
        "wrenbeta",
        4,
    );
    let appended = claude_lines("aaaaaaaa-0000-4000-8000-0000000000e7", "wrengamma", 8);
    std::fs::write(&a, appended).unwrap();
    hook(
        &archive,
        &homes,
        "session-end",
        &serde_json::json!({"transcript_path": b}),
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(!archive.exists(), "a fallback archive was created");

    std::fs::rename(&away, &archive).unwrap();
    let out = run(&archive, &homes, &["ingest", "--catch-up"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(search(&archive, &homes, "wrenbeta"), 1);
    assert_eq!(search(&archive, &homes, "wrengamma"), 1);
    assert_eq!(counts(&archive), (2, 12));
}

#[test]
fn ingest_needs_exactly_one_mode() {
    let (_tmp, archive, homes) = setup();
    for args in [
        &["ingest"][..],
        &["ingest", "--catch-up", "--file", "/x.jsonl"][..],
    ] {
        let out = run(&archive, &homes, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
    }
    let out = run(&archive, &homes, &["scan", "--catch-up"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

#[test]
fn single_file_ingest_does_not_discover_other_transcripts() {
    let (_tmp, archive, homes) = setup();
    let source = write_claude(&homes, "selected", "fixtureselected", 1);
    write_claude(&homes, "unselected", "fixtureunselected", 1);
    assert!(run(
        &archive,
        &homes,
        &["ingest", "--file", source.to_str().unwrap()]
    )
    .status
    .success());
    assert_eq!(counts(&archive), (1, 1));
}

#[test]
fn catch_up_includes_a_restored_transcript_with_an_old_timestamp() {
    let (_tmp, archive, homes) = setup();
    assert!(run(&archive, &homes, &["ingest", "--catch-up"])
        .status
        .success());
    let source = write_claude(&homes, "restored", "fixturerestored", 1);
    std::fs::File::open(&source)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(20))
        .unwrap();
    assert!(run(&archive, &homes, &["ingest", "--catch-up"])
        .status
        .success());
    assert_eq!(counts(&archive), (1, 1));
}

#[test]
fn hook_and_reconciliation_only_accept_transcripts_inside_source_roots() {
    let (tmp, archive, homes) = setup();
    let outside = tmp.path().join("outside.jsonl");
    std::fs::write(&outside, claude_lines("other", "fixtureoutside", 1)).unwrap();
    let linked = homes.join("claude/projects/-repo/linked.jsonl");
    std::os::unix::fs::symlink(&outside, &linked).unwrap();
    let unrelated = homes.join("claude/projects/-repo/journal.jsonl");
    std::fs::write(&unrelated, claude_lines("journal", "fixturejournal", 1)).unwrap();
    for path in [linked, unrelated] {
        assert!(run(
            &archive,
            &homes,
            &["ingest", "--file", path.to_str().unwrap()]
        )
        .status
        .success());
    }
    assert!(run(&archive, &homes, &["ingest", "--catch-up"])
        .status
        .success());
    assert_eq!(counts(&archive), (0, 0));
}

#[test]
fn catch_up_keeps_complete_records_when_the_final_utf8_character_is_interrupted() {
    let (_tmp, archive, homes) = setup();
    let session = "aaaaaaaa-0000-4000-8000-000000000011";
    let path = homes.join(format!("claude/projects/-repo/{session}.jsonl"));
    let first = claude_lines(session, "completefixture", 1);
    let next = claude_lines(session, "laterfixture café", 1)
        .replace(&format!("{session}-0000"), &format!("{session}-0001"));
    let cut = next.find('é').unwrap() + 1;
    let mut bytes = first.into_bytes();
    bytes.extend_from_slice(&next.as_bytes()[..cut]);
    std::fs::write(&path, &bytes).unwrap();

    let catch_up = || {
        let out = run(&archive, &homes, &["ingest", "--catch-up", "--json"]);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let inspect = || {
        let out = run(&archive, &homes, &["inspect", session, "--json"]);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    assert_eq!(catch_up()["failed"], 0);
    assert_eq!(inspect()["parse_status"], "partial");
    assert_eq!(search(&archive, &homes, "completefixture"), 1);
    assert_eq!(search(&archive, &homes, "laterfixture"), 0);
    let conn = lore_core::storage::open_read_only(&archive.join("lore.db")).unwrap();
    let stored: (usize, usize, bool) = conn
        .query_row(
            "SELECT a.size, i.last_offset, i.resume_json IS NULL
         FROM source_artifact a JOIN ingest_state i ON a.id=i.source_artifact_id",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(stored, (bytes.len(), bytes.len() - cut, true));
    drop(conn);
    assert_eq!(catch_up()["ingested"], 0);

    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&next.as_bytes()[cut..])
        .unwrap();
    assert_eq!(catch_up()["ingested"], 1);
    assert_eq!(inspect()["parse_status"], "ok");
    assert_eq!(counts(&archive), (1, 2));
    assert_eq!(search(&archive, &homes, "laterfixture"), 1);
    assert_eq!(catch_up()["ingested"], 0);
}
