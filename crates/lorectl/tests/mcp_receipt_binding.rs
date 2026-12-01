#![allow(clippy::unwrap_used)]

use lore_memory::vault::Vault;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

struct Host(tempfile::TempDir);

impl Host {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        fs::create_dir(&repo).unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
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
        Vault::init(&root.path().join("vault")).unwrap();
        Self(root)
    }

    fn run(&self, args: &[&str], messages: &[Value]) -> Vec<Value> {
        let root = self.0.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_lorectl"))
            .args(args)
            .current_dir(root.join("repo"))
            .env("HOME", root)
            .env("LORE_VAULT_DIR", root.join("vault"))
            .env("LORE_ARCHIVE_DIR", root.join("archive"))
            .env("CLAUDE_CONFIG_DIR", root.join("claude"))
            .env("CODEX_HOME", root.join("codex"))
            .env_remove("CODEX_SQLITE_HOME")
            .env("CLAUDE_CODE_SESSION_ID", "stale")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for message in messages {
            writeln!(input, "{message}").unwrap();
        }
        drop(input);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn remember(&self, client: &str, meta: Value, quote: &str) -> Value {
        self.run(&["mcp"], &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":client,"version":"1"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"remember","_meta":meta,
            "arguments":{"title":"Stamp protocol", "body":quote, "receipt":quote, "session_id":"sibling","cwd":"/untrusted"}}})
        ])[1]["result"].clone()
    }

    fn hook(&self, tool: &str, id: &str, session: &str, file: &Path) {
        assert!(self.run(&["hook", "pre-tool"], &[json!({"hook_event_name":"PreToolUse","tool_name":tool,
            "session_id":session,"tool_use_id":id,"transcript_path":file,"cwd":self.0.path().join("repo")})]).is_empty());
    }
}

const DATE: &str = "2026-01-10T10:30:00Z";

#[test]
fn claude_joins_the_current_hook_even_after_the_servers_session_changes() {
    let f = Host::new();
    let root = f.0.path();
    let projects = root.join("claude/projects/project");
    fs::create_dir_all(&projects).unwrap();
    for (sid, quote) in [
        ("current", "Use aqua stamps."),
        ("sibling", "Use lime stamps."),
    ] {
        let row = json!({"type":"user","sessionId":sid,"userType":"external","entrypoint":"cli",
            "uuid":sid,"timestamp":DATE,"cwd":root.join("repo"),"message":{"role":"user","content":quote}});
        fs::write(projects.join(format!("{sid}.jsonl")), format!("{row}\n")).unwrap();
    }
    let current = projects.join("current.jsonl");
    let meta = json!({"claudecode/toolUseId":"toolu_current"});
    for (tool, quote, success) in [
        ("mcp__other__remember", "Use aqua stamps.", false),
        ("mcp__lore__remember", "Use lime stamps.", false),
        ("mcp__plugin_lore_lore__remember", "Use aqua stamps.", true),
    ] {
        f.hook(tool, "toolu_current", "current", &current);
        let result = f.remember("claude-code", meta.clone(), quote);
        assert_eq!(
            result["structuredContent"]["written"] == true,
            success,
            "{result}"
        );
        if !success {
            assert_eq!(result["isError"], true);
        }
    }
    assert_eq!(
        f.remember("claude-code", meta, "Use aqua stamps.")["structuredContent"]["code"],
        "session_unbound"
    );
}

#[test]
fn codex_checks_index_and_rollout_identities_before_filing() {
    let f = Host::new();
    let root = f.0.path();
    let sessions = root.join("codex/sessions/2026/01/10");
    fs::create_dir_all(&sessions).unwrap();
    let path = sessions.join("rollout-rotated.jsonl");
    let quote = "Use copper stamps.";
    let rows = [
        json!({"type":"session_meta","payload":{"id":"thread","session_id":"rotation","source":"cli","cwd":root.join("repo")}}),
        json!({"type":"turn_context","payload":{"turn_id":"t1","cwd":root.join("repo")}}),
        json!({"type":"response_item","timestamp":DATE,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":quote}],"internal_chat_message_metadata_passthrough":{"content_item_kinds":["user.text"],"turn_id":"t1"}}}),
        json!({"type":"event_msg","timestamp":DATE,"payload":{"type":"item_completed","thread_id":"thread","turn_id":"t1","item":{"type":"UserMessage","id":"u1","content":[{"type":"text","text":quote,"text_elements":[]}]}}}),
    ];
    fs::write(
        &path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let db = Connection::open(root.join("codex/state_5.sqlite")).unwrap();
    db.execute(
        "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, cwd TEXT)",
        [],
    )
    .unwrap();
    for thread in ["thread", "sibling"] {
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3)",
            [
                thread,
                path.to_str().unwrap(),
                root.join("repo").to_str().unwrap(),
            ],
        )
        .unwrap();
    }
    for meta in [
        json!({}),
        json!({"threadId":"sibling"}),
        json!({"threadId":"thread","sessionId":"stale"}),
        json!({"threadId":"thread"}),
        json!({"claudecode/toolUseId":"toolu_claude"}),
    ] {
        assert_eq!(
            f.remember("codex-mcp-client", meta, quote)["structuredContent"]["code"],
            "session_unbound"
        );
    }
    let meta = json!({"threadId":"thread","sessionId":"rotation"});
    let wrong_repo = root.join("different-repository");
    fs::create_dir(&wrong_repo).unwrap();
    let set_cwd = |cwd: &Path| {
        db.execute(
            "UPDATE threads SET cwd = ?1 WHERE id = 'thread'",
            [cwd.to_str().unwrap()],
        )
        .unwrap();
    };
    set_cwd(&wrong_repo);
    assert_eq!(
        f.remember("codex-mcp-client", meta.clone(), quote)["isError"],
        true
    );
    set_cwd(&root.join("repo"));
    let result = f.remember("codex-mcp-client", meta, quote);
    assert_eq!(result["structuredContent"]["written"], true, "{result}");
}
