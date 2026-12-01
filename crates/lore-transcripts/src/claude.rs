use std::collections::HashSet;

use serde_json::Value;

use crate::OwnerBlock;

pub(super) fn owner_blocks(entries: &[Value]) -> Vec<OwnerBlock<'_>> {
    // A resumed file can contain copied history from another session. Without
    // the native file identity we cannot attribute either side of that fork.
    let mut sessions = entries.iter().filter_map(|row| row["sessionId"].as_str());
    let first = sessions.next();
    if sessions.any(|id| Some(id) != first)
        || entries.iter().any(|row| {
            row["entrypoint"]
                .as_str()
                .is_some_and(|entrypoint| entrypoint.starts_with("sdk"))
        })
    {
        return Vec::new();
    }

    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for (line, row) in entries.iter().enumerate() {
        if !ordinary(row) || row.get("userType").is_some_and(|v| v != "external") {
            continue;
        }
        let (content, id, turn_id) = match row["type"].as_str() {
            Some("user") => {
                let message = &row["message"];
                if message["role"] != "user"
                    || !ordinary(message)
                    || !(row["userType"] == "external"
                        || matches!(row["entrypoint"].as_str(), Some("cli" | "claude-desktop")))
                {
                    continue;
                }
                (
                    &message["content"],
                    row["uuid"].as_str(),
                    row["uuid"].as_str(),
                )
            }
            Some("attachment") => {
                let a = &row["attachment"];
                if a["type"] != "queued_command"
                    || a["origin"]["kind"] != "human"
                    || !ordinary(a)
                    || a.get("commandMode").is_some_and(|v| v != "prompt")
                {
                    continue;
                }
                let id = a["delivery_id"]
                    .as_str()
                    .or_else(|| a["source_uuid"].as_str())
                    .or_else(|| row["uuid"].as_str());
                (&a["prompt"], id, a["source_uuid"].as_str())
            }
            _ => continue,
        };
        // An enqueue/remove record has no eligible text. Only a stable native
        // ID can identify a repeated delivery: identical wording is common.
        if id
            .filter(|id| !id.is_empty())
            .is_some_and(|id| !seen.insert(id))
        {
            continue;
        }
        let mut take = |block, text| {
            if plain(text) {
                result.push(OwnerBlock {
                    line,
                    block,
                    text,
                    turn_id,
                    record_id: id,
                });
            }
        };
        if let Some(text) = content.as_str() {
            take(0, text);
        } else if let Some(blocks) = content.as_array() {
            for (block, part) in blocks.iter().enumerate() {
                if part["type"] == "text" && ordinary(part) {
                    if let Some(text) = part["text"].as_str() {
                        take(block, text);
                    }
                }
            }
        }
    }
    result
}

fn ordinary(value: &Value) -> bool {
    [
        "isSidechain",
        "isMeta",
        "isSynthetic",
        "isReplay",
        "isCompactSummary",
        "isVisibleInTranscriptOnly",
    ]
    .iter()
    .all(|key| value.get(*key).is_none_or(|flag| flag == false))
        && [
            "agentId",
            "sourceToolAssistantUUID",
            "toolUseResult",
            "parent_tool_use_id",
        ]
        .iter()
        .all(|key| value.get(*key).is_none_or(Value::is_null))
        && value.get("humanTurn").is_none_or(|flag| flag == true)
        && value
            .get("origin")
            .is_none_or(|origin| origin["kind"] == "human")
}

pub(super) fn plain(text: &str) -> bool {
    // The harness records several synthetic notices as ordinary text.
    let trimmed = text.trim_start();
    !trimmed.is_empty()
        && ![
            "This session is being continued",
            "(Re-invocation of /",
            "Base directory for this skill",
            "[Request interrupted",
            "Another Claude session sent a message",
            "I hit my usage limit while you were working",
            "[Usage limit reached",
            "[Earlier usage-limit notes",
            "[Image #",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
        && !text.contains("<command-")
        && (!text.contains('<') || crate::excerpts::has_unwrapped_text(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(content: Value) -> Value {
        json!({"type":"user", "userType":"external", "message":{"role":"user", "content":content}})
    }

    fn queued(content: Value, id: &str) -> Value {
        json!({"type":"attachment", "attachment":{"type":"queued_command", "prompt":content,
            "origin":{"kind":"human"}, "humanTurn":true, "commandMode":"prompt", "delivery_id":id},
            "rendered":[{"content":"Harness rendering"}], "renderedRole":"system"})
    }

    fn coordinates(rows: &[Value]) -> Vec<(usize, usize, &str)> {
        owner_blocks(rows)
            .into_iter()
            .map(|b| (b.line, b.block, b.text))
            .collect()
    }

    #[test]
    fn queued_source_turn_and_delivery_have_separate_ids() {
        let mut row = queued(json!("Use release tags."), "delivery");
        row["attachment"]["source_uuid"] = json!("owner-turn");
        let rows = [row];
        let blocks = owner_blocks(&rows);
        assert_eq!(blocks[0].turn_id, Some("owner-turn"));
        assert_eq!(blocks[0].record_id, Some("delivery"));
    }

    #[test]
    fn returns_decoded_blocks_with_their_original_coordinates() {
        let human = "  Give café fixtures names.\nKeep this tab:\t ";
        let rows = [
            Value::Null,
            user(json!([
                {"type":"tool_result", "content":[{"type":"text","text":"Tool output"}]},
                {"type":"image", "source":{"text":"Image source"}},
                {"type":"text", "text":human},
                {"type":"text", "text":"<system-reminder>Only harness</system-reminder>"},
                {"type":"text", "text":"Second block"}
            ])),
            user(json!(human)),
        ];
        assert_eq!(
            coordinates(&rows),
            [(1, 2, human), (1, 4, "Second block"), (2, 0, human)]
        );
    }

    #[test]
    fn requires_explicit_owner_and_honors_conflicting_provenance() {
        let bare =
            json!({"type":"user", "message":{"role":"user","content":"Unmarked historical turn"}});
        let mut cases = vec![bare.clone()];
        for (key, value) in [
            ("isSidechain", json!(true)),
            ("isMeta", json!(true)),
            ("isCompactSummary", json!(true)),
            ("isReplay", json!(true)),
            ("isSynthetic", json!(true)),
            ("agentId", json!("a1")),
            ("userType", json!("internal")),
            ("toolUseResult", json!({"stdout":"ok"})),
            ("origin", json!({"kind":"peer"})),
        ] {
            let mut row = user(json!("ignore"));
            row[key] = value;
            cases.push(row);
        }
        let mut assistant = user(json!("ignore"));
        assistant["message"]["role"] = json!("assistant");
        cases.push(assistant);
        let mut cli = bare;
        cli["entrypoint"] = json!("cli");
        cases.push(cli);
        assert_eq!(
            coordinates(&cases),
            [(cases.len() - 1, 0, "Unmarked historical turn")]
        );
    }

    #[test]
    fn queue_mirrors_use_delivery_identity_and_repetitions_survive() {
        let prompt = json!([{"type":"image"}, {"type":"text", "text":"Keep fixture names short"}]);
        let a = queued(prompt.clone(), "d1");
        let b = queued(prompt.clone(), "d2");
        let mut peer = a.clone();
        peer["attachment"]["origin"]["kind"] = json!("coordinator");
        let mut command = a.clone();
        command["attachment"]["commandMode"] = json!("shell");
        let mut contradictory = a.clone();
        contradictory["attachment"]["humanTurn"] = json!(false);
        let rows = [
            json!({"type":"queue-operation", "operation":"enqueue", "content":prompt}),
            peer,
            command,
            contradictory,
            a.clone(),
            a,
            b,
            json!({"type":"queue-operation", "operation":"remove", "content":prompt}),
        ];
        assert_eq!(
            coordinates(&rows),
            [
                (4, 1, "Keep fixture names short"),
                (6, 1, "Keep fixture names short")
            ]
        );
        let minimal = json!({"type":"attachment", "attachment":{"type":"queued_command",
            "origin":{"kind":"human"}, "prompt":"Hello"}});
        assert_eq!(
            coordinates(&[minimal.clone(), minimal]),
            [(0, 0, "Hello"), (1, 0, "Hello")]
        );
    }

    #[test]
    fn preserves_the_owner_correction_after_a_native_paste() {
        let text =
            "<pasted_content id=\"1\">Example only.</pasted_content id=\"1\"> Use café names.";
        let rows = [user(json!(text))];
        let blocks = owner_blocks(&rows);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].exact_range("Example only.").is_none());
        assert_eq!(
            blocks[0].exact_range("Use café names."),
            Some(text.len() - "Use café names.".len()..text.len())
        );
    }

    #[test]
    fn omits_automation_copied_history_and_harness_text() {
        let human = user(json!("Prefer short fixture names"));
        assert!(owner_blocks(&[
            human.clone(),
            json!({"type":"assistant", "entrypoint":"sdk-cli"})
        ])
        .is_empty());
        let mut fork = human;
        fork["sessionId"] = json!("fork");
        assert!(owner_blocks(&[json!({"type":"summary","sessionId":"parent"}), fork]).is_empty());
        for text in [
            "  This session is being continued from a previous conversation",
            "Base directory for this skill: /example",
            "<system-reminder>use something else</system-reminder>",
            "<command-name>review</command-name>",
            "[Request interrupted by user]",
        ] {
            assert!(owner_blocks(&[user(json!(text))]).is_empty());
        }
    }
}
