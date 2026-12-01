//! Lesson runs are claimed after ingest releases its writer lock. The run
//! journal and provider scratch live beside the archive. A completed batch
//! is copied to a hidden destination on the vault's filesystem before publication.
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use lore_core::paths::ARCHIVE_DB_FILENAME;
use lore_lessons::{Agent, Prepared};
use lore_memory::considered::{self, CorrectionId};
use lore_memory::inbox::{self, INBOX_DIR};
use lore_memory::note::NoteId;
use lore_memory::vault::{self, Vault};
use rusqlite::OptionalExtension;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

mod settings;

use crate::cli::Invocation;
use crate::exit::{self, CliError};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub const USAGE: &str =
    "lorectl lessons run [--json]   Check for new corrections and run when due.\n\
lorectl lessons log [--json]   Show the 50 most recent attempts and reported costs.\n\
lorectl lessons settings [--enable|--disable] [--agent auto|claude-code|codex] [--json]\n\
    Show or change this archive's automatic lesson settings.\n\
lorectl lessons agents [--json]   Show installed providers and sign-in status.\n";

pub fn run(invocation: &Invocation) -> std::result::Result<u8, CliError> {
    match invocation.operand.as_deref() {
        Some("agents") => return settings::agents(invocation.json),
        Some("settings") => return settings::run(invocation),
        _ => {}
    }
    let archive = invocation.archive_dir()?;
    let result = match invocation.operand.as_deref() {
        Some("run") => schedule(
            &archive,
            &Vault::open(&vault::resolve_dir(invocation.vault.as_deref())?)?,
            true,
        ),
        Some("log") => log(&archive),
        _ => return Err(CliError::Usage(USAGE.into())),
    }
    .map_err(|e| CliError::Lesson(e.to_string()))?;
    if invocation.json {
        println!("{result}");
    } else if let Some(rows) = result.as_array() {
        for row in rows {
            println!(
                "{} {} {} — {} corrections; cost USD {}",
                row["id"].as_str().unwrap_or(""),
                row["status"].as_str().unwrap_or(""),
                row["agent"].as_str().unwrap_or("unavailable"),
                row["candidates"],
                row["cost_usd"]
                    .as_f64()
                    .map_or_else(|| "unknown".into(), |n| n.to_string())
            );
        }
    } else {
        println!("{}", result["status"].as_str().unwrap_or(""));
    }
    Ok(exit::OK)
}

/// Runs in the already-detached catch-up process, after the archive commit.
/// A headless archive without a memory vault has no lessons to file.
pub fn after_ingest(archive: &Path, changed: bool) {
    // The previous worker may have committed and died before reconciliation.
    // Handle even an unchanged archive before a potentially long backup.
    let vault =
        lore_lessons::open_vault().and_then(|vault| match reconcile_withdrawals(archive, &vault) {
            Ok(()) => Some(vault),
            Err(error) => {
                eprintln!("lorectl: note contest reconciliation deferred: {error}");
                None
            }
        });
    if let Err(error) = maintain(archive) {
        eprintln!("lorectl: archive maintenance deferred: {error}");
    }
    if let Some(vault) = vault {
        if let Err(error) = schedule(archive, &vault, changed) {
            eprintln!("lorectl: lessons: {error}");
        }
    }
}

fn reconcile_withdrawals(archive: &Path, vault: &Vault) -> Result<()> {
    let db = lore_core::storage::open_read_only(&archive.join(ARCHIVE_DB_FILENAME))?;
    lore_memory::contest::apply_verified(vault, &db)?;
    Ok(())
}

fn journal(archive: &Path) -> Result<Connection> {
    let db = Connection::open(archive.join("lesson-runs.db"))?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS run(
        id TEXT PRIMARY KEY, vault TEXT NOT NULL, agent TEXT, started INTEGER NOT NULL, ended INTEGER,
        status TEXT NOT NULL, candidates INTEGER NOT NULL, cost_usd REAL);
        CREATE TABLE IF NOT EXISTS empty_check(vault TEXT PRIMARY KEY, at INTEGER NOT NULL, checkpoint BLOB NOT NULL);",
    )?;
    Ok(db)
}

fn log(archive: &Path) -> Result<Value> {
    if !archive.join("lesson-runs.db").exists() {
        return Ok(json!([]));
    }
    let db = Connection::open_with_flags(
        archive.join("lesson-runs.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut statement = db.prepare(
        "SELECT id,agent,started,ended,status,candidates,cost_usd
        FROM run ORDER BY started DESC,id DESC LIMIT 50",
    )?;
    let rows = statement
        .query_map([], |r| {
            Ok(json!({
                "id":r.get::<_,String>(0)?, "agent":r.get::<_,Option<String>>(1)?,
                "started_ms":r.get::<_,i64>(2)?, "ended_ms":r.get::<_,Option<i64>>(3)?,
                "status":r.get::<_,String>(4)?, "possibly_charged":r.get::<_,String>(4)? == "interrupted", "candidates":r.get::<_,usize>(5)?,
                "cost_usd":r.get::<_,Option<f64>>(6)?
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!(rows))
}

pub(crate) fn schedule(archive: &Path, vault: &Vault, changed: bool) -> Result<Value> {
    let conn = lore_core::storage::open_read_only(&archive.join(ARCHIVE_DB_FILENAME))?;
    let Some(guard) = lore_lessons::try_guard(archive)? else {
        return Ok(json!({"status":"busy"}));
    };
    let db = journal(archive)?;
    recover(&db, archive)?;
    let original = fs::canonicalize(vault.root())?;
    let original = original.to_str().ok_or("vault path must be valid UTF-8")?;
    let pinned_vault = Vault::open(Path::new(original))?;
    let vault = &pinned_vault;
    if lore_memory::policy_store::configured(vault)? {
        let now = time::OffsetDateTime::now_utc();
        lore_memory::policy_log::recover(vault, now)?;
        lore_memory::policy_log::expire(vault, now)?;
    }
    let preferences = settings::load(&conn)?;
    if preferences["enabled"].as_bool() == Some(false) {
        return Ok(json!({"status":"disabled"}));
    }
    let now = lore_core::now_ms();
    if let Some(next) = next_due(&db, &preferences, now)? {
        return Ok(json!({"status":"not_due","next_ms":next}));
    }
    // Compare the exact set of committed parser checkpoints. A worker can
    // die after committing input and before it wakes lessons. The next empty
    // catch-up must still notice that commit despite a recent empty check.
    let snapshot = conn.unchecked_transaction()?;
    let checkpoint = checkpoint(&snapshot)?;
    let checked: Option<i64> = db
        .query_row(
            "SELECT at FROM empty_check WHERE checkpoint=?1 AND vault=?2",
            params![checkpoint, original],
            |r| r.get(0),
        )
        .optional()?;
    if !changed && checked.is_some_and(|at| now < at.saturating_add(HOUR)) {
        return Ok(json!({"status":"no_new_corrections"}));
    }
    let ids = lore_lessons::pending_sources(&snapshot, Some(vault), now)?;
    snapshot.commit()?;
    drop(conn);
    if ids.is_empty() {
        let tx = db.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO empty_check(at,checkpoint,vault) VALUES(?1,?2,?3)",
            params![now, checkpoint, original],
        )?;
        tx.commit()?;
        return Ok(json!({"status":"no_new_corrections"}));
    }
    let id = NoteId::generate();
    let id = id.as_str();
    db.execute(
        "INSERT INTO run(id,started,status,candidates,vault) VALUES(?1,?2,'running',?3,?4)",
        params![id, now, ids.len(), original],
    )?;
    let scratch = archive.join("lesson-runs").join(id);
    let run = || -> Result<()> {
        let last = preferences["agent"].as_str().and_then(Agent::parse);
        let agent =
            lore_lessons::pick(last, lore_lessons::ready).ok_or("no signed-in lesson provider")?;
        db.execute(
            "UPDATE run SET agent=?1 WHERE id=?2",
            params![agent.id(), id],
        )?;
        private_dir(&archive.join("lesson-runs"))?;
        private_dir(&scratch)?;
        private_dir(&scratch.join("staged"))?;
        let mut pinned = File::create(scratch.join("find-lessons.candidates.txt"))?;
        for (correction, session) in &ids {
            writeln!(
                pinned,
                "{}",
                json!({"id": correction.as_str(), "session": session})
            )?;
        }
        pinned.sync_all()?;
        let prepared = Prepared::for_batch(
            agent,
            &std::env::current_exe()?,
            archive,
            &scratch,
            vault,
            id,
        )?;
        prepared.run_batch(&guard)?;
        if !seal_proposals(&scratch.join("staged"))? {
            return Err("incomplete staged proposals. The batch will be retried".into());
        }
        File::open(&scratch)?.sync_all()?;
        File::open(scratch.parent().ok_or("missing run directory")?)?.sync_all()?;
        let cost = match fs::read_to_string(scratch.join("cost-usd")) {
            Ok(raw) => Some(raw.parse::<f64>()?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        db.execute(
            "UPDATE run SET status='ready',cost_usd=?1 WHERE id=?2",
            params![cost, id],
        )?;
        Ok(())
    };
    if let Err(error) = run() {
        finish_failed(&db, archive, id, "failed")?;
        return Err(error);
    }
    fault("ready");
    finalize(&db, vault, archive, id, false)?;
    Ok(json!({"status":"finished","run":id,"candidates":ids.len()}))
}

fn checkpoint(snapshot: &Connection) -> Result<Vec<u8>> {
    let mut hash = Sha256::new();
    let mut query=snapshot.prepare("SELECT source_artifact_id,generation,last_offset,last_line,updated_at,coalesce(prefix_hash,''),state
        FROM ingest_state ORDER BY source_artifact_id")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        for i in [0, 5, 6] {
            let value = row.get_ref(i)?.as_str()?.as_bytes();
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value);
        }
        for i in 1..5 {
            hash.update(row.get::<_, i64>(i)?.to_be_bytes());
        }
    }
    Ok(hash.finalize().to_vec())
}

/// Archive maintenance never holds the lesson lock. A competing writer
/// wins and the next completed run or scan can perform the maintenance.
fn maintain(archive: &Path) -> Result<()> {
    const KEY: &str = "maintenance.headless.completed_ms";
    let recent = |conn: &Connection| -> Result<bool> {
        Ok(lore_core::settings::get(conn, KEY)?
            .and_then(|s| s.parse::<i64>().ok())
            .is_some_and(|t| lore_core::now_ms().saturating_sub(t) < HOUR))
    };
    let path = archive.join(ARCHIVE_DB_FILENAME);
    if recent(&lore_core::storage::open_read_only(&path)?)? {
        return Ok(());
    }
    let _writer = match lore_core::lock::ScanLock::acquire(archive) {
        Ok(lock) => lock,
        Err(lore_core::lock::LockError::Held) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let conn = lore_core::storage::open(&path)?;
    if recent(&conn)? {
        return Ok(());
    }
    lore_core::backup::run_scheduled_backup(
        &conn,
        &archive.join(lore_core::paths::BACKUPS_DIRNAME),
        lore_core::now_ms(),
    )?;
    lore_core::compact::compact(&conn, &std::sync::atomic::AtomicBool::new(false))?;
    lore_core::settings::set(&conn, KEY, &lore_core::now_ms().to_string())?;
    Ok(())
}

/// Honor existing app preferences and cooldown on upgrade. Three recent
/// failures exhaust the retry budget until the oldest falls outside 24h.
fn next_due(db: &Connection, settings: &Value, now: i64) -> Result<Option<i64>> {
    let finished: Option<i64> = db.query_row(
        "SELECT max(ended) FROM run WHERE status='finished'",
        [],
        |r| r.get(0),
    )?;
    let legacy = settings["last_run_ms"].as_i64();
    let legacy_finished = settings["last_outcome"]
        .as_str()
        .is_some_and(|s| s.contains(" new correction") && s.contains(" and filed "));
    let app_finish = settings["last_finished_ms"]
        .as_i64()
        .or(legacy.filter(|_| legacy_finished));
    let finish = finished.max(app_finish);
    let mut next = finish.map(|t| t.saturating_add(DAY));
    let since = finish.unwrap_or(i64::MIN).max(now.saturating_sub(DAY));
    let mut statement = db.prepare("SELECT ended FROM run WHERE status IN ('failed','interrupted') AND ended > ?1 ORDER BY ended DESC LIMIT 3")?;
    let mut failures = statement
        .query_map([since], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let count = settings["consecutive_failures"]
        .as_u64()
        .unwrap_or(1)
        .min(3);
    if let Some(last) = settings["last_attempt_ms"]
        .as_i64()
        .or(legacy.filter(|_| !legacy_finished))
        .filter(|t| *t > since && count > 0)
    {
        failures.push(last);
        let first = settings["failing_since_ms"].as_i64().unwrap_or(last);
        if first > since {
            failures.extend(std::iter::repeat_n(first, count.saturating_sub(1) as usize));
        }
    }
    failures.sort_unstable_by(|a, b| b.cmp(a));
    if let Some(t) = failures.first() {
        next = next.max(Some(t.saturating_add(HOUR)));
    }
    if let Some(t) = failures.get(2) {
        next = next.max(Some(t.saturating_add(DAY)));
    }
    Ok(next.filter(|n| *n > now))
}

fn recover(db: &Connection, archive: &Path) -> Result<()> {
    let mut query = db.prepare(
        "SELECT id,status,vault FROM run WHERE status IN ('ready','running') ORDER BY started",
    )?;
    let runs = query
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, status, original) in runs {
        NoteId::parse(&id)?;
        if status == "ready" {
            let vault = Vault::open(Path::new(&original))?;
            finalize(db, &vault, archive, &id, true)?;
        } else {
            finish_failed(db, archive, &id, "interrupted")?;
        }
    }
    Ok(())
}

/// A successful provider exit alone cannot prove its proposal appends completed.
fn seal_proposals(dir: &Path) -> Result<bool> {
    let (proposals, skipped) = inbox::proposals_in(dir)?;
    if !skipped.is_empty() {
        return Ok(false);
    }
    let files: BTreeSet<_> = proposals.iter().map(|p| p.file_name()).collect();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file()
            || !entry
                .file_name()
                .to_str()
                .is_some_and(|name| files.contains(name))
        {
            // A pending marker or a file with no valid lines is incomplete.
            return Ok(false);
        }
        File::open(entry.path())?.sync_all()?;
    }
    File::open(dir)?.sync_all()?;
    Ok(true)
}

fn finish_failed(db: &Connection, archive: &Path, id: &str, status: &str) -> Result<()> {
    db.execute(
        "UPDATE run SET status=?1,ended=?2 WHERE id=?3",
        params![status, lore_core::now_ms(), id],
    )?;
    // Persist the retry decision before removing evidence needed to recover a ready run.
    match fs::remove_dir_all(archive.join("lesson-runs").join(id)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn finalize(
    db: &Connection,
    vault: &Vault,
    archive: &Path,
    id: &str,
    recovery: bool,
) -> Result<()> {
    let scratch = archive.join("lesson-runs").join(id);
    let count: usize =
        db.query_row("SELECT candidates FROM run WHERE id=?1", [id], |r| r.get(0))?;
    let ids: BTreeSet<CorrectionId> =
        considered::read_ids(&scratch.join("find-lessons.candidates.txt"))?;
    if ids.len() != count || ids.is_empty() {
        return Err("the run's pinned corrections are incomplete".into());
    }
    // Recheck the pinned target after a provider run or storage outage.
    Vault::open(vault.root())?;
    if fs::canonicalize(vault.root())? != vault.root() {
        return Err("the original vault path was redirected".into());
    }
    let inbox = vault.root().join(INBOX_DIR);
    private_dir(&inbox)?;
    let published = inbox.join(format!("lessons-{id}"));
    let staged = scratch.join("staged");
    let temp = inbox.join(format!(".lessons-{id}"));
    let visible = published.try_exists()?;
    if recovery {
        // Older runners could record ready before validating every append.
        let evidence = if visible { &published } else { &staged };
        if !seal_proposals(evidence)? {
            if visible {
                return Err(format!(
                    "lesson batch {id} contains incomplete published proposals. \
                     Repair the proposal files in {} and rerun ingest --catch-up to finish recovery.",
                    published.display()
                ).into());
            }
            // A previous copy might have stopped before the atomic rename.
            match fs::remove_dir_all(&temp) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            return finish_failed(db, archive, id, "failed");
        }
    }
    if !visible {
        // The vault may be on a different device. Only this short-lived
        // destination copy is allowed here; staging and recovery stay on
        // the archive volume. Recopy the sealed source after a partial copy.
        private_dir(&temp)?;
        for entry in fs::read_dir(staged)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                return Err("unexpected entry in completed lesson batch".into());
            }
            let path = temp.join(entry.file_name());
            fs::copy(entry.path(), &path)?;
            File::open(path)?.sync_all()?;
            fault("copied");
        }
        File::open(&temp)?.sync_all()?;
        fs::rename(temp, published)?;
    }
    File::open(&inbox)?.sync_all()?;
    File::open(vault.root())?.sync_all()?;
    fault("published");
    let seen = considered::considered(vault)?;
    considered::record(vault, ids.difference(&seen), id)?;
    File::open(vault.lore_dir().join(considered::CONSIDERED_FILE))?.sync_all()?;
    fault("considered");
    crate::activation::apply_batch(vault, archive, id)?;
    db.execute(
        "UPDATE run SET status='finished',ended=?1 WHERE id=?2",
        params![lore_core::now_ms(), id],
    )?;
    // Cleanup is optional once the durable receipt has been written.
    let _ = fs::remove_dir_all(scratch);
    Ok(())
}

fn private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(dir) {
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(dir)?.file_type().is_dir() =>
        {
            Ok(())
        }
        other => other,
    }
}

fn fault(point: &str) {
    if cfg!(debug_assertions)
        && std::env::var("LORE_TEST_LESSON_FAULT").is_ok_and(|value| value == point)
    {
        std::process::exit(86);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn retry_budget_and_daily_completion_use_exact_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let db = journal(dir.path()).unwrap();
        let pref = Value::Null;
        let failed = |t| {
            db.execute(
                "INSERT INTO run(id,started,ended,status,candidates,vault) VALUES(?1,?2,?2,'failed',1,'/fixture')",
                params![format!("r-{t}"), t],
            )
            .unwrap()
        };
        failed(0);
        assert_eq!(next_due(&db, &pref, HOUR - 1).unwrap(), Some(HOUR));
        assert_eq!(next_due(&db, &pref, HOUR).unwrap(), None);
        failed(HOUR);
        failed(2 * HOUR);
        assert_eq!(next_due(&db, &pref, 3 * HOUR).unwrap(), Some(DAY));
        assert_eq!(next_due(&db, &pref, DAY).unwrap(), None);
        db.execute("INSERT INTO run(id,started,ended,status,candidates,vault) VALUES('success',?1,?1,'finished',1,'/fixture')",[DAY]).unwrap();
        assert_eq!(next_due(&db, &pref, 2 * DAY - 1).unwrap(), Some(2 * DAY));
        assert_eq!(next_due(&db, &pref, 2 * DAY).unwrap(), None);
    }
}
