//! Exercise the post-ingest scheduler with fake signed-in providers and a
//! real pinned MCP child. Each test has its own archive, vault and agent home.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use lore_core::{paths::ARCHIVE_DB_FILENAME, settings, storage};
use lore_memory::{considered, inbox, vault::Vault};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const PROVIDER: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys, time
root = pathlib.Path(os.environ["HOME"])
claude = pathlib.Path(sys.argv[0]).name == "claude"
if sys.argv[1:3] == ["auth","status"]:
    print(json.dumps({"loggedIn": not (root/"use-codex").exists()}))
    sys.exit(0)
if sys.argv[1:3] == ["login","status"]:
    sys.exit(0)
assert "lore-lessons" in sys.stdin.read()
with (root/"calls").open("a") as f:
    print("claude" if claude else "codex",file=f)
if not claude:
    assert "--ignore-user-config" in sys.argv and "--strict-config" in sys.argv
    assert any("LORE_LESSON_RUN=" in s and "LORE_VAULT_DIR=" in s for s in sys.argv)
    pathlib.Path(sys.argv[sys.argv.index("-o")+1]).write_text("finished")
    sys.exit(0)
cfg = json.load(open(sys.argv[sys.argv.index("--mcp-config")+1]))["mcpServers"]["lore"]
assert "--strict-mcp-config" in sys.argv and "sonnet" in sys.argv
assert pathlib.Path(cfg["env"]["LORE_CANDIDATES_FILE"]).read_text().startswith("cr-")
args = {"title":"Use pnpm to install workspace dependencies","body":"Use pnpm to install JS dependencies.",
        "scope":"global","type":"convention","session_id":"test-session"}
rpc = {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"propose_memory","arguments":args}}
o=subprocess.run([cfg["command"],*cfg["args"]],input=json.dumps(rpc)+"\n",text=True,capture_output=True,env={**os.environ,**cfg["env"]},check=True)
reply=json.loads(o.stdout)["result"]
assert not reply.get("isError"),reply
(root/"staged").touch()
while (root/"hold").exists():
    time.sleep(.02)
if (root/"fail").exists():
    sys.exit(2)
print(json.dumps({"result":"finished","total_cost_usd":0.012}))
"#;

struct Fixture {
    dir: tempfile::TempDir,
    archive: PathBuf,
    vault: Vault,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let archive = root.join("archive");
        fs::create_dir(&archive).unwrap();
        storage::open(&archive.join(ARCHIVE_DB_FILENAME)).unwrap();
        let (vault, _) = Vault::init(&root.join("vault")).unwrap();
        fs::create_dir_all(root.join("claude/projects/-repo")).unwrap();
        fs::create_dir_all(root.join("codex/sessions")).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        for name in ["claude", "codex"] {
            let file = root.join("bin").join(name);
            fs::write(&file, PROVIDER).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self {
            dir,
            archive,
            vault,
        }
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lorectl"));
        c.arg("--archive").arg(&self.archive).args(args);
        self.configure(&mut c);
        c
    }
    fn configure(&self, c: &mut Command) {
        c.current_dir(self.root())
            .env("HOME", self.root())
            .env(
                "PATH",
                format!("{}/bin:/usr/bin:/bin", self.root().display()),
            )
            .env("CLAUDE_CONFIG_DIR", self.root().join("claude"))
            .env("CODEX_HOME", self.root().join("codex"))
            .env("LORE_VAULT_DIR", self.vault.root())
            .env_remove("LORE_LESSON_RUN")
            .env_remove("LORE_TEST_LESSON_FAULT")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    fn ok(&self, args: &[&str]) -> Value {
        let o = self.cmd(args).output().unwrap();
        parse(&o)
    }
    fn run(&self) -> Value {
        self.ok(&["lessons", "run", "--json"])
    }
    fn log(&self) -> Value {
        self.ok(&["lessons", "log", "--json"])
    }
    fn transcript(&self) -> PathBuf {
        let file = self.root().join("claude/projects/-repo/test-session.jsonl");
        let mut body = String::new();
        for (i, (role, text)) in [
            ("user", "install deps"),
            ("assistant", "I will use npm install."),
            ("user", "No, use pnpm instead of npm."),
        ]
        .iter()
        .enumerate()
        {
            let line = json!({"type":role,"uuid":format!("msg-{i}"),"sessionId":"test-session","cwd":"/repo",
              "timestamp":format!("2026-11-30T10:00:0{i}.000Z"),"message":{"role":role,"content":text}});
            body.push_str(&format!("{line}\n"));
        }
        fs::write(&file, body).unwrap();
        file
    }
    fn ingest(&self) {
        self.ok(&[
            "ingest",
            "--file",
            self.transcript().to_str().unwrap(),
            "--json",
        ]);
    }
    fn wait_for_stage(&self) {
        let t = Instant::now();
        while !self.root().join("staged").exists() {
            assert!(
                t.elapsed() < Duration::from_secs(12),
                "provider did not stage a proposal; journal {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    fn calls(&self) -> usize {
        fs::read_to_string(self.root().join("calls"))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

fn parse(o: &Output) -> Value {
    assert!(o.status.success(), "{o:?}");
    serde_json::from_slice(&o.stdout).unwrap()
}

#[test]
fn catch_up_only_launches_after_a_commit_and_single_flights_concurrent_calls() {
    let f = Fixture::new();
    assert_eq!(f.run()["status"], "no_new_corrections");
    assert_eq!(f.calls(), 0);
    f.transcript();
    fs::write(f.root().join("hold"), "").unwrap();
    let mut ingest = f
        .cmd(&["ingest", "--catch-up", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    f.wait_for_stage();
    // Provider holds only its own guard. An independent archive writer can
    // start now and every concurrent hook/CLI sees the same running claim.
    let writer = lore_core::lock::ScanLock::acquire(&f.archive).unwrap();
    assert_eq!(f.run()["status"], "busy");
    let (other, _) = Vault::init(&f.root().join("another-vault")).unwrap();
    assert_eq!(
        parse(
            &f.cmd(&["lessons", "run", "--json"])
                .env("LORE_VAULT_DIR", other.root())
                .output()
                .unwrap()
        )["status"],
        "busy"
    );
    assert!(!other.lore_dir().join("lesson-run.lock").exists());
    assert!(f.archive.join("lesson-run.lock").is_file());
    assert_eq!(f.calls(), 1);
    drop(writer);
    let transcript = f.root().join("claude/projects/-repo/test-session.jsonl");
    let mut body = fs::read_to_string(&transcript).unwrap();
    for (i, role, text) in [
        (3, "assistant", "I will use yarn next time."),
        (4, "user", "No, use the pnpm workspace lockfile."),
    ] {
        body.push_str(&format!("{}\n",json!({"type":role,"uuid":format!("msg-{i}"),"sessionId":"test-session","cwd":"/repo",
            "timestamp":format!("2026-11-30T10:00:0{i}.000Z"),"message":{"role":role,"content":text}})));
    }
    fs::write(&transcript, body).unwrap();
    f.ok(&["ingest", "--file", transcript.to_str().unwrap(), "--json"]);
    assert!(inbox::proposals(&f.vault).unwrap().0.is_empty());
    assert!(considered::considered(&f.vault).unwrap().is_empty());
    fs::remove_file(f.root().join("hold")).unwrap();
    assert!(ingest.wait().unwrap().success());
    assert_eq!(f.run()["status"], "not_due");
    let log = f.log();
    assert_eq!(log[0]["status"], "finished");
    assert_eq!(log[0]["cost_usd"], 0.012);
    assert_eq!(log[0]["candidates"], 1);
    assert_eq!(inbox::proposals(&f.vault).unwrap().0.len(), 1);
    assert_eq!(considered::considered(&f.vault).unwrap().len(), 1);
    assert_eq!(
        lore_lessons::pending(&f.archive, Some(&f.vault), lore_core::now_ms())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn empty_queue_recovers_a_committed_transcript_after_an_empty_lesson_check() {
    let f = Fixture::new();
    assert_eq!(f.run()["status"], "no_new_corrections");
    f.ingest(); // synchronous ingestion commits without a lesson wake
    assert_eq!(f.calls(), 0);
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(f.calls(), 1);
    assert_eq!(f.log()[0]["status"], "finished");
}

#[test]
fn failed_provider_keeps_its_inputs_retryable_and_its_partial_batch_private() {
    let f = Fixture::new();
    f.ingest();
    fs::write(f.root().join("fail"), "").unwrap();
    assert!(!f
        .cmd(&["lessons", "run"])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(f.log()[0]["status"], "failed");
    assert_eq!(f.run()["status"], "not_due");
    assert!(inbox::proposals(&f.vault).unwrap().0.is_empty());
    assert!(considered::considered(&f.vault).unwrap().is_empty());
}

#[test]
fn killing_the_runner_cannot_launch_a_second_provider_while_the_first_lives() {
    let f = Fixture::new();
    f.ingest();
    fs::write(f.root().join("hold"), "").unwrap();
    let mut worker = f
        .cmd(&["lessons", "run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    f.wait_for_stage();
    worker.kill().unwrap();
    worker.wait().unwrap();
    assert_eq!(f.run()["status"], "busy");
    fs::remove_file(f.root().join("hold")).unwrap();
    let t = Instant::now();
    while f.run()["status"] == "busy" {
        assert!(t.elapsed() < Duration::from_secs(8));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.log()[0]["status"], "interrupted");
    assert_eq!(f.log()[0]["possibly_charged"], true);
    assert_eq!(f.calls(), 1);
    assert!(inbox::proposals(&f.vault).unwrap().0.is_empty());
    assert!(considered::considered(&f.vault).unwrap().is_empty());
}

#[test]
fn recovery_replays_a_completed_batch_and_ledger_once_without_another_provider() {
    if !cfg!(debug_assertions) {
        return;
    }
    for point in ["ready", "copied", "published", "considered"] {
        let f = Fixture::new();
        f.ingest();
        let result = f
            .cmd(&["lessons", "run"])
            .env("LORE_TEST_LESSON_FAULT", point)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(86), "{point}: {result:?}");
        assert_eq!(f.run()["status"], "not_due");
        assert_eq!(f.run()["status"], "not_due");
        assert_eq!(f.calls(), 1);
        assert_eq!(f.log()[0]["status"], "finished");
        assert_eq!(inbox::proposals(&f.vault).unwrap().0.len(), 1);
        assert_eq!(
            fs::read_to_string(f.vault.lore_dir().join(considered::CONSIDERED_FILE))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}

#[test]
fn honors_existing_disable_preference_and_codex_has_unknown_cost() {
    let f = Fixture::new();
    f.ingest();
    let conn = storage::open(&f.archive.join(ARCHIVE_DB_FILENAME)).unwrap();
    settings::set(&conn, "lessons.auto", r#"{"enabled":false}"#).unwrap();
    assert_eq!(f.run()["status"], "disabled");
    assert_eq!(f.calls(), 0);
    settings::set(&conn, "lessons.auto", r#"{"enabled":true,"agent":"codex"}"#).unwrap();
    assert_eq!(f.run()["status"], "finished");
    assert_eq!(f.log()[0]["agent"], "codex");
    assert!(f.log()[0]["cost_usd"].is_null());
}

#[test]
fn due_backup_runs_after_ingest_even_when_there_are_no_candidates() {
    let f = Fixture::new();
    let conn = storage::open(&f.archive.join(ARCHIVE_DB_FILENAME)).unwrap();
    use lore_core::backup::{self, BackupInterval, BackupSchedule};
    backup::write_schedule(
        &conn,
        BackupSchedule {
            interval: BackupInterval::Daily,
            keep: 2,
        },
    )
    .unwrap();
    f.ok(&["ingest", "--catch-up", "--json"]);
    let dir = f.archive.join(lore_core::paths::BACKUPS_DIRNAME);
    assert_eq!(backup::list_backups(&dir).unwrap().len(), 1);
    assert_eq!(f.calls(), 0);
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(backup::list_backups(&dir).unwrap().len(), 1);
}

#[test]
fn recovery_uses_the_original_vault_after_a_partial_destination_copy() {
    if !cfg!(debug_assertions) {
        return;
    }
    let f = Fixture::new();
    f.ingest();
    let root = if let Some(path) = std::env::var_os("LORE_TEST_SECOND_VAULT_ROOT") {
        use std::os::unix::fs::MetadataExt;
        let root = PathBuf::from(path);
        assert_ne!(
            fs::metadata(&root).unwrap().dev(),
            fs::metadata(&f.archive).unwrap().dev(),
            "configured vault fixture must be on a different filesystem"
        );
        root
    } else {
        f.root().to_owned()
    };
    let location = tempfile::tempdir_in(root).unwrap();
    let original = location.path().join("original");
    let (target, _) = Vault::init(&original).unwrap();
    let stopped = f
        .cmd(&["lessons", "run"])
        .env("LORE_VAULT_DIR", &original)
        .env("LORE_TEST_LESSON_FAULT", "copied")
        .output()
        .unwrap();
    assert_eq!(stopped.status.code(), Some(86), "{stopped:?}");
    assert!(inbox::proposals(&target).unwrap().0.is_empty());
    assert!(f.archive.join("lesson-runs.db").is_file());
    assert!(!target.lore_dir().join("lesson-runs.db").exists());
    let parked = location.path().join("offline");
    fs::rename(&original, &parked).unwrap();
    let blocked = f.cmd(&["lessons", "run"]).output().unwrap();
    assert!(!blocked.status.success());
    assert!(!original.exists());
    assert!(inbox::proposals(&f.vault).unwrap().0.is_empty());
    assert_eq!(f.log()[0]["status"], "ready");
    fs::rename(parked, &original).unwrap();
    assert_eq!(f.run()["status"], "not_due");
    assert_eq!(f.calls(), 1);
    assert_eq!(inbox::proposals(&target).unwrap().0.len(), 1);
    assert!(inbox::proposals(&f.vault).unwrap().0.is_empty());
    assert!(considered::considered(&f.vault).unwrap().is_empty());
    assert_eq!(considered::considered(&target).unwrap().len(), 1);
}

#[test]
fn headless_settings_preserve_legacy_budgets_and_control_the_next_run() {
    let f = Fixture::new();
    assert_eq!(
        f.ok(&["lessons", "settings", "--json"]),
        json!({"enabled":true,"agent":"auto"})
    );
    let agents = f.ok(&["lessons", "agents", "--json"]);
    assert_eq!(agents[0]["id"], "claude-code");
    assert_eq!(agents[1]["id"], "codex");
    assert!(agents
        .as_array()
        .unwrap()
        .iter()
        .all(|a| a["installed"] == true && a["signed_in"] == true));
    assert_eq!(f.calls(), 0);
    let raw = json!({"enabled":true, "agent":"claude-code", "last_run_ms":1,
        "consecutive_failures":2, "last_attempt_ms":1, "failing_since_ms":1, "future":{"field":42}});
    let conn = storage::open(&f.archive.join(ARCHIVE_DB_FILENAME)).unwrap();
    settings::set(&conn, "lessons.auto", &raw.to_string()).unwrap();
    let before = f.ok(&["lessons", "settings", "--json"]);
    assert_eq!(before["agent"], "claude-code");
    let disabled = f.ok(&[
        "lessons",
        "settings",
        "--disable",
        "--agent",
        "codex",
        "--json",
    ]);
    assert_eq!(disabled, json!({"enabled":false,"agent":"codex"}));
    let read = || {
        serde_json::from_str::<Value>(&settings::get(&conn, "lessons.auto").unwrap().unwrap())
            .unwrap()
    };
    let mut expected = raw.clone();
    expected["enabled"] = false.into();
    expected["agent"] = "codex".into();
    assert_eq!(read(), expected);
    f.ingest();
    assert_eq!(f.run()["status"], "disabled");
    assert_eq!(f.calls(), 0);
    assert_eq!(
        f.ok(&["lessons", "settings", "--enable", "--json"])["agent"],
        "codex"
    );
    assert_eq!(f.run()["status"], "finished");
    assert_eq!(f.log()[0]["agent"], "codex");
    f.ok(&["lessons", "settings", "--agent", "auto", "--json"]);
    assert_eq!(f.run()["status"], "not_due");
    assert_eq!(read()["future"], raw["future"]);
    assert_eq!(f.calls(), 1);
}

#[test]
fn settings_refuse_invalid_data_concurrent_writes_and_an_absent_archive() {
    let f = Fixture::new();
    let conn = storage::open(&f.archive.join(ARCHIVE_DB_FILENAME)).unwrap();
    let raw = r#"{"enabled":"false","consecutive_failures":3}"#;
    settings::set(&conn, "lessons.auto", raw).unwrap();
    assert!(!f
        .cmd(&["lessons", "settings"])
        .output()
        .unwrap()
        .status
        .success());
    f.ingest();
    assert!(!f
        .cmd(&["lessons", "run"])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(f.calls(), 0);
    for args in [
        &["--agent", "unknown"][..],
        &["--disable", "--enable"],
        &["--agent"],
        &["--enable", "--enable"],
    ] {
        let mut argv = vec!["lessons", "settings"];
        argv.extend(args);
        assert!(!f.cmd(&argv).output().unwrap().status.success());
        assert_eq!(
            settings::get(&conn, "lessons.auto").unwrap().as_deref(),
            Some(raw)
        );
    }
    let lock = lore_core::lock::ScanLock::acquire(&f.archive).unwrap();
    assert!(!f
        .cmd(&["lessons", "settings", "--disable"])
        .output()
        .unwrap()
        .status
        .success());
    drop(lock);
    assert_eq!(
        f.ok(&["lessons", "settings", "--disable", "--json"])["enabled"],
        false
    );
    let missing = f.root().join("absent");
    assert!(!f
        .cmd(&[
            "lessons",
            "settings",
            "--enable",
            "--archive",
            missing.to_str().unwrap()
        ])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!missing.exists());
}

#[test]
fn desktop_and_hook_wakes_consume_one_daily_and_retry_budget() {
    for failing in [false, true] {
        let f = Fixture::new();
        f.ingest();
        if failing {
            fs::write(f.root().join("fail"), "").unwrap();
        }
        let desktop = || {
            let mut command = lore_lessons::automatic_command(
                Path::new(env!("CARGO_BIN_EXE_lorectl")),
                &f.archive,
                &f.vault,
            );
            f.configure(&mut command);
            command.output().unwrap()
        };
        assert_eq!(desktop().status.success(), !failing);
        f.ok(&["ingest", "--catch-up", "--json"]);
        assert_eq!(parse(&desktop())["status"], "not_due");
        assert_eq!(f.calls(), 1);
        assert_eq!(f.log().as_array().unwrap().len(), 1);
        assert_eq!(
            considered::considered(&f.vault).unwrap().is_empty(),
            failing
        );
    }
}
