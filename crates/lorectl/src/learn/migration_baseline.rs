use super::{catch_up, stamp, Cursor, Seen};
use lore_memory::vault::Vault;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub(crate) fn initialize(
    vault: &Vault,
    files: &[PathBuf],
    started: OffsetDateTime,
) -> Result<(), Box<dyn Error>> {
    let mut seen = Seen::load(&vault.lore_dir().join("seen.json"))?;
    let cutoff = catch_up::cutoff(&seen)?.unwrap_or(started);
    seen.started_at = Some(cutoff.format(&Rfc3339)?);
    for path in files {
        let path = path.canonicalize()?;
        if seen.files.contains_key(&path) {
            continue;
        }
        let file = File::open(&path)?;
        let snapshot = stamp(&file)?;
        if OffsetDateTime::from(file.metadata()?.modified()?) > cutoff {
            // Catch-up handles files containing work since activation using native timestamps.
            continue;
        }
        let mut reader = BufReader::new(&file);
        let mut hash = Sha256::new();
        let mut offset = 0;
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 {
            if line.last() != Some(&b'\n') {
                break;
            }
            hash.update(&line);
            offset += line.len();
            line.clear();
        }
        if stamp(&file)? == snapshot {
            seen.files.insert(
                path,
                Cursor {
                    offset,
                    part: None,
                    hash: format!("{:x}", hash.finalize()),
                    stamp: snapshot,
                },
            );
        }
    }
    seen.save(vault)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn preserves_prior_activation_and_partial_progress() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::init(&dir.path().join("vault")).unwrap().0;
        let tracked = dir.path().join("known.jsonl");
        let new_file = dir.path().join("new.jsonl");
        for path in [&tracked, &new_file] {
            std::fs::write(path, b"one\ntwo\n").unwrap();
        }
        let tracked = tracked.canonicalize().unwrap();
        let mut seen = Seen {
            started_at: Some("2000-01-01T00:00:00Z".into()),
            ..Seen::default()
        };
        seen.files.insert(
            tracked.clone(),
            Cursor {
                offset: 4,
                part: None,
                hash: super::super::sha(b"one\n"),
                stamp: String::new(),
            },
        );
        seen.save(&vault).unwrap();
        initialize(
            &vault,
            &[tracked.clone(), new_file],
            OffsetDateTime::now_utc(),
        )
        .unwrap();
        let result = Seen::load(&vault.lore_dir().join("seen.json")).unwrap();
        assert_eq!(result.started_at, seen.started_at);
        assert_eq!(result.files.len(), 1);
        assert_eq!(result.files[&tracked].offset, 4);
    }
}
