//! Exercise the native readers through the installed command without an archive.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};

const NATIVE: &str = "01a1a371-ecbd-7873-9451-a0afb83c99a1";
const RULE: &str =
    "No, always format headings in our documentation and examples using sentence case.";

fn extract(home: &Path, files: &[&Path]) -> Vec<Value> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lore-replay"));
    cmd.arg("cases")
        .env_clear()
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CODEX_HOME", home.join("codex"))
        .env("LORE_ARCHIVE_DIR", home.join("absent"));
    for f in files {
        cmd.arg("--transcript").arg(f);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!home.join("absent").exists());
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn write(path: &Path, rows: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        rows.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
}

#[test]
fn claude_native_case_retains_archived_fixture_coordinates() {
    let tmp = tempfile::tempdir().unwrap();
    let native_file = tmp
        .path()
        .join(format!("claude/projects/style/{NATIVE}.jsonl"));
    let row = |role: &str, second: u8, content: Value| json!({"type":role,"userType":"external","sessionId":NATIVE,"timestamp":format!("2026-01-01T00:00:{second:02}Z"),"message":{"role":role,"content":content}});
    write(
        &native_file,
        &[
            row("user", 0, json!("Edit the style guide.")),
            row(
                "assistant",
                1,
                json!([{"type":"text","text":"I used capitals."}]),
            ),
            row("user", 2, json!(RULE)),
        ],
    );
    let found = extract(tmp.path(), &[]);
    assert_eq!(found, extract(tmp.path(), &[&native_file, &native_file]));
    assert_eq!(found.len(), 1);
    let case = &found[0];
    // The v1 archive-backed command produced this ID and these replay coordinates.
    assert_eq!(case["id"], "s_17967b44b60306e1:2");
    assert_eq!(case["prompt_line"], 0);
    assert_eq!(case["prompt_ms"], 1_767_225_600_000_i64);
    assert_eq!(case["correction_line"], 2);
    assert_eq!(case["correction_ms"], 1_767_225_602_000_i64);
    assert_eq!(case["prompt"], "Edit the style guide.");
    assert_eq!(
        case["actions"],
        json!([{"kind":"text","text":"I used capitals."}])
    );
    assert_eq!(case["correction"], RULE);
    assert_eq!(
        case["correction_span"],
        json!({"block":0,"start":0,"end":RULE.len()})
    );
}

#[test]
fn codex_keeps_attributed_blocks_and_uses_the_prompt_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join(format!(
        "codex/sessions/2026/01/01/rollout-2026-01-01T00-00-00-{NATIVE}.jsonl"
    ));
    let item = |sec: u8, payload: Value| json!({"type":"response_item","timestamp":format!("2026-01-01T00:00:{sec:02}Z"),"payload":payload});
    let input = |sec, text| {
        item(
            sec,
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}],"internal_chat_message_metadata_passthrough":{"content_item_metadata":[{"provenance":{"type":"user"}}]}}),
        )
    };
    let mut rows = vec![
        json!({"type":"session_meta","payload":{"id":NATIVE,"source":"cli","cwd":"/original","git":{"branch":"topic"}}}),
        json!({"type":"turn_context","payload":{"turn_id":"t1","model":"fixture-model","cwd":"/checkout"}}),
        input(1, "Edit the guide."),
        item(
            2,
            json!({"type":"function_call","name":"edit","arguments":"{}"}),
        ),
        input(3, RULE),
    ];
    rows[4]["payload"]["content"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"type":"input_text","text":"Injected text."}));
    rows[4]["payload"]["internal_chat_message_metadata_passthrough"]["content_item_metadata"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"provenance":{"type":"injected"}}));
    write(&file, &rows);
    let cases = extract(tmp.path(), &[]);
    assert_eq!(cases.len(), 1);
    let case = &cases[0];
    assert_eq!(case["native"], NATIVE);
    assert_eq!(case["agent"], "codex");
    assert_eq!(case["prompt_line"], 2);
    assert_eq!(case["cwd"], "/checkout");
    assert_eq!(case["branch"], "topic");
    assert_eq!(case["model"], "fixture-model");
    assert_eq!(case["actions"][0]["name"], "edit");
    assert_eq!(case["correction"], RULE);
    assert_eq!(
        case["correction_span"],
        json!({"block":1,"start":0,"end":RULE.len()})
    );
    rows.push(item(
        4,
        json!({"type":"function_call","name":"edit","arguments":"{}"}),
    ));
    rows.push(input(5, "Thanks, that works."));
    write(&file, &rows);
    assert_eq!(extract(tmp.path(), &[&file]), cases);
    rows[0]["payload"]["thread_source"] = json!("subagent");
    write(&file, &rows);
    assert!(extract(tmp.path(), &[&file]).is_empty());
}
