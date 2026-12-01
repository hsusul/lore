//! `lorectl hook <EVENT>` — the entry point an agent calls, not a person.
//!
//! ## The rule that shapes everything here
//!
//! A hook runs inside someone's coding session. If it is slow, the session
//! stalls; if it fails, the agent may refuse to start. Neither is a price worth
//! paying for a status line. So this command is **bounded and always
//! succeeds**. A missing vault or an unfamiliar event does not prevent the
//! session from starting.
//!
//! That is a deliberate inversion of the rest of the CLI, where a wrong
//! invocation is a usage error. Here the caller is a machine that cannot act on
//! the distinction, and a broken session is a far worse outcome than a missing
//! notice.
//!
//! ## What it says, and when it says nothing
//!
//! `session-start` lists the accepted memory notes that apply where the
//! session runs, each with its freshness label, followed by recent learning
//! notices. It uses the `cwd` of the hook JSON on stdin, else the process's
//! own. Recall may refresh the vault's derived index under `.lore/`, the same
//! cache `lorectl mem recall` keeps, and waits at most `LOCK_WAIT` for it.
//!
//! `prompt` runs when a person sends a prompt. It recalls the notes that share
//! words with the prompt (see [`PROMPT_NOTE_CAP`] for which) and prints them
//! as the UserPromptSubmit `additionalContext` reply, so a lesson arrives
//! next to the request it is about rather than far back at session start.
//! A prompt with no content words, such as "yes", prints nothing. Nor does
//! a turn the host wrote rather than the person, such as a background task's
//! `<task-notification>` or a usage-limit note: recall reads only the
//! person's words, as the miner does (`lore_memory::mine::persons_words`),
//! so a typed request with a notification block in it recalls on the typed
//! words alone.
//!
//! `pre-edit` runs before a tool changes a file. It reads `tool_input.file_path`
//! (or `notebook_path`) from the hook JSON, or for Codex's `apply_patch` every
//! file the patch text in `tool_input` adds, updates, deletes, or
//! moves to, and prints the accepted notes anchored to those files, each with
//! its freshness label, as the PreToolUse `additionalContext` reply Claude
//! Code and Codex pass to the model. It never answers with a permission
//! decision, so it cannot allow or block the edit. No note on those files
//! prints nothing.
//!
//! `pre-tool` runs before any tool call the plugins route to it (shell
//! commands and file writes). It first checks the `enforce` rules of the
//! active notes in scope, global and the repository at `cwd`
//! (`lore_memory::enforce`). A `write` rule looks only at the lines a call
//! adds: for a `Write`, the lines of its content the file on disk (a path
//! relative to `cwd`, at most 2 MB, read only) does not already hold; for an
//! `Edit`, the lines of `new_string` not in `old_string`. The first rule the
//! call matches makes it print a
//! PreToolUse `deny` naming the note, and nothing else. When no rule matches,
//! it prints what `pre-edit` would for the same input, so one hook carries
//! both and an edit starts one process, not two. Reading the rules reads only
//! note files that have an `enforce:` key; an unreadable vault, or a rule
//! that does not parse, blocks nothing. `pre-edit` stays for configs
//! written before `pre-tool` existed.
//!
//! All four record the note ids they print for the hook JSON's `session_id`
//! (`lore_memory::shown`). `prompt` skips a note the session was already
//! shown. `session-start` and `pre-edit` print theirs regardless: the first
//! comes before anything else, and the second exists to repeat a note at the
//! moment its file is touched.
//!
//! Every part that reads the working tree at `cwd` first asks whether it
//! answers within [`WORKTREE_LIMIT`] (`crate::worktree`): macOS can hold an
//! open under Desktop or Documents until a person answers a privacy prompt.
//! One that does not answer is left out, as if `cwd` were not a repository:
//! `pre-tool` then checks only global rules, and a `Write` whose file on disk
//! cannot be read in time counts every line it writes as added.
//!
//! `session-end` detaches the learner when the hook supplies an absolute
//! `transcript_path`. The learner reads that file directly and writes to the vault.
//! After printing its notes, session start wakes the learner to catch up on
//! native transcripts whose end hook was missed.
//!
//! No hook scans in the foreground. A scan is unbounded — it can walk hundreds
//! of megabytes — and taking that time inside a hook would make Lore the reason
//! a session is slow to begin or end.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lore_memory::enforce::{self, Rules, ToolCall};
use lore_memory::mine;
use lore_memory::note::{RelPath, Scope};
use lore_memory::recall;
use lore_memory::session_start::{self, line};
use lore_memory::shown::Shown;
use lore_memory::vault::{self, Vault};

use crate::cli::Invocation;
use crate::exit::{self, CliError};
use crate::worktree;

/// The event names this build understands.
///
/// An unknown event is not an error: agents add hook points over time, and a
/// Lore that refused an unfamiliar one would break sessions on upgrade.
const SESSION_START: &str = "session-start";
const SESSION_END: &str = "session-end";
const PRE_EDIT: &str = "pre-edit";
const PRE_TOOL: &str = "pre-tool";
const PROMPT: &str = "prompt";
const REFRESH_PROMPT_INDEX: &str = "refresh-prompt-index";
const PROMPT_REFRESH_WORKER: &str = "LORE_PROMPT_REFRESH_WORKER";
const PENDING_REFRESH: &str = "prompt-refresh.pending";

/// At most this many notes before an edit, in at most this many bytes.
const EDIT_NOTE_CAP: usize = 5;
const EDIT_CHAR_CAP: usize = 1_000;
/// At most this many notes for a prompt, in at most this many bytes.
const PROMPT_NOTE_CAP: usize = 3;
const PROMPT_CHAR_CAP: usize = 800;
/// Recall this many for a prompt, so notes already shown can be skipped.
const PROMPT_CANDIDATES: usize = 10;
/// Hook JSON past this many bytes is not read.
const STDIN_CAP: u64 = 1 << 20;
/// How long a hook waits on the working tree at `cwd` before going on
/// without it. Well inside the 10 s the plugins allow the hook.
const WORKTREE_LIMIT: Duration = Duration::from_secs(1);

/// The agent may wait for both the hook process and its output pipes.
#[allow(
    clippy::zombie_processes,
    reason = "the hook exits and init reaps its detached worker"
)]
fn wake_learner(file: Option<&Path>, cwd: Option<&Path>, active: Option<&str>) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    if std::env::var_os("LORE_LEARN_WORKER").is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut worker = Command::new(exe);
    if file.is_none() {
        // A detached hook may be launched outside the agent's repository.
        worker.env(
            "LORE_CONSOLIDATE_CWD",
            cwd.filter(|path| path.is_absolute())
                .unwrap_or(Path::new("")),
        );
    } else if let Some(repo) = cwd {
        if !repo.is_absolute() {
            return;
        }
        worker.current_dir(repo);
    }
    if let Some(id) = active {
        worker.env("LORE_LEARN_ACTIVE_SESSION", id);
    }
    worker.arg("learn");
    match file {
        Some(file) => worker.arg("--").arg(file),
        None => worker.arg("--catch-up"),
    };
    let _ = worker
        .env("LORE_LEARN_WORKER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
}

/// Run a hook event. Always returns `Ok(exit::OK)`.
pub fn run(invocation: &Invocation) -> Result<u8, CliError> {
    let event = invocation.operand.as_deref().unwrap_or_default();
    if event == SESSION_START {
        let input = hook_input();
        let supplied_cwd = input.cwd.is_some();
        let cwd = input.cwd.or_else(|| std::env::current_dir().ok());
        let cwd = cwd.filter(|cwd| worktree::discover(cwd, WORKTREE_LIMIT).is_ok());
        let mut stdout = std::io::stdout().lock();
        memory_notes(
            cwd.as_deref(),
            input.session_id.as_deref(),
            input.client,
            &mut stdout,
        );
        let _ = stdout.flush();
        drop(stdout);
        let worker_cwd = cwd.as_deref().filter(|_| supplied_cwd);
        wake_learner(None, worker_cwd, input.session_id.as_deref());
    } else if event == SESSION_END {
        let json = stdin_json().unwrap_or_default();
        let transcript = json
            .get("transcript_path")
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        if let Some(file) = transcript.as_deref().filter(|file| file.is_absolute()) {
            wake_learner(
                Some(file),
                json.get("cwd")
                    .and_then(serde_json::Value::as_str)
                    .map(Path::new),
                None,
            );
        }
    } else if event == PRE_EDIT {
        if let Some(text) = anchored_notes(&hook_input()) {
            reply("PreToolUse", &text);
        }
    } else if event == PRE_TOOL {
        let json = stdin_json().unwrap_or_default();
        if crate::mcp::receipt_binding::remember_hook(&json) {
            return Ok(exit::OK);
        }
        let input = read_input(&json);
        if let Some(reason) = denial(&json, &input) {
            let reply = serde_json::json!({ "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason } });
            let _ = writeln!(std::io::stdout().lock(), "{reply}");
        } else if let Some(text) = anchored_notes(&input) {
            reply("PreToolUse", &text);
        }
    } else if event == REFRESH_PROMPT_INDEX {
        if std::env::var_os(PROMPT_REFRESH_WORKER).is_some() {
            run_prompt_refresh();
        }
    } else if event == PROMPT {
        if let Some(text) = prompt_notes(&hook_input()) {
            reply("UserPromptSubmit", &text);
        }
    }
    Ok(exit::OK)
}

/// Print `text` as the `additionalContext` of a hook reply for `event`.
/// Plain stdout before a tool call reaches no model; this field does.
fn reply(event: &str, text: &str) {
    let reply = serde_json::json!({ "hookSpecificOutput": {
        "hookEventName": event, "additionalContext": text } });
    let _ = writeln!(std::io::stdout().lock(), "{reply}");
}

/// What an agent's hook JSON on stdin says, as far as this hook uses it.
#[derive(Default)]
struct HookInput {
    /// The absolute `cwd`.
    cwd: Option<PathBuf>,
    session_id: Option<String>,
    client: &'static str,
    /// The files a tool is about to change, as the agent wrote them.
    file_paths: Vec<PathBuf>,
    /// What the person just sent.
    prompt: Option<String>,
}

/// The reason the first `enforce` rule in scope that matches the tool call in
/// `json` gives, or `None` when none does or the vault cannot be read.
fn denial(json: &serde_json::Value, input: &HookInput) -> Option<String> {
    let name = json.get("tool_name").and_then(serde_json::Value::as_str)?;
    let tool_input = json.get("tool_input").cloned().unwrap_or_default();
    if ToolCall::from_tool(name, &tool_input).is_empty() {
        return None;
    }
    let vault = Vault::open(&vault::resolve_dir(None).ok()?).ok()?;
    let rules = Rules::load(&vault).ok()?;
    if rules.rules.is_empty() {
        return None;
    }
    let cwd = input.cwd.clone().or_else(|| std::env::current_dir().ok())?;
    // A `Write` matches only the lines the file does not already hold, so
    // rewriting a file never trips on text that was there before.
    let existing = (name == "Write")
        .then(|| {
            tool_input
                .get("file_path")
                .and_then(serde_json::Value::as_str)
        })
        .flatten()
        .filter(|path| !path.is_empty())
        .and_then(|path| {
            let file = cwd.join(path);
            worktree::within(&cwd, WORKTREE_LIMIT, move || enforce::read_existing(&file))
                .ok()
                .flatten()
        });
    let call = ToolCall::from_tool_over(name, &tool_input, existing.as_deref());
    let repo_rules = (rules.rules.iter())
        .any(|rule| !matches!(rule.scope, Scope::Global) || !rule.contested_scopes.is_empty());
    let in_scope = if repo_rules && worktree::discover(&cwd, WORKTREE_LIMIT).is_err() {
        let global = rules.rules.iter();
        global
            .filter(|rule| matches!(rule.scope, Scope::Global) && rule.contested_scopes.is_empty())
            .collect()
    } else {
        rules.in_scope(&cwd)
    };
    let (rule, found) = enforce::first_denial(&in_scope, &call)?;
    Shown::open(&vault, input.session_id.as_deref()).record([rule.id.as_str()]);
    Some(enforce::deny_reason(rule, found))
}

/// The hook JSON on stdin. Anything unreadable reads as empty.
fn hook_input() -> HookInput {
    read_input(&stdin_json().unwrap_or_default())
}

/// What `json`, an agent's hook JSON, says.
fn read_input(json: &serde_json::Value) -> HookInput {
    let text = |key: &str| json.get(key).and_then(serde_json::Value::as_str);
    let client = match std::env::var("LORE_HOOK_HOST").as_deref() {
        Ok("codex") => "codex",
        Ok("claude") => "claude",
        _ => match text("transcript_path")
            .and_then(|p| Path::new(p).file_name())
            .and_then(|s| s.to_str())
        {
            Some(name) if name.starts_with("rollout-") => "codex",
            Some(name) if name.ends_with(".jsonl") => "claude",
            _ if json.get("permission_mode").is_some() => "claude",
            _ if std::env::var_os("CODEX_THREAD_ID").is_some() => "codex",
            _ if std::env::var_os("CLAUDE_PROJECT_DIR").is_some() => "claude",
            _ => "unknown",
        },
    };
    HookInput {
        client,
        cwd: text("cwd")
            .map(PathBuf::from)
            .filter(|cwd| cwd.is_absolute()),
        session_id: text("session_id")
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        file_paths: if text("tool_name") == Some("apply_patch") {
            let input = json.get("tool_input");
            let patch = input
                .and_then(|ti| {
                    ["command", "input", "patch"]
                        .iter()
                        .find_map(|key| ti.get(key).and_then(serde_json::Value::as_str))
                        .or_else(|| ti.as_str())
                })
                .unwrap_or_default();
            enforce::patch_paths(patch)
                .into_iter()
                .map(PathBuf::from)
                .collect()
        } else {
            ["/tool_input/file_path", "/tool_input/notebook_path"]
                .iter()
                .find_map(|at| json.pointer(at).and_then(serde_json::Value::as_str))
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .into_iter()
                .collect()
        },
        prompt: text("prompt").map(str::to_owned),
    }
}

/// The first JSON value on stdin. A terminal is never read, so a person
/// running the hook is not left waiting. Reading stops at the end of that
/// value, not at end of file: a parent that keeps the pipe open, or a child
/// that inherited its write end, would otherwise hold every hook until it
/// exits.
fn stdin_json() -> Option<serde_json::Value> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return None;
    }
    let reader = stdin.lock().take(STDIN_CAP);
    serde_json::Deserializer::from_reader(reader)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()
}

/// The notes section for `cwd`, or `None` when there is nothing to add. The
/// notes it holds are recorded as shown to `session_id`.
fn memory_notes(
    cwd: Option<&Path>,
    session_id: Option<&str>,
    client: &str,
    out: &mut impl Write,
) -> Option<()> {
    let vault = Vault::open(&vault::resolve_dir(None).ok()?).ok()?;
    let found = session_start::session_start(&vault, cwd?).ok()??;
    let shown = found.notes.iter().take(found.shown);
    Shown::open(&vault, session_id).record(shown.map(|r| r.note.id.as_str()));
    out.write_all(found.text.as_bytes()).ok()?;
    crate::log::write_notices(&vault, &found.context, client, session_id, out)
}

/// The notes that match what the person just sent and the session has not
/// been shown, or `None` when there are none. See [`PROMPT_NOTE_CAP`].
fn prompt_notes(input: &HookInput) -> Option<String> {
    let prompt = mine::persons_words(input.prompt.as_deref()?)?;
    let vault = Vault::open(&vault::resolve_dir(None).ok()?).ok()?;
    prompt_notes_in(&vault, input, &prompt)
}

fn prompt_notes_in(vault: &Vault, input: &HookInput, prompt: &str) -> Option<String> {
    let notes = if vault
        .lore_dir()
        .join(lore_memory::index::INDEX_FILE)
        .is_file()
    {
        cached_prompt_notes(vault, input, prompt)
    } else {
        None
    };
    wake_prompt_index(vault);
    notes
}

fn cached_prompt_notes(vault: &Vault, input: &HookInput, prompt: &str) -> Option<String> {
    let cwd = input.cwd.clone().or_else(|| std::env::current_dir().ok())?;
    let context = worktree::discover(&cwd, WORKTREE_LIMIT).ok()?;
    let mut shown = Shown::open(vault, input.session_id.as_deref());
    let notes = recall::for_prompt(vault, prompt, &context, PROMPT_CANDIDATES, |id| {
        shown.contains(id)
    })
    .ok()?;
    let mut out = String::from("Lore notes for this request:\n");
    let mut ids = Vec::new();
    for (note, freshness) in notes.iter().take(PROMPT_NOTE_CAP) {
        let line = session_start::note_line(note, *freshness);
        if out.len() + line.len() + 1 > PROMPT_CHAR_CAP {
            break;
        }
        out.push_str(&line);
        out.push('\n');
        ids.push(note.id.as_str());
    }
    if ids.is_empty() {
        return None;
    }
    shown.record(ids);
    Some(out)
}

/// Only one worker per vault scans Markdown. Passing the lock as stdin keeps
/// it held across spawn and releases it when the detached child exits.
#[allow(
    clippy::zombie_processes,
    reason = "the detached worker outlives the hook"
)]
fn wake_prompt_index(vault: &Vault) -> Option<()> {
    use std::fs::{self, OpenOptions};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let dir = vault.lore_dir();
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    let lock = match options.open(dir.join("prompt-refresh.lock")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&dir).ok()?;
            options.open(dir.join("prompt-refresh.lock")).ok()?
        }
        result => result.ok()?,
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            // The current scan may have already passed an edit. Ask it to scan
            // again, or take over if it just released the lock to exit.
            options.open(dir.join(PENDING_REFRESH)).ok()?;
            lock.try_lock().ok()?;
        }
        Err(fs::TryLockError::Error(_)) => return None,
    }
    Command::new(std::env::current_exe().ok()?)
        .args(["hook", REFRESH_PROMPT_INDEX])
        .env(vault::VAULT_ENV, vault.root())
        .env(PROMPT_REFRESH_WORKER, "1")
        .stdin(Stdio::from(lock))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    Some(())
}

fn run_prompt_refresh() -> Option<()> {
    use std::os::fd::AsFd;

    let vault = Vault::open(&vault::resolve_dir(None).ok()?).ok()?;
    let lock = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned().ok()?);
    let pending = vault.lore_dir().join(PENDING_REFRESH);
    loop {
        let _ = std::fs::remove_file(&pending);
        let _ = vault.index();
        lock.unlock().ok()?;
        if !pending.exists() || lock.try_lock().is_err() {
            return Some(());
        }
    }
}

/// The notes anchored to the files the hook JSON says a tool will change, a
/// heading per file, or `None` when there are none. A relative path is
/// relative to `cwd`. A note anchored to several of the files is listed once.
fn anchored_notes(input: &HookInput) -> Option<String> {
    let cwd = input.cwd.clone().or_else(|| std::env::current_dir().ok())?;
    if input.file_paths.is_empty() {
        return None;
    }
    let context = worktree::discover(&cwd, WORKTREE_LIMIT).ok()?;
    let root = context.root()?.to_path_buf();
    let vault = Vault::open(&vault::resolve_dir(None).ok()?).ok()?;
    // Look no further once the files read so far fill the cap.
    let (mut notes, mut count) = (Vec::new(), 0);
    for file in &input.file_paths {
        if count >= EDIT_NOTE_CAP {
            break;
        }
        let Some(rel) = repo_relative(&root, &cwd.join(file)) else {
            continue;
        };
        let Ok(found) = recall::anchored_to(&vault, &cwd, &rel, EDIT_NOTE_CAP) else {
            continue;
        };
        count += found.len();
        notes.push((rel, found));
    }
    let mut out = String::new();
    let mut ids: Vec<&str> = Vec::new();
    'files: for (rel, found) in &notes {
        let mut block = format!("Lore notes anchored to {}:\n", rel.as_str());
        let heading = block.len();
        for recalled in found {
            let id = recalled.note.id.as_str();
            if ids.contains(&id) {
                continue;
            }
            let line = line(recalled);
            let full = ids.len() >= EDIT_NOTE_CAP
                || out.len() + block.len() + line.len() + 1 > EDIT_CHAR_CAP;
            if full {
                if block.len() > heading {
                    out.push_str(&block);
                }
                break 'files;
            }
            block.push_str(&line);
            block.push('\n');
            ids.push(id);
        }
        if block.len() > heading {
            out.push_str(&block);
        }
    }
    if ids.is_empty() {
        return None;
    }
    Shown::open(&vault, input.session_id.as_deref()).record(ids);
    Some(out)
}

/// `file` relative to `root`, comparing real paths when the two are spelled
/// differently. The file itself may not exist yet; its folder must.
fn repo_relative(root: &Path, file: &Path) -> Option<RelPath> {
    let rel = match file.strip_prefix(root) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => {
            let dir = std::fs::canonicalize(file.parent()?).ok()?;
            let real = dir.join(file.file_name()?);
            real.strip_prefix(std::fs::canonicalize(root).ok()?)
                .ok()?
                .to_path_buf()
        }
    };
    RelPath::parse(&rel.to_str()?.replace('\\', "/")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_repository_still_requests_index_refresh() {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        let (vault, _) = Vault::init(&home.path().join("vault")).unwrap();
        let dir = vault.lore_dir();
        // Hold the worker lease so each refresh request leaves a pending marker.
        let lease = std::fs::File::create(dir.join("prompt-refresh.lock")).unwrap();
        lease.lock().unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started, entered) = std::sync::mpsc::channel();
        assert!(worktree::within(&repo, Duration::ZERO, move || {
            started.send(()).unwrap();
            let _ = wait.recv();
        })
        .is_err());
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let input = HookInput {
            cwd: Some(repo),
            ..HookInput::default()
        };
        vault.reindex().unwrap();
        let pending = dir.join(PENDING_REFRESH);
        assert!(prompt_notes_in(&vault, &input, "retry migrations").is_none());
        std::fs::remove_file(&pending).unwrap();
        std::fs::remove_file(dir.join(lore_memory::index::INDEX_FILE)).unwrap();
        assert!(prompt_notes_in(&vault, &input, "retry migrations").is_none());
        assert!(pending.is_file());
        release.send(()).unwrap();
    }

    #[test]
    fn an_unknown_event_is_silently_accepted() {
        // Agents gain hook points over time. Refusing an unfamiliar one would
        // break sessions the day the agent adds it.
        let invocation = crate::cli::parse(["hook", "some-future-event"]).unwrap();
        assert_eq!(run(&invocation).unwrap(), exit::OK);
    }
}
