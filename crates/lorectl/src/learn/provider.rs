use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lore_lessons::Agent;
use serde_json::Value;

use super::Operation;

pub(super) fn ask(prompt: &str) -> Result<Vec<Operation>, String> {
    let (agent, program) = match std::env::var("LORE_LEARN_PROVIDER").as_deref() {
        Ok("codex") => (Agent::Codex, "codex"),
        Err(_) | Ok("claude" | "claude-code") => (Agent::Claude, "claude"),
        _ => return Err("unknown learner provider".into()),
    };
    let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
    let last = scratch.path().join("last.json");
    let mut args = agent.text_only_arguments(&last);
    let model = std::env::var("LORE_LEARN_MODEL")
        .ok()
        .filter(|s| !s.is_empty());
    match agent {
        Agent::Claude => args.extend(
            [
                "--model",
                model.as_deref().unwrap_or("haiku"),
                "--no-session-persistence",
                "--setting-sources",
                "",
                "--settings",
                r#"{"disableAllHooks":true,"autoMemoryEnabled":false}"#,
            ]
            .map(str::to_owned),
        ),
        Agent::Codex => {
            let mut options = vec!["-c".into(), "features.hooks=false".into()];
            if let Some(model) = model {
                options.extend(["--model".into(), model]);
            }
            args.splice(1..1, options);
        }
    }
    // Anonymous files avoid a pipe deadlock when the provider stops reading or writes diagnostics.
    let mut input = super::disk(tempfile::tempfile_in(scratch.path()))?;
    super::disk(input.write_all(prompt.as_bytes()))?;
    super::disk(input.rewind())?;
    let mut stdout = super::disk(tempfile::tempfile_in(scratch.path()))?;
    let mut child = Command::new(program)
        .args(args)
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
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err("learner provider failed; transcript remains pending".into()),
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
        if envelope["is_error"] == true {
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
    use super::Operation;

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
