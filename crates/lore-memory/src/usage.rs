//! Machine-local evidence for consolidation. Hook delivery files last seven days.
//! A detached worker folds them into this database without another hook write.
//! Direct recalls and MCP reads leave a timestamp per matched note. No queries or sessions
//! are stored here. Coverage describes observation, not proof of non-use.

use crate::note::NoteId;
use crate::shown;
use crate::vault::Vault;
use rusqlite::{params, Connection};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DB: &str = "usage.db";
const MATCHES: &str = "matched";

fn seconds(at: SystemTime) -> io::Result<u64> {
    at.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(io::Error::other)
}

/// Remember direct recall results outside the hook path. The stable file per
/// note also handles separate MCP connections reading the same note.
pub fn record_matches<'a>(
    vault: &Vault,
    ids: impl IntoIterator<Item = &'a NoteId>,
) -> io::Result<()> {
    let mut ids = ids.into_iter().peekable();
    if ids.peek().is_none() {
        return Ok(());
    }
    let dir = vault.lore_dir().join(MATCHES);
    fs::create_dir_all(&dir)?;
    for id in ids {
        let path = dir.join(id.as_str());
        let file = match fs::File::create_new(&path) {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if !path.symlink_metadata()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected match record",
                    ));
                }
                fs::File::open(path)?
            }
            Err(e) => return Err(e),
        };
        file.set_modified(SystemTime::now())?;
    }
    Ok(())
}

fn entries(
    dir: &Path,
    optional: bool,
    mut visit: impl FnMut(&fs::DirEntry) -> io::Result<()>,
) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if optional && e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected usage record",
            ));
        }
        visit(&entry)?;
    }
    Ok(())
}

/// Collect positive evidence in the detached session-start worker. The source
/// mtime is a conservative upper bound for every ID in the session file.
pub fn collect(vault: &Vault, now: SystemTime) -> io::Result<()> {
    let now = seconds(now)?;
    let dir = vault.lore_dir();
    let mut db = Connection::open(dir.join(DB)).map_err(io::Error::other)?;
    db.busy_timeout(Duration::ZERO).map_err(io::Error::other)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS note_use (
            id TEXT PRIMARY KEY, last_seen INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS coverage (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            since INTEGER NOT NULL, through INTEGER NOT NULL
        );",
    )
    .map_err(io::Error::other)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let mut upsert = tx
        .prepare(
            "INSERT INTO note_use VALUES (?1, ?2)
         ON CONFLICT(id) DO UPDATE SET last_seen = excluded.last_seen
         WHERE last_seen < excluded.last_seen",
        )
        .map_err(io::Error::other)?;
    let mut observe = |id: &str, timestamp: u64| -> io::Result<()> {
        NoteId::parse(id).map_err(io::Error::other)?;
        upsert
            .execute(params![id, timestamp])
            .map_err(io::Error::other)?;
        Ok(())
    };
    let deliveries = entries(&dir.join(shown::DIR), false, |entry| {
        let text = fs::read_to_string(entry.path())?;
        let at = seconds(entry.metadata()?.modified()?)?;
        for id in text.lines() {
            observe(id, at)?;
        }
        Ok(())
    });
    let matches = entries(&dir.join(MATCHES), true, |entry| {
        let name = entry.file_name();
        let id = name.to_str().ok_or(io::ErrorKind::InvalidData)?;
        observe(id, seconds(entry.metadata()?.modified()?)?)
    });
    drop(upsert);
    if let Err(err) = deliveries.and(matches) {
        tx.execute("DELETE FROM coverage", [])
            .map_err(io::Error::other)?;
        tx.commit().map_err(io::Error::other)?;
        return Err(err);
    }
    tx.execute(
        "INSERT INTO coverage VALUES (1, ?1, ?1)
         ON CONFLICT(singleton) DO UPDATE SET
            since = CASE WHEN through > ?1 OR through <= ?1 - ?2 THEN ?1 ELSE since END,
            through = ?1",
        params![now, shown::MAX_AGE.as_secs()],
    )
    .map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OptionalExtension;
    use tempfile::TempDir;

    const DAY: u64 = 86_400;
    const G: &str = "01JC9V6Q4M8K2T7X3N5R0B1H11";
    const H: &str = "01JC9V6Q4M8K2T7X3N5R0B1H12";

    fn at(day: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs((20_000 + day) * DAY)
    }

    fn coverage(db: &Connection) -> Option<(u64, u64)> {
        db.query_row("SELECT since, through FROM coverage", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()
        .unwrap()
    }

    fn fixture() -> (TempDir, Vault) {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        let vault = Vault::open(dir.path()).unwrap();
        fs::create_dir_all(vault.lore_dir()).unwrap();
        (dir, vault)
    }

    #[test]
    fn folded_shows_and_mcp_matches_survive_expiry_and_reindex() {
        let (_dir, vault) = fixture();
        let shown = vault.lore_dir().join(shown::DIR);
        fs::create_dir(&shown).unwrap();
        let session = shown.join("fixture-session");
        fs::write(&session, format!("{H}\n")).unwrap();
        fs::File::open(&session)
            .unwrap()
            .set_modified(at(0))
            .unwrap();
        for day in 0..=91 {
            if day == 2 {
                let id = NoteId::parse(G).unwrap();
                record_matches(&vault, [&id]).unwrap();
                fs::File::open(vault.lore_dir().join(MATCHES).join(G))
                    .unwrap()
                    .set_modified(at(day))
                    .unwrap();
            }
            if day == 8 {
                fs::remove_file(&session).unwrap();
            }
            collect(&vault, at(day)).unwrap();
        }
        vault.reindex().unwrap();
        let db = Connection::open(vault.lore_dir().join(DB)).unwrap();
        assert_eq!(
            coverage(&db),
            Some((seconds(at(0)).unwrap(), seconds(at(91)).unwrap()))
        );
        for (id, age) in [(G, 89), (H, 91)] {
            let last: u64 = db
                .query_row("SELECT last_seen FROM note_use WHERE id=?1", [id], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(seconds(at(91)).unwrap() - last, age * DAY);
        }
    }

    #[test]
    fn missing_records_invalid_input_and_long_absences_restart_coverage() {
        let (_dir, vault) = fixture();
        assert!(collect(&vault, at(0)).is_err());
        let db = Connection::open(vault.lore_dir().join(DB)).unwrap();
        assert_eq!(coverage(&db), None);
        let shown = vault.lore_dir().join(shown::DIR);
        fs::create_dir(&shown).unwrap();
        collect(&vault, at(1)).unwrap();
        collect(&vault, at(2)).unwrap();
        assert_eq!(
            coverage(&db),
            Some((seconds(at(1)).unwrap(), seconds(at(2)).unwrap()))
        );
        collect(&vault, at(10)).unwrap();
        assert_eq!(
            coverage(&db),
            Some((seconds(at(10)).unwrap(), seconds(at(10)).unwrap()))
        );
        fs::write(shown.join("bad"), "not a note identifier\n").unwrap();
        assert!(collect(&vault, at(11)).is_err());
        assert_eq!(coverage(&db), None);
    }
}
