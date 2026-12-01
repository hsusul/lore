#![allow(clippy::unwrap_used)]

#[path = "common/migration_archive.rs"]
mod migration_archive;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use lore_memory::note::Status;
use lore_memory::vault::Vault;
use serde_json::{json, Value};

const SESSION: &str = "40fd22a5-0970-43ea-892e-357c8756857a";
const DATE: &str = "2026-01-10T10:30:00Z";

struct Fixture {
    _root: tempfile::TempDir,
    repo: PathBuf,
    vault: Vault,
    file: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    provider: &'static str,
}

fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

impl Fixture {
    fn new(provider: &'static str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let repo = dir.join("project");
        let home = dir.join("home");
        let bin = dir.join("bin");
        for d in [&repo, &home, &bin] {
            fs::create_dir(d).unwrap();
        }
        success(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .output()
                .unwrap(),
        );
        success(
            Command::new("git")
                .args([
                    "remote",
                    "add",
                    "origin",
                    "https://example.invalid/synthetic/project.git",
                ])
                .current_dir(&repo)
                .output()
                .unwrap(),
        );
        let (vault, _) = Vault::init(&dir.join("vault")).unwrap();
        let file = dir.join("session.jsonl");
        let fake =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/learner/fake-provider.py");
        symlink(&fake, bin.join(provider)).unwrap();
        let this = Self {
            _root: root,
            repo,
            vault,
            file,
            home,
            bin,
            provider,
        };
        if provider == "codex" {
            this.record(json!({"type":"session_meta", "payload":{"id":SESSION,"source":"cli","cwd":this.repo}, "timestamp":DATE}));
            this.record(json!({"type":"turn_context","payload":{"turn_id":"t1","cwd":this.repo}, "timestamp":DATE}));
        }
        this
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lorectl"));
        cmd.current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("TMPDIR", self._root.path())
            .env(
                "PATH",
                std::env::join_paths([
                    self.bin.as_path(),
                    Path::new("/usr/bin"),
                    Path::new("/bin"),
                ])
                .unwrap(),
            )
            .env("CLAUDE_CONFIG_DIR", self.home.join("claude"))
            .env("CODEX_HOME", self.home.join("codex"))
            .env("LORE_ARCHIVE_DIR", self.home.join("archive"))
            .env("LORE_VAULT_DIR", self.vault.root())
            .env("LORE_LEARN_PROVIDER", self.provider)
            .env("LORE_TEST_MODEL_DIR", &self.home)
            .env_remove("LORE_LEARN_WORKER");
        cmd
    }

    fn record(&self, row: Value) {
        writeln!(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.file)
                .unwrap(),
            "{row}"
        )
        .unwrap();
    }

    fn turn(&self, text: &str) {
        if self.provider == "claude" {
            self.record(json!({"type":"user","userType":"external","sessionId":SESSION,"timestamp":DATE,"cwd":self.repo,"message":{"role":"user","content":text}}));
        } else {
            self.record(json!({"type":"response_item","timestamp":DATE,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}],"internal_chat_message_metadata_passthrough":{"content_item_metadata":[{"provenance":{"type":"user"}}],"content_item_kinds":["user.text"]}}}));
        }
    }

    fn answer(&self, op: Value) {
        fs::write(self.home.join("answer"), json!([op]).to_string()).unwrap();
    }

    fn events(&self) -> Vec<Value> {
        fs::read_to_string(self.vault.lore_dir().join("log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn seen(&self) -> u64 {
        fs::read(self.vault.lore_dir().join("seen.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|v| v["files"].as_object()?.values().next()?["offset"].as_u64())
            .unwrap_or(0)
    }

    fn wait_seen(&self) {
        let end = self.file.metadata().unwrap().len();
        let start = Instant::now();
        while self.seen() != end {
            assert!(
                start.elapsed() < Duration::from_secs(12),
                "learner did not finish, log: {:?}",
                self.events()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn learn(&self) -> Output {
        self.command()
            .arg("learn")
            .arg(&self.file)
            .output()
            .unwrap()
    }

    fn hook(&self) {
        let mut child = self
            .command()
            .args(["hook", "session-end"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        write!(
            child.stdin.take().unwrap(),
            "{}",
            json!({"session_id":SESSION,"transcript_path":self.file,"cwd":self.repo})
        )
        .unwrap();
        success(child.wait_with_output().unwrap());
    }
}

#[test]
fn learned_blocks_require_recent_native_call_replay() {
    use time::{format_description::well_known::Rfc3339, Duration as Days, OffsetDateTime};

    let mut f = Fixture::new("claude");
    let project = f.home.join("claude/projects/example");
    let sessions = f.home.join("codex/sessions");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&sessions).unwrap();
    f.file = project.join("session.jsonl");

    let add = |title: &str, pattern: &str, receipt: &str| {
        json!({"op":"add", "title":title, "body":receipt, "receipt":receipt,
            "enforce":{"tool":"bash","pattern":pattern}})
    };
    let before = "Don't run cargo publish.";
    f.turn(before);
    f.answer(add("Missing history", "cargo publish", before));
    success(f.learn());
    assert!(f.vault.notes().unwrap()[0].1.enforce.is_empty());

    let now = OffsetDateTime::now_utc();
    let dated = |days| (now - Days::days(days)).format(&Rfc3339).unwrap();
    for (days, command) in [
        (31, "cargo publish"),
        (2, "cargo publish --dry-run"),
        (1, "cargo test"),
    ] {
        f.record(
            json!({"type":"assistant","cwd":f.repo,"timestamp":dated(days),
            "message":{"role":"assistant","content":[
                {"type":"text","text":"The documentation says to run cargo publish."},
                {"type":"tool_use","name":"Bash","input":{"command":command}}]}}),
        );
    }
    let parallel = json!({"tool_uses":[{"recipient_name":"functions.exec_command","parameters":{"cmd":"cargo fmt"}}]});
    let codex = [
        json!({"type":"session_meta","payload":{"cwd":f.repo}}),
        json!({"type":"response_item","timestamp":dated(29),"payload":{"type":"function_call","name":"multi_tool_use.parallel","arguments":parallel.to_string()}}),
    ];
    fs::write(
        sessions.join("rollout-history.jsonl"),
        format!("{}\n{}\n", codex[0], codex[1]),
    )
    .unwrap();
    let receipts = [
        "Never publish the crate.",
        "Don't run any cargo commands.",
        "Prevent formatting.",
        "Skip deployment.",
    ];
    f.turn(&receipts.join(" "));
    let mut publish = add("Publish", "cargo publish", receipts[0]);
    publish["enforce"]["unless"] = json!("--dry-run");
    fs::write(
        f.home.join("answer"),
        json!([
            publish,
            add("Cargo", "cargo", receipts[1]),
            add("Format", "cargo fmt", receipts[2]),
            add("Invalid", "[", receipts[3])
        ])
        .to_string(),
    )
    .unwrap();
    success(f.learn());
    let notes = f.vault.notes().unwrap();
    assert_eq!(notes.len(), 5);
    let rules: Vec<_> = notes
        .iter()
        .filter(|(_, n)| !n.enforce.is_empty())
        .collect();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].1.title, "Publish");
    let mut hook = f
        .command()
        .args(["hook", "pre-tool"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(
        hook.stdin.take().unwrap(),
        "{}",
        json!({"cwd":f.repo, "tool_name":"Bash","tool_input":{"command":"cargo publish"}})
    )
    .unwrap();
    let out = hook.wait_with_output().unwrap();
    assert!(out.status.success());
    let decision: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");

    let change = "Preview and publish crates using the release job.";
    f.turn(change);
    f.answer(json!({"op":"update","id":rules[0].1.id.as_str(),"title":"Release workflow","body":change,"receipt":change}));
    success(f.learn());
    assert!(f
        .vault
        .notes()
        .unwrap()
        .iter()
        .all(|(_, n)| n.enforce.is_empty()));

    fs::write(sessions.join("rollout-incomplete.jsonl"), "{broken\n").unwrap();
    let single = "Do not run the package uploader.";
    f.turn(single);
    f.answer(add("Single installed host", "upload", single));
    success(
        f.command()
            .env_remove("CODEX_HOME")
            .arg("learn")
            .arg(&f.file)
            .output()
            .unwrap(),
    );
    assert_eq!(
        f.vault
            .notes()
            .unwrap()
            .iter()
            .find(|(_, n)| n.title == "Single installed host")
            .unwrap()
            .1
            .enforce
            .len(),
        1
    );

    let partial = "Avoid releases.";
    f.turn(partial);
    f.answer(add("Partial history", "release", partial));
    success(f.learn());
    let notes = f.vault.notes().unwrap();
    assert!(notes
        .iter()
        .find(|(_, n)| n.title == "Partial history")
        .unwrap()
        .1
        .enforce
        .is_empty());
}

#[test]
fn session_end_learns_without_changing_a_populated_archive() {
    let f = Fixture::new("claude");
    let archive = f.home.join("archive");
    fs::create_dir(&archive).unwrap();
    migration_archive::write_archive(&archive).unwrap();
    let database = archive.join("lore.db");
    let before = fs::read(&database).unwrap();

    let rule = "Keep release notes in sentence case.";
    f.turn(rule);
    f.answer(json!({"op":"add","title":"Release notes","body":rule,"receipt":rule}));
    f.hook();
    f.wait_seen();

    assert_eq!(f.events()[0]["op"], "add");
    assert_eq!(fs::read(&database).unwrap(), before);
    let files: Vec<_> = fs::read_dir(&archive)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files, [database]);
}

#[test]
fn both_session_end_hooks_file_update_and_retire_through_the_model() {
    for provider in ["claude", "codex"] {
        let f = Fixture::new(provider);
        let first = "Keep release notes in sentence case.";
        f.turn(first);
        f.answer(
            json!({"op":"add","title":"Release notes","body":"Use sentence case.","receipt":first}),
        );
        // The model waits for this test to release it, proving the hook and its pipes detach.
        fs::write(f.home.join("hold"), "").unwrap();
        f.hook();
        fs::remove_file(f.home.join("hold")).unwrap();
        f.wait_seen();
        assert_eq!(f.events().len(), 1);
        let id = f.events()[0]["id"].as_str().unwrap().to_owned();
        let notes = f.vault.notes().unwrap();
        assert_eq!(notes.len(), 1);
        let (rel, note) = &notes[0];
        let markdown = f.vault.read(rel).unwrap();
        assert!(
            markdown.contains(first)
                && markdown.contains(SESSION)
                && markdown.contains("2026-01-10")
        );
        assert!(note.scope.as_str().starts_with("repo:"));
        let committed = Command::new("git")
            .args(["show", &format!("HEAD:{rel}")])
            .current_dir(f.vault.root())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(committed.stdout).unwrap(), markdown);
        success(f.learn());
        assert_eq!(
            fs::read_to_string(f.home.join("calls"))
                .unwrap()
                .lines()
                .count(),
            1
        );

        let update = "Use title case for release notes from now on.";
        f.turn(update);
        f.answer(json!({"op":"update","id":id,"title":"Release notes","body":"Use title case.","receipt":update}));
        success(f.learn());
        assert!(f.vault.notes().unwrap()[0].1.body.contains(update));
        let retire = "Stop using the release note casing rule.";
        f.turn(retire);
        f.answer(
            json!({"op":"retire","id":id,"reason":"Owner retired the rule.","receipt":retire}),
        );
        success(f.learn());
        assert_eq!(f.vault.notes().unwrap()[0].1.status, Status::Retired);
        assert_eq!(
            f.events()
                .iter()
                .map(|e| e["op"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["add", "update", "retire"]
        );
        f.wait_seen();

        let old = f.seen();
        f.turn("Please display the latest build output.");
        f.answer(json!({"op":"add","title":"Unknown","body":"Unsupported rule","receipt":"An invented rule"}));
        assert!(!f.learn().status.success());
        assert_eq!(f.seen(), old);
        assert_eq!(f.events().len(), 3);
        f.answer(json!({"op":"none"}));
        success(f.learn());
        f.wait_seen();
    }
}

#[test]
fn pause_keeps_recall_available_and_resume_omits_paused_turns_and_context() {
    let f = Fixture::new("claude");
    let seed = "Keep migration retries idempotent.";
    f.turn(seed);
    f.answer(json!({"op":"add","title":"Migration retries","body":seed,"receipt":seed}));
    success(f.learn());
    f.turn("Keep release tags annotated.");
    for _ in 0..2 {
        success(f.command().arg("pause").output().unwrap());
    }
    let timestamp = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let paused = "Keep the private paused example.";
    f.record(json!({"type":"user","userType":"external","sessionId":SESSION,"timestamp":timestamp,"cwd":f.repo,"message":{"role":"user","content":paused}}));
    f.record(json!({"type":"assistant","sessionId":SESSION,"timestamp":timestamp,"cwd":f.repo,"message":{"role":"assistant","content":paused}}));
    let partial = json!({"type":"user","userType":"external","sessionId":SESSION,"timestamp":timestamp,"cwd":f.repo,"message":{"role":"user","content":paused}}).to_string();
    let (prefix, suffix) = partial.split_at(partial.len() / 2);
    let mut transcript = OpenOptions::new().append(true).open(&f.file).unwrap();
    transcript.write_all(prefix.as_bytes()).unwrap();
    let before = f.seen();
    success(f.learn());
    assert_eq!(f.seen(), before);
    assert_eq!(
        fs::read_to_string(f.home.join("calls"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    let mut hook = f
        .command()
        .args(["hook", "prompt"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(hook.stdin.take().unwrap(), "{}", json!({"session_id":"recall-paused","cwd":f.repo,"prompt":"Describe our migration retries."})).unwrap();
    let output = hook.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Migration retries"));

    for _ in 0..2 {
        success(f.command().arg("resume").output().unwrap());
    }
    writeln!(transcript, "{suffix}").unwrap();
    let after = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let resumed_turn = "Keep signed tags available for audits.";
    f.record(json!({"type":"user","userType":"external","sessionId":SESSION,"timestamp":after,"cwd":f.repo,"message":{"role":"user","content":resumed_turn}}));
    let fake = f.bin.join("claude");
    let original = fs::read_link(&fake).unwrap();
    fs::remove_file(&fake).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::write(&fake, "#!/bin/sh\ncat > \"$LORE_TEST_MODEL_DIR/prompt\"\nexec \"$TEST_PROVIDER\" \"$@\" < \"$LORE_TEST_MODEL_DIR/prompt\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    f.answer(json!({"op":"add","title":"Annotated tags","body":"Keep release tags annotated.","receipt":"Keep release tags annotated."}));
    success(
        f.command()
            .env("TEST_PROVIDER", original)
            .arg("learn")
            .arg(&f.file)
            .output()
            .unwrap(),
    );
    let input = fs::read_to_string(f.home.join("prompt")).unwrap();
    assert!(input.contains("Keep release tags annotated."));
    assert!(input.contains(resumed_turn));
    assert!(!input.contains(paused));
    assert_eq!(f.events().len(), 2);
    f.wait_seen();
}

#[test]
fn a_pause_and_fast_resume_invalidate_an_inflight_provider_result() {
    let f = Fixture::new("claude");
    let text = "Keep release notes concise.";
    f.turn(text);
    f.answer(json!({"op":"add","title":"Release notes","body":text,"receipt":text}));
    fs::write(f.home.join("hold"), "").unwrap();
    let child = f
        .command()
        .arg("learn")
        .arg(&f.file)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !f.vault.lore_dir().join("seen.json").exists() {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    success(f.command().arg("pause").output().unwrap());
    success(f.command().arg("resume").output().unwrap());
    fs::remove_file(f.home.join("hold")).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("paused during this batch"));
    assert_eq!(f.seen(), 0);
    assert!(f.events().is_empty());
    success(f.learn());
    assert_eq!(f.events().len(), 1);
}

#[test]
fn session_hooks_sync_committed_notes_without_waiting_for_the_remote() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new("claude");
    let bare = f._root.path().join("private.git");
    success(
        Command::new("git")
            .args(["init", "--bare"])
            .arg(&bare)
            .output()
            .unwrap(),
    );
    let (peer, _) = Vault::init(&f._root.path().join("peer")).unwrap();
    for vault in [&f.vault, &peer] {
        success(
            f.command()
                .arg("sync")
                .arg("--remote")
                .arg(&bare)
                .env("LORE_VAULT_DIR", vault.root())
                .output()
                .unwrap(),
        );
    }

    fn wait_until(ready: impl Fn() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "sync worker did not finish"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    let wrapper = f.bin.join("git");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
for arg do
    if [ "$arg" = merge-tree ]; then
        /usr/bin/git "$@" || { touch "$LORE_TEST_MODEL_DIR/merge-refused"; exit 1; }
        exit 0
    fi
    if [ "$arg" = ls-remote ] && [ -e "$LORE_TEST_MODEL_DIR/hold-remote" ]; then
        touch "$LORE_TEST_MODEL_DIR/remote-started"
        for i in $(seq 1 300); do
            [ -e "$LORE_TEST_MODEL_DIR/hold-remote" ] || break
            sleep 0.05
        done
        [ ! -e "$LORE_TEST_MODEL_DIR/hold-remote" ] || exit 1
    fi
done
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let sentence = "Always use the release label.";
    f.turn(sentence);
    f.answer(json!({"op":"add","title":"Release label","body":sentence,"receipt":sentence}));
    f.hook();
    f.wait_seen();
    let rel = f.vault.notes().unwrap()[0].0.clone();
    wait_until(|| {
        Command::new("git")
            .current_dir(&bare)
            .args(["cat-file", "-e", &format!("HEAD:{rel}")])
            .output()
            .unwrap()
            .status
            .success()
    });

    // Keep the transport blocked until the session-start process has released both pipes.
    let gate = f.home.join("hold-remote");
    fs::write(&gate, "").unwrap();
    let start = || {
        f.command()
            .args(["hook", "session-start"])
            .env("LORE_VAULT_DIR", peer.root())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    success(start());
    wait_until(|| f.home.join("remote-started").exists());
    // Other local writers can proceed while remote I/O is blocked.
    let local = peer.lock().unwrap();
    drop(local);
    fs::remove_file(gate).unwrap();
    wait_until(|| peer.root().join(&rel).is_file());
    assert_eq!(peer.read(&rel).unwrap(), f.vault.read(&rel).unwrap());

    let mut peer_note = peer.notes().unwrap().remove(0).1;
    let mut remote_note = peer_note.clone();
    peer_note.body = "Peer correction.".into();
    remote_note.body = "Remote correction.".into();
    peer.write(&rel, &peer_note).unwrap();
    f.vault.write(&rel, &remote_note).unwrap();
    success(f.command().arg("sync").output().unwrap());
    success(start());
    wait_until(|| f.home.join("merge-refused").exists());
    assert_eq!(peer.read(&rel).unwrap(), peer_note.render());
    assert_eq!(f.vault.read(&rel).unwrap(), remote_note.render());

    // An offline remote leaves the next learned note and its cursor durable.
    fs::rename(&bare, bare.with_extension("offline")).unwrap();
    let other = "Always use a separate changelog.";
    f.turn(other);
    f.answer(json!({"op":"add","title":"Separate changelog","body":other,"receipt":other}));
    success(f.learn());
    assert_eq!(f.events().len(), 2);
    assert_eq!(f.seen(), f.file.metadata().unwrap().len());
    assert_eq!(f.vault.notes().unwrap().len(), 2);
}

#[test]
fn codex_stock_receipt_needs_completion_and_replays_once() {
    let f = Fixture::new("codex");
    let mut rows: Vec<Value> =
        include_str!("../../lore-transcripts/tests/fixtures/codex-0.162.1/aqua.jsonl")
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
    fs::remove_file(&f.file).unwrap();
    rows[0]["payload"]["cwd"] = json!(f.repo);
    f.record(rows[0].clone());
    f.record(rows[1].clone());

    // The same words in a paste-marked completion are ineligible.
    let mut pasted = rows[2].clone();
    pasted["payload"]["id"] = json!("msg_pasted");
    let mut marked = rows[3].clone();
    marked["payload"]["item"]["content"][0]["text_elements"] =
        json!([{"byte_range":{"start":0,"end":16}}]);
    f.record(pasted);
    f.record(marked);
    let quote = "Use aqua stamps.";
    f.answer(json!({"op":"add","title":"Stamp color","body":quote,"receipt":quote}));
    success(f.learn());
    assert!(f.events().is_empty());
    assert!(!f.home.join("calls").exists());

    let old = f.seen();
    f.record(rows[2].clone());
    success(f.learn());
    assert_eq!(f.seen(), old);
    assert!(!f.home.join("calls").exists());
    f.record(rows[3].clone());
    success(f.learn());
    success(f.learn());
    assert_eq!(f.seen(), f.file.metadata().unwrap().len());
    let events = f.events();
    assert_eq!(events.len(), 1);
    let source = &events[0]["receipt_source"];
    assert_eq!(source["record_id"], rows[2]["payload"]["id"]);
    assert_eq!(source["turn_id"], rows[1]["payload"]["turn_id"]);
    assert_eq!(source["line"], 4);
    assert_eq!(source["block"], 0);
    assert_eq!(source["start_byte"], 0);
    assert_eq!(source["end_byte"], quote.len());
    let notes = f.vault.notes().unwrap();
    assert_eq!(notes.len(), 1);
    let markdown = f.vault.read(&notes[0].0).unwrap();
    assert!(markdown.contains(quote));
    assert!(markdown.contains(rows[0]["payload"]["id"].as_str().unwrap()));
    assert_eq!(
        fs::read_to_string(f.home.join("calls"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn undo_recovers_and_suppresses_only_the_selected_source_across_model_operations() {
    let f = Fixture::new("claude");
    let first = "Use sentence case for release notes.";
    let newer = "Use title case for release notes.";
    f.turn(first);
    f.answer(json!({"op":"add","title":"Release notes","body":first,"receipt":first}));
    success(f.learn());
    let original = f.events().remove(0);
    let id = original["id"].as_str().unwrap();
    let before = f.vault.read(&f.vault.notes().unwrap()[0].0).unwrap();
    f.turn(newer);
    f.answer(json!({"op":"update","id":id,"title":"Release notes","body":newer,"receipt":newer}));
    success(f.learn());
    let update = f.events().remove(1);
    let key = update["key"].as_str().unwrap();
    let journal = f.vault.lore_dir().join("log.jsonl");
    let pre_undo = fs::read(&journal).unwrap();
    success(f.command().args(["undo", id]).output().unwrap());
    assert_eq!(
        f.vault.read(&f.vault.notes().unwrap()[0].0).unwrap(),
        before
    );
    let undone = f.events().remove(2);
    assert_eq!(undone["undo_of"], key);
    assert_ne!(undone["key"], key);
    assert_eq!(undone["outcome"], "reverted");
    assert_eq!(undone["receipt_key"], update["receipt_key"]);

    // Recreate the crash boundary between the Git inverse and its log publication.
    fs::write(&journal, pre_undo).unwrap();
    fs::write(
        f.vault.lore_dir().join("undo-event-pending.json"),
        json!({"target":key,"date":undone["date"]}).to_string(),
    )
    .unwrap();
    fs::remove_file(f.vault.lore_dir().join("seen.json")).unwrap();
    f.answer(
        json!({"op":"retire","id":id,"receipt":newer,"reason":"same source, different operation"}),
    );
    success(f.learn());
    assert_eq!(f.events().len(), 3);
    assert_eq!(f.events()[2], undone);
    assert_eq!(f.vault.notes().unwrap()[0].1.status, Status::Active);
    assert!(!f.vault.lore_dir().join("undo-event-pending.json").exists());

    // A fresh owner turn uses the same words, date, repository and session.
    f.turn(newer);
    f.answer(
        json!({"op":"update","id":id,"title":"Revised release notes","body":newer,"receipt":newer}),
    );
    success(f.learn());
    let fresh = f.events().remove(3);
    assert_ne!(fresh["receipt_key"], update["receipt_key"]);
    success(f.command().args(["undo", key]).output().unwrap());
    assert_eq!(f.events().len(), 4);
    assert_eq!(f.vault.notes().unwrap()[0].1.title, "Revised release notes");
    success(f.command().arg("undo").output().unwrap());
    assert_eq!(f.events()[4]["undo_of"], fresh["key"]);
}

#[test]
fn undo_conflict_keeps_owner_bytes_and_suppresses_a_legacy_source() {
    let f = Fixture::new("claude");
    let receipt = "Retain signing instructions for releases.";
    f.turn(receipt);
    f.answer(json!({"op":"add","title":"Signing instructions","body":receipt,"receipt":receipt}));
    success(f.learn());
    let mut legacy = f.events().remove(0);
    for field in ["receipt_source", "receipt_key", "receipt_version"] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    fs::write(f.vault.lore_dir().join("log.jsonl"), format!("{legacy}\n")).unwrap();
    let (rel, _) = f.vault.notes().unwrap().remove(0);
    let edited = format!("{}\nOwner edit.\n", f.vault.read(&rel).unwrap());
    fs::write(f.vault.root().join(&rel), &edited).unwrap();
    let id = legacy["id"].as_str().unwrap();
    for _ in 0..2 {
        let out = f.command().args(["undo", "--json", id]).output().unwrap();
        assert_eq!(out.status.code(), Some(7));
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(row["undo_of"], legacy["key"]);
        assert_eq!(row["outcome"], "conflict");
        assert!(row["commit"].is_null());
        assert_eq!(f.vault.read(&rel).unwrap(), edited);
    }
    fs::remove_file(f.vault.lore_dir().join("seen.json")).unwrap();
    f.answer(json!({"op":"retire","id":id,"reason":"Same source","receipt":receipt}));
    success(f.learn());
    assert_eq!(f.events().len(), 2);
    assert_eq!(f.vault.read(&rel).unwrap(), edited);
}

#[test]
fn catch_up_rewrites_verified_history_once_and_preserves_declines_and_owner_edits() {
    const TITLE: &str = "Rollback checks";
    const LATEST: &str = "Run rollback tests before tagging a stable release.";
    const MARKER: &str = "\n\n## Learner receipts\n";
    for case in [
        "rewrite",
        "superseded",
        "decline",
        "fabricated",
        "owner-edit",
        "active-qualifier",
        "sibling-undo",
    ] {
        let f = Fixture::new("claude");
        for dir in ["claude/projects", "codex/sessions"] {
            fs::create_dir_all(f.home.join(dir)).unwrap();
        }
        let first = "Run rollback tests.";
        f.turn(first);
        f.answer(json!({"op":"add","title":TITLE,"body":first,"receipt":first}));
        success(f.learn());
        let (path, initial) = f.vault.notes().unwrap().remove(0);
        let sibling = (case == "sibling-undo").then(|| {
            let quote = "Track rollback alerts on the dashboard.";
            f.turn(quote);
            f.answer(json!({"op":"add","title":"Dashboard alerts","body":quote,"receipt":quote}));
            success(f.learn());
            f.events()[1]["id"].clone()
        });
        let update = |body: &str, receipt: &str| {
            json!({"op":"update", "id":initial.id.as_str(),
            "title":TITLE, "body":body, "receipt":receipt})
        };
        let previous = "Run rollback tests before tagging.";
        let verbose = match case {
            "superseded" => format!("Superseded: {previous}\n\n{LATEST}"),
            "active-qualifier" => format!("{LATEST}\n\nOnly on staging."),
            _ => format!("{LATEST}\n\n{LATEST}"),
        };
        for (body, quote) in [(previous.to_string(), previous), (verbose.clone(), LATEST)] {
            f.turn(quote);
            if sibling.is_some() && quote == LATEST {
                let retire = json!({"op":"retire","id":sibling,"reason":"Replaced old guidance","receipt":quote});
                fs::write(
                    f.home.join("answer"),
                    json!([update(&body, quote), retire]).to_string(),
                )
                .unwrap();
            } else if case == "rewrite" && quote == previous {
                // An add corroborating this exact note retains an add operation key.
                f.answer(json!({"op":"add","title":TITLE,"body":first,"receipt":quote}));
            } else {
                f.answer(update(&body, quote));
            }
            success(f.learn());
        }
        let seed_count = if sibling.is_some() { 5 } else { 3 };
        assert_eq!(f.events().len(), seed_count);
        let file = f.vault.root().join(path);
        if case == "owner-edit" {
            let mut content = fs::read_to_string(&file).unwrap();
            content.push_str("\nKeep my addition.\n");
            fs::write(&file, content).unwrap();
        }
        let before = fs::read_to_string(&file).unwrap();
        let seen = fs::read(f.vault.lore_dir().join("seen.json")).unwrap();
        f.answer(match case {
            "decline" => json!({"op":"none"}),
            "fabricated" => update("Always publish to production.", LATEST),
            _ => update(LATEST, LATEST),
        });
        let mut undo_key = String::new();
        if let Some(ref sibling_id) = sibling {
            let events = f.events();
            assert_eq!(events[3]["receipt_key"], events[4]["receipt_key"]);
            assert_eq!(events[4]["id"], *sibling_id);
            undo_key = events[4]["key"].as_str().unwrap().into();
        }
        let catch_up = |limit: &str| {
            f.command()
                .args(["learn", "--catch-up"])
                .env("LORE_CONSOLIDATE_DAILY_LIMIT", limit)
                .env("LORE_TEST_EXE", env!("CARGO_BIN_EXE_lorectl"))
                .env("LORE_TEST_UNDO", &undo_key)
                .output()
                .unwrap()
        };
        if case == "rewrite" {
            let log = f.vault.lore_dir().join("log.jsonl");
            let original = fs::read(&log).unwrap();
            for (key, bad) in [
                ("receipt_source", json!({})),
                ("receipt_key", json!("wrong")),
                ("key", json!("wrong")),
            ] {
                let mut events = f.events();
                events[1][key] = bad;
                let text: String = events.iter().map(|event| format!("{event}\n")).collect();
                fs::write(&log, text).unwrap();
                success(catch_up("0"));
                assert_eq!(fs::read_to_string(&file).unwrap(), before);
                assert_eq!(f.events().len(), 3);
                fs::remove_file(f.vault.lore_dir().join("consolidation.json")).unwrap();
                fs::write(&log, &original).unwrap();
            }
        }
        let eligible = !matches!(case, "owner-edit" | "active-qualifier");
        if eligible {
            let denied = catch_up("0");
            assert!(!denied.status.success());
            assert!(String::from_utf8_lossy(&denied.stderr).contains("daily provider limit"));
        }
        success(catch_up("1"));
        let state = f.vault.lore_dir().join("consolidation.json");
        // Force another due pass against the same vault and note version.
        let mut schedule: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        schedule["completed_at"] = Value::Null;
        fs::write(&state, schedule.to_string()).unwrap();
        success(catch_up("1"));
        let count = fs::read_to_string(f.home.join("calls"))
            .unwrap()
            .lines()
            .count();
        assert_eq!(
            count,
            3 + usize::from(sibling.is_some()) + usize::from(eligible),
            "{case}"
        );
        let after = fs::read_to_string(&file).unwrap();
        if matches!(case, "rewrite" | "superseded") {
            assert_eq!(
                after,
                before.replacen(
                    &format!("{verbose}{MARKER}"),
                    &format!("{LATEST}{MARKER}"),
                    1
                )
            );
            let events = f.events();
            assert_eq!(events.len(), 4);
            assert_eq!(events[3]["op"], "update");
            assert_eq!(events[3]["agent"], "consolidation");
            success(f.command().args(["log", "--json"]).output().unwrap());
            success(
                f.command()
                    .args(["undo", initial.id.as_str()])
                    .output()
                    .unwrap(),
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), before);
            assert_eq!(events[3]["parent_key"], events[2]["key"]);
        } else {
            assert_eq!(before, after);
            let events = f.events();
            assert_eq!(events.len(), seed_count + usize::from(sibling.is_some()));
            if sibling.is_some() {
                assert_eq!(events[5]["undo_of"], undo_key);
                assert_eq!(events[5]["outcome"], "reverted");
            }
        }
        // Initial catch-up may initialize discovery metadata. The learner charge is independent.
        let original: Value = serde_json::from_slice(&seen).unwrap();
        let current: Value =
            serde_json::from_slice(&fs::read(f.vault.lore_dir().join("seen.json")).unwrap())
                .unwrap();
        assert_eq!(current["calls"], original["calls"]);
    }
}
