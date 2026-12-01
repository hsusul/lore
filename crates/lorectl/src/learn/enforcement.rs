//! Replay proposed rules on native tool calls before taking the vault writer lock.
use super::{Operation, VerifiedOp};
use lore_memory::enforce::{EnforceTool, Enforcement, ToolCall};
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};

pub(super) const ADD_INSTRUCTION: &str = "An add may include one enforce object with tool (bash, write or path), pattern (regex) and optional unless (regex) for an explicit durable prohibition.";

struct Candidate {
    rule: Enforcement,
    seen_before: bool,
    seen_recent: bool,
}

pub(super) fn approve(ops: &mut [VerifiedOp], cwd: &Path, transcript: &Path) {
    let mut candidates: Vec<_> = ops
        .iter()
        .map(|v| match &v.op {
            Operation::Add {
                enforce: Some(value),
                ..
            } => candidate(value),
            _ => None,
        })
        .collect();
    if candidates.iter().all(Option::is_none) {
        return;
    }
    let checked = lore_skills::Roots::from_env().and_then(|roots| {
        let scan = lore_transcripts::discovery::scan(&roots.claude, &roots.codex);
        let absent_host = |path: &Path| {
            // A machine may have only one agent. A missing explicitly configured
            // home or a missing sessions directory in an installed home is a gap.
            [
                ("CLAUDE_CONFIG_DIR", &roots.claude, "projects"),
                ("CODEX_HOME", &roots.codex, "sessions"),
            ]
            .into_iter()
            .any(|(var, home, subdir)| {
                path == home.join(subdir)
                    && std::env::var_os(var).is_none_or(|v| v.is_empty())
                    && std::fs::symlink_metadata(home)
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
        };
        if scan.unavailable.iter().any(|p| !absent_host(p))
            || !scan.files.iter().any(|p| p == transcript)
        {
            return None;
        }
        let now = OffsetDateTime::now_utc();
        for path in scan.files {
            let reader = BufReader::new(File::open(path).ok()?);
            replay(reader, cwd, now, &mut candidates)?;
            if candidates.iter().all(Option::is_none) {
                break;
            }
        }
        Some(())
    });
    if checked.is_some() {
        for (v, c) in ops.iter_mut().zip(candidates) {
            v.enforcement = c.filter(|c| c.seen_before && c.seen_recent).map(|c| c.rule);
        }
    }
}

fn candidate(value: &Value) -> Option<Candidate> {
    Some(Candidate {
        rule: Enforcement::from_json(value).ok()?,
        seen_before: false,
        seen_recent: false,
    })
}

// Require a tool call in this working directory on each side of the 30-day
// boundary. Check *all* recent calls for conflicts: a moved worktree or an
// ambiguous correction must never turn a false positive into a blocking rule.
fn replay(
    reader: impl BufRead,
    cwd: &Path,
    now: OffsetDateTime,
    candidates: &mut [Option<Candidate>],
) -> Option<()> {
    let cutoff = now - Duration::days(30);
    let mut codex_dir = None;
    for line in reader.lines() {
        let line = line.ok()?;
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(&line).ok()?;
        let p = &row["payload"];
        if matches!(row["type"].as_str(), Some("turn_context" | "session_meta")) {
            if let Some(dir) = p["cwd"].as_str() {
                codex_dir = Some(dir.to_owned());
            }
            continue;
        }
        let in_cwd = if row["type"] == "assistant" {
            row["cwd"].as_str()
        } else {
            codex_dir.as_deref()
        }
        .is_some_and(|dir| Path::new(dir) == cwd);
        let timestamp = row["timestamp"].as_str();
        let mut visit =
            |name: &str, input: &Value| observe(name, input, timestamp, in_cwd, now, candidates);
        match row["type"].as_str() {
            Some("assistant") if row["message"]["role"] == "assistant" => {
                if let Some(parts) = row["message"]["content"].as_array() {
                    for part in parts.iter().filter(|p| p["type"] == "tool_use") {
                        visit(part["name"].as_str()?, &part["input"])?;
                    }
                }
            }
            Some("response_item") => match p["type"].as_str() {
                Some("function_call") => {
                    let input = match &p["arguments"] {
                        Value::String(s) => serde_json::from_str(s).ok()?,
                        other => other.clone(),
                    };
                    visit(p["name"].as_str()?, &input)?;
                }
                Some("custom_tool_call") => visit(p["name"].as_str()?, &p["input"])?,
                Some("local_shell_call") => visit("local_shell", &p["action"])?,
                _ => {}
            },
            Some("event_msg")
                if matches!(
                    p["type"].as_str(),
                    Some("exec_command_begin" | "exec_command_end")
                ) =>
            {
                visit("exec", p)?
            }
            // Event-only patches lack the original apply_patch input.
            Some("event_msg") if p["type"] == "patch_apply_end" => {
                for slot in candidates.iter_mut() {
                    if slot
                        .as_ref()
                        .is_some_and(|c| c.rule.tool != EnforceTool::Bash)
                    {
                        let at =
                            OffsetDateTime::parse(row["timestamp"].as_str()?, &Rfc3339).ok()?;
                        if at >= cutoff {
                            *slot = None;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Some(())
}

fn observe(
    name: &str,
    input: &Value,
    timestamp: Option<&str>,
    in_cwd: bool,
    now: OffsetDateTime,
    candidates: &mut [Option<Candidate>],
) -> Option<()> {
    if name == "multi_tool_use.parallel" {
        for child in input["tool_uses"].as_array()? {
            observe(
                child["recipient_name"].as_str()?,
                &child["parameters"],
                timestamp,
                in_cwd,
                now,
                candidates,
            )?;
        }
        return Some(());
    }
    let name = name.strip_prefix("functions.").unwrap_or(name);
    let call = ToolCall::from_tool(name, input);
    if call.is_empty() {
        // Known tool calls with unreadable input have unknown effects.
        if matches!(
            name,
            "Bash"
                | "bash"
                | "exec_command"
                | "exec"
                | "shell"
                | "local_shell"
                | "unified_exec"
                | "Write"
                | "Edit"
                | "MultiEdit"
                | "NotebookEdit"
                | "apply_patch"
        ) {
            return None;
        }
        return Some(());
    }
    let at = OffsetDateTime::parse(timestamp?, &Rfc3339).ok()?;
    let cutoff = now - Duration::days(30);
    if at > now {
        return None;
    }
    for slot in candidates.iter_mut() {
        let Some(c) = slot else { continue };
        if at >= cutoff && c.rule.check(&call).is_some() {
            *slot = None;
            continue;
        }
        let relevant = match c.rule.tool {
            EnforceTool::Bash => !call.commands.is_empty(),
            EnforceTool::Write => !call.writes.is_empty(),
            EnforceTool::Path => !call.paths.is_empty(),
        };
        if in_cwd && relevant {
            c.seen_before |= at < cutoff;
            c.seen_recent |= at >= cutoff;
        }
    }
    Some(())
}
