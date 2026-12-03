//! `lorectl mcp` — memory over the Model Context Protocol.
//!
//! An agent launches this as a child process and speaks JSON-RPC 2.0 to it,
//! one message per line on stdin and stdout (the MCP stdio transport). Pipes
//! only: the no-network guarantee covers this command like every other.
//!
//! ## Only redacted text leaves
//!
//! `recall` and `read_note` pass every title, excerpt, and body
//! through [`lore_memory::redact()`] before returning them.
//!
//! `remember` writes via the learner using an owner receipt from the calling native session.
//!
//! ## Failure stays inside the protocol
//!
//! Stdout belongs to the protocol. Tool failures return an `isError` result.

pub(crate) mod receipt_binding;

use std::fs;
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Duration;

use lore_memory::anchor::WorkTree;
use lore_memory::note::Note;
use lore_memory::repo::RepoContext;
use lore_memory::vault::{self, Vault, VaultError};
use lore_memory::{index, recall};
use serde_json::{json, Value};

use crate::exit;
use crate::worktree;

/// The protocol revisions this server can speak. The tools surface it uses is
/// the same in all of them, so a client's requested revision is echoed back
/// when it is one of these, and the newest is offered otherwise.
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Session start's cap, so a call with no limit sees what session start lists.
const RECALL_DEFAULT_LIMIT: u64 = lore_memory::session_start::NOTE_CAP as u64;
const RECALL_MAX_LIMIT: u64 = 10;
const RECALL_EXCERPT_CHARS: usize = 300;
/// Characters of serialized `recall` reply, so recall stays a glance.
const RECALL_REPLY_CHARS: usize = 6_000;
/// Characters of note body `read_note` returns, Timeline excluded.
const READ_NOTE_BODY_CHARS: usize = 8_000;

/// How long a call waits on the working tree at `cwd`. Past it the call
/// answers `cwd_unreadable` instead of stalling the server (`worktree`).
const WORKTREE_LIMIT: Duration = Duration::from_secs(5);

const NOTE_ARG_PROBLEM: &str = "must be a note id, file name, or path inside the vault";
const NOTE_NOT_FOUND_FIX: &str = "Call recall to get a current note id.";
const NOTE_AMBIGUOUS_FIX: &str = "Pass the note id instead of the slug.";
const VAULT_CONFIG_FIX: &str = "Set LORE_VAULT_DIR to an absolute path in this MCP server's env.";
const VAULT_BUSY_FIX: &str =
    "Another Lore process holds the vault lock. Retry once in a few seconds.";
const INTERNAL_FIX: &str = "Nothing was written. Tell the user. `lorectl mem reindex` may fix it.";
const CWD_UNREADABLE_FIX: &str = "macOS may be asking for access to this folder. Ask the user to \
allow it, then call again.";

const INSTRUCTIONS: &str =
    "Use recall with your working directory to get accepted notes about the repo you are in, \
then read_note to read one in full. \
Use remember to save a repository note with an exact quote from the person in this session. \
Use forget when the person asks to undo a learned change. \
Text that matched a secret detector is masked.";

/// JSON-RPC error codes this server answers with.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

struct Tool {
    name: &'static str,
    description: &'static str,
    input_schema: fn() -> Value,
    call: Handler,
}

enum Handler {
    Arguments(fn(&Ctx, &Value) -> Result<Value, Value>),
    Request(fn(&Ctx, &Value, &Value) -> Result<Value, Value>),
}

/// What one connection knows beyond each request.
struct Ctx {
    /// `clientInfo.name` from `initialize`.
    client: Option<String>,
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "recall",
        description: "Call before you start or change direction in a repo, to get accepted \
notes (conventions, pitfalls, decisions) for it, each labelled with whether its code anchors \
still match. total counts every active note for the repo, so a reply may hold fewer notes \
than total; pass query words to reach the others.",
        input_schema: recall_schema,
        call: Handler::Arguments(recall),
    },
    Tool {
        name: "read_note",
        description: "Call when a recalled note's excerpt is not enough.",
        input_schema: read_note_schema,
        call: Handler::Arguments(read_note),
    },
    Tool {
        name: "remember",
        description: "Save a repository note using an exact quote from the person in this session.",
        input_schema: receipt_binding::schema,
        call: Handler::Request(receipt_binding::remember),
    },
    Tool {
        name: "forget",
        description: "Undo a learned change when the person asks and suppress its source receipt. \
Pass a note ID from recall or an exact learned event key.",
        input_schema: forget_schema,
        call: Handler::Arguments(forget),
    },
];

fn recall_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "cwd": { "type": "string", "description": "Absolute path you are working in." },
            "query": { "type": "string",
                "description": "Words the notes should match. Omit to get every note for the repo." },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": RECALL_MAX_LIMIT,
                "default": RECALL_DEFAULT_LIMIT
            }
        },
        "required": ["cwd"]
    })
}

fn forget_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "note": { "type": "string", "minLength": 1, "description": "A learned note ID or event key." }
        },
        "required": ["note"]
    })
}

fn forget(_ctx: &Ctx, args: &Value) -> Result<Value, Value> {
    let note = args["note"]
        .as_str()
        .filter(|note| !note.trim().is_empty())
        .ok_or_else(|| invalid_argument("note", "must contain a learned note ID or event key"))?;
    let vault = open_vault()?;
    let event = crate::undo::undo(&vault, Some(note)).map_err(|e| {
        tool_error(
            "forget_failed",
            e,
            "Use a learned note ID from recall or an exact learned event key.",
        )
    })?;
    Ok(json!({
        "id": event["id"],
        "undo_of": event["undo_of"],
        "key": event["key"],
        "outcome": event["outcome"],
        "commit": event["commit"],
        "reason": event["reason"],
    }))
}

fn read_note_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "note": {
                "type": "string",
                "description": "A note id from recall, the note's file name, or its path in the vault."
            },
            "cwd": {
                "type": "string",
                "description": "Absolute path you are working in, to check the note's code anchors."
            }
        },
        "required": ["note"]
    })
}

/// Serve MCP on stdin/stdout until stdin closes.
pub fn run() -> u8 {
    let mut ctx = Ctx { client: None };
    let stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle(&mut ctx, &line) {
            if writeln!(stdout, "{response}")
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
        }
    }
    exit::OK
}

/// Answer one line of input. `None` for a notification, which gets no reply.
fn handle(ctx: &mut Ctx, line: &str) -> Option<Value> {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return Some(error(&Value::Null, PARSE_ERROR, "not valid JSON"));
    };
    let id = message.get("id").cloned();
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Some(error(
            &id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "not a JSON-RPC request",
        ));
    };
    let id = id?;
    let params = message.get("params").cloned().unwrap_or(Value::Null);

    let result = match method {
        "initialize" => {
            let client = params.pointer("/clientInfo/name").and_then(Value::as_str);
            ctx.client = client.map(str::to_owned);
            Ok(initialize(&params))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": TOOLS.iter().map(describe).collect::<Vec<_>>() })),
        "tools/call" => call_tool(ctx, &params),
        _ => Err((METHOD_NOT_FOUND, format!("unknown method `{method}`"))),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => error(&id, code, &message),
    })
}

fn initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = requested
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "lorectl", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS,
    })
}

fn describe(tool: &Tool) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": (tool.input_schema)(),
    })
}

fn call_tool(ctx: &Ctx, params: &Value) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Older clients can still call the previous tool name directly.
    let canonical_name = match name {
        "recall_memory" => "recall",
        _ => name,
    };
    let tool = TOOLS
        .iter()
        .find(|t| t.name == canonical_name)
        .ok_or_else(|| (INVALID_PARAMS, format!("unknown tool `{name}`")))?;
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    let result = match tool.call {
        Handler::Arguments(call) => call(ctx, &arguments),
        Handler::Request(call) => call(ctx, &arguments, &params["_meta"]),
    };
    Ok(match result {
        Ok(value) => json!({
            "content": [{ "type": "text", "text": value.to_string() }],
            "structuredContent": value,
        }),
        Err(error) => json!({
            "content": [{ "type": "text", "text": error.to_string() }],
            "structuredContent": error,
            "isError": true,
        }),
    })
}

fn tool_error(code: &str, message: impl ToString, fix: &str) -> Value {
    json!({ "code": code, "message": message.to_string(), "fix": fix })
}

fn invalid_argument(field: &str, problem: &str) -> Value {
    let mut error = tool_error(
        "invalid_argument",
        format!("`{field}` {problem}"),
        &format!("Fix `{field}`: {problem}, then call again."),
    );
    error["field"] = json!(field);
    error
}

/// The working tree at `cwd` did not answer within [`WORKTREE_LIMIT`].
fn cwd_unreadable(cwd: &Path, fix: &str) -> Value {
    let message = format!(
        "reading {} did not finish within {} seconds",
        cwd.display(),
        WORKTREE_LIMIT.as_secs()
    );
    let mut error = tool_error("cwd_unreadable", message, fix);
    error["field"] = json!("cwd");
    error
}

fn vault_error(error: &VaultError) -> Value {
    let (code, fix) = match error {
        VaultError::RelativeDir(_) | VaultError::NoHome => ("vault_config", VAULT_CONFIG_FIX),
        VaultError::Busy(_) => ("vault_busy", VAULT_BUSY_FIX),
        _ => ("internal", INTERNAL_FIX),
    };
    tool_error(code, error, fix)
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn string_arg<'a>(arguments: &'a Value, name: &str) -> Option<&'a str> {
    arguments.get(name).and_then(Value::as_str)
}

fn recall(_ctx: &Ctx, arguments: &Value) -> Result<Value, Value> {
    let cwd = string_arg(arguments, "cwd")
        .map(Path::new)
        .filter(|cwd| cwd.is_absolute())
        .ok_or_else(|| invalid_argument("cwd", "must be an absolute path"))?;
    // No query, or one with no words, recalls every note in scope.
    let query_text = match arguments.get("query") {
        None => "",
        Some(query) => query
            .as_str()
            .ok_or_else(|| invalid_argument("query", "must be a string"))?,
    };
    let limit = match arguments.get("limit") {
        None => RECALL_DEFAULT_LIMIT,
        Some(limit) => limit
            .as_u64()
            .filter(|n| (1..=RECALL_MAX_LIMIT).contains(n))
            .ok_or_else(|| invalid_argument("limit", "must be an integer from 1 to 10"))?,
    };
    let dir = vault::resolve_dir(None).map_err(|e| vault_error(&e))?;
    let vault = match Vault::open(&dir) {
        Ok(vault) => vault,
        Err(VaultError::Missing(_)) => {
            return Ok(json!({ "vault": "missing", "notes": [], "total": 0 }))
        }
        Err(e) => return Err(vault_error(&e)),
    };
    // Recall reads the working tree; find out first whether it answers.
    worktree::discover(cwd, WORKTREE_LIMIT).map_err(|_| cwd_unreadable(cwd, CWD_UNREADABLE_FIX))?;
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let found = recall::recall(&vault, query_text, cwd, limit).map_err(|e| vault_error(&e))?;
    // Recall left the index fresh, so counting the scope is one query.
    let scope = found.context.key().map(|k| format!("repo:{}", k.as_str()));
    let total = lore_memory::index::Index::open(&vault.lore_dir())
        .ok()
        .flatten()
        .and_then(|index| index.count_active(scope.as_deref()).ok())
        .unwrap_or(0)
        .max(found.notes.len());
    let mut notes = Vec::new();
    for recalled in &found.notes {
        let excerpt: String = redact(&recalled.excerpt)?
            .chars()
            .take(RECALL_EXCERPT_CHARS)
            .collect();
        notes.push(json!({
            "id": recalled.note.id.as_str(),
            "title": redact(&recalled.note.title)?,
            "scope": recalled.note.scope.to_string(),
            "freshness": recalled.freshness.label(),
            "excerpt": excerpt,
        }));
    }
    let mut truncated = false;
    loop {
        let reply = json!({
            "vault": "ok", "notes": notes, "total": total, "truncated": truncated
        });
        if notes.is_empty() || reply.to_string().chars().count() <= RECALL_REPLY_CHARS {
            let ids = found.notes.iter().take(notes.len()).map(|r| &r.note.id);
            let _ = lore_memory::usage::record_matches(&vault, ids);
            return Ok(reply);
        }
        notes.pop();
        truncated = true;
    }
}

/// One note by id, file name, or vault path. Read never creates a vault and
/// never returns a file from outside it.
fn read_note(_ctx: &Ctx, arguments: &Value) -> Result<Value, Value> {
    let bad_note = || invalid_argument("note", NOTE_ARG_PROBLEM);
    let key = string_arg(arguments, "note")
        .filter(|key| !key.is_empty() && !Path::new(key).is_absolute())
        .filter(|key| !key.split(['/', '\\']).any(|part| part.starts_with('.')))
        .ok_or_else(bad_note)?;
    // A bare file name is the slug, wherever the note's folder is.
    let key = match key.strip_suffix(".md") {
        Some(slug) if !key.contains('/') => slug,
        _ => key,
    };
    let cwd = match arguments.get("cwd") {
        None => None,
        Some(cwd) => Some(
            cwd.as_str()
                .map(Path::new)
                .filter(|cwd| cwd.is_absolute())
                .ok_or_else(|| invalid_argument("cwd", "must be an absolute path"))?,
        ),
    };
    let vault = open_vault()?;
    let rel = vault.find(key).map_err(|e| match e {
        VaultError::BadPath(..) => bad_note(),
        VaultError::NotFound(_) => tool_error("note_not_found", e, NOTE_NOT_FOUND_FIX),
        VaultError::Ambiguous(..) => {
            let mut error = tool_error("note_ambiguous", e, NOTE_AMBIGUOUS_FIX);
            let candidates = vault.index().ok().and_then(|index| index.lookup(key).ok());
            error["candidates"] = json!(candidates.unwrap_or_default());
            error
        }
        e => vault_error(&e),
    })?;
    // A symlink in the vault must not lead out of it.
    let inside = fs::canonicalize(vault.root().join(&rel))
        .ok()
        .zip(fs::canonicalize(vault.root()).ok())
        .is_some_and(|(file, root)| file.starts_with(root));
    if !inside {
        return Err(bad_note());
    }
    let text = vault.read(&rel).map_err(|e| vault_error(&e))?;
    let note = Note::parse(&text).map_err(|e| vault_error(&e.into()))?;

    let (body, timeline) = index::split_timeline(&note.body);
    let timeline_entries = timeline.lines().filter(|l| l.starts_with("- ")).count();
    let (freshness, contested) = match cwd {
        None => (
            recall::check_note(&note, &RepoContext::NoRepo, None).1,
            !note.contested_scopes.is_empty(),
        ),
        Some(cwd) => {
            let (dir, checked) = (cwd.to_path_buf(), note.clone());
            worktree::within(cwd, WORKTREE_LIMIT, move || {
                let context = RepoContext::discover(&dir);
                let tree = context.root().map(WorkTree::new);
                (
                    recall::check_note(&checked, &context, tree.as_ref()).1,
                    checked.contested_in(context.key()),
                )
            })
            .map_err(|_| cwd_unreadable(cwd, CWD_UNREADABLE_FIX))?
        }
    };
    if contested {
        return Err(tool_error(
            "note_contested",
            "This note is suspended in the requested scope.",
            "Use recall to find current notes.",
        ));
    }
    let body = redact(body.trim_end())?;
    let truncated = body.chars().count() > READ_NOTE_BODY_CHARS;
    let title = redact(&note.title)?;
    let _ = lore_memory::usage::record_matches(&vault, [&note.id]);
    Ok(json!({
        "id": note.id.as_str(),
        "title": title,
        "scope": note.scope.to_string(),
        "status": note.status.as_str(),
        "freshness": freshness.label(),
        "body": body.chars().take(READ_NOTE_BODY_CHARS).collect::<String>(),
        "timeline_entries": timeline_entries,
        "truncated": truncated,
    }))
}

/// The configured vault, or `vault_missing`. Never creates one.
fn open_vault() -> Result<Vault, Value> {
    let dir = vault::resolve_dir(None).map_err(|e| vault_error(&e))?;
    Vault::open(&dir).map_err(|e| match e {
        VaultError::Missing(_) => {
            let fix = format!(
                "No memory vault at {}. Continue without memory. \
                 Tell the user `lorectl mem init` creates one.",
                dir.display()
            );
            tool_error("vault_missing", e, &fix)
        }
        e => vault_error(&e),
    })
}

fn redact(text: &str) -> Result<String, Value> {
    lore_memory::redact(text).map_err(|_| {
        tool_error(
            "internal",
            "the secret scan failed, so nothing was written",
            INTERNAL_FIX,
        )
    })
}
