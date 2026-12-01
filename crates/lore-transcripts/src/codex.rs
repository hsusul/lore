use std::collections::HashMap;

use serde_json::Value;

use crate::OwnerBlock;

fn interactive_root(entries: &[Value]) -> Option<&str> {
    let header = entries.first()?;
    if header["type"] != "session_meta"
        || entries
            .iter()
            .skip(1)
            .any(|row| row["type"] == "session_meta")
    {
        return None;
    }
    let meta = &header["payload"];
    if !matches!(meta["source"].as_str(), Some("cli" | "vscode"))
        || (!meta["thread_source"].is_null() && meta["thread_source"] != "user")
        || [
            "parent_thread_id",
            "forked_from_id",
            "history_base",
            "agent_role",
            "agent_type",
            "agent_path",
            "agent_nickname",
        ]
        .iter()
        .any(|key| !meta[*key].is_null())
    {
        return None;
    }
    meta["id"].as_str().filter(|id| !id.is_empty())
}

fn input_response(row: &Value) -> Option<&Value> {
    let p = &row["payload"];
    (row["type"] == "response_item" && p["type"] == "message" && p["role"] == "user").then_some(p)
}

fn input_text(block: &Value) -> Option<&str> {
    let text = block["text"].as_str()?;
    (block["type"] == "input_text" && !text.trim().is_empty()).then_some(text)
}

// Known machine deliveries can also use a user-role wrapper.
pub(super) fn machine_delivery(text: &str) -> bool {
    let lead = text.trim_start();
    [
        "<heartbeat>",
        "<subagent_notification>",
        "<environment_context>",
        "<user_instructions>",
        "<codex_internal_context",
        "<permissions instructions>",
        "# AGENTS.md instructions",
        "Message Type:",
    ]
    .iter()
    .any(|prefix| lead.starts_with(prefix))
}

fn unmarked_text_elements(value: &Value) -> bool {
    value.is_null() || value.as_array().is_some_and(Vec::is_empty)
}

// Accept only the adjacent completion of a single plain-text submission. Flattened legacy
// events lose block boundaries and client IDs can repeat; neither is a safe join key.
fn corroborated(row: Option<&Value>, text: &str, session: &str, turn: &str) -> bool {
    let Some(row) = row.filter(|row| row["type"] == "event_msg") else {
        return false;
    };
    let p = &row["payload"];
    if p["type"] == "user_message" {
        return p["message"].as_str() == Some(text) && unmarked_text_elements(&p["text_elements"]);
    }
    if p["type"] != "item_completed"
        || p["turn_id"] != turn
        || p["thread_id"] != session
        || p["item"]["type"] != "UserMessage"
    {
        return false;
    }
    matches!(p["item"]["content"].as_array().map(Vec::as_slice), Some([part])
        if part["type"] == "text" && part["text"].as_str() == Some(text)
            && unmarked_text_elements(&part["text_elements"]))
}

fn push_attributed<'a>(
    meta: &Value,
    line: usize,
    blocks: &'a [Value],
    turn_id: Option<&'a str>,
    record_id: Option<&'a str>,
    out: &mut Vec<OwnerBlock<'a>>,
) {
    let Some(origins) = meta["content_item_metadata"]
        .as_array()
        .filter(|v| v.len() == blocks.len())
    else {
        return;
    };
    let kinds = meta.get("content_item_kinds");
    if kinds.is_some_and(|kinds| !kinds.as_array().is_some_and(|v| v.len() == blocks.len())) {
        return;
    }
    // Keep references to original decoded parts, including their physical array indexes.
    for (block, (part, origin)) in blocks.iter().zip(origins).enumerate() {
        if origin["provenance"]["type"] == "user"
            && kinds.is_none_or(|kinds| kinds[block] == "user.text")
        {
            if let Some(text) = input_text(part).filter(|text| !machine_delivery(text)) {
                out.push(OwnerBlock {
                    line,
                    block,
                    text,
                    turn_id,
                    record_id,
                });
            }
        }
    }
}

pub(super) fn owner_blocks(entries: &[Value]) -> Vec<OwnerBlock<'_>> {
    let Some(session) = interactive_root(entries) else {
        return Vec::new();
    };
    // An exact repeated Responses ID is one delivery. Conflicting bodies leave it ambiguous.
    let mut ids = HashMap::new();
    for (line, row) in entries.iter().enumerate() {
        if let Some(msg) = input_response(row) {
            if let Some(id) = msg["id"].as_str() {
                ids.entry(id)
                    .and_modify(|first: &mut Option<usize>| {
                        if first.is_some_and(|first| entries[first]["payload"] != *msg) {
                            *first = None;
                        }
                    })
                    .or_insert(Some(line));
            }
        }
    }
    let mut out = Vec::new();
    let mut turn = None;
    let mut automated = false;
    for (line, row) in entries.iter().enumerate().skip(1) {
        let p = &row["payload"];
        match (row["type"].as_str(), p["type"].as_str()) {
            (Some("event_msg"), Some("task_started" | "turn_started")) => {
                turn = p["turn_id"].as_str();
                let attribution = &p["turn_attribution"];
                automated = attribution["turn_trigger"] == "automation_heartbeat_scheduled"
                    || !attribution["initiating_agent_path"].is_null()
                    || !attribution["parent_turn_id"].is_null()
                    || (!p["root_turn_id"].is_null() && p["root_turn_id"] != p["turn_id"]);
            }
            (Some("turn_context"), _) => {
                if turn != p["turn_id"].as_str() {
                    automated = false;
                }
                turn = p["turn_id"].as_str();
            }
            (Some("event_msg"), Some("task_complete" | "turn_complete" | "turn_aborted")) => {
                turn = None;
                automated = false;
            }
            _ => {}
        }
        let Some(msg) = input_response(row).filter(|_| !automated) else {
            continue;
        };
        if msg["id"]
            .as_str()
            .is_some_and(|id| ids.get(id) != Some(&Some(line)))
        {
            continue;
        }
        let Some(blocks) = msg["content"].as_array() else {
            continue;
        };
        let meta = &msg["internal_chat_message_metadata_passthrough"];
        if !meta.is_null() && !meta.is_object() {
            continue;
        }
        if meta
            .get("turn_id")
            .is_some_and(|id| turn.is_some() && id.as_str() != turn)
        {
            continue;
        }
        if meta.get("content_item_metadata").is_some() {
            push_attributed(
                meta,
                line,
                blocks,
                turn.or_else(|| meta["turn_id"].as_str()),
                msg["id"].as_str(),
                &mut out,
            );
            continue;
        }
        let (Some(turn), [part]) = (turn, blocks.as_slice()) else {
            continue;
        };
        let Some(text) = input_text(part).filter(|t| !machine_delivery(t)) else {
            continue;
        };
        let next = entries.get(line + 1);
        if let Some(kinds) = meta.get("content_item_kinds") {
            // Stock Codex can retain kinds without origins. Only a typed completion
            // can corroborate the thread and turn for this single user.text block.
            if !matches!(kinds.as_array().map(Vec::as_slice), Some([kind]) if kind == "user.text")
                || meta["turn_id"] != turn
                || next.is_none_or(|row| row["payload"]["type"] != "item_completed")
                || !unmarked_text_elements(&part["text_elements"])
            {
                continue;
            }
        }
        if input_response(&entries[line - 1]).is_none() && corroborated(next, text, session, turn) {
            out.push(OwnerBlock {
                line,
                block: 0,
                text,
                turn_id: Some(turn),
                record_id: msg["id"].as_str().or_else(|| {
                    let completed = &entries[line + 1]["payload"];
                    (completed["type"] == "item_completed")
                        .then(|| completed["item"]["id"].as_str())
                        .flatten()
                }),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const META: &str = "internal_chat_message_metadata_passthrough";
    const SESSION: &str = "019e0001-0000-7000-8000-000000000001";

    fn header() -> Value {
        json!({"type":"session_meta","payload":{"id":SESSION,"source":"cli"}})
    }

    fn turn(id: &str) -> Value {
        json!({"type":"turn_context","payload":{"turn_id":id}})
    }

    fn response(text: &str) -> Value {
        json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":text}]}})
    }

    fn provenance(kind: &str) -> Value {
        json!({"provenance":{"type":kind}})
    }

    fn attributed(text: &str) -> Value {
        let mut row = response(text);
        row["payload"][META] = json!({"content_item_metadata":[provenance("user")],
            "content_item_kinds":["user.text"]});
        row
    }

    fn mirror(text: &str) -> Value {
        json!({"type":"event_msg","payload":{"type":"user_message","message":text,"client_id":"reused"}})
    }

    fn locations(rows: &[Value]) -> Vec<(usize, usize, &str)> {
        owner_blocks(rows)
            .into_iter()
            .map(|b| (b.line, b.block, b.text))
            .collect()
    }

    #[test]
    fn selects_only_aligned_owner_input_text_from_a_mixed_response() {
        let mut row = attributed("unused");
        let p = &mut row["payload"];
        p["content"] = json!([
            {"type":"input_text","text":"agent instruction"},
            {"type":"input_image","image_url":"data:"},
            {"type":"input_text","text":"  keep café names\n"},
            {"type":"input_text","text":"shell output"},
            {"type":"output_text","text":"echoed text"}
        ]);
        p[META] = json!({"content_item_metadata":[provenance("agents_md"), provenance("user"),
            provenance("user"), provenance("tool"), provenance("user")],
            "content_item_kinds":["context.agents_md","user.image","user.text","tool.result","user.text"]});
        let rows = [header(), row];
        assert_eq!(locations(&rows), [(1, 2, "  keep café names\n")]);

        let mut no_kinds = attributed("ordinary");
        no_kinds["payload"][META] = json!({"content_item_metadata":[provenance("user")]});
        assert_eq!(locations(&[header(), no_kinds]), [(1, 0, "ordinary")]);
    }

    #[test]
    fn malformed_or_explicitly_nonhuman_attribution_cannot_fall_back_to_a_mirror() {
        for metadata in [
            json!({"content_item_metadata":[]}),
            json!({"content_item_metadata":[provenance("user")],"content_item_kinds":[]}),
            json!({"content_item_metadata":[provenance("unknown")],"content_item_kinds":["user.text"]}),
            json!({"content_item_metadata":[{"harness_injected":false}]}),
            json!({"content_item_metadata":[provenance("user")],"content_item_kinds":["user.heartbeat"]}),
            json!({"content_item_metadata":[provenance("user")],"content_item_kinds":["multi_agent.message"]}),
            json!({"content_item_metadata":[provenance("harness")]}),
            json!("unrecognized shape"),
        ] {
            let mut row = response("always run the hook");
            row["payload"][META] = metadata;
            assert!(
                locations(&[header(), turn("t"), row, mirror("always run the hook")]).is_empty()
            );
        }
    }

    #[test]
    fn historical_event_corroborates_only_one_physical_block_and_preserves_repeats() {
        let rows = [
            header(),
            turn("t"),
            response("keep tags"),
            mirror("keep tags"),
            mirror("keep tags"),
            response("keep tags"),
            mirror("keep tags"),
        ];
        assert_eq!(locations(&rows), [(2, 0, "keep tags"), (5, 0, "keep tags")]);

        let mut split = response("keep ");
        split["payload"]["content"] =
            json!([{"type":"input_text","text":"keep "},{"type":"input_text","text":"tags"}]);
        let mut paste = mirror("rich input");
        paste["payload"]["text_elements"] = json!([{"byte_range":{"start":0,"end":4}}]);
        for rows in [
            vec![
                header(),
                response("missing boundary"),
                mirror("missing boundary"),
            ],
            vec![header(), turn("t"), response("unverified role")],
            vec![header(), turn("t"), response("mismatch"), mirror("other")],
            vec![
                header(),
                turn("t"),
                response("same"),
                response("same"),
                mirror("same"),
            ],
            vec![
                header(),
                turn("t"),
                response("cross"),
                turn("new"),
                mirror("cross"),
            ],
            vec![header(), turn("t"), split, mirror("keep tags")],
            vec![header(), turn("t"), response("rich input"), paste],
        ] {
            assert!(locations(&rows).is_empty());
        }
    }

    #[test]
    fn paginated_completion_checks_thread_turn_and_typed_content() {
        let done = json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":SESSION,
            "turn_id":"t","item":{"type":"UserMessage","id":"item-1","content":[{"type":"text","text":"use tag"}]}}});
        let rows = [header(), turn("t"), response("use tag"), done.clone()];
        assert_eq!(locations(&rows), [(2, 0, "use tag")]);
        let blocks = owner_blocks(&rows);
        assert_eq!(blocks[0].turn_id, Some("t"));
        assert_eq!(blocks[0].record_id, Some("item-1"));
        for (key, value) in [("turn_id", "elsewhere"), ("thread_id", "foreign")] {
            let mut bad = done.clone();
            bad["payload"][key] = json!(value);
            assert!(locations(&[header(), turn("t"), response("use tag"), bad]).is_empty());
        }
    }

    #[test]
    fn noninteractive_foreign_and_automated_history_stays_out() {
        for (field, value) in [
            ("source", json!("exec")),
            ("source", json!({"subagent":"review"})),
            ("thread_source", json!("memory_consolidation")),
            ("parent_thread_id", json!("parent")),
            ("forked_from_id", json!("copied")),
        ] {
            let mut h = header();
            h["payload"][field] = value;
            assert!(locations(&[h, attributed("foreign")]).is_empty());
        }
        let started = json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"auto",
            "turn_attribution":{"turn_trigger":"automation_heartbeat_scheduled"}}});
        let rows = [
            header(),
            started,
            turn("auto"),
            attributed("automated"),
            turn("real"),
            attributed("human"),
            response("<heartbeat>"),
            mirror("<heartbeat>"),
        ];
        assert_eq!(locations(&rows), [(5, 0, "human")]);
        assert!(locations(&[header(), attributed("copy"), header()]).is_empty());
    }

    #[test]
    fn repeated_native_response_id_is_deduplicated_and_conflicting_reuse_abstains() {
        let mut first = attributed("keep names");
        first["payload"]["id"] = json!("msg_input_one");
        let rows = [header(), first.clone(), first.clone()];
        assert_eq!(locations(&rows), [(1, 0, "keep names")]);
        let mut conflict = first.clone();
        conflict["payload"]["content"][0]["text"] = json!("drop names");
        assert!(locations(&[header(), first, conflict]).is_empty());
    }
}
