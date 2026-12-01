//! Codex CLI adapter (see `docs/agents/CODEX.md`).
//!
//! Reads rollout JSONL from `~/.codex/sessions/**` and `~/.codex/archived_sessions/`.
//! Each line is `{ type, timestamp, payload }`. A session is a **linear** event
//! log (no message tree). This step handles `session_meta` (optional git),
//! `response_item` message/reasoning (with `encrypted_content` kept opaque and
//! never indexed/exported), turn-context segmentation, and compaction markers.
//! Tool-call pairing and `patch_apply_end` file events follow in later steps.
//! Read-only and tolerant: unknown/partial input degrades to `partial`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::paths::env_dir;

use super::common::{
    bounded, epoch_ms, finish_parse, non_negative_int_field, resolve_file_event_segments,
    resume_session, sanitize_path, str_field, unified_diff_line_counts, ParseEnd, ParseRun,
};
use super::{
    AgentAdapter, AgentId, AgentMetadata, ArchivedSession, Capabilities, Detection, DiscoveryRoots,
    NothingArchived, SessionRef,
};
use crate::model::{
    EventKind, FileChangeKind, FileEventSource, ParseCheckpoint, ParsedAppend, ParsedFileEvent,
    ParsedMessage, ParsedPart, ParsedSegment, ParsedSession, ParsedToolCall, ParsedToolResult,
    PartKind, Role, Tokens,
};

const AGENT_ID: AgentId = AgentId("codex");

/// Read-only adapter for Codex CLI rollout sessions.
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexAdapter;

/// Git identity as recorded in `session_meta` (any field may be absent).
type RecordedGit = (Option<String>, Option<String>, Option<String>);

impl CodexAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    fn default_roots() -> Vec<PathBuf> {
        let base = env_dir("CODEX_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".codex")));
        let Some(base) = base else {
            return Vec::new();
        };
        vec![base.join("sessions"), base.join("archived_sessions")]
    }

    fn effective_roots(roots: &DiscoveryRoots) -> Vec<PathBuf> {
        if roots.roots.is_empty() {
            Self::default_roots()
        } else {
            roots.roots.clone()
        }
    }

    /// Parse rollout content. Separated for deterministic testing.
    #[must_use]
    pub fn parse_str(&self, content: &str, fallback_dedupe: &str) -> ParsedSession {
        self.parse_checkpointed(content, fallback_dedupe).0
    }
}

/// Parse rollout `content` as the lines that follow `from`.
fn parse_from(
    from: &ParseCheckpoint,
    content: &str,
    fallback_dedupe: &str,
    archived: &dyn ArchivedSession,
) -> ParseRun {
    let mut session = resume_session(from, fallback_dedupe);
    let mut cwd = from.cwd.clone();
    let mut model = from.model.clone();
    // Every segment carries the provider. Recorded git reaches only the
    // first segment, which a checkpoint has already emitted.
    let mut provider = from.open_segment.as_ref().and_then(|s| s.provider.clone());
    let mut git: RecordedGit = (None, None, None);
    let mut restates_session = false;
    // (cwd, model) at each emitted message, for segmentation.
    let mut contexts: Vec<(Option<String>, Option<String>)> = Vec::new();
    let mut offset = from.offset;
    let mut seq = from.next_seq;
    // native call_id -> index into session.tool_calls, for result pairing.
    let mut id_map: HashMap<String, usize> = HashMap::new();
    let mut earlier_results = Vec::new();

    for line in content.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len() as i64;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(trimmed) else {
            session.note_partial("unparseable line (possibly truncated)");
            continue;
        };
        let typ = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(epoch_ms);
        if let Some(ts) = ts {
            session.started_at = Some(session.started_at.map_or(ts, |s| s.min(ts)));
            session.ended_at = Some(session.ended_at.map_or(ts, |e| e.max(ts)));
        }
        let payload = obj.get("payload");

        match typ {
            "session_meta" => {
                restates_session = true;
                if let Some(p) = payload {
                    session.native_session_id = str_field(p, "id");
                    session.agent_version = str_field(p, "cli_version");
                    if started_by_a_program(p) {
                        session.automated = true;
                    }
                    provider = str_field(p, "model_provider");
                    if let Some(c) = str_field(p, "cwd") {
                        cwd = Some(c);
                    }
                    git = recorded_git(p);
                }
            }
            "turn_context" => {
                if let Some(p) = payload {
                    if let Some(c) = str_field(p, "cwd") {
                        cwd = Some(c);
                    }
                    if let Some(m) = str_field(p, "model") {
                        model = Some(m);
                    }
                }
            }
            "response_item" => {
                let Some(p) = payload else { continue };
                let kept;
                let p = if carries_passthrough(p) {
                    kept = without_passthrough(p.clone());
                    &kept
                } else {
                    p
                };
                match p.get("type").and_then(Value::as_str).unwrap_or("") {
                    "message" => {
                        let msg = message_item(p, seq, ts, model.clone(), line_start);
                        session.messages.push(msg);
                        contexts.push((cwd.clone(), model.clone()));
                        seq += 1;
                    }
                    "reasoning" => {
                        let msg = reasoning_item(p, seq, ts, model.clone(), line_start);
                        session.messages.push(msg);
                        contexts.push((cwd.clone(), model.clone()));
                        seq += 1;
                    }
                    "function_call" | "custom_tool_call" => {
                        let part = tool_part(PartKind::ToolUse, None, p);
                        session.messages.push(tool_message(
                            Role::Assistant,
                            part,
                            seq,
                            ts,
                            line_start,
                        ));
                        contexts.push((cwd.clone(), model.clone()));
                        register_tool_call(p, seq, &mut session, &mut id_map);
                        seq += 1;
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let output_text = json_text(p.get("output"));
                        let part = tool_part(PartKind::ToolResult, output_text.clone(), p);
                        session
                            .messages
                            .push(tool_message(Role::Tool, part, seq, ts, line_start));
                        contexts.push((cwd.clone(), model.clone()));
                        let paired = attach_tool_output(
                            p,
                            seq,
                            output_text,
                            &mut session,
                            &id_map,
                            archived,
                        );
                        earlier_results.extend(paired);
                        seq += 1;
                    }
                    "agent_message" => {
                        let msg = agent_message(p, seq, ts, model.clone(), line_start);
                        session.messages.push(msg);
                        contexts.push((cwd.clone(), model.clone()));
                        seq += 1;
                    }
                    // tool_search_* / web_search_call are recorded but not yet modeled.
                    // additional_tools lists tool definitions, not conversation.
                    "tool_search_call" | "tool_search_output" | "web_search_call"
                    | "additional_tools" => {}
                    other => {
                        session.note_partial(format!("unknown response_item: {}", bounded(other)));
                    }
                }
            }
            "event_msg" => {
                let Some(p) = payload else { continue };
                // Conversation comes from response_item; most event_msg entries are
                // telemetry. context_compacted leaves a marker; patch_apply_end yields
                // file events attached to the matching tool call by call_id.
                match p.get("type").and_then(Value::as_str).unwrap_or("") {
                    "context_compacted" => {
                        session
                            .messages
                            .push(compaction_marker(None, seq, ts, line_start));
                        contexts.push((cwd.clone(), model.clone()));
                        seq += 1;
                    }
                    "patch_apply_end" => extract_patch_changes(p, ts, &mut session),
                    "token_count" => {
                        if let Some(tokens) = token_totals(p) {
                            session.total_tokens = tokens;
                        }
                    }
                    // Known telemetry that carries no conversation content of
                    // its own (the conversation is reconstructed from
                    // response_item). Intentionally ignored, not flagged
                    // (CODEX.md §3).
                    "task_started"
                    | "user_message"
                    | "agent_message"
                    | "agent_reasoning"
                    | "thread_settings_applied"
                    | "mcp_tool_call_start"
                    | "mcp_tool_call_end"
                    | "web_search_start"
                    | "web_search_end"
                    | "task_complete"
                    | "turn_aborted"
                    // Repeats a finished item (command output, reasoning, a
                    // message) that a response_item already carries.
                    | "item_completed" => {}
                    // A genuinely new event_msg subtype: degrade to a bounded,
                    // content-free note rather than dropping it silently.
                    other => {
                        session.note_partial(format!("unknown event_msg: {}", bounded(other)));
                    }
                }
            }
            "compacted" => {
                let text = payload.and_then(|p| str_field(p, "message"));
                session
                    .messages
                    .push(compaction_marker(text, seq, ts, line_start));
                contexts.push((cwd.clone(), model.clone()));
                seq += 1;
            }
            // Known non-conversation record types.
            // token_usage_record repeats per-response usage; session totals
            // come from event_msg token_count.
            "world_state" | "inter_agent_communication_metadata" | "token_usage_record" => {}
            other => {
                session.note_partial(format!("unknown record type: {}", bounded(other)));
            }
        }
    }

    assign_segments(&mut session, &contexts, from, provider.as_ref(), &git);
    resolve_file_event_segments(&mut session);
    let end = ParseEnd {
        offset,
        next_seq: seq,
        earlier_results,
        cwd,
        model,
        restates_session,
    };
    finish_parse(from, session, end, archived)
}

/// Derive file events from a `patch_apply_end.changes` object (keyed by path).
/// Each value is `{type, content}` (create/write) or `{type, unified_diff,
/// move_path?}` (update/move). Line counts come only from a valid unified diff.
fn extract_patch_changes(p: &Value, ts: Option<i64>, session: &mut ParsedSession) {
    let call_id = str_field(p, "call_id");
    let Some(changes) = p.get("changes").and_then(Value::as_object) else {
        // A patch_apply_end whose `changes` is absent or not an object is
        // malformed; note it rather than silently recording nothing.
        if p.get("changes").is_some() {
            session.note_partial("malformed patch_apply_end changes (not an object)");
        }
        return;
    };
    for (path, change) in changes {
        let typ = change.get("type").and_then(Value::as_str);
        let move_path = change.get("move_path").and_then(Value::as_str);
        let unified_diff = change.get("unified_diff").and_then(Value::as_str);
        let content = change.get("content").and_then(Value::as_str);

        // An unrecognized change value shape still yields a path-only file event
        // (no content is invented), but the parse is flagged partial so the loss
        // of the recorded payload is visible.
        if typ.is_none() && move_path.is_none() && unified_diff.is_none() && content.is_none() {
            session.note_partial("unrecognized patch_apply_end change shape");
        }

        let (change_kind, event_path, old_path) = if let Some(dest) = move_path {
            (
                FileChangeKind::Move,
                sanitize_path(dest),
                Some(sanitize_path(path)),
            )
        } else {
            let kind = match typ {
                Some("add" | "create") => FileChangeKind::Create,
                Some("delete" | "remove") => FileChangeKind::Delete,
                Some("update" | "modify" | "edit") => FileChangeKind::Edit,
                _ if unified_diff.is_some() => FileChangeKind::Edit,
                _ if content.is_some() => FileChangeKind::Write,
                _ => FileChangeKind::Patch,
            };
            (kind, sanitize_path(path), None)
        };

        let (lines_added, lines_removed) = unified_diff
            .and_then(unified_diff_line_counts)
            .map_or((None, None), |(a, r)| (Some(a), Some(r)));

        session.file_events.push(ParsedFileEvent {
            segment_ix: 0,
            tool_native_call_id: call_id.clone(),
            path: event_path,
            change_kind,
            old_path,
            lines_added,
            lines_removed,
            patch_text: unified_diff.or(content).map(str::to_string),
            source: FileEventSource::AgentPatch,
            event_ts: ts,
        });
    }
}

/// Whether a program, not a person, started this session: `codex exec`
/// (`source: "exec"`, originator `codex_exec`) or a subagent thread another
/// agent spawned (`source: {"subagent": ...}`). The TUI, the IDE extensions,
/// and the desktop app record their own sources.
fn started_by_a_program(meta: &Value) -> bool {
    let source = meta.get("source");
    source.and_then(Value::as_str) == Some("exec")
        || source.is_some_and(|s| s.get("subagent").is_some())
        || meta.get("originator").and_then(Value::as_str) == Some("codex_exec")
}

/// Extract the recorded git fields that are actually present (absence is normal).
fn recorded_git(meta: &Value) -> RecordedGit {
    let Some(g) = meta.get("git").filter(|v| v.is_object()) else {
        return (None, None, None);
    };
    (
        str_field(g, "branch"),
        str_field(g, "commit_hash"),
        str_field(g, "repository_url"),
    )
}

/// Read the latest cumulative token totals. Current Codex nests these under
/// `info.total_token_usage`; the flat `info.{input,output}` form is retained as
/// a tolerant legacy fallback because the on-disk format is version-sensitive.
fn token_totals(payload: &Value) -> Option<Tokens> {
    let info = payload.get("info")?;
    let usage = info.get("total_token_usage").unwrap_or(info);
    let input = non_negative_int_field(usage, "input_tokens")
        .or_else(|| non_negative_int_field(usage, "input"));
    let output = non_negative_int_field(usage, "output_tokens")
        .or_else(|| non_negative_int_field(usage, "output"));
    let cache = optional_sum([
        non_negative_int_field(usage, "cached_input_tokens"),
        non_negative_int_field(usage, "cache_write_input_tokens"),
    ]);
    if input.is_none() && output.is_none() && cache.is_none() {
        None
    } else {
        Some(Tokens {
            input,
            output,
            cache,
        })
    }
}

fn optional_sum<const N: usize>(values: [Option<i64>; N]) -> Option<i64> {
    let mut seen = false;
    let total = values.into_iter().fold(0_i64, |sum, value| {
        if value.is_some() {
            seen = true;
        }
        sum.saturating_add(value.unwrap_or(0))
    });
    seen.then_some(total)
}

fn message_item(
    p: &Value,
    seq: i64,
    ts: Option<i64>,
    model: Option<String>,
    offset: i64,
) -> ParsedMessage {
    let parts = text_parts(p.get("content"));
    let role = match p.get("role").and_then(Value::as_str).unwrap_or("") {
        "assistant" => Role::Assistant,
        "system" | "developer" => Role::System,
        "tool" => Role::Tool,
        _ if is_injected_context(&parts) => Role::System,
        _ => Role::User,
    };
    ParsedMessage {
        seq,
        segment_ix: 0,
        native_uuid: None,
        parent_native_uuid: None,
        role,
        event_kind: EventKind::Message,
        is_sidechain: false,
        ts,
        model,
        tokens: Tokens::default(),
        stop_reason: None,
        source_offset: Some(offset),
        metadata_json: None,
        parts,
    }
}

/// How the blocks open that Codex writes into a user-role message on the
/// person's behalf: the repository's instructions, the environment, and the
/// desktop app's page and goal context.
const INJECTED_CONTEXT: &[&str] = &[
    "# AGENTS.md instructions",
    "<environment_context>",
    "<user_instructions>",
    "<external_codex_apps_open_page>",
    "<codex_internal_context",
];

/// Whether a user-role message is only context Codex injected, with nothing
/// the person typed. Such a message is filed as system text, so the person's
/// next turn reads as the reply to the agent's last turn.
fn is_injected_context(parts: &[ParsedPart]) -> bool {
    !parts.is_empty()
        && parts.iter().all(|part| {
            let text = part.text.as_deref().unwrap_or("").trim_start();
            INJECTED_CONTEXT.iter().any(|p| text.starts_with(p))
        })
}

/// A message one Codex agent sent another, such as a subagent's final answer
/// to its parent. It is filed as tool output, not as the person's turn, so it
/// never reads as something the user said. Only its plain text is kept, which
/// names the sender; an encrypted payload has no text.
fn agent_message(
    p: &Value,
    seq: i64,
    ts: Option<i64>,
    model: Option<String>,
    offset: i64,
) -> ParsedMessage {
    ParsedMessage {
        role: Role::Tool,
        ..message_item(p, seq, ts, model, offset)
    }
}

fn reasoning_item(
    p: &Value,
    seq: i64,
    ts: Option<i64>,
    model: Option<String>,
    offset: i64,
) -> ParsedMessage {
    let mut parts = Vec::new();
    let mut ord = 0_i64;
    push_reasoning_text(p.get("summary"), &mut parts, &mut ord);
    push_reasoning_text(p.get("content"), &mut parts, &mut ord);
    // Opaque encrypted reasoning: preserved but never rendered/indexed/exported.
    if let Some(enc) = p.get("encrypted_content").and_then(Value::as_str) {
        parts.push(ParsedPart {
            ordinal: ord,
            kind: PartKind::Opaque,
            text: None,
            content_json: serde_json::to_string(&serde_json::json!({ "encrypted_content": enc }))
                .ok(),
            searchable: false,
            metadata_json: Some(r#"{"opaque":"encrypted_content"}"#.to_string()),
        });
    }
    ParsedMessage {
        seq,
        segment_ix: 0,
        native_uuid: None,
        parent_native_uuid: None,
        role: Role::Assistant,
        event_kind: EventKind::Message,
        is_sidechain: false,
        ts,
        model,
        tokens: Tokens::default(),
        stop_reason: None,
        source_offset: Some(offset),
        metadata_json: None,
        parts,
    }
}

fn compaction_marker(
    text: Option<String>,
    seq: i64,
    ts: Option<i64>,
    offset: i64,
) -> ParsedMessage {
    ParsedMessage {
        seq,
        segment_ix: 0,
        native_uuid: None,
        parent_native_uuid: None,
        role: Role::Meta,
        event_kind: EventKind::Compaction,
        is_sidechain: false,
        ts,
        model: None,
        tokens: Tokens::default(),
        stop_reason: None,
        source_offset: Some(offset),
        metadata_json: None,
        parts: text
            .map(|t| {
                vec![ParsedPart {
                    ordinal: 0,
                    kind: PartKind::Summary,
                    text: Some(t),
                    content_json: None,
                    searchable: true,
                    metadata_json: None,
                }]
            })
            .unwrap_or_default(),
    }
}

/// Convert a Codex message `content` (string or array of `{text}` blocks) into
/// ordered text parts.
fn text_parts(content: Option<&Value>) -> Vec<ParsedPart> {
    let Some(content) = content else {
        return Vec::new();
    };
    if let Some(s) = content.as_str() {
        return vec![ParsedPart {
            ordinal: 0,
            kind: PartKind::Text,
            text: Some(s.to_string()),
            content_json: None,
            searchable: true,
            metadata_json: None,
        }];
    }
    let Some(arr) = content.as_array() else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        let text = block
            .as_str()
            .or_else(|| block.get("text").and_then(Value::as_str));
        if let Some(t) = text {
            parts.push(ParsedPart {
                ordinal: parts.len() as i64,
                kind: PartKind::Text,
                text: Some(t.to_string()),
                content_json: None,
                searchable: true,
                metadata_json: None,
            });
        }
    }
    parts
}

/// Reasoning `content`/`summary` may be a string or array of `{text}` blocks;
/// each becomes a non-searchable thinking part.
fn push_reasoning_text(value: Option<&Value>, parts: &mut Vec<ParsedPart>, ord: &mut i64) {
    let Some(value) = value else { return };
    let mut push = |text: &str| {
        parts.push(ParsedPart {
            ordinal: *ord,
            kind: PartKind::Thinking,
            text: Some(text.to_string()),
            content_json: None,
            searchable: false,
            metadata_json: None,
        });
        *ord += 1;
    };
    if let Some(s) = value.as_str() {
        push(s);
    } else if let Some(arr) = value.as_array() {
        for block in arr {
            if let Some(s) = block.as_str() {
                push(s);
            } else if let Some(t) = block.get("text").and_then(Value::as_str) {
                push(t);
            }
        }
    }
}

/// Group consecutive messages by (cwd, model), continuing the segment `from`
/// left open. Recorded git attaches to the first segment only (it is stamped
/// once at session start), and provider to all.
fn assign_segments(
    session: &mut ParsedSession,
    contexts: &[(Option<String>, Option<String>)],
    from: &ParseCheckpoint,
    provider: Option<&String>,
    git: &RecordedGit,
) {
    session.segments = from.open_segment.iter().cloned().collect();
    let base = from.segment_count.saturating_sub(session.segments.len());
    let mut current = from
        .open_segment
        .as_ref()
        .map(|s| (s.cwd.clone(), s.model.clone()));
    for (i, ctx) in contexts.iter().enumerate() {
        let seq = session.messages[i].seq;
        if current.as_ref() != Some(ctx) {
            let first = session.segments.is_empty();
            session.segments.push(ParsedSegment {
                seq_start: seq,
                seq_end: seq,
                cwd: ctx.0.clone(),
                model: ctx.1.clone(),
                provider: provider.cloned(),
                git_branch: if first { git.0.clone() } else { None },
                git_commit_sha: if first { git.1.clone() } else { None },
                git_remote_url: if first { git.2.clone() } else { None },
            });
            current = Some(ctx.clone());
        }
        session.messages[i].segment_ix = base + session.segments.len() - 1;
        if let Some(last) = session.segments.last_mut() {
            last.seq_end = seq;
        }
    }
}

/// Build a single-part message wrapping a tool invocation or result.
fn tool_message(
    role: Role,
    part: ParsedPart,
    seq: i64,
    ts: Option<i64>,
    offset: i64,
) -> ParsedMessage {
    ParsedMessage {
        seq,
        segment_ix: 0,
        native_uuid: None,
        parent_native_uuid: None,
        role,
        event_kind: EventKind::Message,
        is_sidechain: false,
        ts,
        model: None,
        tokens: Tokens::default(),
        stop_reason: None,
        source_offset: Some(offset),
        metadata_json: None,
        parts: vec![part],
    }
}

/// Internal metadata Codex attaches to response items, often large, that
/// nothing in Lore reads. It is dropped before a payload is stored.
const PASSTHROUGH: &str = "internal_chat_message_metadata_passthrough";

fn carries_passthrough(v: &Value) -> bool {
    match v {
        Value::Object(map) => {
            map.contains_key(PASSTHROUGH) || map.values().any(carries_passthrough)
        }
        Value::Array(items) => items.iter().any(carries_passthrough),
        _ => false,
    }
}

fn without_passthrough(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(k, _)| k != PASSTHROUGH)
                .map(|(k, v)| (k, without_passthrough(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(without_passthrough).collect()),
        other => other,
    }
}

/// A tool_use/tool_result part preserving the raw payload as JSON content.
fn tool_part(kind: PartKind, text: Option<String>, payload: &Value) -> ParsedPart {
    ParsedPart {
        ordinal: 0,
        kind,
        text,
        content_json: serde_json::to_string(payload).ok(),
        searchable: matches!(kind, PartKind::ToolResult),
        metadata_json: None,
    }
}

/// Register a function/custom tool call, keyed by `call_id`.
fn register_tool_call(
    p: &Value,
    seq: i64,
    session: &mut ParsedSession,
    id_map: &mut HashMap<String, usize>,
) {
    let Some(call_id) = str_field(p, "call_id") else {
        session.note_partial("tool call without call_id");
        return;
    };
    let name = str_field(p, "name").unwrap_or_default();
    // function_call uses "arguments" (a JSON string); custom_tool_call uses "input".
    let input_json = json_text(p.get("arguments").or_else(|| p.get("input")));
    let idx = session.tool_calls.len();
    session.tool_calls.push(ParsedToolCall {
        native_call_id: call_id.clone(),
        name,
        call_ref: (seq, 0),
        result_ref: None,
        input_json,
        output_text: None,
        is_error: None,
        duration_ms: None,
    });
    id_map.insert(call_id, idx);
}

/// Attach a tool output to its call by `call_id`. A call parsed before this run
/// gets the output back as a result for the caller to record.
fn attach_tool_output(
    p: &Value,
    seq: i64,
    output_text: Option<String>,
    session: &mut ParsedSession,
    id_map: &HashMap<String, usize>,
    archived: &dyn ArchivedSession,
) -> Option<ParsedToolResult> {
    let Some(call_id) = str_field(p, "call_id") else {
        session.note_partial("tool output without call_id");
        return None;
    };
    let call = id_map.get(&call_id).copied();
    if call.is_none() && !archived.has_tool_call(&call_id) {
        session.note_partial("tool output without matching call");
        return None;
    }
    let is_error = str_field(p, "status")
        .as_deref()
        .map(|s| !matches!(s, "completed" | "success" | "ok"))
        .or_else(|| p.get("is_error").and_then(Value::as_bool))
        .or_else(|| p.get("exit_code").and_then(Value::as_i64).map(|c| c != 0))
        .or_else(|| {
            p.get("error").and_then(|v| {
                if v.is_null() {
                    None
                } else if let Some(b) = v.as_bool() {
                    Some(b)
                } else {
                    Some(true)
                }
            })
        })
        .or_else(|| exit_code_failed(p.get("output")?));
    let Some(idx) = call else {
        return Some(ParsedToolResult {
            native_call_id: call_id,
            result_ref: (seq, 0),
            output_text,
            is_error,
        });
    };
    let tc = &mut session.tool_calls[idx];
    tc.result_ref = Some((seq, 0));
    tc.output_text = output_text;
    tc.is_error = is_error;
    None
}

/// How many lines a Codex exec header can take before its `Output:` line.
const EXEC_HEADER_LINES: usize = 8;

/// Whether the exit code Codex wrote into a tool output's text is nonzero.
/// `None` when the text carries no exit code.
///
/// Codex (codex-rs) does not mark a failed command anywhere but the text the
/// model reads. Shell and `apply_patch` results start with an `Exit code: N`
/// line; `exec_command` results carry `Process exited with code N` in a header
/// that ends with an `Output:` line, and no exit code while the process runs.
/// `exec` scripts start with `Script failed` when the script itself failed;
/// `Script completed` says nothing about the commands the script ran, so it
/// stays `None`. Older releases wrote a JSON object with `metadata.exit_code` instead. Only
/// the header is read, so a command that prints `Exit code: 1` is not taken
/// for its own result.
fn exit_code_failed(output: &Value) -> Option<bool> {
    let text = match output {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    if let Ok(Value::Object(json)) = serde_json::from_str::<Value>(&text) {
        let code = json.get("metadata")?.get("exit_code")?.as_i64()?;
        return Some(code != 0);
    }
    let header: Vec<&str> = text
        .lines()
        .take(EXEC_HEADER_LINES)
        .take_while(|line| *line != "Output:")
        .collect();
    if header.len() == text.lines().take(EXEC_HEADER_LINES).count() {
        return None; // no `Output:` line, so this is not an exec header
    }
    header.iter().find_map(|line| {
        if *line == "Script failed" {
            return Some(true);
        }
        let code = line
            .strip_prefix("Exit code: ")
            .or_else(|| line.strip_prefix("Process exited with code "))?;
        code.trim().parse::<i64>().ok().map(|code| code != 0)
    })
}

/// Extract text from a JSON value that may be a string or a structured object.
fn json_text(v: Option<&Value>) -> Option<String> {
    let v = v?;
    if let Some(s) = v.as_str() {
        Some(s.to_string())
    } else {
        serde_json::to_string(v).ok()
    }
}

impl AgentAdapter for CodexAdapter {
    fn id(&self) -> AgentId {
        AGENT_ID
    }

    fn metadata(&self) -> AgentMetadata {
        AgentMetadata {
            display_name: "Codex",
            format_id: "codex/rollout-jsonl",
            doc_link: "docs/agents/CODEX.md",
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            messages: true,
            thinking: true,
            tool_calls: true,
            file_events: true,
            token_usage: true,
            // Cost estimation (est_cost_usd) is not implemented for any adapter
            // yet; token usage is captured but no priced cost is produced.
            cost: false,
            model_name: true,
            summaries: true,
            git_context: true,
            message_tree: false, // linear
            // `task_complete.duration_ms` is turn latency; per-tool duration is
            // not normalized yet.
            durations: false,
            encrypted_regions: true,
        }
    }

    fn detect_installation(&self, roots: &DiscoveryRoots) -> Detection {
        let found: Vec<PathBuf> = Self::effective_roots(roots)
            .into_iter()
            .filter(|p| p.is_dir())
            .collect();
        Detection {
            installed: !found.is_empty(),
            version: None,
            roots_found: found,
        }
    }

    fn roots(&self, overrides: &DiscoveryRoots) -> Vec<PathBuf> {
        Self::effective_roots(overrides)
    }

    fn protected_paths(&self, overrides: &DiscoveryRoots) -> Vec<PathBuf> {
        let mut paths = Self::effective_roots(overrides);
        if let Some(home) = env_dir("HOME") {
            paths.push(home.join(".codex"));
        }
        if let Some(codex_dir) = env_dir("CODEX_HOME") {
            paths.push(codex_dir);
        }
        paths
    }

    fn discover_sessions(&self, roots: &DiscoveryRoots) -> Vec<SessionRef> {
        let mut out = Vec::new();
        for root in Self::effective_roots(roots) {
            collect_rollouts(&root, 5, &mut out);
        }
        out
    }

    fn parse_content(&self, content: &str, fallback_dedupe: &str) -> ParsedSession {
        self.parse_str(content, fallback_dedupe)
    }

    fn parse_checkpointed(
        &self,
        content: &str,
        fallback_dedupe: &str,
    ) -> (ParsedSession, Option<ParseCheckpoint>) {
        parse_from(
            &ParseCheckpoint::default(),
            content,
            fallback_dedupe,
            &NothingArchived,
        )
        .checkpointed()
    }

    fn parse_append(
        &self,
        from: &ParseCheckpoint,
        tail: &str,
        fallback_dedupe: &str,
        archived: &dyn ArchivedSession,
    ) -> Option<ParsedAppend> {
        parse_from(from, tail, fallback_dedupe, archived).append()
    }
}

/// Recursively collect `rollout-*.jsonl` files up to `depth` levels below `dir`.
///
/// Only real directories are descended into: [`std::fs::DirEntry::file_type`] does not
/// follow symlinks, so a symlink cycle cannot recurse forever or escape the root.
fn collect_rollouts(dir: &Path, depth: usize, out: &mut Vec<SessionRef>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if depth > 0 {
                collect_rollouts(&entry.path(), depth - 1, out);
            }
        } else if file_type.is_file() {
            let name = entry.file_name();
            let is_rollout = name
                .to_str()
                .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"));
            if is_rollout {
                let meta = entry.metadata().ok();
                let native_id = Path::new(&name)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned());
                out.push(SessionRef {
                    agent: AGENT_ID,
                    native_id,
                    size: meta.as_ref().map_or(0, std::fs::Metadata::len),
                    revision: meta.as_ref().and_then(super::FileRevision::from_metadata),
                    mtime: meta.and_then(|m| m.modified().ok()),
                    path: entry.path(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/codex")
            .join(name);
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn capabilities_reflect_implemented_output() {
        let c = CodexAdapter::new().capabilities();
        // Implemented normalized output.
        assert!(c.messages && c.tool_calls && c.file_events && c.token_usage);
        assert!(c.thinking && c.model_name && c.git_context && c.encrypted_regions);
        // Codex rollouts are a linear log.
        assert!(!c.message_tree);
        // Not yet implemented anywhere.
        assert!(!c.cost, "cost estimation is not implemented");
        assert!(!c.durations, "per-tool durations are not normalized");
    }

    #[test]
    fn parses_minimal_session_with_git_and_reasoning() {
        let s = CodexAdapter::new().parse_str(&fixture("minimal.jsonl"), "fallback");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(
            s.native_session_id.as_deref(),
            Some("019e0000-0000-7000-8000-000000000001")
        );
        assert_eq!(s.agent_version.as_deref(), Some("0.133.0"));
        assert_eq!(s.title.as_deref(), Some("add a retry to the client"));

        // user message + reasoning + assistant message.
        assert_eq!(s.messages.len(), 3);
        assert_eq!(s.messages[0].role, Role::User);
        assert_eq!(s.messages[1].role, Role::Assistant);
        assert_eq!(s.messages[1].parts[0].kind, PartKind::Thinking);
        assert!(!s.messages[1].parts[0].searchable);
        assert_eq!(s.messages[2].role, Role::Assistant);

        // git recorded on the first segment; provider set.
        assert_eq!(s.segments.len(), 1);
        assert_eq!(s.segments[0].git_branch.as_deref(), Some("main"));
        assert_eq!(s.segments[0].git_commit_sha.as_deref(), Some("3ab9f1"));
        assert_eq!(s.segments[0].provider.as_deref(), Some("openai"));
        assert_eq!(s.segments[0].cwd.as_deref(), Some("/proj"));
    }

    #[test]
    fn title_skips_injected_context_before_the_user_request() {
        let content = concat!(
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"<permissions instructions>\\n…\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Fix repository discovery\"}}\n"
        );
        let session = CodexAdapter::new().parse_str(content, "fallback");
        assert_eq!(session.title.as_deref(), Some("Fix repository discovery"));
    }

    #[test]
    fn encrypted_reasoning_is_opaque_and_not_searchable() {
        let content = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"reasoning\",\"summary\":\"plan\",\"encrypted_content\":\"ENCRYPTED-BLOB\"}}\n";
        let s = CodexAdapter::new().parse_str(content, "fallback");
        let opaque = s.messages[0]
            .parts
            .iter()
            .find(|p| p.kind == PartKind::Opaque)
            .expect("opaque part present");
        assert!(
            !opaque.searchable,
            "encrypted content must not be searchable"
        );
        assert!(
            opaque.text.is_none(),
            "encrypted content is never rendered as text"
        );
    }

    #[test]
    fn missing_git_is_not_an_error() {
        let content = concat!(
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"id\":\"x\",\"cli_version\":\"1\",\"cwd\":\"/p\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hi\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "fallback");
        assert_eq!(
            s.status,
            crate::model::ParseStatus::Ok,
            "absent git is normal"
        );
        assert!(s.segments[0].git_branch.is_none());
    }

    #[test]
    fn unknown_record_type_degrades_partial() {
        let content = "{\"type\":\"brand_new_type\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{}}\n";
        let s = CodexAdapter::new().parse_str(content, "fallback");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
    }

    #[test]
    fn a_nonzero_exit_code_in_the_output_text_marks_the_call_failed() {
        let s = CodexAdapter::new().parse_str(&fixture("tool_exit_codes.jsonl"), "fallback");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        let errors: Vec<(&str, Option<bool>)> = s
            .tool_calls
            .iter()
            .map(|tc| (tc.native_call_id.as_str(), tc.is_error))
            .collect();
        assert_eq!(
            errors,
            [
                ("call_1", Some(true)),  // shell, `Exit code: 1`
                ("call_2", Some(false)), // `Exit code: 0`; the body's text is not the header
                ("call_3", Some(true)),  // exec_command, `Process exited with code 2`
                ("call_4", None),        // exec_command still running: no exit code yet
                ("call_5", Some(true)),  // apply_patch, `Exit code: 1`
                ("call_6", Some(false)), // apply_patch, `Exit code: 0`
                ("call_7", Some(true)),  // older JSON form, `metadata.exit_code: 2`
                ("call_8", Some(false)), // older JSON form, `metadata.exit_code: 0`
                ("call_9", None),        // no exit code at all
                ("call_10", Some(true)), // exec script, `Script failed`
                ("call_11", None),       // exec script, `Script completed`
            ]
        );
    }

    #[test]
    fn a_top_level_status_still_wins_over_the_output_text() {
        let line = |cid: &str, extra: &str| {
            format!(
                "{{\"type\":\"response_item\",\"timestamp\":\"2026-11-02T12:00:01.000Z\",\"payload\":{{\"type\":\"function_call\",\"name\":\"shell\",\"arguments\":\"{{}}\",\"call_id\":\"{cid}\"}}}}\n\
                 {{\"type\":\"response_item\",\"timestamp\":\"2026-11-02T12:00:02.000Z\",\"payload\":{{\"type\":\"function_call_output\",\"call_id\":\"{cid}\",\"output\":\"Exit code: 1\\nOutput:\\n\"{extra}}}}}\n"
            )
        };
        let text = format!(
            "{}{}",
            line("a", ",\"status\":\"completed\""),
            line("b", ",\"exit_code\":0")
        );
        let s = CodexAdapter::new().parse_str(&text, "fallback");
        let errors: Vec<Option<bool>> = s.tool_calls.iter().map(|tc| tc.is_error).collect();
        assert_eq!(errors, [Some(false), Some(false)]);
    }

    #[test]
    fn pairs_function_call_with_output() {
        let s = CodexAdapter::new().parse_str(&fixture("function_call.jsonl"), "fallback");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.tool_calls.len(), 1);
        let tc = &s.tool_calls[0];
        assert_eq!(tc.native_call_id, "call_1");
        assert_eq!(tc.name, "shell");
        assert!(tc
            .input_json
            .as_deref()
            .is_some_and(|j| j.contains("migrate")));
        assert!(tc.result_ref.is_some());
        assert_eq!(tc.output_text.as_deref(), Some("migration complete"));
        assert_eq!(tc.is_error, Some(false));

        // Call and output are distinct linear records; the invocation part is a
        // tool_use and the output part is a tool_result.
        assert_eq!(s.tool_calls[0].call_ref.0, 1, "invoked at seq 1");
        assert_eq!(s.tool_calls[0].result_ref.map(|r| r.0), Some(2));
    }

    #[test]
    fn tool_output_detects_error_from_is_error_exit_code_and_error_fields() {
        let content = concat!(
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"call_id\":\"c1\",\"name\":\"exec\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call_output\",\"call_id\":\"c1\",\"is_error\":true,\"output\":\"failed\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"sh\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"c2\",\"exit_code\":127,\"output\":\"not found\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"c3\",\"name\":\"read\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"c3\",\"error\":\"permission denied\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "fallback");
        assert_eq!(s.tool_calls.len(), 3);
        assert_eq!(s.tool_calls[0].is_error, Some(true));
        assert_eq!(s.tool_calls[1].is_error, Some(true));
        assert_eq!(s.tool_calls[2].is_error, Some(true));
    }

    #[test]
    fn tool_output_without_matching_call_degrades_partial() {
        let content = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T12:00:00.000Z\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"ghost\",\"output\":\"x\"}}\n";
        let s = CodexAdapter::new().parse_str(content, "fallback");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert!(s.tool_calls.is_empty());
    }

    #[test]
    fn tool_call_and_output_without_call_id_degrade_partial() {
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T12:00:00.000Z\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T12:00:01.000Z\",\"payload\":{\"type\":\"function_call_output\",\"output\":\"done\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "missing-call-id");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert!(s.tool_calls.is_empty());
        assert_eq!(s.messages.len(), 2, "messages are still retained");
    }

    #[test]
    fn patch_apply_end_yields_file_events() {
        let s = CodexAdapter::new().parse_str(&fixture("patch_apply.jsonl"), "fallback");
        assert_eq!(s.file_events.len(), 3);

        let by_path = |p: &str| s.file_events.iter().find(|f| f.path == p).unwrap().clone();

        // Create from content (no diff → no line counts).
        let created = by_path("src/new.ts");
        assert_eq!(created.change_kind, FileChangeKind::Create);
        assert_eq!(created.source, FileEventSource::AgentPatch);
        assert_eq!(created.lines_added, None);
        assert!(created
            .patch_text
            .as_deref()
            .is_some_and(|t| t.contains("export")));

        // Update from unified diff → line counts derived.
        let edited = by_path("src/edit.ts");
        assert_eq!(edited.change_kind, FileChangeKind::Edit);
        assert_eq!(edited.lines_added, Some(1));
        assert_eq!(edited.lines_removed, Some(1));

        // Move: destination is the path, source is old_path.
        let moved = by_path("src/renamed.ts");
        assert_eq!(moved.change_kind, FileChangeKind::Move);
        assert_eq!(moved.old_path.as_deref(), Some("src/old.ts"));

        // All attach to the apply_patch tool call and its segment.
        assert!(s
            .file_events
            .iter()
            .all(|f| f.tool_native_call_id.as_deref() == Some("call_9")));
    }

    #[test]
    fn malformed_patch_changes_degrade_without_loss_or_crash() {
        // `changes` present but not an object: flagged, no file events invented.
        let bad_shape = "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"patch_apply_end\",\"call_id\":\"c\",\"changes\":\"oops\"}}\n";
        let s = CodexAdapter::new().parse_str(bad_shape, "bad");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert!(s.file_events.is_empty());

        // A change value with an unrecognized shape: the path is still recorded
        // (no silent total loss) but no content is fabricated and the parse is
        // flagged partial.
        let unknown_value = "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"patch_apply_end\",\"call_id\":\"c\",\"changes\":{\"src/x.ts\":{\"unexpected\":true}}}}\n";
        let s = CodexAdapter::new().parse_str(unknown_value, "bad2");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert_eq!(s.file_events.len(), 1);
        assert_eq!(s.file_events[0].path, "src/x.ts");
        assert_eq!(s.file_events[0].change_kind, FileChangeKind::Patch);
        assert!(s.file_events[0].patch_text.is_none());
    }

    #[test]
    fn delete_patch_maps_kind_and_derives_removed_counts() {
        // A delete recorded with a unified diff keeps the delete kind (not
        // downgraded to edit) and derives removed-line counts from the diff.
        let content = concat!(
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{",
            "\"type\":\"patch_apply_end\",\"call_id\":\"c\",\"changes\":{\"src/gone.ts\":{",
            "\"type\":\"delete\",\"unified_diff\":\"--- a/src/gone.ts\\n+++ /dev/null\\n@@ -1,2 +0,0 @@\\n-line one\\n-line two\\n\"}}}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "del");
        assert_eq!(s.file_events.len(), 1);
        let fe = &s.file_events[0];
        assert_eq!(fe.change_kind, FileChangeKind::Delete);
        assert_eq!(fe.path, "src/gone.ts");
        assert_eq!(fe.lines_removed, Some(2));
        assert_eq!(fe.lines_added, Some(0));
        assert!(fe
            .patch_text
            .as_deref()
            .is_some_and(|t| t.contains("-line one")));

        let remove_content = concat!(
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{",
            "\"type\":\"patch_apply_end\",\"call_id\":\"c\",\"changes\":{\"src/removed.ts\":{",
            "\"type\":\"remove\",\"content\":\"old content\"}}}}\n"
        );
        let s2 = CodexAdapter::new().parse_str(remove_content, "remove-action");
        assert_eq!(s2.file_events.len(), 1);
        assert_eq!(s2.file_events[0].change_kind, FileChangeKind::Delete);
        assert_eq!(s2.file_events[0].path, "src/removed.ts");
    }

    #[test]
    fn non_openai_provider_is_preserved() {
        let content = concat!(
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"id\":\"z\",\"cli_version\":\"1\",\"cwd\":\"/p\",\"model_provider\":\"anthropic\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hi\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "fallback");
        assert_eq!(s.segments[0].provider.as_deref(), Some("anthropic"));
    }

    #[test]
    fn token_count_uses_latest_cumulative_totals() {
        let content = concat!(
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":100,\"output_tokens\":20,\"cached_input_tokens\":30,\"cache_write_input_tokens\":4}}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":140,\"output_tokens\":25,\"cached_input_tokens\":35,\"cache_write_input_tokens\":5}}}}\n"
        );
        let session = CodexAdapter::new().parse_str(content, "tokens");
        assert_eq!(session.total_tokens.input, Some(140));
        assert_eq!(session.total_tokens.output, Some(25));
        assert_eq!(session.total_tokens.cache, Some(40));
    }

    #[test]
    fn token_count_tolerates_flat_legacy_shape() {
        let content = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"input\":7,\"output\":3}}}\n";
        let session = CodexAdapter::new().parse_str(content, "legacy-tokens");
        assert_eq!(session.total_tokens.input, Some(7));
        assert_eq!(session.total_tokens.output, Some(3));
        assert_eq!(session.total_tokens.cache, None);
    }

    #[test]
    fn token_count_sparse_or_partial_fields_are_captured() {
        let content = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"cached_input_tokens\":50}}}}\n";
        let session = CodexAdapter::new().parse_str(content, "sparse-tokens");
        assert_eq!(session.total_tokens.input, None);
        assert_eq!(session.total_tokens.output, None);
        assert_eq!(session.total_tokens.cache, Some(50));
    }

    #[test]
    fn top_level_compacted_and_context_compacted_become_markers() {
        // A mid-session compaction (both the top-level `compacted` record and the
        // `event_msg.context_compacted` marker) must be represented, not dropped.
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"before\"}}\n",
            "{\"type\":\"compacted\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"message\":\"summary of earlier turns\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:02.000Z\",\"payload\":{\"type\":\"context_compacted\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:03.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"after\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "compaction");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(
            s.messages.len(),
            4,
            "compaction markers preserve surrounding turns"
        );

        let markers: Vec<_> = s
            .messages
            .iter()
            .filter(|m| m.event_kind == EventKind::Compaction)
            .collect();
        assert_eq!(markers.len(), 2);
        assert!(markers.iter().all(|m| m.role == Role::Meta));
        // The top-level marker keeps its summary text; the context marker has none.
        assert_eq!(
            markers[0].parts[0].text.as_deref(),
            Some("summary of earlier turns")
        );
        assert!(markers[1].parts.is_empty());
    }

    #[test]
    fn session_meta_git_variants_map_only_present_fields() {
        let parse_git = |git: &str| {
            let content = format!(
                concat!(
                    "{{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{{\"id\":\"x\",\"cli_version\":\"1\",\"cwd\":\"/p\"{git}}}}}\n",
                    "{{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"hi\"}}}}\n"
                ),
                git = git
            );
            let s = CodexAdapter::new().parse_str(&content, "git");
            assert_eq!(
                s.status,
                crate::model::ParseStatus::Ok,
                "git shape never fails a parse"
            );
            let seg = s.segments[0].clone();
            (seg.git_branch, seg.git_commit_sha, seg.git_remote_url)
        };

        // Empty object: no fields.
        assert_eq!(parse_git(",\"git\":{}"), (None, None, None));
        // Branch only.
        assert_eq!(
            parse_git(",\"git\":{\"branch\":\"dev\"}"),
            (Some("dev".into()), None, None)
        );
        // Branch + commit.
        assert_eq!(
            parse_git(",\"git\":{\"branch\":\"dev\",\"commit_hash\":\"abc\"}"),
            (Some("dev".into()), Some("abc".into()), None)
        );
        // Full: branch + commit + repository url.
        assert_eq!(
            parse_git(",\"git\":{\"branch\":\"dev\",\"commit_hash\":\"abc\",\"repository_url\":\"github.com/x/y\"}"),
            (Some("dev".into()), Some("abc".into()), Some("github.com/x/y".into()))
        );
    }

    #[test]
    fn unknown_event_msg_is_flagged_but_known_telemetry_is_not() {
        // Documented telemetry keeps the session Ok...
        let known = concat!(
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"task_started\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.100Z\",\"payload\":{\"type\":\"mcp_tool_call_start\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.500Z\",\"payload\":{\"type\":\"web_search_start\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"task_complete\"}}\n"
        );
        assert_eq!(
            CodexAdapter::new().parse_str(known, "known").status,
            crate::model::ParseStatus::Ok
        );

        // ...but a genuinely new event_msg subtype degrades to partial.
        let unknown = "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"brand_new_event\"}}\n";
        assert_eq!(
            CodexAdapter::new().parse_str(unknown, "unknown").status,
            crate::model::ParseStatus::Partial
        );
    }

    #[test]
    fn truncated_final_line_degrades_to_partial() {
        // A partial final record (interrupted write) is noted, and complete
        // records before it still parse.
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"complete\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11"
        );
        let s = CodexAdapter::new().parse_str(content, "truncated");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert_eq!(s.messages.len(), 1, "the complete record is kept");
    }

    #[test]
    fn parses_string_arrays_in_message_content_and_reasoning() {
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[\"first line\",\"second line\"]}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"reasoning\",\"summary\":[\"thinking step 1\",\"thinking step 2\"],\"content\":[\"detailed step\"]}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "arrays");
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].parts.len(), 2);
        assert_eq!(s.messages[0].parts[0].text.as_deref(), Some("first line"));
        assert_eq!(s.messages[0].parts[1].text.as_deref(), Some("second line"));

        assert_eq!(s.messages[1].parts.len(), 3);
        assert_eq!(
            s.messages[1].parts[0].text.as_deref(),
            Some("thinking step 1")
        );
        assert_eq!(
            s.messages[1].parts[1].text.as_deref(),
            Some("thinking step 2")
        );
        assert_eq!(
            s.messages[1].parts[2].text.as_deref(),
            Some("detailed step")
        );
    }

    #[test]
    fn parses_empty_or_null_reasoning_and_message_content() {
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":null}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:02.000Z\",\"payload\":{\"type\":\"reasoning\",\"summary\":null,\"content\":[]}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:03.000Z\",\"payload\":{\"type\":\"reasoning\",\"summary\":\"single thought\",\"content\":null}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:04.000Z\",\"payload\":{\"type\":\"reasoning\",\"summary\":null,\"content\":null}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "null-reasoning");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.messages.len(), 5);
        assert_eq!(s.messages[0].parts.len(), 1);
        assert_eq!(s.messages[0].parts[0].text.as_deref(), Some(""));
        assert_eq!(s.messages[1].parts.len(), 0);
        assert_eq!(s.messages[2].parts.len(), 0);
        assert_eq!(s.messages[3].parts.len(), 1);
        assert_eq!(
            s.messages[3].parts[0].text.as_deref(),
            Some("single thought")
        );
        assert_eq!(s.messages[4].parts.len(), 0);
    }

    #[test]
    fn unknown_response_item_type_degrades_partial() {
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"unknown_future_item\",\"payload\":{}}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "unknown-item");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert_eq!(
            s.messages.len(),
            1,
            "known message before unknown item is preserved"
        );
    }

    #[test]
    fn parses_patch_apply_end_with_null_and_empty_content_and_empty_changes() {
        let content = concat!(
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"patch_apply_end\",\"call_id\":\"c1\",\"changes\":{}}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"patch_apply_end\",\"call_id\":\"c2\",\"changes\":{\"src/empty.txt\":{\"type\":\"add\",\"content\":\"\"},\"src/null.txt\":{\"type\":\"create\",\"content\":null}}}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "empty-patch");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.file_events.len(), 2);

        let empty_event = s
            .file_events
            .iter()
            .find(|e| e.path == "src/empty.txt")
            .unwrap();
        assert_eq!(empty_event.change_kind, FileChangeKind::Create);
        assert_eq!(empty_event.patch_text.as_deref(), Some(""));

        let null_event = s
            .file_events
            .iter()
            .find(|e| e.path == "src/null.txt")
            .unwrap();
        assert_eq!(null_event.change_kind, FileChangeKind::Create);
        assert_eq!(null_event.patch_text, None);
    }

    #[test]
    fn parses_message_with_system_and_custom_roles_and_mixed_content_array() {
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"system\",\"content\":\"system prompt\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[\"first line\",{\"text\":\"second line\"}]}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:02.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"custom_unknown\",\"content\":\"fallback to user\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "roles-and-arrays");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.messages.len(), 3);

        assert_eq!(s.messages[0].role, Role::System);
        assert_eq!(s.messages[0].parts.len(), 1);
        assert_eq!(
            s.messages[0].parts[0].text.as_deref(),
            Some("system prompt")
        );

        assert_eq!(s.messages[1].role, Role::User);
        assert_eq!(s.messages[1].parts.len(), 2);
        assert_eq!(s.messages[1].parts[0].text.as_deref(), Some("first line"));
        assert_eq!(s.messages[1].parts[1].text.as_deref(), Some("second line"));

        assert_eq!(s.messages[2].role, Role::User);
        assert_eq!(s.messages[2].parts.len(), 1);
        assert_eq!(
            s.messages[2].parts[0].text.as_deref(),
            Some("fallback to user")
        );
    }

    #[test]
    fn developer_notes_and_injected_context_are_system_text() {
        let blocks = |role: &str, texts: &[&str]| {
            let content: Vec<Value> = texts
                .iter()
                .map(|t| serde_json::json!({"type": "input_text", "text": t}))
                .collect();
            serde_json::json!({"type": "response_item", "payload": {"type": "message",
                "role": role, "content": content}})
            .to_string()
                + "\n"
        };
        let line = |role: &str, text: &str| blocks(role, &[text]);
        let content = [
            line("developer", "<model_switch>switched</model_switch>"),
            line(
                "user",
                "# AGENTS.md instructions for /repo\n\n<INSTRUCTIONS>x</INSTRUCTIONS>",
            ),
            line(
                "user",
                "  <environment_context><cwd>/repo</cwd></environment_context>",
            ),
            line("user", "<user_instructions>be brief</user_instructions>"),
            blocks(
                "user",
                &[
                    "<environment_context>x</environment_context>",
                    "rename the flag",
                ],
            ),
            line("user", "<turn_aborted>stopped</turn_aborted>"),
            line("user", "rename the flag"),
        ]
        .concat();
        let s = CodexAdapter::new().parse_str(&content, "injected-context");
        let roles: Vec<Role> = s.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            [
                Role::System,
                Role::System,
                Role::System,
                Role::System,
                // The person typed something after the context: still theirs.
                Role::User,
                // A harness notice, like Claude's, stays where it was filed.
                Role::User,
                Role::User,
            ]
        );
    }

    #[test]
    fn parses_reasoning_with_empty_arrays_and_non_string_types() {
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"reasoning\",\"summary\":[],\"content\":[]}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"reasoning\",\"summary\":12345,\"content\":[{\"invalid\":true}]}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "empty-reasoning");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].parts.len(), 0);
        assert_eq!(s.messages[1].parts.len(), 0);
    }

    #[test]
    fn title_derivation_from_multipart_user_prompt_and_synthetic_flag() {
        let content = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"text\":\"Refactor session store\"}]}}\n";
        let s = CodexAdapter::new().parse_str(content, "multipart-title");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.title.as_deref(), Some("Refactor session store"));
        assert!(s.title_is_synthetic);

        let system_only = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"system\",\"content\":\"system prompt\"}}\n";
        let s2 = CodexAdapter::new().parse_str(system_only, "system-only");
        assert_eq!(s2.title, None);
        assert!(!s2.title_is_synthetic);
    }

    #[test]
    fn parses_single_char_user_prompt_and_sets_title() {
        let content = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"?\"}}\n";
        let s = CodexAdapter::new().parse_str(content, "single-char");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.title.as_deref(), Some("?"));
        assert!(s.title_is_synthetic);
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].parts.len(), 1);
        assert_eq!(s.messages[0].parts[0].text.as_deref(), Some("?"));
    }

    #[test]
    fn parses_user_prompt_with_unicode_whitespace_and_newlines() {
        // Non-breaking spaces (\u{00a0}) and escaped JSON newlines
        let content = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"\\n\\n\u{00a0}\u{00a0}Fix\u{00a0}caching\u{00a0}race\\n\\nDetails...\"}}\n";
        let s = CodexAdapter::new().parse_str(content, "unicode-ws");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.title.as_deref(), Some("Fix caching race"));
        assert!(s.title_is_synthetic);
        assert_eq!(s.messages.len(), 1);
    }

    #[test]
    fn parses_patch_apply_end_with_unknown_type_and_patch_fallback() {
        let content = "{\"type\":\"event_msg\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"patch_apply_end\",\"call_id\":\"call_custom\",\"changes\":{\"src/file.txt\":{\"type\":\"custom_action\"}}}}\n";
        let s = CodexAdapter::new().parse_str(content, "custom-action");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.file_events.len(), 1);
        assert_eq!(s.file_events[0].change_kind, FileChangeKind::Patch);
        assert_eq!(s.file_events[0].path, "src/file.txt");
    }

    #[test]
    fn parses_reasoning_with_mixed_text_and_encrypted_content() {
        let content = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Planning steps\"}],\"encrypted_content\":\"enc-payload-123\"}}\n";
        let s = CodexAdapter::new().parse_str(content, "mixed-reasoning");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].parts.len(), 2);
        assert_eq!(s.messages[0].parts[0].kind, PartKind::Thinking);
        assert_eq!(
            s.messages[0].parts[0].text.as_deref(),
            Some("Planning steps")
        );
        assert_eq!(s.messages[0].parts[1].kind, PartKind::Opaque);
    }

    #[test]
    fn parses_message_item_with_empty_payload_and_null_role() {
        let content = concat!(
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:01.000Z\",\"payload\":{\"type\":\"message\",\"role\":null,\"content\":null}}\n"
        );
        let s = CodexAdapter::new().parse_str(content, "empty-msg");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].role, Role::User);
        assert_eq!(s.messages[0].parts.len(), 0);
        assert_eq!(s.messages[1].role, Role::User);
        assert_eq!(s.messages[1].parts.len(), 0);
    }

    #[test]
    fn parses_empty_reasoning_payload_object() {
        let content = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"reasoning\"}}\n";
        let s = CodexAdapter::new().parse_str(content, "empty-reasoning-obj");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0].parts.len(), 0);
    }

    #[test]
    fn parses_response_item_with_empty_string_type_and_notes_partial() {
        let content = "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"\"}}\n";
        let s = CodexAdapter::new().parse_str(content, "empty-type");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert!(s
            .notes
            .iter()
            .any(|n| n.message.contains("unknown response_item")));
    }

    #[test]
    fn codex_home_environment_variable_overrides_default_roots() {
        let temp = tempfile::tempdir().unwrap();
        let codex_home = temp.path().join("custom_codex");
        // Restored, not removed — see the sibling test in `claude_code`.
        let previous = std::env::var_os("CODEX_HOME");
        std::env::set_var("CODEX_HOME", &codex_home);
        let roots = CodexAdapter::default_roots();
        match previous {
            Some(value) => std::env::set_var("CODEX_HOME", value),
            None => std::env::remove_var("CODEX_HOME"),
        }

        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0], codex_home.join("sessions"));
        assert_eq!(roots[1], codex_home.join("archived_sessions"));
    }

    #[cfg(unix)]
    #[test]
    fn discovery_does_not_follow_symlinked_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let date_dir = root.join("2026/08/26");
        std::fs::create_dir_all(&date_dir).unwrap();
        std::fs::write(date_dir.join("rollout-2026-08-26-test.jsonl"), "{}\n").unwrap();
        // Create a symlink loop pointing back to root
        std::os::unix::fs::symlink(&root, date_dir.join("loop")).unwrap();

        let sessions = CodexAdapter::new().discover_sessions(&DiscoveryRoots::new(vec![root]));
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].path.file_name().unwrap(),
            "rollout-2026-08-26-test.jsonl"
        );
    }

    #[test]
    fn turn_context_updates_segments_on_model_and_cwd_changes() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_turns\",\"cwd\":\"/dir1\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/dir1\",\"model\":\"gpt-4o\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello\"}}\n",
            "{\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/dir2\",\"model\":\"gpt-4o-mini\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"hi from dir2\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_turns");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.segments.len(), 2);

        assert_eq!(s.segments[0].cwd.as_deref(), Some("/dir1"));
        assert_eq!(s.segments[0].model.as_deref(), Some("gpt-4o"));
        assert_eq!(s.segments[0].seq_start, 0);
        assert_eq!(s.segments[0].seq_end, 0);
        assert_eq!(s.messages[0].segment_ix, 0);

        assert_eq!(s.segments[1].cwd.as_deref(), Some("/dir2"));
        assert_eq!(s.segments[1].model.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(s.segments[1].seq_start, 1);
        assert_eq!(s.segments[1].seq_end, 1);
        assert_eq!(s.messages[1].segment_ix, 1);
    }

    #[test]
    fn parses_timestamps_with_integer_seconds_and_timezone_offsets() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:00Z\",\"payload\":{\"id\":\"s_tz\",\"cwd\":\"/dir\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:05:30+00:00\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:06:00.500Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"response\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_tz");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(
            s.started_at,
            crate::adapters::common::epoch_ms("2026-08-11T10:00:00Z")
        );
        assert_eq!(
            s.ended_at,
            crate::adapters::common::epoch_ms("2026-08-11T10:06:00.500Z")
        );
        assert_eq!(
            s.messages[0].ts,
            crate::adapters::common::epoch_ms("2026-08-11T10:05:30Z")
        );
        assert_eq!(
            s.messages[1].ts,
            crate::adapters::common::epoch_ms("2026-08-11T10:06:00.500Z")
        );
    }

    #[test]
    fn parses_message_item_with_whitespace_and_unknown_roles() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_roles\",\"cwd\":\"/dir\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"   \",\"content\":\"whitespace role\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"custom_agent\",\"content\":\"unknown role\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_roles");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].role, Role::User);
        assert_eq!(s.messages[1].role, Role::User);
    }

    #[test]
    fn parses_tool_call_with_empty_and_whitespace_arguments() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_empty_tc\",\"cwd\":\"/dir\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"noop\",\"arguments\":\"\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"ping\",\"arguments\":\"   \"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"call_1\",\"output\":\"ok\",\"status\":\"completed\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_empty_tc");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.tool_calls.len(), 2);
        assert_eq!(s.tool_calls[0].input_json.as_deref(), Some(""));
        assert_eq!(s.tool_calls[1].input_json.as_deref(), Some("   "));
        assert_eq!(s.tool_calls[0].output_text.as_deref(), Some("ok"));
    }

    #[test]
    fn parses_token_count_telemetry_with_nested_and_flat_usages() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_tokens\",\"cwd\":\"/dir\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":500,\"output_tokens\":120,\"cached_input_tokens\":40,\"cache_write_input_tokens\":10}}}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_tokens");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.total_tokens.input, Some(500));
        assert_eq!(s.total_tokens.output, Some(120));
        assert_eq!(s.total_tokens.cache, Some(50));
    }

    #[test]
    fn parses_session_meta_and_turn_context_with_semver_and_unicode_paths() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_meta\",\"cli_version\":\"v2.5.0-rc.1+x86_64\",\"cwd\":\"/Users/dev/📁-プロジェクト\",\"model_provider\":\"openai-azure\"}}\n",
            "{\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/Users/dev/📁-プロジェクト/subfolder\",\"model\":\"gpt-4o-2026-08-06\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"Hello!\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_meta");
        assert_eq!(s.status, crate::model::ParseStatus::Ok);
        assert_eq!(s.agent_version.as_deref(), Some("v2.5.0-rc.1+x86_64"));
        assert_eq!(s.segments.len(), 1);
        assert_eq!(
            s.segments[0].cwd.as_deref(),
            Some("/Users/dev/📁-プロジェクト/subfolder")
        );
        assert_eq!(s.segments[0].model.as_deref(), Some("gpt-4o-2026-08-06"));
        assert_eq!(s.segments[0].provider.as_deref(), Some("openai-azure"));
    }

    #[test]
    fn resilience_malformed_turn_markers_and_consecutive_context_updates() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_turn_resilience\",\"cwd\":\"/dir0\",\"model_provider\":\"openai\"}}\n",
            // Malformed turn_context: non-object payload and null payload
            "{\"type\":\"turn_context\",\"payload\":\"not an object\"}\n",
            "{\"type\":\"turn_context\",\"payload\":null}\n",
            "{\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/dir1\",\"model\":\"gpt-4o\"}}\n",
            // Consecutive turn_context before any message
            "{\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/dir2\",\"model\":\"gpt-4o-mini\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"first prompt\"}}\n",
            // Malformed compacted: null and non-object payloads
            "{\"type\":\"compacted\",\"payload\":null}\n",
            "{\"type\":\"compacted\",\"payload\":12345}\n",
            "{\"type\":\"compacted\",\"payload\":{\"message\":\"compacted summary\"}}\n",
            // Malformed context_compacted: null payload degrades gracefully to partial note
            "{\"type\":\"event_msg\",\"payload\":null}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"context_compacted\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"final answer\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_turn_resilience");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert_eq!(s.messages.len(), 6); // user message, 2 malformed compacted markers, 1 valid compacted, 1 context_compacted, 1 assistant msg
        assert_eq!(s.messages[0].role, Role::User);
        assert_eq!(s.messages[1].role, Role::Meta);
        assert_eq!(s.messages[1].parts.len(), 0);
        assert_eq!(s.messages[2].role, Role::Meta);
        assert_eq!(s.messages[2].parts.len(), 0);
        assert_eq!(s.messages[3].role, Role::Meta);
        assert_eq!(
            s.messages[3].parts[0].text.as_deref(),
            Some("compacted summary")
        );
        assert_eq!(s.messages[4].role, Role::Meta);
        assert_eq!(s.messages[4].parts.len(), 0);
        assert_eq!(s.messages[5].role, Role::Assistant);

        // Segment boundaries and consistency
        assert!(!s.segments.is_empty());
        for msg in &s.messages {
            assert!(msg.segment_ix < s.segments.len());
        }
        for seg in &s.segments {
            assert!(seg.seq_start <= seg.seq_end);
        }
        assert_eq!(s.segments[0].cwd.as_deref(), Some("/dir2"));
        assert_eq!(s.segments[0].model.as_deref(), Some("gpt-4o-mini"));
    }

    #[test]
    fn resilience_unexpected_event_types_and_missing_payloads() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_unexp\",\"cwd\":\"/dir\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello\"}}\n",
            // Unexpected top-level record type
            "{\"type\":\"quantum_state_event\",\"payload\":{\"state\":\"superposition\"}}\n",
            // response_item with missing and null payloads
            "{\"type\":\"response_item\"}\n",
            "{\"type\":\"response_item\",\"payload\":null}\n",
            // response_item with unknown payload type
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"future_experimental_stream\",\"data\":\"xyz\"}}\n",
            // event_msg with missing and null payloads
            "{\"type\":\"event_msg\"}\n",
            "{\"type\":\"event_msg\",\"payload\":null}\n",
            // event_msg with unknown payload type
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"custom_telemetry_event\",\"metric\":99}}\n",
            // Known non-conversation types (should not add notes)
            "{\"type\":\"world_state\",\"payload\":{\"open_tabs\":[]}}\n",
            "{\"type\":\"inter_agent_communication_metadata\",\"payload\":{}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"world\"}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_unexp");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].parts[0].text.as_deref(), Some("hello"));
        assert_eq!(s.messages[1].parts[0].text.as_deref(), Some("world"));

        // Verify notes record the unexpected events
        assert!(s.notes.iter().any(|n| n
            .message
            .contains("unknown record type: quantum_state_event")));
        assert!(s.notes.iter().any(|n| n
            .message
            .contains("unknown response_item: future_experimental_stream")));
        assert!(s.notes.iter().any(|n| n
            .message
            .contains("unknown event_msg: custom_telemetry_event")));
        // world_state and inter_agent_communication_metadata should NOT create notes
        assert!(!s.notes.iter().any(|n| n.message.contains("world_state")
            || n.message.contains("inter_agent_communication_metadata")));
    }

    #[test]
    fn agent_messages_are_kept_and_tool_bookkeeping_is_skipped() {
        let jsonl = concat!(
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"additional_tools\",\"role\":\"developer\",\"tools\":[]}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"agent_message\",\"author\":\"/root/scan\",\"recipient\":\"/root\",\"content\":[{\"type\":\"input_text\",\"text\":\"Message Type: FINAL_ANSWER\\nPayload:\\nNo candidate found.\"},{\"type\":\"encrypted_content\",\"encrypted_content\":\"gAAA\"}]}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"CommandExecution\",\"aggregated_output\":\"ok\"}}}\n",
            "{\"type\":\"token_usage_record\",\"payload\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_agents");
        assert_eq!(s.status, crate::model::ParseStatus::Ok, "{:?}", s.notes);
        assert_eq!(s.messages.len(), 1);
        let m = &s.messages[0];
        assert_eq!(m.role, Role::Tool);
        assert_eq!(m.parts.len(), 1);
        assert_eq!(
            m.parts[0].text.as_deref(),
            Some("Message Type: FINAL_ANSWER\nPayload:\nNo candidate found.")
        );
    }

    #[test]
    fn resilience_truncated_and_corrupt_json_lines_mid_session() {
        let jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_trunc\",\"cwd\":\"/dir\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"first prompt\"}}\n",
            "\n",
            "   \t  \r\n",
            // Corrupt / truncated line in the middle of the stream
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"type\":\"message\",\"role\":\"assista\n",
            // Another invalid json line
            "{{{{bad json\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"second response\"}}\n",
            // Truncated line at the end without trailing newline
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"patch_"
        );
        let s = CodexAdapter::new().parse_str(jsonl, "s_trunc");
        assert_eq!(s.status, crate::model::ParseStatus::Partial);
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[0].parts[0].text.as_deref(), Some("first prompt"));
        assert_eq!(
            s.messages[1].parts[0].text.as_deref(),
            Some("second response")
        );

        let unparseable_notes: Vec<_> = s
            .notes
            .iter()
            .filter(|n| n.message.contains("unparseable line (possibly truncated)"))
            .collect();
        assert_eq!(
            unparseable_notes.len(),
            3,
            "3 truncated/corrupted lines noted"
        );
    }

    #[test]
    fn resilience_empty_and_whitespace_only_input() {
        let s_empty = CodexAdapter::new().parse_str("", "s_empty");
        assert_eq!(s_empty.status, crate::model::ParseStatus::Ok);
        assert_eq!(s_empty.messages.len(), 0);
        assert_eq!(s_empty.segments.len(), 0);
        assert_eq!(s_empty.started_at, None);
        assert_eq!(s_empty.ended_at, None);

        let s_ws = CodexAdapter::new().parse_str("  \n\n\t\r\n   \n", "s_ws");
        assert_eq!(s_ws.status, crate::model::ParseStatus::Ok);
        assert_eq!(s_ws.messages.len(), 0);
        assert_eq!(s_ws.segments.len(), 0);
    }

    #[test]
    fn resilience_missing_null_and_malformed_timestamps() {
        // Session 1: No timestamps anywhere in the file
        let no_ts = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_no_ts\",\"cwd\":\"/dir\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"world\"}}\n"
        );
        let s1 = CodexAdapter::new().parse_str(no_ts, "s_no_ts");
        assert_eq!(s1.status, crate::model::ParseStatus::Ok);
        assert_eq!(s1.started_at, None);
        assert_eq!(s1.ended_at, None);
        assert_eq!(s1.messages[0].ts, None);
        assert_eq!(s1.messages[1].ts, None);

        // Session 2: Mixed timestamps (valid RFC3339, null, integer, invalid string, boolean)
        let mixed_ts = concat!(
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-08-11T10:00:00.000Z\",\"payload\":{\"id\":\"s_mixed_ts\",\"cwd\":\"/dir\",\"model_provider\":\"openai\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":null,\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"prompt 1\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":1723370400,\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"response 1\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"not-a-valid-timestamp\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"prompt 2\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":true,\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"response 2\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-08-11T10:15:30.500Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"response 3\"}}\n"
        );
        let s2 = CodexAdapter::new().parse_str(mixed_ts, "s_mixed_ts");
        assert_eq!(s2.status, crate::model::ParseStatus::Ok);
        assert_eq!(
            s2.started_at,
            crate::adapters::common::epoch_ms("2026-08-11T10:00:00.000Z")
        );
        assert_eq!(
            s2.ended_at,
            crate::adapters::common::epoch_ms("2026-08-11T10:15:30.500Z")
        );
        assert_eq!(s2.messages[0].ts, None, "null timestamp resolves to None");
        assert_eq!(
            s2.messages[1].ts, None,
            "numeric timestamp resolves to None gracefully"
        );
        assert_eq!(
            s2.messages[2].ts, None,
            "invalid string timestamp resolves to None"
        );
        assert_eq!(
            s2.messages[3].ts, None,
            "boolean timestamp resolves to None"
        );
        assert_eq!(
            s2.messages[4].ts,
            crate::adapters::common::epoch_ms("2026-08-11T10:15:30.500Z")
        );
    }

    #[test]
    fn parses_token_totals_sparse_and_nested_formats() {
        // Flat legacy info structure with partial token counts inside event_msg
        let flat_jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_tokens_flat\",\"cwd\":\"/dir\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"input_tokens\":500,\"output_tokens\":120}}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"hello\"}}\n"
        );
        let s1 = CodexAdapter::new().parse_str(flat_jsonl, "s_tokens_flat");
        assert_eq!(s1.status, crate::model::ParseStatus::Ok);
        assert_eq!(s1.total_tokens.input, Some(500));
        assert_eq!(s1.total_tokens.output, Some(120));
        assert_eq!(s1.total_tokens.cache, None);

        // Nested total_token_usage structure with cache write and read inside event_msg
        let nested_jsonl = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s_tokens_nested\",\"cwd\":\"/dir\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input\":1000,\"output\":250,\"cached_input_tokens\":400,\"cache_write_input_tokens\":100}}}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"done\"}}\n"
        );
        let s2 = CodexAdapter::new().parse_str(nested_jsonl, "s_tokens_nested");
        assert_eq!(s2.status, crate::model::ParseStatus::Ok);
        assert_eq!(s2.total_tokens.input, Some(1000));
        assert_eq!(s2.total_tokens.output, Some(250));
        assert_eq!(s2.total_tokens.cache, Some(500));
    }

    #[test]
    fn codex_adapter_capabilities_and_empty_content_handling() {
        let adapter = CodexAdapter::new();
        assert_eq!(adapter.id(), AgentId("codex"));
        let meta = adapter.metadata();
        assert_eq!(meta.display_name, "Codex");
        assert_eq!(meta.format_id, "codex/rollout-jsonl");

        let caps = adapter.capabilities();
        assert!(caps.git_context);
        assert!(!caps.message_tree);
        assert!(caps.encrypted_regions);

        // Empty content produces empty parsed session with default dedupe id
        let parsed = adapter.parse_str("", "default_id");
        assert_eq!(parsed.dedupe_key, "default_id");
        assert!(parsed.messages.is_empty());
        assert_eq!(parsed.status, crate::model::ParseStatus::Ok);

        // Whitespace-only lines are ignored cleanly
        let ws_parsed = adapter.parse_str("   \n\n\t  \n", "ws_id");
        assert_eq!(ws_parsed.dedupe_key, "ws_id");
        assert!(ws_parsed.messages.is_empty());
        assert_eq!(ws_parsed.status, crate::model::ParseStatus::Ok);
    }

    #[test]
    fn codex_adapter_effective_roots_custom_vs_empty() {
        let adapter = CodexAdapter::new();
        let custom_dir = PathBuf::from("/custom/codex/path");
        let custom_roots = DiscoveryRoots::new(vec![custom_dir.clone()]);
        let roots = adapter.roots(&custom_roots);
        assert_eq!(roots, vec![custom_dir]);

        let empty_roots = DiscoveryRoots::new(vec![]);
        let default_roots = adapter.roots(&empty_roots);
        // Default roots derive from CODEX_HOME or HOME or empty
        assert!(default_roots.len() <= 2);
    }

    #[test]
    fn codex_adapter_detect_installation_with_custom_roots() {
        let adapter = CodexAdapter::new();
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        let roots = DiscoveryRoots::new(vec![session_dir.clone()]);
        let detection = adapter.detect_installation(&roots);
        assert!(detection.installed);
        assert_eq!(detection.roots_found, vec![session_dir]);

        let missing = temp.path().join("missing_sessions");
        let missing_roots = DiscoveryRoots::new(vec![missing]);
        let missing_det = adapter.detect_installation(&missing_roots);
        assert!(!missing_det.installed);
        assert!(missing_det.roots_found.is_empty());
    }

    #[test]
    fn codex_adapter_default_and_turn_context_parsing() {
        let adapter = CodexAdapter;
        let jsonl = r#"{"type":"session_meta","timestamp":"2026-08-10T10:00:00.000Z","payload":{"id":"session_123","cwd":"/repo/root"}}
{"type":"turn_context","timestamp":"2026-08-10T10:00:01.000Z","payload":{"model":"o3-mini","cwd":"/repo/root"}}
{"type":"response_item","timestamp":"2026-08-10T10:00:02.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}
"#;
        let session = adapter.parse_str(jsonl, "fallback_id");
        assert_eq!(session.native_session_id.as_deref(), Some("session_123"));
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].model.as_deref(), Some("o3-mini"));
        assert_eq!(session.segments.len(), 1);
        assert_eq!(session.segments[0].model.as_deref(), Some("o3-mini"));
        assert_eq!(session.segments[0].cwd.as_deref(), Some("/repo/root"));
    }

    #[test]
    fn codex_empty_lines_and_whitespace_skips() {
        let adapter = CodexAdapter;
        let jsonl = "\n\n  \n\t\n{\"type\":\"session_meta\",\"timestamp\":\"2026-08-10T10:00:00.000Z\",\"payload\":{\"id\":\"sess_empty_lines\"}}\n\n\n";
        let session = adapter.parse_str(jsonl, "fallback_id");
        assert_eq!(
            session.native_session_id.as_deref(),
            Some("sess_empty_lines")
        );
        assert!(session.messages.is_empty());
        assert_eq!(session.status, crate::model::ParseStatus::Ok);
    }

    #[test]
    fn codex_adapter_metadata_and_capabilities() {
        let adapter = CodexAdapter;
        assert_eq!(adapter.id(), AgentId("codex"));
        let meta = adapter.metadata();
        assert_eq!(meta.display_name, "Codex");
        assert_eq!(meta.format_id, "codex/rollout-jsonl");
        assert_eq!(meta.doc_link, "docs/agents/CODEX.md");

        let caps = adapter.capabilities();
        assert!(caps.messages);
        assert!(caps.thinking);
        assert!(caps.tool_calls);
        assert!(caps.file_events);
        assert!(caps.encrypted_regions);
        assert!(!caps.message_tree);
    }
}
