use super::{invalid_argument, open_vault, tool_error, Ctx};
use lore_core::paths::env_dir;
use lore_memory::vault::Vault;
use lore_transcripts::Agent;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

const BINDING_FIX: &str =
    "Run remember from the original native session with the Lore integration installed.";

#[derive(Serialize, Deserialize)]
struct Session {
    session_id: String,
    transcript_path: PathBuf,
    cwd: PathBuf,
}

pub(super) fn schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "properties": {
            "title": {"type":"string"}, "body": {"type":"string"},
            "receipt": {"type":"string", "description":"Exact words the person wrote in this session."}
        },
        "required":["title","body","receipt"]
    })
}

fn component(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| {
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn call_dir(vault: &Vault, tool_id: &str) -> PathBuf {
    vault.lore_dir().join("remember-calls").join(tool_id)
}

/// Claude can keep its MCP subprocess across /clear. Join the per-call host ID
/// to the native hook, which still knows the current session and working tree.
pub(crate) fn remember_hook(input: &Value) -> bool {
    if !matches!(
        input["tool_name"].as_str(),
        Some("mcp__lore__remember" | "mcp__plugin_lore_lore__remember")
    ) {
        return false;
    }
    if input["hook_event_name"] == "PreToolUse" {
        let _ = save_hook(input);
    }
    true
}

fn save_hook(input: &Value) -> Option<()> {
    let id = component(&input["tool_use_id"])?;
    let session_id = component(&input["session_id"])?;
    let session = Session {
        session_id: session_id.to_owned(),
        transcript_path: PathBuf::from(input["transcript_path"].as_str()?),
        cwd: PathBuf::from(input["cwd"].as_str()?),
    };
    let vault = open_vault().ok()?;
    let dir = call_dir(&vault, id);
    fs::create_dir_all(&dir).ok()?;
    let temp = tempfile::NamedTempFile::new_in(&dir).ok()?;
    serde_json::to_writer(temp.as_file(), &session).ok()?;
    temp.persist(dir.join(session_id)).ok()?;
    Some(())
}

fn profile(variable: &str, fallback: &str) -> Option<PathBuf> {
    env_dir(variable)
        .or_else(|| env_dir("HOME").map(|home| home.join(fallback)))
        .filter(|path| path.is_absolute())
}

fn claude_session(vault: &Vault, meta: &Value) -> Option<Session> {
    let dir = call_dir(vault, component(&meta["claudecode/toolUseId"])?);
    let mut entries = fs::read_dir(&dir).ok()?;
    let file = entries.next()?.ok()?.path();
    if entries.next().is_some() {
        return None;
    }
    let mut session: Session = serde_json::from_reader(File::open(&file).ok()?).ok()?;
    let _ = fs::remove_file(&file);
    let _ = fs::remove_dir(&dir);
    let projects = profile("CLAUDE_CONFIG_DIR", ".claude")?
        .join("projects")
        .canonicalize()
        .ok()?;
    session.transcript_path = session.transcript_path.canonicalize().ok()?;
    let path = &session.transcript_path;
    if path.parent()?.parent()? != projects
        || path.extension()? != "jsonl"
        || path.file_stem()?.to_str()? != session.session_id
        || !session.cwd.is_absolute()
    {
        return None;
    }
    Some(session)
}

fn codex_session(meta: &Value) -> Option<Session> {
    let thread = component(&meta["threadId"])?;
    let home = profile("CODEX_HOME", ".codex")?;
    let db = env_dir("CODEX_SQLITE_HOME")
        .unwrap_or_else(|| home.clone())
        .join("state_5.sqlite");
    let index = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let (file, cwd): (String, String) = index
        .query_row(
            "SELECT rollout_path, cwd FROM threads WHERE id = ?1",
            [thread],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()?;
    let file = Path::new(&file).canonicalize().ok()?;
    let sessions = home.join("sessions").canonicalize().ok()?;
    if !file.starts_with(sessions) || file.extension()? != "jsonl" {
        return None;
    }
    let header = BufReader::new(File::open(&file).ok()?)
        .lines()
        .next()?
        .ok()?;
    let header: Value = serde_json::from_str(&header).ok()?;
    let payload = &header["payload"];
    let current = match meta.get("sessionId") {
        Some(id) => component(id)?,
        None => thread,
    };
    if header["type"] != "session_meta"
        || payload["id"] != thread
        || payload
            .get("session_id")
            .map_or(thread != current, |id| id != current)
    {
        return None;
    }
    // The writer checks the owner turn against the workspace in the native thread index.
    let cwd = PathBuf::from(cwd);
    cwd.is_absolute().then(|| Session {
        session_id: thread.to_owned(),
        transcript_path: file,
        cwd,
    })
}

pub(super) fn remember(ctx: &Ctx, args: &Value, meta: &Value) -> Result<Value, Value> {
    let text = |key: &str| {
        args[key]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| invalid_argument(key, "must contain text"))
    };
    let (title, body, receipt) = (text("title")?, text("body")?, text("receipt")?);
    let vault = open_vault()?;
    let (agent, session) = match ctx.client.as_deref() {
        Some("claude-code") => (Agent::Claude, claude_session(&vault, meta)),
        Some("codex-mcp-client") => (Agent::Codex, codex_session(meta)),
        _ => {
            return Err(tool_error(
                "session_unbound",
                "Unsupported native client",
                BINDING_FIX,
            ))
        }
    };
    let session = session.ok_or_else(|| {
        tool_error(
            "session_unbound",
            "Native session metadata could not be verified",
            BINDING_FIX,
        )
    })?;
    let remember = crate::learn::Remember {
        agent,
        session: &session.session_id,
        title,
        body,
        receipt,
    };
    let wrote = crate::learn::file_session(
        &vault,
        &session.transcript_path,
        &session.cwd,
        Some(remember),
    )
    .map_err(|e| {
        tool_error(
            "remember_failed",
            e,
            "Check the exact owner quote and the current repository.",
        )
    })?;
    if wrote {
        sync_in_background(&vault);
    }
    Ok(json!({"written": wrote}))
}

fn sync_in_background(vault: &Vault) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Ok(mut worker) = Command::new(exe)
        .arg("sync")
        .arg("--vault")
        .arg(vault.root())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    else {
        return;
    };
    let _ = std::thread::Builder::new().spawn(move || worker.wait());
}
