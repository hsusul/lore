#![allow(clippy::unwrap_used)]

use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lore_memory::{repo::RepoContext, vault::Vault};
use serde_json::{json, Value};
use tempfile::TempDir;

const SESSION: &str = "45365b30-cac1-47aa-87c2-264b08f4fef5";
const ACTIVE: &str = "00000000-0000-4000-8000-000000000001";
const BEFORE: &str = "Retain every draft build report.";
const AFTER: &str = "Keep only the signed release report.";
const DATE: &str = "2026-06-01T12:00:00Z";

fn ok(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Fixture {
    root: TempDir,
    source: PathBuf,
    vault: Vault,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let source = dir.join("source");
        for path in [
            "claude/projects/example",
            "codex/sessions/2026/06/01",
            "starter",
            "bin",
            "home",
        ] {
            fs::create_dir_all(dir.join(path)).unwrap();
        }
        ok(Command::new("git")
            .args(["init", "-q"])
            .arg(&source)
            .output()
            .unwrap());
        ok(Command::new("git")
            .current_dir(&source)
            .args([
                "remote",
                "add",
                "origin",
                "https://example.invalid/catch-up/source.git",
            ])
            .output()
            .unwrap());
        let (vault, _) = Vault::init(&dir.join("vault")).unwrap();
        fs::write(
            vault.lore_dir().join("seen.json"),
            json!({"started_at":"2026-06-01T00:00:00Z"}).to_string(),
        )
        .unwrap();
        let fake = dir.join("bin/claude");
        fs::write(&fake, "#!/bin/sh\nset -eu\ncat >> \"$HOME/prompts\"\nprintf 'call\\n' >> \"$HOME/calls\"\ncat \"$HOME/answer\"\n").unwrap();
        fs::set_permissions(fake, Permissions::from_mode(0o755)).unwrap();
        let op =
            json!([{"op":"add","title":"Release report retention","body":AFTER,"receipt":AFTER}]);
        fs::write(
            dir.join("home/answer"),
            json!({"result":op.to_string(),"is_error":false}).to_string(),
        )
        .unwrap();
        Self {
            root,
            source,
            vault,
        }
    }

    fn write_session(&self, codex: bool, session: &str) -> PathBuf {
        let path;
        let mut rows = Vec::new();
        if codex {
            path = self.root.path().join(format!(
                "codex/sessions/2026/06/01/rollout-2026-06-01T12-00-00-{session}.jsonl"
            ));
            rows.push(json!({"type":"session_meta","timestamp":DATE,"payload":{"id":session,"source":"cli","cwd":self.source}}));
            rows.push(json!({"type":"turn_context","timestamp":DATE,"payload":{"turn_id":"turn","cwd":self.source}}));
        } else {
            path = self
                .root
                .path()
                .join(format!("claude/projects/example/{session}.jsonl"));
        }
        for (date, text) in [("2026-05-31T23:59:00Z", BEFORE), (DATE, AFTER)] {
            let row = if codex {
                json!({"type":"response_item","timestamp":date,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}],"internal_chat_message_metadata_passthrough":{"content_item_metadata":[{"provenance":{"type":"user"}}],"content_item_kinds":["user.text"]}}})
            } else {
                json!({"type":"user","userType":"external","sessionId":session,"timestamp":date,"cwd":self.source,"message":{"role":"user","content":text}})
            };
            rows.push(row);
        }
        let mut file = File::create(&path).unwrap();
        for row in rows {
            writeln!(file, "{row}").unwrap();
        }
        path
    }

    fn command(&self) -> Command {
        let dir = self.root.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lorectl"));
        cmd.current_dir(dir.join("starter"))
            .env_clear()
            .env("HOME", dir.join("home"))
            .env("TMPDIR", dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", dir.join("bin").display()),
            )
            .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
            .env("CODEX_HOME", dir.join("codex"))
            .env("LORE_ARCHIVE_DIR", dir.join("archive"))
            .env("LORE_VAULT_DIR", self.vault.root());
        cmd
    }

    fn catch_up(&self) -> Output {
        self.command()
            .args(["learn", "--catch-up"])
            .output()
            .unwrap()
    }

    fn start(&self, codex: bool, active: &std::path::Path, cwd: &std::path::Path) -> String {
        let mut event = json!({"hook_event_name":"SessionStart","session_id":ACTIVE,"cwd":cwd,"source":"startup"});
        if !codex {
            event["transcript_path"] = json!(active);
            event["permission_mode"] = json!("default");
        }
        let start = Instant::now();
        let mut child = self
            .command()
            .args(["hook", "session-start"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "{event}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        eprintln!(
            "session-start host={} elapsed_us={}",
            if codex { "codex" } else { "claude" },
            start.elapsed().as_micros()
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn check_result(&self) {
        let home = self.root.path().join("home");
        assert_eq!(fs::read_to_string(home.join("calls")).unwrap(), "call\n");
        let prompt = fs::read_to_string(home.join("prompts")).unwrap();
        assert!(prompt.contains(AFTER));
        assert!(!prompt.contains(BEFORE));
        let log = fs::read_to_string(self.vault.lore_dir().join("log.jsonl")).unwrap();
        let event: Value = serde_json::from_str(&log).unwrap();
        assert_eq!(event["receipt"], AFTER);
        assert_eq!(event["session"], SESSION);
        let repo = RepoContext::discover(&self.source);
        assert_eq!(event["repo"], repo.key().unwrap().as_str());
        assert_eq!(self.vault.notes().unwrap().len(), 1);
    }
}

#[test]
fn session_start_recovers_missed_end_once_after_busy_learner_unlocks() {
    for codex in [false, true] {
        let f = Fixture::new();
        let archive = f.root.path().join("archive");
        fs::create_dir(&archive).unwrap();
        let db = archive.join(lore_core::paths::ARCHIVE_DB_FILENAME);
        drop(lore_core::storage::open(&db).unwrap());
        let original = fs::read(&db).unwrap();
        f.write_session(codex, SESSION);
        let active = f.write_session(codex, ACTIVE);
        let lock = File::create(f.vault.lore_dir().join("learner.lock")).unwrap();
        lock.lock().unwrap();
        // A synchronous hook would wait on this lock. Bound the wait so a regression fails CI.
        let (release, held) = mpsc::channel();
        let guard = std::thread::spawn(move || {
            let result = held.recv_timeout(Duration::from_secs(60));
            drop(lock);
            result
        });
        let starter = f.root.path().join("starter");
        f.start(codex, &active, &starter);
        f.start(codex, &active, &starter);
        assert!(!f.root.path().join("home/calls").exists());
        release.send(()).unwrap();
        guard.join().unwrap().unwrap();
        let released = Instant::now();
        let deadline = released + Duration::from_secs(120);
        while !f.vault.lore_dir().join("log.jsonl").exists() {
            assert!(
                Instant::now() < deadline,
                "detached catch-up did not log a note; state: {:?}",
                fs::read_to_string(f.vault.lore_dir().join("seen.json"))
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!(
            "recovery host={} elapsed_us={}",
            if codex { "codex" } else { "claude" },
            released.elapsed().as_micros()
        );
        fs::remove_file(&active).unwrap();
        ok(f.catch_up());
        f.check_result();
        let context = f.start(codex, &active, &f.source);
        assert!(
            context.contains("Lore learned: Release report retention"),
            "{context}"
        );
        assert_eq!(fs::read(&db).unwrap(), original);
        assert!(!archive.join("lore.db-wal").exists());
        assert!(!archive.join("lore.db-shm").exists());
        assert!(!archive.join("ingest-status.json").exists());
        assert!(!archive.join("ingest-queue").exists());
    }
}

#[test]
fn public_catch_up_recovers_a_remounted_source() {
    let f = Fixture::new();
    f.write_session(true, SESSION);
    let mounted = f.root.path().join("codex/sessions");
    let offline = f.root.path().join("offline");
    fs::rename(&mounted, &offline).unwrap();
    assert!(!f.catch_up().status.success());
    assert!(!f.root.path().join("home/calls").exists());
    fs::rename(&offline, &mounted).unwrap();
    ok(f.catch_up());
    ok(f.catch_up());
    f.check_result();
}

#[test]
fn public_catch_up_resumes_partial_utf8_without_reprocessing_complete_records() {
    const LATER: &str = "Label the café menu with the current date.";
    let f = Fixture::new();
    let path = f.write_session(false, SESSION);
    let tail = format!(
        "{}\n",
        json!({"type":"user","userType":"external","sessionId":SESSION,"timestamp":DATE,"cwd":f.source,"message":{"role":"user","content":LATER}})
    );
    let split = tail.find('é').unwrap() + 1;
    let (prefix, suffix) = tail.as_bytes().split_at(split);
    assert!(std::str::from_utf8(prefix).is_err());
    let mut source = File::options().append(true).open(path).unwrap();
    source.write_all(prefix).unwrap();

    ok(f.catch_up());
    ok(f.catch_up());
    f.check_result();
    let home = f.root.path().join("home");
    assert!(!fs::read_to_string(home.join("prompts"))
        .unwrap()
        .contains("Label the"));

    let add = json!([{"op":"add","title":"Menu dating","body":LATER,"receipt":LATER}]);
    fs::write(
        home.join("answer"),
        json!({"result":add.to_string(),"is_error":false}).to_string(),
    )
    .unwrap();
    source.write_all(suffix).unwrap();

    ok(f.catch_up());
    ok(f.catch_up());
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        "call\ncall\n"
    );
    let log = fs::read_to_string(f.vault.lore_dir().join("log.jsonl")).unwrap();
    let receipts: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["receipt"].clone())
        .collect();
    assert_eq!(receipts, [json!(AFTER), json!(LATER)]);
    assert_eq!(f.vault.notes().unwrap().len(), 2);
}
