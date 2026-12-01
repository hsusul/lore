#![allow(clippy::unwrap_used)]

use lore_memory::vault::Vault;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

struct Fixture {
    home: tempfile::TempDir,
    vault: Vault,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        for args in [
            &["init", "-q"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/team/project.git",
            ],
        ] {
            assert!(Command::new("git")
                .current_dir(&repo)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let (vault, _) = Vault::init(&root.join("vault")).unwrap();
        Self { home, vault }
    }

    fn command(&self) -> Command {
        let root = self.home.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_lorectl"));
        command
            .current_dir(root.join("repo"))
            .env("HOME", root)
            .env("LORE_VAULT_DIR", self.vault.root())
            .env("LORE_ARCHIVE_DIR", root.join("archive"))
            .env("CLAUDE_CONFIG_DIR", root.join("claude"));
        command
    }

    fn tool(&self, client: &str, name: &str, arguments: Value, meta: Value) -> Value {
        let mut child = self
            .command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for request in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"clientInfo":{"name":client,"version":"1"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":name,"arguments":arguments,"_meta":meta}}),
        ] {
            writeln!(input, "{request}").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let reply = String::from_utf8(output.stdout).unwrap();
        serde_json::from_str::<Value>(reply.lines().nth(1).unwrap()).unwrap()["result"].clone()
    }

    fn remember(&self, session: &str, title: &str, body: &str) -> Value {
        let repo = self.home.path().join("repo");
        let projects = self.home.path().join("claude/projects/project");
        fs::create_dir_all(&projects).unwrap();
        let transcript = projects.join(format!("{session}.jsonl"));
        let row = json!({"type":"user","sessionId":session,"uuid":session,"userType":"external",
            "timestamp":"2026-01-10T10:30:00Z","cwd":repo,
            "message":{"role":"user","content":QUOTE}});
        fs::write(&transcript, format!("{row}\n")).unwrap();

        let mut hook = self
            .command()
            .args(["hook", "pre-tool"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = hook.stdin.take().unwrap();
        let request = json!({"hook_event_name":"PreToolUse","tool_name":"mcp__lore__remember",
            "session_id":session,"tool_use_id":"toolu_fixture","cwd":repo,"transcript_path":transcript});
        writeln!(input, "{request}").unwrap();
        drop(input);
        assert!(hook.wait().unwrap().success());
        self.tool(
            "claude-code",
            "remember",
            json!({"title": title,"body":body,"receipt":QUOTE}),
            json!({"claudecode/toolUseId":"toolu_fixture"}),
        )
    }

    fn log(&self) -> Vec<Value> {
        fs::read_to_string(self.vault.lore_dir().join("log.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn notes(&self) -> Value {
        let cwd = self.home.path().join("repo");
        let result = self.tool(
            "claude-code",
            "recall_memory",
            json!({"cwd":cwd}),
            Value::Null,
        );
        assert_ne!(result["isError"], true, "{result}");
        result["structuredContent"]["notes"].clone()
    }

    fn forget(&self, note: &Value) -> Value {
        self.tool("claude-code", "forget", json!({"note":note}), Value::Null)
    }
}

const QUOTE: &str = "Use sapphire envelopes.";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn forget_uses_a_recalled_id_and_suppresses_only_the_same_span() {
    let f = Fixture::new();

    let unsupported = f.tool(
        "other",
        "remember",
        json!({"title":"Envelopes","body":QUOTE,"receipt":QUOTE}),
        Value::Null,
    );
    assert_eq!(unsupported["structuredContent"]["code"], "session_unbound");
    assert_eq!(
        f.forget(&json!(" "))["structuredContent"]["code"],
        "invalid_argument"
    );
    assert_eq!(
        f.forget(&json!("unknown"))["structuredContent"]["code"],
        "forget_failed"
    );

    let result = f.remember("first", "Envelope convention", QUOTE);
    assert_eq!(result["structuredContent"]["written"], true, "{result}");
    let id = f.notes()[0]["id"].clone();
    let original = f.log().remove(0);
    assert_eq!(id, original["id"]);
    let undo = f.forget(&id);
    assert_eq!(undo["structuredContent"]["outcome"], "reverted", "{undo}");
    assert_eq!(undo["structuredContent"]["undo_of"], original["key"]);
    assert!(undo["structuredContent"].get("receipt").is_none());
    assert_eq!(f.forget(&original["key"]), undo);
    assert_eq!(f.notes(), json!([]));

    for title in ["Envelope convention", "Changed title"] {
        let replay = f.remember(
            "first",
            title,
            "Even a different body should stay suppressed.",
        );
        assert_eq!(replay["structuredContent"]["written"], false, "{replay}");
    }
    assert_eq!(f.log().len(), 2);

    let fresh = f.remember("second", "Envelope convention", QUOTE);
    assert_eq!(fresh["structuredContent"]["written"], true, "{fresh}");
    let events = f.log();
    assert_eq!(events.len(), 3);
    assert_ne!(events[0]["receipt_key"], events[2]["receipt_key"]);
    assert_eq!(f.notes().as_array().unwrap().len(), 1);
}

#[test]
fn forget_preserves_owner_edits_and_still_suppresses_the_receipt() {
    let f = Fixture::new();
    let result = f.remember("edited", "Envelope convention", QUOTE);
    assert_eq!(result["structuredContent"]["written"], true, "{result}");
    let (path, note) = f.vault.notes().unwrap().remove(0);
    let file = f.vault.root().join(path);
    let before = fs::read_to_string(&file).unwrap();
    let edited = before.replace(QUOTE, "Owner-edited envelope convention.");
    assert_ne!(edited, before);
    fs::write(&file, &edited).unwrap();
    let head = git(f.vault.root(), &["rev-parse", "HEAD"]);
    let undo = f.forget(&json!(note.id.as_str()));
    assert_eq!(undo["structuredContent"]["outcome"], "conflict", "{undo}");
    assert_eq!(fs::read_to_string(file).unwrap(), edited);
    assert_eq!(git(f.vault.root(), &["rev-parse", "HEAD"]), head);
    let replay = f.remember("edited", "Envelope convention", QUOTE);
    assert_eq!(replay["structuredContent"]["written"], false, "{replay}");
    assert_eq!(f.log().len(), 2);
}

#[test]
fn new_remember_syncs_after_the_mcp_response() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let f = Fixture::new();
    let root = f.home.path();
    let remote = root.join("remote.git");
    git(root, &["init", "--bare", remote.to_str().unwrap()]);
    git(
        f.vault.root(),
        &[
            "config",
            "--local",
            "lore.syncRemote",
            remote.to_str().unwrap(),
        ],
    );
    let hook = remote.join("hooks/pre-receive");
    fs::write(
        &hook,
        r#"#!/bin/sh
touch started
n=0
while [ ! -f release ] && [ "$n" -lt 200 ]; do
    sleep .05
    n=$((n + 1))
done
test -f release
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let result = f.remember("synced", "Envelope convention", QUOTE);
    assert_eq!(result["structuredContent"]["written"], true, "{result}");
    let branch = git(f.vault.root(), &["symbolic-ref", "HEAD"]);
    let head = git(f.vault.root(), &["rev-parse", "HEAD"]);
    let wait_for = |check: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !check() {
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "sync worker made no progress"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for(&|| remote.join("started").exists());
    assert_eq!(git(&remote, &["for-each-ref", &branch]), "");
    fs::write(remote.join("release"), "").unwrap();
    wait_for(&|| {
        git(
            &remote,
            &["for-each-ref", "--format=%(objectname)", &branch],
        ) == head
    });
}
