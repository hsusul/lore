//! An explicit add backed by one identifiable span in the caller's native session.

use super::{agent_label, apply, check_sources, context, disk, identity};
use super::{parse_records, row_directories, verify, Operation, Part, Seen};
use crate::pause::Pauses;
use lore_memory::vault::Vault;
use lore_transcripts::{owner_blocks, Agent};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(crate) struct Remember<'a> {
    pub(crate) agent: Agent,
    pub(crate) session: &'a str,
    pub(crate) title: &'a str,
    pub(crate) body: &'a str,
    pub(crate) receipt: &'a str,
}

impl Remember<'_> {
    pub(super) fn file(self, vault: &Vault, path: &Path, cwd: &Path) -> Result<bool, String> {
        let pauses = Pauses::load(vault)?;
        if pauses.paused() {
            return Err("learning is paused".into());
        }
        if !cwd.is_absolute() || !path.is_absolute() {
            return Err("remember needs an absolute native transcript and repository".into());
        }
        if self.receipt.trim().is_empty() || self.receipt.len() > context::MAX_RECEIPT {
            return Err("invalid receipt length".into());
        }
        let file = disk(File::open(path))?;
        let size = disk(file.metadata())?.len();
        let mut bytes = Vec::new();
        disk((&file).take(size).read_to_end(&mut bytes))?;
        if bytes.len() as u64 != size {
            return Err("transcript shortened while reading the receipt".into());
        }
        let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let (rows, _) = parse_records(&bytes[..end])?;
        if identity(&rows)? != (self.agent, self.session) {
            return Err("bound native session does not match this transcript".into());
        }

        let blocks = owner_blocks(self.agent, &rows);
        let mut matches = blocks
            .iter()
            .filter_map(|block| block.exact_range(self.receipt).map(|range| (block, range)));
        let (block, range) = matches
            .next()
            .ok_or("receipt does not match an eligible owner block")?;
        // Advance one character to include overlapping occurrences of the same quote.
        let after = range.start + self.receipt.chars().next().map_or(0, char::len_utf8);
        if matches.next().is_some()
            || block
                .exact_range_in(self.receipt, after..block.text.len())
                .is_some()
        {
            return Err("receipt is ambiguous; provide a longer unique quote".into());
        }
        let parts = [Part {
            source: block,
            fresh: range.start,
            window: range,
        }];
        check_sources(
            self.agent,
            self.session,
            cwd,
            &row_directories(self.agent, &rows),
            &rows,
            &parts,
        )?;
        let seen = Seen::load(&vault.lore_dir().join("seen.json"))?;
        if !super::eligible_record(&rows[block.line], &pauses, super::catch_up::cutoff(&seen)?)? {
            return Err("receipt predates activation or falls in a learning pause".into());
        }
        let add = Operation::Add {
            enforce: None,
            title: self.title.into(),
            body: self.body.into(),
            receipt: self.receipt.into(),
        };
        let verified = verify(vec![add], &parts, &rows, &[])?;
        verify_prefix(path, &file, &bytes)?;
        apply::write(
            vault,
            cwd,
            agent_label(self.agent),
            self.session,
            &pauses,
            &verified,
            &[],
        )
    }
}

// A native host can append its tool call while Lore verifies the owner's quote.
fn verify_prefix(path: &Path, original: &File, prefix: &[u8]) -> Result<(), String> {
    let mut current = disk(File::open(path))?;
    let first = disk(original.metadata())?;
    let same_file = |m: &std::fs::Metadata| (first.dev(), first.ino()) == (m.dev(), m.ino());
    let changed = "transcript changed while verifying the receipt";
    if !same_file(&disk(current.metadata())?) {
        return Err(changed.into());
    }

    let mut buf = [0; 8192];
    for chunk in prefix.chunks(buf.len()) {
        let read = &mut buf[..chunk.len()];
        disk(current.read_exact(read))?;
        if read != chunk {
            return Err(changed.into());
        }
    }
    let final_metadata = disk(std::fs::metadata(path))?;
    if !same_file(&final_metadata) || final_metadata.len() < prefix.len() as u64 {
        return Err(changed.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::learn::file_session;
    use serde_json::{json, Value};
    use std::{fs, process::Command};

    const QUOTE: &str = "Keep release tags.";

    fn transcript(path: &Path, agent: Agent, session: &str, cwd: &Path, text: &str) {
        let ts = "2026-01-12T13:44:05Z";
        let rows = match agent {
            Agent::Claude => vec![
                json!({"type":"user", "sessionId":session, "uuid":"turn-record", "userType":"external", "cwd":cwd, "timestamp":ts, "message":{"role":"user","content":text}}),
            ],
            Agent::Codex => vec![
                json!({"type":"session_meta","payload":{"id":session,"source":"cli","cwd":cwd}}),
                json!({"type":"turn_context","timestamp":ts,"payload":{"turn_id":"fixture-turn","cwd":cwd}}),
                json!({"type":"response_item","timestamp":ts,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}],"internal_chat_message_metadata_passthrough":{"content_item_metadata":[{"provenance":{"type":"user"}}],"content_item_kinds":["user.text"]}}}),
            ],
        };
        let mut raw = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        raw.push_str("\n{"); // A host may be appending its next record during the call.
        fs::write(path, raw).unwrap();
    }

    #[test]
    fn native_receipt_accepts_only_growth_of_the_original_file() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let prefix = b"owner row\n{";
        fs::write(&path, prefix).unwrap();
        let original = File::open(&path).unwrap();
        let mut tail = fs::OpenOptions::new().append(true).open(&path).unwrap();
        tail.write_all(b"more}\n").unwrap();
        assert!(verify_prefix(&path, &original, prefix).is_ok());

        fs::write(&path, b"other row\n{more}\n").unwrap();
        assert!(verify_prefix(&path, &original, prefix).is_err());
        fs::write(&path, &prefix[..4]).unwrap();
        assert!(verify_prefix(&path, &original, prefix).is_err());
        let replacement = dir.path().join("replacement");
        fs::write(&replacement, prefix).unwrap();
        fs::rename(replacement, &path).unwrap();
        assert!(verify_prefix(&path, &original, prefix).is_err());
    }

    #[test]
    fn both_hosts_share_receipt_ids_and_preserve_hand_edits_on_replay() {
        for agent in [Agent::Claude, Agent::Codex] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().join("repository");
            fs::create_dir(&cwd).unwrap();
            for args in [
                vec!["init", "-q"],
                vec![
                    "remote",
                    "add",
                    "origin",
                    "https://example.invalid/fixture/project.git",
                ],
            ] {
                assert!(Command::new("git")
                    .current_dir(&cwd)
                    .args(args)
                    .status()
                    .unwrap()
                    .success());
            }
            let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
            let path = dir.path().join("native.jsonl");
            let file = |agent, session, cwd: &Path, receipt| {
                file_session(
                    &vault,
                    &path,
                    cwd,
                    Some(Remember {
                        agent,
                        session,
                        title: "Release tags",
                        body: QUOTE,
                        receipt,
                    }),
                )
            };
            let source = "日本 Keep release tags.";
            transcript(&path, agent, "bound", &cwd, source);
            assert!(file(agent, "sibling", &cwd, QUOTE).is_err());
            let other = if agent == Agent::Claude {
                Agent::Codex
            } else {
                Agent::Claude
            };
            assert!(file(other, "bound", &cwd, QUOTE).is_err());
            assert!(file(agent, "bound", dir.path(), QUOTE).is_err());
            assert!(file(agent, "bound", &cwd, "Invent a new rule.").is_err());
            transcript(
                &path,
                agent,
                "bound",
                &cwd,
                "Keep release tags. Keep release tags.",
            );
            assert!(file(agent, "bound", &cwd, QUOTE)
                .unwrap_err()
                .contains("ambiguous"));
            transcript(&path, agent, "bound", &cwd, source);
            assert!(vault.notes().unwrap().is_empty());
            assert!(file(agent, "bound", &cwd, QUOTE).unwrap());
            assert!(!file(agent, "bound", &cwd, QUOTE).unwrap());
            let log = vault.lore_dir().join("log.jsonl");
            let raw = fs::read_to_string(&log).unwrap();
            let event: Value = serde_json::from_str(&raw).unwrap();
            let bytes = fs::read(&path).unwrap();
            let (rows, _) = parse_records(&bytes[..bytes.len() - 1]).unwrap();
            let blocks = owner_blocks(agent, &rows);
            let parts: Vec<_> = blocks.iter().flat_map(|b| context::parts(b, 0)).collect();
            let op = Operation::Add {
                enforce: None,
                title: "Release tags".into(),
                body: QUOTE.into(),
                receipt: QUOTE.into(),
            };
            let normal = verify(vec![op], &parts, &rows, &[]).unwrap();
            assert_eq!(
                event["receipt_key"],
                normal[0]
                    .source
                    .key(event["repo"].as_str().unwrap(), agent_label(agent), "bound")
            );
            assert!(!apply::write(
                &vault,
                &cwd,
                agent_label(agent),
                "bound",
                &Pauses::default(),
                &normal,
                &[],
            )
            .unwrap());
            assert_eq!(event["receipt_source"]["start_byte"], "日本 ".len());
            assert_eq!(event["receipt_source"]["end_byte"], source.len());
            assert_eq!(vault.notes().unwrap().len(), 1);
            let note = vault.root().join(&vault.notes().unwrap()[0].0);
            let edited = format!(
                "{}\nOwner added a detail.\n",
                fs::read_to_string(&note).unwrap()
            );
            fs::write(&note, &edited).unwrap();
            transcript(&path, agent, "later", &cwd, source);
            crate::pause::set(&vault, true).unwrap();
            assert!(file(agent, "later", &cwd, QUOTE).is_err());
            crate::pause::set(&vault, false).unwrap();
            assert!(!file(agent, "later", &cwd, QUOTE).unwrap());
            assert_eq!(fs::read_to_string(note).unwrap(), edited);
            assert_eq!(fs::read_to_string(log).unwrap(), raw);
            assert!(!vault.lore_dir().join("seen.json").exists());
        }
    }
}
