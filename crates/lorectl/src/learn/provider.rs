use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lore_transcripts::Agent;
use serde_json::Value;

use super::Operation;

fn command(agent: Agent, last: &Path, model: Option<&str>) -> Command {
    match agent {
        Agent::Claude => {
            let mut cmd = Command::new("claude");
            cmd.args([
                "-p",
                "--strict-mcp-config",
                "--tools",
                "",
                "--output-format",
                "json",
                "--model",
                model.unwrap_or("haiku"),
                "--no-session-persistence",
                "--setting-sources",
                "",
                "--settings",
                r#"{"disableAllHooks":true,"autoMemoryEnabled":false}"#,
            ]);
            cmd
        }
        Agent::Codex => {
            let mut cmd = Command::new("codex");
            cmd.args(["exec", "-c", "features.hooks=false"]);
            if let Some(model) = model {
                cmd.args(["--model", model]);
            }
            cmd.args([
                "--skip-git-repo-check",
                "--ephemeral",
                "-s",
                "read-only",
                "--ignore-user-config",
                "--strict-config",
                "-c",
                "features.shell_tool=false",
                "-c",
                "features.view_image=false",
                "-c",
                "features.multi_agent=false",
                "-c",
                r#"web_search="disabled""#,
                "-o",
            ])
            .arg(last)
            .arg("-");
            cmd
        }
    }
}

pub(super) fn ask(
    prompt: &str,
    usage: &mut super::budget::Usage,
) -> Result<Vec<Operation>, String> {
    dispatch(prompt, usage)
}

pub(crate) fn judge<T: serde::de::DeserializeOwned>(prompt: &str) -> Result<T, String> {
    dispatch(prompt, &mut super::budget::Usage::default())
}

fn dispatch<T: serde::de::DeserializeOwned>(
    prompt: &str,
    usage: &mut super::budget::Usage,
) -> Result<T, String> {
    let agent = match std::env::var("LORE_LEARN_PROVIDER").as_deref() {
        Ok("codex") => Agent::Codex,
        Err(_) | Ok("claude" | "claude-code") => Agent::Claude,
        _ => return Err("unknown learner provider".into()),
    };
    let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
    let last = scratch.path().join("last.json");
    let model = std::env::var("LORE_LEARN_MODEL")
        .ok()
        .filter(|s| !s.is_empty());
    // Anonymous files avoid a pipe deadlock when the provider stops reading or writes diagnostics.
    let mut input = super::disk(tempfile::tempfile_in(scratch.path()))?;
    super::disk(input.write_all(prompt.as_bytes()))?;
    super::disk(input.rewind())?;
    let mut stdout = super::disk(tempfile::tempfile_in(scratch.path()))?;
    let mut child = command(agent, &last, model.as_deref())
        .current_dir(scratch.path())
        .env("LORE_LEARN_WORKER", "1")
        .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .stdin(input)
        .stdout(super::disk(stdout.try_clone())?)
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|_| "could not start learner provider")?;
    usage.provider = Some(match agent {
        Agent::Claude => "claude",
        Agent::Codex => "codex",
    });
    let deadline = Instant::now() + Duration::from_secs(180);
    let succeeded = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err("learner provider timed out or stopped responding".into());
            }
        }
    };
    if !succeeded && agent == Agent::Codex {
        return Err("learner provider failed; transcript remains pending".into());
    }
    let mut reply = String::new();
    let output = match agent {
        Agent::Codex => super::disk(File::open(last))?,
        Agent::Claude => {
            super::disk(stdout.rewind())?;
            stdout
        }
    };
    super::disk(output.take(256 * 1024 + 1).read_to_string(&mut reply))?;
    if reply.len() > 256 * 1024 {
        return Err("learner output too large".into());
    }
    if agent == Agent::Claude {
        let envelope: Value =
            serde_json::from_str(&reply).map_err(|_| "invalid Claude learner response")?;
        usage.cost_usd = envelope["total_cost_usd"].as_f64().filter(|n| *n >= 0.0);
        if !succeeded || envelope["is_error"] == true {
            return Err("learner provider returned an error".into());
        }
        reply = envelope["result"]
            .as_str()
            .ok_or("missing Claude learner result")?
            .to_owned();
    }
    serde_json::from_str(&reply).map_err(|_| "invalid learner JSON operations".into())
}

#[cfg(test)]
mod tests {
    use super::{command, Agent, Operation};
    use std::path::Path;

    #[test]
    fn a_text_only_run_gets_no_tools() {
        assert_eq!(
            command(Agent::Claude, Path::new("/s/last.txt"), None)
                .get_args()
                .collect::<Vec<_>>(),
            [
                "-p",
                "--strict-mcp-config",
                "--tools",
                "",
                "--output-format",
                "json",
                "--model",
                "haiku",
                "--no-session-persistence",
                "--setting-sources",
                "",
                "--settings",
                r#"{"disableAllHooks":true,"autoMemoryEnabled":false}"#,
            ]
        );
        assert_eq!(
            command(Agent::Codex, Path::new("/s/last.txt"), Some("test-model"))
                .get_args()
                .collect::<Vec<_>>(),
            [
                "exec",
                "-c",
                "features.hooks=false",
                "--model",
                "test-model",
                "--skip-git-repo-check",
                "--ephemeral",
                "-s",
                "read-only",
                "--ignore-user-config",
                "--strict-config",
                "-c",
                "features.shell_tool=false",
                "-c",
                "features.view_image=false",
                "-c",
                "features.multi_agent=false",
                "-c",
                "web_search=\"disabled\"",
                "-o",
                "/s/last.txt",
                "-"
            ]
        );
    }

    #[test]
    fn operations_reject_unrecognized_or_extra_fields() {
        for input in [
            r#"[{"op":"write","file":"a"}]"#,
            r#"[{"op":"add","title":"Note","body":"Do it","receipt":"do it","scope":"global"}]"#,
            r#"[{"op":"none","scope":"global"}]"#,
        ] {
            assert!(
                serde_json::from_str::<Vec<Operation>>(input).is_err(),
                "{input}"
            );
        }
    }
}
