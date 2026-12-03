//! Machine-local evidence for consolidation. Hook delivery files last seven days.
//! The detached worker folds each receipt into the local database.
//! Direct recalls and MCP reads leave a timestamp per returned note. No query
//! text or raw session identifiers are stored here.

use crate::note::NoteId;
use crate::shown;
use crate::vault::Vault;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DB: &str = "usage.db";
const MATCHES: &str = "matched";
const GAP: &str = "usage-gap";
pub const PROMPT_REFRESH_LOCK: &str = "prompt-refresh.lock";
pub const PENDING_REFRESH: &str = "prompt-refresh.pending";
const FOLDING_GAP: &str = "prompt-refresh.unverified";

fn refresh_file(vault: &Vault, name: &str) -> io::Result<fs::File> {
    let dir = vault.lore_dir();
    let path = dir.join(name);
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    match shown::open_regular(&path, &mut options) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            shown::open_regular(&path, &mut options)
        }
        result => result,
    }
}

pub fn prompt_refresh_lock(vault: &Vault) -> io::Result<fs::File> {
    refresh_file(vault, PROMPT_REFRESH_LOCK)
}

/// Register before lookup. Carry an exclusive lease into the detached verifier.
/// A caller that cannot register marks the gap before it queries the cache.
pub fn begin_prompt(vault: &Vault) -> Option<(fs::File, bool)> {
    let lease = prompt_refresh_lock(vault).ok().map(|file| {
        let owned = file.try_lock().is_ok();
        (file, owned)
    });
    if !matches!(lease, Some((_, true))) && request_another_refresh(vault).is_err() {
        record_gap(vault);
    }
    lease
}

pub fn request_another_refresh(vault: &Vault) -> io::Result<fs::File> {
    refresh_file(vault, PENDING_REFRESH)
}

struct AgeLease(fs::File);

impl Drop for AgeLease {
    fn drop(&mut self) {
        // A concurrent fork can briefly inherit this open file description.
        // Release at the end of the snapshot even if that descriptor lives on.
        let _ = self.0.unlock();
    }
}

fn age_snapshot_lease(vault: &Vault) -> Option<AgeLease> {
    let lease = prompt_refresh_lock(vault).ok()?;
    lease.try_lock_shared().ok()?;
    [PENDING_REFRESH, FOLDING_GAP].iter().all(|name|
        matches!(fs::symlink_metadata(vault.lore_dir().join(name)), Err(e) if e.kind() == io::ErrorKind::NotFound)
    ).then_some(AgeLease(lease))
}

/// Mark a locally visible interruption without delaying a hook on collection.
pub fn record_gap(vault: &Vault) {
    let _ = persist_gap(vault);
}

fn persist_gap(vault: &Vault) -> io::Result<()> {
    shown::open_regular(
        &vault.lore_dir().join(GAP),
        fs::OpenOptions::new().create(true).append(true),
    )?
    .set_modified(SystemTime::now())
}

/// Called under the worker's exclusive lease. Rename first so a newer
/// request can create its own pending marker. An interrupted fold retains
/// either marker until the permanent gap has been written successfully.
pub fn fold_pending_gap(vault: &Vault) -> io::Result<()> {
    let dir = vault.lore_dir();
    let folding = dir.join(FOLDING_GAP);
    let finish = || -> io::Result<()> {
        let meta = fs::symlink_metadata(&folding)?;
        if !meta.is_file() || meta.len() != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        persist_gap(vault)?;
        fs::remove_file(&folding)
    };
    match fs::symlink_metadata(&folding) {
        Ok(_) => finish()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    match fs::rename(dir.join(PENDING_REFRESH), &folding) {
        Ok(()) => finish(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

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
    let result = write_matches(vault, ids);
    if result.is_err() {
        record_gap(vault);
    }
    result
}

fn write_matches<'a>(vault: &Vault, ids: impl IntoIterator<Item = &'a NoteId>) -> io::Result<()> {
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
    let mut first_error = None;
    for entry in entries {
        let result = entry.and_then(|entry| {
            if !entry.file_type()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected usage record",
                ));
            }
            visit(&entry)
        });
        if let Err(error) = result {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Collect positive evidence in the detached session-start worker. The source
/// mtime is a conservative upper bound for every ID in the session file.
pub fn collect(vault: &Vault, now: SystemTime) -> io::Result<()> {
    fold(vault, seconds(now)?).map(|_| ())
}

/// A snapshot of the evidence available at a consolidation decision.
/// A configured remote makes the absence of local use inconclusive.
pub struct Observation {
    window: Option<(u64, u64)>,
    latest_possible_use: HashMap<String, u64>,
}

impl Observation {
    /// Fold immediately before the decision so pending hook receipts are included.
    pub fn collect(vault: &Vault, now: SystemTime) -> io::Result<Self> {
        Self::collect_with(vault, now, fold)
    }

    fn collect_with(
        vault: &Vault,
        now: SystemTime,
        fold: impl FnOnce(&Vault, u64) -> io::Result<Connection>,
    ) -> io::Result<Self> {
        // Keep the shared lease through the fold. A subsequent lookup either
        // begins after this snapshot or declares a gap before accessing the cache.
        let lease = age_snapshot_lease(vault);
        let now = seconds(now)?;
        let db = fold(vault, now)?;
        let window = db
            .query_row(
                "SELECT since, through FROM observed_coverage WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(io::Error::other)?
            .filter(|(_, through)| *through == now && lease.is_some());
        let mut query = db
            .prepare(
                "SELECT id, MAX(at) FROM (
                    SELECT id, last_seen AS at FROM note_use
                    UNION ALL SELECT id, through AS at FROM possible_match
                ) GROUP BY id",
            )
            .map_err(io::Error::other)?;
        let latest_possible_use = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(io::Error::other)?
            .collect::<Result<HashMap<_, _>, _>>()
            .map_err(io::Error::other)?;
        Ok(Self {
            window,
            latest_possible_use,
        })
    }

    /// Whether the boundary is covered by this machine's uninterrupted sampled
    /// interval with no recorded use since then. A hook the host never invokes,
    /// or a failure that prevents all local writes, cannot leave a local marker.
    /// The caller must separately establish the note's age.
    pub fn unused_since(&self, id: &NoteId, boundary: SystemTime) -> bool {
        seconds(boundary).is_ok_and(|boundary| {
            self.window.is_some_and(|(since, through)| {
                since <= boundary
                    && boundary <= through
                    && self
                        .latest_possible_use
                        .get(id.as_str())
                        .is_none_or(|at| *at < boundary)
            })
        })
    }
}

fn fold(vault: &Vault, now: u64) -> io::Result<Connection> {
    let local_only = vault
        .git(&["config", "--name-only", "--list"])
        .is_ok_and(|keys| {
            !keys.lines().any(|key| {
                key.eq_ignore_ascii_case("lore.syncremote") || key.starts_with("remote.")
            })
        });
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
        );
        CREATE TABLE IF NOT EXISTS observed_coverage (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            since INTEGER NOT NULL, through INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS possible_match (
            id TEXT PRIMARY KEY, through INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS note_observation (
            id TEXT PRIMARY KEY, matched INTEGER, shown INTEGER
        );
        CREATE TABLE IF NOT EXISTS usage_receipt (
            name TEXT PRIMARY KEY, modified INTEGER NOT NULL, bytes INTEGER NOT NULL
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
    let mut upsert_match = tx
        .prepare(
            "INSERT INTO note_observation (id, matched) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET matched = MAX(COALESCE(matched, 0), excluded.matched)",
        )
        .map_err(io::Error::other)?;
    let mut upsert_shown = tx
        .prepare(
            "INSERT INTO note_observation (id, shown) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET shown = MAX(COALESCE(shown, 0), excluded.shown)",
        )
        .map_err(io::Error::other)?;
    let mut possible_match = tx
        .prepare(
            "INSERT INTO possible_match VALUES (?1, ?2) ON CONFLICT(id)
         DO UPDATE SET through = MAX(through, excluded.through)",
        )
        .map_err(io::Error::other)?;
    let mut observe = |id: &str, timestamp: u64, matched: bool| -> io::Result<()> {
        NoteId::parse(id).map_err(io::Error::other)?;
        upsert
            .execute(params![id, timestamp])
            .map_err(io::Error::other)?;
        let statement = if matched {
            &mut upsert_match
        } else {
            &mut upsert_shown
        };
        statement
            .execute(params![id, timestamp])
            .map_err(io::Error::other)?;
        Ok(())
    };
    let mut complete = true;
    let mut receipts = HashMap::new();
    let deliveries = entries(&dir.join(shown::DIR), false, |entry| {
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let text = fs::read_to_string(entry.path())?;
        let modified = seconds(entry.metadata()?.modified()?)?;
        receipts.insert(name, (modified, text.len()));
        if text.is_empty() || !text.ends_with('\n') {
            complete = false;
        }
        for line in text.split_inclusive('\n') {
            let Some(line) = line.strip_suffix('\n') else {
                complete = false;
                continue;
            };
            let row = shown::parse_row(line).ok_or(io::ErrorKind::InvalidData)?;
            let at = row.at.map(seconds).transpose()?;
            if at.is_none_or(|at| at > now) {
                complete = false;
            }
            let at = at.unwrap_or(modified);
            for id in row.matched.split_ascii_whitespace() {
                observe(id, at, true)?;
                if row.at.is_some() && row.shown.is_empty() {
                    possible_match
                        .execute(params![id, at + shown::REPEAT_WINDOW_SECONDS])
                        .map_err(io::Error::other)?;
                }
            }
            for id in row.shown.split_ascii_whitespace() {
                observe(id, at, false)?;
            }
        }
        Ok(())
    });
    let matches = entries(&dir.join(MATCHES), true, |entry| {
        let name = entry.file_name();
        let id = name.to_str().ok_or(io::ErrorKind::InvalidData)?;
        observe(id, seconds(entry.metadata()?.modified()?)?, true)
    });
    drop((upsert, upsert_match, upsert_shown, possible_match));
    if let Err(err) = deliveries.and(matches) {
        tx.execute_batch("DELETE FROM coverage; DELETE FROM observed_coverage;")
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
    let max_age = shown::MAX_AGE.as_secs();
    {
        let mut previous = tx
            .prepare("SELECT name, modified, bytes FROM usage_receipt")
            .map_err(io::Error::other)?;
        let rows = previous
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, usize>(2)?,
                ))
            })
            .map_err(io::Error::other)?;
        for row in rows {
            let (name, modified, bytes) = row.map_err(io::Error::other)?;
            if receipts
                .get(&name)
                .is_some_and(|(at, size)| *at < modified || *size < bytes)
                || (!receipts.contains_key(&name) && now.saturating_sub(modified) < max_age)
            {
                complete = false;
            }
        }
        tx.execute("DELETE FROM usage_receipt", [])
            .map_err(io::Error::other)?;
        let mut insert = tx
            .prepare("INSERT INTO usage_receipt VALUES (?1, ?2, ?3)")
            .map_err(io::Error::other)?;
        for (name, (at, bytes)) in &receipts {
            insert
                .execute(params![name, at, bytes])
                .map_err(io::Error::other)?;
        }
    }
    let gap = match fs::symlink_metadata(dir.join(GAP)) {
        Ok(meta) if meta.is_file() => seconds(meta.modified()?)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        _ => {
            complete = false;
            0
        }
    };
    if complete && local_only && gap < now {
        tx.execute(
            "INSERT INTO observed_coverage VALUES (1, ?1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET
                since = CASE WHEN through > ?1 OR through <= ?1 - ?2 OR through <= ?3
                             THEN ?1 ELSE since END,
                through = ?1",
            params![now, max_age, gap],
        )
        .map_err(io::Error::other)?;
    } else {
        tx.execute("DELETE FROM observed_coverage", [])
            .map_err(io::Error::other)?;
    }
    tx.commit().map_err(io::Error::other)?;
    if let Some(clock) = UNIX_EPOCH.checked_add(Duration::from_secs(now)) {
        for (name, (modified, _)) in receipts {
            if now.saturating_sub(modified) > max_age {
                shown::prune(&dir.join(shown::DIR).join(name), clock);
            }
        }
    }
    Ok(db)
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
        let vault = Vault::init(dir.path()).unwrap().0;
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
            collect(&vault, at(day)).unwrap();
            if day == 8 {
                assert!(!session.exists());
            }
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
    fn age_evidence_requires_complete_local_coverage_and_no_recent_positive() {
        let dir = TempDir::new().unwrap();
        let vault = Vault::init(dir.path()).unwrap().0;
        let receipts = vault.lore_dir().join(shown::DIR);
        fs::create_dir_all(&receipts).unwrap();
        let file = receipts.join("receipt");
        let stamp = |day| at(day).duration_since(UNIX_EPOCH).unwrap().as_nanos();
        fs::write(&file, format!("v2\t{}\t\t{H}\n", stamp(0))).unwrap();
        for day in 0..91 {
            if day == 2 {
                use std::io::Write as _;
                fs::OpenOptions::new()
                    .append(true)
                    .open(&file)
                    .unwrap()
                    .write_all(format!("v2\t{}\t{G}\t\n", stamp(day)).as_bytes())
                    .unwrap();
            }
            collect(&vault, at(day)).unwrap();
        }
        let g = NoteId::parse(G).unwrap();
        let h = NoteId::parse(H).unwrap();
        let evidence = Observation::collect(&vault, at(91)).unwrap();
        assert!(!evidence.unused_since(&g, at(1)));
        assert!(evidence.unused_since(&h, at(1)));
        assert!(!evidence.unused_since(&h, at(0)));
        let lock = fs::File::create(vault.lore_dir().join(PROMPT_REFRESH_LOCK)).unwrap();
        lock.lock().unwrap();
        assert!(!Observation::collect(&vault, at(91))
            .unwrap()
            .unused_since(&h, at(1)));
        drop(lock);
        assert!(Observation::collect(&vault, at(91))
            .unwrap()
            .unused_since(&h, at(1)));
        let db = Connection::open(vault.lore_dir().join(DB)).unwrap();
        for (id, expected) in [
            (G, (Some(seconds(at(2)).unwrap()), None)),
            (H, (None, Some(seconds(at(0)).unwrap()))),
        ] {
            let row = db
                .query_row(
                    "SELECT matched, shown FROM note_observation WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(expected, row);
        }
        vault
            .git(&["config", "--local", "lore.syncRemote", "unused"])
            .unwrap();
        assert!(!Observation::collect(&vault, at(91))
            .unwrap()
            .unused_since(&h, at(1)));
        vault
            .git(&["config", "--local", "--unset", "lore.syncRemote"])
            .unwrap();
        fs::write(&file, format!("v2\t{}\t", stamp(92))).unwrap();
        assert!(!Observation::collect(&vault, at(92))
            .unwrap()
            .unused_since(&h, at(1)));
        assert!(Observation::collect(&vault, at(100))
            .unwrap()
            .window
            .is_none());
    }

    #[test]
    fn prompt_registration_and_age_snapshots_have_one_order() {
        let dir = TempDir::new().unwrap();
        let vault = Vault::init(dir.path()).unwrap().0;
        fs::create_dir_all(vault.lore_dir().join(shown::DIR)).unwrap();
        for day in (0..=90).step_by(6) {
            collect(&vault, at(day)).unwrap();
        }
        let note = NoteId::parse(H).unwrap();
        let eligible = |observation: Observation| observation.unused_since(&note, at(1));
        assert!(eligible(Observation::collect(&vault, at(91)).unwrap()));

        // A duplicate open description outlives the snapshot, as it can
        // between fork and exec in a different thread.
        let snapshot = age_snapshot_lease(&vault).unwrap();
        let duplicate = snapshot.0.try_clone().unwrap();
        drop(snapshot);

        // A query has registered, but has not passed the lease to a worker yet.
        let (query, owned) = begin_prompt(&vault).unwrap();
        assert!(owned);
        assert!(!eligible(Observation::collect(&vault, at(91)).unwrap()));
        query.unlock().unwrap();
        drop(query);
        drop(duplicate);

        // Start another query after the collector read the gap. It must register
        // uncertainty before lookup and cannot complete a verified refresh inside this fold.
        let first = Observation::collect_with(&vault, at(91), |vault, now| {
            let db = fold(vault, now)?;
            let (_query, owned) = begin_prompt(vault).unwrap();
            assert!(!owned);
            assert!(vault.lore_dir().join(PENDING_REFRESH).is_file());
            Ok(db)
        })
        .unwrap();
        assert!(eligible(first));
        assert!(!eligible(Observation::collect(&vault, at(91)).unwrap()));
    }

    #[test]
    fn interrupted_pending_gap_keeps_age_evidence_unavailable() {
        let dir = TempDir::new().unwrap();
        let vault = Vault::init(dir.path()).unwrap().0;
        let meta = vault.lore_dir();
        request_another_refresh(&vault).unwrap();
        assert!(age_snapshot_lease(&vault).is_none());
        fs::rename(meta.join(PENDING_REFRESH), meta.join(FOLDING_GAP)).unwrap();
        assert!(age_snapshot_lease(&vault).is_none());
        fs::create_dir(meta.join(GAP)).unwrap();
        assert!(fold_pending_gap(&vault).is_err());
        assert!(meta.join(FOLDING_GAP).is_file());
        assert!(age_snapshot_lease(&vault).is_none());
        fs::remove_dir(meta.join(GAP)).unwrap();
        fold_pending_gap(&vault).unwrap();
        assert!(meta.join(GAP).is_file());
        assert!(!meta.join(FOLDING_GAP).exists());
    }

    #[test]
    fn missing_recent_receipt_and_explicit_gap_clear_coverage() {
        let (_dir, vault) = fixture();
        let receipts = vault.lore_dir().join(shown::DIR);
        fs::create_dir(&receipts).unwrap();
        let file = receipts.join("receipt");
        let timestamp = at(0).duration_since(UNIX_EPOCH).unwrap().as_nanos();
        fs::write(&file, format!("v2\t{timestamp}\t{G}\t\n")).unwrap();
        fs::File::open(&file).unwrap().set_modified(at(0)).unwrap();
        collect(&vault, at(0)).unwrap();
        fs::remove_file(&file).unwrap();
        collect(&vault, at(1)).unwrap();
        let db = Connection::open(vault.lore_dir().join(DB)).unwrap();
        let empty = || {
            db.query_row("SELECT COUNT(*) FROM observed_coverage", [], |r| {
                r.get::<_, u64>(0)
            })
            .unwrap()
                == 0
        };
        assert!(empty());
        collect(&vault, at(2)).unwrap();
        assert!(!empty());
        record_gap(&vault);
        fs::File::open(vault.lore_dir().join(GAP))
            .unwrap()
            .set_modified(at(3))
            .unwrap();
        collect(&vault, at(3)).unwrap();
        assert!(empty());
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
