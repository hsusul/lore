//! Exercise the receipt through the archived miner and the shipped read-only command.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::process::Command;

use lore_core::adapters::claude_code::ClaudeCodeAdapter;
use lore_core::ingest::ingest_file;
use lore_core::paths::ARCHIVE_DB_FILENAME;
use lore_core::storage::{self, blob::BlobStore};
use serde_json::{json, Value};

#[test]
fn cases_prefers_the_complete_owner_quote_over_a_closer_shared_prefix() {
    let home = tempfile::tempdir().unwrap();
    let archive = home.path().join("archive");
    let project = home.path().join("claude/projects/styles");
    fs::create_dir_all(&archive).unwrap();
    fs::create_dir_all(&project).unwrap();
    let native = "01a1a371-ecbd-7873-9451-a0afb83c99a1";
    let file = project.join(format!("{native}.jsonl"));
    let message = |role: &str, ts: &str, content: Value| {
        json!({"type":role, "userType":"external", "sessionId":native, "timestamp":ts,
               "message":{"role":role, "content":content}})
    };
    let prompt = message(
        "user",
        "2026-01-01T00:00:00Z",
        json!("Edit the style guide."),
    );
    let answer = message(
        "assistant",
        "2026-01-01T00:00:01Z",
        json!("I used capitals."),
    );
    let shared = "No, always format headings in our documentation and examples using ";
    let rule = format!("{shared}sentence case.");
    let good = message("user", "2026-01-01T00:00:02Z", json!(rule));
    let jsonl = |rows: &[Value]| rows.iter().map(|r| format!("{r}\n")).collect::<String>();
    fs::write(&file, jsonl(&[prompt.clone(), answer.clone(), good])).unwrap();
    let db = storage::open(&archive.join(ARCHIVE_DB_FILENAME)).unwrap();
    let blobs = BlobStore::open(&archive).unwrap();
    ingest_file(&db, &ClaudeCodeAdapter::new(), &file, &blobs).unwrap();
    drop(db);

    // The archive's timestamp now selects the wrong line if only the prefix is compared.
    let decoy = message(
        "user",
        "2026-01-01T00:00:02Z",
        json!(format!("{shared}title case.")),
    );
    let body = format!("Résumé. {rule}");
    let actual = message(
        "user",
        "2026-01-01T00:00:03Z",
        json!([
            {"type":"image", "source":{}}, {"type":"text", "text":body}
        ]),
    );
    let records = [prompt, answer, decoy, actual];
    fs::write(&file, jsonl(&records)).unwrap();
    let extract = || {
        let output = Command::new(env!("CARGO_BIN_EXE_lore-replay"))
            .args(["cases", "--archive"])
            .arg(&archive)
            .env("HOME", home.path())
            .env("CLAUDE_CONFIG_DIR", home.path().join("claude"))
            .env("CODEX_HOME", home.path().join("codex"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let case = extract();
    assert_eq!(case["correction_line"], 3);
    assert_eq!(case["correction"], body);
    assert_eq!(
        case["correction_span"],
        json!({"block":1, "start":"Résumé. ".len(), "end":body.len()})
    );

    // Reopening the same pathname cannot certify another session's words.
    for id in [Some("replacement"), None] {
        let mut replaced = records.clone();
        for row in &mut replaced {
            match id {
                Some(id) => row["sessionId"] = json!(id),
                None => {
                    row.as_object_mut().unwrap().remove("sessionId");
                }
            }
        }
        fs::write(&file, jsonl(&replaced)).unwrap();
        let fallback = extract();
        assert_eq!(fallback["native"], native);
        assert_eq!(fallback["correction_line"], 2);
        assert!(fallback.get("correction_span").is_none());
    }
    let mut missing_on_receipt = records;
    missing_on_receipt[3]
        .as_object_mut()
        .unwrap()
        .remove("sessionId");
    fs::write(&file, jsonl(&missing_on_receipt)).unwrap();
    assert!(extract().get("correction_span").is_none());
}
