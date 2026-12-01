use std::io::BufRead;
use std::path::Path;

use crate::{cli::Invocation, connect, exit, learn};

pub(crate) fn run(invocation: &Invocation) -> Result<u8, exit::CliError> {
    let exe = std::env::current_exe().map_err(|e| exit::CliError::Usage(e.to_string()))?;
    let report = connect::report(&exe.to_string_lossy(), true);
    println!("Agent configuration\n{}", report.text);
    let mut healthy = report.healthy;
    if let Some(path) = &invocation.file {
        match transcript(path) {
            Ok(message) => println!("Transcript: {message}"),
            Err(message) => {
                println!("Transcript: {message}");
                healthy = false;
            }
        }
    }
    Ok(if healthy { exit::OK } else { exit::USAGE })
}

fn transcript(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| {
        format!(
            "cannot open {} ({e}). Check the path and permissions.",
            path.display()
        )
    })?;
    let mut reader = std::io::BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0;
    let mut agent = None;
    loop {
        line.clear();
        if reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("could not read transcript ({e}). Check the source file."))?
            == 0
        {
            break;
        }
        if !line.ends_with(b"\n") {
            return Err(format!(
                "record {} is incomplete. Retry after the agent finishes writing.",
                count + 1
            ));
        }
        count += 1;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let row: serde_json::Value = serde_json::from_slice(&line).map_err(|_| {
            format!("record {count} is invalid JSON. Check that this is a native JSONL transcript.")
        })?;
        if agent.is_none() && (count == 1 || row.get("sessionId").is_some()) {
            match learn::identity(std::slice::from_ref(&row)) {
                Ok((host, _)) => agent = Some(host),
                Err(reason) if count == 1 && row["type"] == "session_meta" => {
                    return Err(format!("{reason}. Check the Codex transcript header."))
                }
                _ => {}
            }
        }
    }
    let agent = match agent {
        Some(lore_transcripts::Agent::Claude) => "Claude Code",
        Some(lore_transcripts::Agent::Codex) => "Codex",
        None => return Err("no recognized session identity. Select a native Claude Code or Codex JSONL transcript.".into()),
    };
    Ok(format!(
        "{agent} session identity, {count} complete JSONL records"
    ))
}
