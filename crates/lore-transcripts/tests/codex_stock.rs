#![allow(clippy::unwrap_used)]

use lore_transcripts::{owner_blocks, Agent};
use serde_json::{json, Value};

const AQUA: &str = include_str!("fixtures/codex-0.162.1/aqua.jsonl");
const LIME: &str = include_str!("fixtures/codex-0.162.1/lime.jsonl");

fn records(fixture: &str) -> Vec<Value> {
    fixture
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

#[test]
fn stock_submissions_preserve_the_original_block_and_byte_span() {
    for (fixture, quote) in [(AQUA, "aqua stamps"), (LIME, "lime stamps")] {
        let rows = records(fixture);
        let blocks = owner_blocks(Agent::Codex, &rows);
        let [b] = blocks.as_slice() else {
            panic!("expected one owner block: {blocks:?}")
        };
        assert_eq!((b.line, b.block), (2, 0));
        assert_eq!(b.turn_id, rows[1]["payload"]["turn_id"].as_str());
        assert_eq!(b.record_id, rows[2]["payload"]["id"].as_str());
        assert_eq!(
            b.text,
            rows[2]["payload"]["content"][0]["text"].as_str().unwrap()
        );
        assert_eq!(b.exact_range(quote), Some(4..15));
    }
}

#[test]
fn stock_kinds_need_an_unambiguous_plain_owner_submission() {
    let rows = records(AQUA);
    for (index, pointer, value) in [
        (3, "/payload/thread_id", json!("copied-thread")),
        (3, "/payload/turn_id", json!("different-turn")),
        (3, "/payload/item/type", json!("AgentMessage")),
        (3, "/payload/item/content/0/text", json!("different text")),
        (
            3,
            "/payload/item/content/0/text_elements",
            json!([{"byte_range":{"start":0,"end":3}}]),
        ),
        (2, "/payload/role", json!("assistant")),
        (
            2,
            "/payload/internal_chat_message_metadata_passthrough/turn_id",
            Value::Null,
        ),
        (
            2,
            "/payload/internal_chat_message_metadata_passthrough/content_item_kinds",
            json!(["user.heartbeat"]),
        ),
        (
            2,
            "/payload/content",
            json!([{"type":"input_text","text":"Use "},{"type":"input_text","text":"aqua stamps."}]),
        ),
        (
            3,
            "/payload",
            json!({"type":"user_message","message":"Use aqua stamps."}),
        ),
    ] {
        let mut bad = rows.clone();
        *bad[index].pointer_mut(pointer).unwrap() = value;
        assert!(owner_blocks(Agent::Codex, &bad).is_empty(), "{pointer}");
    }
    let mut explicit = rows.clone();
    explicit[2]["payload"]["internal_chat_message_metadata_passthrough"]["content_item_metadata"] =
        json!([{"provenance":{"type":"tool"}}]);
    assert!(owner_blocks(Agent::Codex, &explicit).is_empty());
    assert!(owner_blocks(Agent::Codex, &rows[..3]).is_empty());

    let mut quoted = rows;
    let text = "The template says: “Use aqua stamps.”";
    quoted[2]["payload"]["content"][0]["text"] = json!(text);
    quoted[3]["payload"]["item"]["content"][0]["text"] = json!(text);
    let blocks = owner_blocks(Agent::Codex, &quoted);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].exact_range("Use aqua stamps."), None);
}
