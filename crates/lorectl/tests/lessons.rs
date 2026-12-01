//! Exercise the post-ingest scheduler with fake signed-in providers and a
//! real pinned MCP child. Each test has its own archive, vault and agent home.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/policy_evidence.rs"]
mod policy_evidence;

use lore_core::{paths::ARCHIVE_DB_FILENAME, settings, storage};
use lore_memory::{considered, inbox, note::NoteId, policy_log, vault::Vault};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const PROVIDER: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, re, subprocess, sys, time
root = pathlib.Path(os.environ["HOME"])
def save_error(kind, value, frames):
    import traceback
    (root/"provider-error").write_text("".join(traceback.format_exception(kind, value, frames)))
sys.excepthook = save_error
claude = pathlib.Path(sys.argv[0]).name == "claude"
if sys.argv[1:3] == ["auth","status"]:
    if (root/"slow-login").exists():
        with (root/"probes").open("a") as f:
            print("claude",file=f)
        time.sleep(8)
    print(json.dumps({"loggedIn": not (root/"use-codex").exists()}))
    sys.exit(0)
if sys.argv[1:3] == ["login","status"]:
    sys.exit(0)
assert "lore-lessons" in sys.stdin.read()
with (root/"calls").open("a") as f:
    print("claude" if claude else "codex",file=f)
if claude:
    cfg = json.load(open(sys.argv[sys.argv.index("--mcp-config")+1]))["mcpServers"]["lore"]
    assert "--strict-mcp-config" in sys.argv and "sonnet" in sys.argv
else:
    assert "--ignore-user-config" in sys.argv and "--strict-config" in sys.argv
    props=dict(arg.split("=",1) for arg in sys.argv if arg.startswith("mcp_servers.lore."))
    env={k:json.loads(v) for k,v in re.findall(r'(\w+)=("(?:\\.|[^"\\])*")',props["mcp_servers.lore.env"])}
    cfg={"command":json.loads(props["mcp_servers.lore.command"]), "args":json.loads(props["mcp_servers.lore.args"]), "env":env}
assert json.loads(pathlib.Path(cfg["env"]["LORE_CANDIDATES_FILE"]).read_text().splitlines()[0])["id"].startswith("cr-")
def call(name,args,expected_error=None,limit_write=True):
    limit_file=root/"stage-file-limit"
    size=None
    if name=="propose_memory" and limit_write and limit_file.is_file():
        staged=pathlib.Path(cfg["env"]["LORE_CANDIDATES_FILE"]).parent/"staged"
        requested=limit_file.read_text()
        size=next(staged.glob("*.jsonl")).stat().st_size if requested=="existing" else int(requested)
    def short_write():
        import resource, signal
        signal.signal(signal.SIGXFSZ,signal.SIG_IGN)
        resource.setrlimit(resource.RLIMIT_FSIZE,(size,size))
    rpc = {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}
    o=subprocess.run([cfg["command"],*cfg["args"]],input=json.dumps(rpc)+"\n",text=True,capture_output=True,env={**os.environ,**cfg["env"]},preexec_fn=short_write if size is not None else None,check=True)
    result=json.loads(o.stdout)["result"]
    if size is not None:
        import errno
        files={p.name:p.stat().st_size for p in staged.iterdir()}
        err=result.get("structuredContent",{})
        evidence={"error":err,"files":files,"limit":size}
        assert result.get("isError") and err.get("code")=="internal",evidence
        entries=[f for f in files if f.endswith(".jsonl")]
        assert len(entries)==1 and files[entries[0]]==size,evidence
        assert err["message"].startswith("append to _inbox/"+entries[0]+": "),evidence
        assert err["message"].endswith(f"(os error {errno.EFBIG})"),evidence
        markers=[f for f in files if re.fullmatch(r"\.[0-7][0-9A-HJKMNP-TV-Z]{25}\.pending",f)]
        assert len(markers)==1 and files[markers[0]]==0,evidence
        (root/"observed-short-write").write_text(json.dumps(evidence))
        return
    if expected_error:
        assert result.get("isError") and result["structuredContent"]["code"] == expected_error, result
        return
    assert not result.get("isError"),result
    return result["structuredContent"]
if (root/"verbatim").exists():
    candidates=call("mine_candidates",{})["candidates"]
    wanted=(root/"verbatim").read_text() or "Always "
    receipt=next(r for c in candidates for r in c["receipts"] if r["new"] and r["correction"].startswith(wanted))
    args={"title":receipt["correction"],"body":receipt["correction"],"scope":"repo","type":"convention",
          "session_id":receipt["session"],"receipt_ids":[receipt["correction_id"]]}
    if (root/"wrong-source").exists():
        call("propose_memory",{**args,"session_id":(root/"wrong-source").read_text()},"session_mismatch")
    call("propose_memory",args)
    if (root/"also-held").exists():
        call("propose_memory",{**args,"title":"Document provenance for release artifacts","body":"The assistant should document why the build tool was chosen."})
elif claude:
    session="test-session"
    if (root/"valid-sibling").exists():
        session="unarchived-fixture-session"
        call("propose_memory",{"title":"Verify binary signatures before release","body":"Verify binary signatures before release.",
            "scope":"global","type":"convention","session_id":session},limit_write=False)
    call("propose_memory",{"title":"Use pnpm to install workspace dependencies","body":"Use pnpm to install JS dependencies.",
        "scope":"global","type":"convention","session_id":session})
if not claude:
    pathlib.Path(sys.argv[sys.argv.index("-o")+1]).write_text("finished")
    sys.exit(0)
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
    fn hold(&self, title: &str, at: OffsetDateTime) -> NoteId {
        let p = inbox::Proposal::from_line(
            &json!({
                "id": NoteId::generate().as_str(), "agent":"codex", "session":"review",
                "scope":"global", "type":"convention", "title":title, "body":"Pending review.",
                "proposed_at":at.format(&Rfc3339).unwrap()
            })
            .to_string(),
        )
        .unwrap();
        let p = inbox::propose(&self.vault, p).unwrap();
        let proof = policy_log::FilingEvidence {
            version: lore_memory::own_words::VERSION.into(),
            receipts: vec![],
            reason: "unverified".into(),
        };
        policy_log::hold(&self.vault, &p, &proof, at).unwrap();
        p.id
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
fn catch_up_recovers_a_withdrawal_committed_before_its_callback() {
    let f = Fixture::new();
    let repo = f.root().join("project");
    fs::create_dir(&repo).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["remote", "add", "origin", "https://example.invalid/scope"],
        vec![
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ],
    ] {
        let result = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }
    let (note, _) = f
        .vault
        .add("---\ntype: convention\ntitle: Use pnpm everywhere\n---\nRun pnpm locally.\n")
        .unwrap();
    let request = format!(
        "Stop applying Lore note {} in this repository.",
        note.id.as_str()
    );
    let path = f.root().join("claude/projects/-repo/withdrawal.jsonl");
    let row = json!({"type":"user","uuid":"human-correction","sessionId":"withdrawal","cwd":repo,
        "timestamp":"2026-11-30T08:00:00Z","message":{"role":"user","content":request}});
    fs::write(&path, format!("{row}\n")).unwrap();
    f.ok(&["ingest", "--file", path.to_str().unwrap(), "--json"]);
    let in_scope = || {
        lore_memory::recall::recall(&f.vault, "", &repo, 10)
            .unwrap()
            .notes
            .len()
    };
    // This wake also owes a policy maintenance pass, even with lessons
    // disabled. A dirty note blocks reconciliation and keeps that work pending.
    lore_memory::policy_store::relocate(&f.vault, &f.archive).unwrap();
    f.ok(&["lessons", "settings", "--disable", "--json"]);
    let held = f.hold(
        "An old proposal",
        OffsetDateTime::now_utc() - time::Duration::days(31),
    );
    let expirations = || {
        policy_log::events(&f.vault)
            .unwrap()
            .iter()
            .filter(|row| row["outcome"] == "expired" && row["proposal_id"] == held.as_str())
            .count()
    };
    let note_path = f.vault.root().join(f.vault.find(note.id.as_str()).unwrap());
    let original = fs::read_to_string(&note_path).unwrap();
    fs::write(&note_path, format!("{original}\nOwner draft.\n")).unwrap();
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(expirations(), 0);
    fs::write(&note_path, original).unwrap();

    assert_eq!(in_scope(), 1);
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(in_scope(), 0);
    assert_eq!(expirations(), 1);
    f.ok(&["ingest", "--catch-up", "--json"]);
    assert_eq!(in_scope(), 0);
    assert_eq!(expirations(), 1);
    assert_eq!(f.calls(), 0);
}

#[test]
fn reconnect_expires_only_unreviewed_holds_after_an_interrupted_owner_acceptance() {
    let f = Fixture::new();
    f.ok(&["mem", "policy-store", f.archive.to_str().unwrap(), "--json"]);
    f.ok(&["lessons", "settings", "--disable", "--json"]);
    let now = OffsetDateTime::now_utc();
    let old = now - time::Duration::days(31);
    let recent = f.hold("Still pending", now);
    let unreviewed = f.hold("An older pending rule", old);
    let rejected = f.hold("Declined rule", old);
    let accepted = f.hold("Owner approved rule", old);
    let reject = f
        .cmd(&["mem", "reject", rejected.as_str(), "--reason", "one-off"])
        .output()
        .unwrap();
    assert!(reject.status.success(), "{reject:?}");
    let mut accept = f.cmd(&["mem", "accept", accepted.as_str()]);
    let accepted_at = (old + time::Duration::days(1)).format(&Rfc3339).unwrap();
    accept
        .env("GIT_COMMITTER_DATE", &accepted_at)
        .env("GIT_AUTHOR_DATE", &accepted_at);
    let result = common::on_a_terminal(&mut accept, "");
    assert!(result.status.success(), "{result:?}");

    // Crash after Git accepted the proposal but before its cache line finished.
    let decisions = f.vault.root().join(".lore/decisions.jsonl");
    let cache = fs::read(&decisions).unwrap();
    let torn = &cache[..cache.len() - 5];
    fs::write(&decisions, torn).unwrap();
    let note = f.vault.root().join(
        std::str::from_utf8(&result.stdout)
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap(),
    );
    let edited = format!(
        "{}\nOwner's later edit.\n",
        fs::read_to_string(&note).unwrap()
    );
    fs::write(&note, &edited).unwrap();

    for volume in [f.archive.as_path(), f.vault.root()] {
        let offline = volume.with_extension("offline");
        fs::rename(volume, &offline).unwrap();
        assert!(!f
            .cmd(&["lessons", "run", "--json"])
            .output()
            .unwrap()
            .status
            .success());
        assert!(!volume.exists());
        fs::rename(offline, volume).unwrap();
    }
    for _ in 0..2 {
        f.ok(&["ingest", "--catch-up", "--json"]);
    }
    let log = f.cmd(&["mem", "log", "--json"]).output().unwrap();
    assert!(log.status.success(), "{log:?}");
    let rows: Vec<Value> = std::str::from_utf8(&log.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let outcomes = |id: &NoteId| {
        rows.iter()
            .filter(|r| r["proposal_id"] == id.as_str())
            .map(|r| r["outcome"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(outcomes(&unreviewed), ["held", "expired"]);
    assert_eq!(outcomes(&rejected), ["held", "rejected"]);
    assert_eq!(outcomes(&recent), ["held"]);
    assert_eq!(outcomes(&accepted), ["held", "accepted"]);
    let recovered = rows.iter().find(|r| r["outcome"] == "accepted").unwrap();
    let at = OffsetDateTime::parse(recovered["at"].as_str().unwrap(), &Rfc3339).unwrap();
    assert_eq!(
        at.unix_timestamp(),
        (old + time::Duration::days(1)).unix_timestamp()
    );
    assert_eq!(recovered["actor"], "owner");
    let eval = f.ok(&["mem", "eval", "--policy", "own-words", "--json"]);
    assert_eq!(eval["accepts"], 0);
    assert_eq!(eval["rejects"], 1);
    let pending = f.ok(&["mem", "inbox", "--json"]);
    assert_eq!(pending.as_array().unwrap().len(), 1);
    assert_eq!(pending[0]["id"], recent.as_str());
    assert_eq!(fs::read(&decisions).unwrap(), torn);
    assert_eq!(fs::read_to_string(note).unwrap(), edited);
    assert_eq!(f.calls(), 0);
}

#[test]
fn an_unresponsive_preferred_login_probe_falls_back_once() {
    let f = Fixture::new();
    f.ingest();
    fs::write(f.root().join("slow-login"), "").unwrap();
    f.ok(&["lessons", "settings", "--agent", "claude-code", "--json"]);
    assert_eq!(f.run()["status"], "finished");
    assert_eq!(
        fs::read_to_string(f.root().join("calls")).unwrap(),
        "codex\n"
    );
    assert_eq!(
        fs::read_to_string(f.root().join("probes")).unwrap(),
        "claude\n"
    );
    assert_eq!(f.log()[0]["agent"], "codex");
    assert_eq!(considered::considered(&f.vault).unwrap().len(), 1);
    assert_eq!(f.run()["status"], "not_due");
    assert_eq!(f.calls(), 1);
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
fn recovering_a_legacy_ready_batch_validates_the_proposals_before_advancing() {
    if !cfg!(debug_assertions) {
        return;
    }
    for point in ["ready", "copied", "published", "considered"] {
        for bound in [false, true] {
            let f = Fixture::new();
            f.transcript();
            if bound {
                lore_memory::policy_store::relocate(&f.vault, &f.archive).unwrap();
            }
            let crashed = f
                .cmd(&["ingest", "--catch-up", "--json"])
                .env("LORE_TEST_LESSON_FAULT", point)
                .output()
                .unwrap();
            assert_eq!(crashed.status.code(), Some(86));
            let log = f.log();
            let id = log[0]["id"].as_str().unwrap();
            let staged = f.archive.join("lesson-runs").join(id).join("staged");
            let entry = fs::read_dir(&staged).unwrap().next().unwrap().unwrap();
            let original = fs::read(entry.path()).unwrap();
            let damaged: &[u8] = if bound { b" \n " } else { b"{\"id\":" };
            fs::write(entry.path(), damaged).unwrap();
            let inbox = f.vault.root().join(inbox::INBOX_DIR);
            let published = inbox.join(format!("lessons-{id}"));
            let copied = inbox.join(format!(".lessons-{id}"));
            let visible = published.join(entry.file_name());
            if visible.exists() {
                fs::write(&visible, damaged).unwrap();
            }
            let recovery = f.cmd(&["ingest", "--catch-up", "--json"]).output().unwrap();
            assert!(recovery.status.success());
            if visible.exists() {
                let diagnostic = String::from_utf8(recovery.stderr).unwrap();
                assert!(diagnostic.contains(published.to_str().unwrap()));
                assert!(diagnostic.contains("rerun ingest --catch-up"));
            }
            f.ok(&["ingest", "--catch-up", "--json"]);
            assert_eq!(f.calls(), 1);
            assert_eq!(
                considered::considered(&f.vault).unwrap().len(),
                usize::from(point == "considered"),
                "{point} bound={bound}"
            );
            if matches!(point, "ready" | "copied") {
                assert_eq!(f.log()[0]["status"], "failed");
                assert!(!copied.exists() && !published.exists());
                let db = rusqlite::Connection::open(f.archive.join("lesson-runs.db")).unwrap();
                db.execute(
                    "UPDATE run SET started=started-3600001, ended=ended-3600001",
                    [],
                )
                .unwrap();
                drop(db);
                f.ok(&["ingest", "--catch-up", "--json"]);
                assert_eq!(f.calls(), 2);
            } else {
                assert_eq!(f.log()[0]["status"], "ready");
                assert_eq!(fs::read(&visible).unwrap(), damaged);
                fs::write(visible, original).unwrap();
                f.ok(&["ingest", "--catch-up", "--json"]);
                assert_eq!(f.calls(), 1);
            }
            assert_eq!(f.log()[0]["status"], "finished");
            assert_eq!(considered::considered(&f.vault).unwrap().len(), 1);
            let (proposals, skipped) = inbox::proposals(&f.vault).unwrap();
            assert_eq!((proposals.len(), skipped.len()), (1, 0));
        }
    }
}

#[test]
fn a_short_mcp_write_cannot_consume_the_correction_or_publish_a_partial_batch() {
    for limit in ["128", "0", "existing"] {
        let f = Fixture::new();
        f.transcript();
        if limit == "0" {
            lore_memory::policy_store::relocate(&f.vault, &f.archive).unwrap();
        }
        if limit == "existing" {
            fs::write(f.root().join("valid-sibling"), "").unwrap();
        }
        fs::write(f.root().join("stage-file-limit"), limit).unwrap();
        f.ok(&["ingest", "--catch-up", "--json"]);
        assert!(
            f.root().join("observed-short-write").exists(),
            "{:?}",
            fs::read_to_string(f.root().join("provider-error"))
        );
        let log = f.log();
        let (proposals, skipped) = inbox::proposals(&f.vault).unwrap();
        let seen = considered::considered(&f.vault).unwrap();
        assert_eq!(
            (
                log[0]["status"].as_str(),
                proposals.len(),
                skipped.len(),
                seen.len()
            ),
            (Some("failed"), 0, 0, 0),
            "file size limit {limit}: {}",
            fs::read_to_string(f.root().join("observed-short-write")).unwrap()
        );
        assert_eq!(f.calls(), 1);
        f.ok(&["ingest", "--catch-up", "--json"]);
        assert_eq!(f.calls(), 1);
        fs::remove_file(f.root().join("stage-file-limit")).unwrap();
        let journal = rusqlite::Connection::open(f.archive.join("lesson-runs.db")).unwrap();
        journal
            .execute(
                "UPDATE run SET started=started-3600001,ended=ended-3600001",
                [],
            )
            .unwrap();
        drop(journal);
        if cfg!(debug_assertions) {
            let published = f
                .cmd(&["ingest", "--catch-up", "--json"])
                .env("LORE_TEST_LESSON_FAULT", "published")
                .output()
                .unwrap();
            assert_eq!(published.status.code(), Some(86));
            assert_eq!(f.log()[0]["status"], "ready");
            assert!(considered::considered(&f.vault).unwrap().is_empty());
        }
        f.ok(&["ingest", "--catch-up", "--json"]);
        f.ok(&["ingest", "--catch-up", "--json"]);
        assert_eq!(f.calls(), 2);
        let (proposals, skipped) = inbox::proposals(&f.vault).unwrap();
        let expected = if limit == "existing" { 2 } else { 1 };
        assert_eq!((proposals.len(), skipped.len()), (expected, 0));
        assert_eq!(considered::considered(&f.vault).unwrap().len(), 1);
        assert_eq!(f.log()[0]["status"], "finished");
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
fn both_providers_file_a_verbatim_pinned_receipt_outside_the_note_body() {
    let rule = "Always use pnpm to install workspace dependencies";
    for agent in ["claude-code", "codex"] {
        let f = Fixture::new();
        lore_memory::policy_store::relocate(&f.vault, &f.archive).unwrap();
        fs::write(f.root().join("verbatim"), "").unwrap();
        let file = if agent == "claude-code" {
            let file = f.transcript();
            let text = fs::read_to_string(&file)
                .unwrap()
                .replace("No, use pnpm instead of npm.", rule);
            fs::write(&file, text).unwrap();
            file
        } else {
            let dir = f.root().join("codex/sessions/2026/11/30");
            fs::create_dir_all(&dir).unwrap();
            let file = dir.join("rollout-019e0000-0000-7000-8000-000000000001.jsonl");
            let mut lines = vec![
                json!({"type":"session_meta","timestamp":"2026-11-30T10:00:00Z","payload":{"id":"019e0000-0000-7000-8000-000000000001","cwd":"/repo","cli_version":"0.133.0","model_provider":"openai"}}),
            ];
            for (i, (role, text)) in [
                ("user", "install dependencies"),
                ("assistant", "I will use npm"),
                ("user", rule),
            ]
            .iter()
            .enumerate()
            {
                lines.push(json!({"type":"response_item","timestamp":format!("2026-11-30T10:00:0{i}Z"),"payload":{"type":"message","role":role,"content":[{"type":if *role=="user"{"input_text"}else{"output_text"},"text":text}]}}));
            }
            fs::write(
                &file,
                lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
            )
            .unwrap();
            file
        };
        f.ok(&["ingest", "--file", file.to_str().unwrap(), "--json"]);
        let db = storage::open(&f.archive.join(ARCHIVE_DB_FILENAME)).unwrap();
        db.execute_batch("INSERT INTO repository(id,identity_key,display_name,created_at,updated_at) VALUES('repo','repo','example',0,0);
            INSERT INTO repository_identity_evidence(id,repository_id,kind,value_hash,display_value,confidence,first_seen_at,last_seen_at) VALUES('remote','repo','remote','hash','https://example.test/repo','high',0,0);
            UPDATE session_segment SET repository_id='repo',resolution_confidence='high';").unwrap();
        settings::set(&db, "lessons.auto", &json!({"agent":agent}).to_string()).unwrap();
        assert_eq!(f.run()["status"], "finished");
        let (mut ps, skipped) = inbox::proposals(&f.vault).unwrap();
        assert!(skipped.is_empty());
        let p = ps.pop().unwrap();
        assert_eq!(p.title, rule);
        assert_eq!(p.body, rule);
        assert_eq!(p.receipt_ids.len(), 1);
        let audit = lore_memory::policy_log::events(&f.vault)
            .unwrap()
            .into_iter()
            .find(|e| e["outcome"] == "shadow")
            .unwrap();
        assert!(
            audit["reason"].as_str().unwrap().starts_with("accept"),
            "{audit}"
        );
        assert_eq!(audit["receipts"][0], p.receipt_ids[0].as_str());
        assert!(f.vault.notes().unwrap().is_empty());
    }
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
fn unbound_vault_can_receive_a_batch_without_automatic_policy_writes() {
    let f = Fixture::new();
    f.ingest();
    assert_eq!(f.run()["status"], "finished");
    assert_eq!(inbox::proposals(&f.vault).unwrap().0.len(), 1);
    assert!(!f.vault.lore_dir().join("policy-history.db").exists());
    assert!(!f.vault.lore_dir().join("own-words-shadow-v1.json").exists());
}

#[test]
fn an_enabled_scope_completes_the_headless_learning_cycle() {
    let evidence = policy_evidence::Evidence::new();
    evidence.seed_human_evidence();
    let mut host = Fixture::new();
    host.archive = evidence.archive.clone();
    host.vault = Vault::open(evidence.vault.root()).unwrap();
    let bundle = host.root().join("replay.json");
    fs::write(&bundle, evidence.bundle().to_string()).unwrap();
    let bound = host
        .cmd(&["mem", "policy-store", host.archive.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(bound.status.success(), "{bound:?}");
    let enabled = common::on_a_terminal(
        &mut host.cmd(&[
            "mem",
            "auto",
            "enable",
            "--scope",
            &evidence.scope.as_str(),
            "--replay",
            bundle.to_str().unwrap(),
            "--json",
        ]),
        "",
    );
    let enabled = parse(&enabled);
    assert_eq!(enabled["mode"], "enabled");
    let rule = &evidence.rules[67];
    let candidate = evidence.proposal(67);
    let decision =
        lore_memory::own_words::predict(Some(&evidence.db), &candidate, lore_core::now_ms(), &[]);
    let target = decision.json(&candidate)["receipts"][0]["correction_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut read =
        lore_lessons::pending(&host.archive, Some(&host.vault), lore_core::now_ms()).unwrap();
    let target = considered::CorrectionId::parse(&target).unwrap();
    assert!(read.remove(&target));
    considered::record(&host.vault, &read, "previous-finished-batch").unwrap();
    fs::write(host.root().join("verbatim"), rule).unwrap();
    fs::write(host.root().join("wrong-source"), &evidence.ids[66]).unwrap();
    fs::write(host.root().join("also-held"), "").unwrap();
    let output = host.cmd(&["lessons", "run", "--json"]).output().unwrap();
    assert!(
        output.status.success(),
        "{output:?} {}",
        fs::read_to_string(host.root().join("provider-error")).unwrap_or_default()
    );
    let completed = parse(&output);
    assert_eq!(completed["status"], "finished", "{completed}");
    assert_eq!(host.calls(), 1);
    let notes = host.vault.notes().unwrap();
    let note = notes.iter().find(|(_, n)| n.title == *rule).unwrap();
    assert_eq!(note.1.scope, evidence.scope);
    assert!(note.1.enforce.is_empty());
    assert_eq!(note.1.sources[0].agent.as_str(), "codex");
    let (proposals, _) = inbox::proposals(&host.vault).unwrap();
    let filed = proposals.iter().find(|p| p.title == *rule).unwrap();
    assert_eq!(filed.agent.as_str(), "claude-code");
    assert_eq!(filed.source().agent.as_str(), "codex");
    let audit = lore_memory::policy_log::events(&host.vault).unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e["outcome"] == "held" && e["receipts"][0] == target.as_str()),
        "{audit:?}"
    );
    assert!(audit.iter().any(|e| e["outcome"] == "filed"
        && e["note_id"] == note.1.id.as_str()
        && e["receipts"][0] == target.as_str()));
    assert_eq!(host.run()["status"], "not_due");
    assert_eq!(host.calls(), 1);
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

fn published_repair_fixture(f: &Fixture) -> (PathBuf, Vec<u8>, considered::CorrectionId) {
    f.ingest();
    let pinned = lore_lessons::pending(&f.archive, Some(&f.vault), lore_core::now_ms()).unwrap();
    assert_eq!(pinned.len(), 1);
    let stopped = f
        .cmd(&["lessons", "run"])
        .env("LORE_TEST_LESSON_FAULT", "published")
        .output()
        .unwrap();
    assert_eq!(stopped.status.code(), Some(86));
    let log = f.log();
    let id = log[0]["id"].as_str().unwrap();
    let batch = f
        .vault
        .root()
        .join(inbox::INBOX_DIR)
        .join(format!("lessons-{id}"));
    let file = fs::read_dir(batch).unwrap().next().unwrap().unwrap().path();
    let valid = fs::read(&file).unwrap();
    fs::write(&file, b"{\"id\":").unwrap();
    (file, valid, pinned.into_iter().next().unwrap())
}

#[test]
fn unrelated_lessons_run_and_recover_while_a_published_batch_awaits_repair() {
    if !cfg!(debug_assertions) {
        return;
    }
    let f = Fixture::new();
    let (visible, valid, held) = published_repair_fixture(&f);
    let transcript = f.root().join("claude/projects/-repo/test-session.jsonl");
    let other = transcript.with_file_name("colors.jsonl");
    let text = fs::read_to_string(transcript)
        .unwrap()
        .replace("test-session", "colors")
        .replace("msg-", "color-")
        .replace("pnpm instead of npm", "violet instead of crimson");
    fs::write(&other, text).unwrap();
    f.ok(&["ingest", "--file", other.to_str().unwrap(), "--json"]);

    let pending = lore_lessons::pending(&f.archive, Some(&f.vault), lore_core::now_ms()).unwrap();
    assert!(
        !pending.contains(&held),
        "manual Find lessons must leave this correction pinned"
    );
    assert_eq!(pending.len(), 1);
    let stopped = f
        .cmd(&["ingest", "--catch-up", "--json"])
        .env("LORE_TEST_LESSON_FAULT", "ready")
        .output()
        .unwrap();
    assert_eq!(stopped.status.code(), Some(86), "{stopped:?}");
    assert!(String::from_utf8_lossy(&stopped.stderr)
        .contains(visible.parent().unwrap().to_str().unwrap()));
    assert_eq!(f.calls(), 2);

    for _ in 0..2 {
        f.ok(&["ingest", "--catch-up", "--json"]);
    }
    assert_eq!(f.calls(), 2);
    assert_eq!(considered::considered(&f.vault).unwrap(), pending);
    assert_eq!(fs::read(&visible).unwrap(), b"{\"id\":");
    let log = f.log();
    assert_eq!(log[0]["status"], "finished");
    assert_eq!(log[1]["status"], "ready");

    fs::write(&visible, valid).unwrap();
    for _ in 0..2 {
        f.ok(&["ingest", "--catch-up", "--json"]);
    }
    assert_eq!(f.calls(), 2);
    assert_eq!(f.log()[1]["status"], "finished");
    let ledger = fs::read_to_string(f.vault.lore_dir().join(considered::CONSIDERED_FILE)).unwrap();
    assert_eq!(ledger.lines().count(), 2);
    assert_eq!(
        ledger
            .lines()
            .filter(|line| line.contains(held.as_str()))
            .count(),
        1
    );
}

#[test]
fn a_pending_repair_reserves_its_corrections_only_in_its_original_vault() {
    if !cfg!(debug_assertions) {
        return;
    }
    let f = Fixture::new();
    let (visible, valid, held) = published_repair_fixture(&f);
    let (other, _) = Vault::init(&f.root().join("other-vault")).unwrap();
    let picked = lore_lessons::pending(&f.archive, Some(&other), lore_core::now_ms()).unwrap();
    assert!(picked.contains(&held));
    let result = f
        .cmd(&["lessons", "run", "--json"])
        .env("LORE_VAULT_DIR", other.root())
        .output()
        .unwrap();
    assert_eq!(parse(&result)["status"], "finished");
    assert_eq!(considered::considered(&other).unwrap(), picked);
    assert!(considered::considered(&f.vault).unwrap().is_empty());
    assert_eq!(fs::read(&visible).unwrap(), b"{\"id\":");
    fs::write(visible, valid).unwrap();
    assert_eq!(f.run()["status"], "not_due");
    assert_eq!(considered::considered(&f.vault).unwrap(), picked);
    assert_eq!(f.calls(), 2);
}
