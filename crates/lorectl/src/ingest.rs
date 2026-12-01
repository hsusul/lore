//! `lorectl ingest`: keep the archive current without the desktop app.
//!
//! ## The pieces
//!
//! `lorectl hook session-end` reads the transcript path from the host's hook
//! JSON, writes it to the archive's queue, starts `lorectl ingest --catch-up`
//! detached, and returns. The worker drains the queue first, then reconciles
//! the configured transcript roots against the archive in bounded batches,
//! checking the queue again between batches so a session that just ended never
//! waits behind old work. `lorectl hook session-start` starts the same worker,
//! and so does a hook with no transcript path.
//!
//! ## The queue
//!
//! One file per arrival under `<archive>/ingest-queue/`, written to a hidden
//! temporary name, flushed, and renamed, so a reader sees whole entries only
//! and concurrent hooks never share a file. It is written before the worker
//! tries the writer lock, so a busy archive loses nothing. An entry is removed
//! only after the ingest it asked for has committed (or was refused for a
//! reason a retry cannot fix), and only entries read before that ingest
//! started: an arrival during the ingest stays for the next round. Replaying
//! an entry is harmless, because ingest is incremental and a source whose
//! bytes are already archived is skipped.
//!
//! The flush is a plain fsync(2), not F_FULLFSYNC: the entry survives this
//! process and the host crashing, which is the failure a hook lives with. A
//! power loss can drop the newest entries, and the next reconcile finds their
//! transcripts anyway.
//!
//! ## No archive, no files
//!
//! Everything here first checks that the archive database exists. When the
//! archive lives on a volume that is not mounted, nothing is written anywhere:
//! no queue, no fallback. The transcripts stay where the agents wrote them,
//! and the first worker after the volume returns finds them by comparing every
//! discovered transcript's size and modification time with what the archive
//! holds. That reconcile is resumable: its pending jobs live in the archive's
//! job table, so a pass cut short by its time budget continues on the next
//! wake, newest sources first.
//!
//! ## The lock
//!
//! The worker takes the archive writer lock the way `lorectl scan` does, before
//! opening the database. When another process holds it (the desktop app holds
//! it for its whole run), the worker retries with a bounded backoff, then
//! exits 5 and leaves the queue as it was.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lore_core::adapters::AdapterRegistry;
use lore_core::jobs::JobState;
use lore_core::lock::{LockError, ScanLock};
use lore_core::paths::{ARCHIVE_DB_FILENAME, BLOBS_DIRNAME};
use lore_core::pipeline::{DrainSummary, NullSink};
use lore_core::storage::blob::BlobStore;
use lore_core::storage::StorageError;
use lore_core::worker::{self, Worker, WorkerConfig};
use lore_core::{settings, source_roots, storage};
use serde_json::{json, Value};

use crate::cli::Invocation;
use crate::exit::{self, CliError};

/// The queue directory inside the archive directory.
pub const QUEUE_DIRNAME: &str = "ingest-queue";
/// The last worker run's report, beside the database.
pub const STATUS_FILENAME: &str = "ingest-status.json";
/// Waits between attempts on a held writer lock: about 6.4 s in all.
const LOCK_BACKOFF_MS: [u64; 7] = [50, 100, 200, 400, 800, 1_600, 3_200];
/// Sources a reconcile batch ingests before the queue is checked again.
const RECOVERY_BATCH: usize = 32;
/// How long one worker run spends before leaving the rest for the next wake.
const RUN_BUDGET: Duration = Duration::from_secs(30);
/// When the last full reconcile that reached every source started.
const RECONCILED_KEY: &str = "ingest.reconciled_through_ms";
/// Failures the status file keeps, newest first.
const FAILURES_KEPT: usize = 20;
/// A temporary queue file this old was left by a crashed writer.
const STALE_TMP: Duration = Duration::from_secs(60 * 60);
/// Rounds of queue draining in one call before the rest waits for the next.
const QUEUE_ROUNDS: usize = 8;

/// `lorectl ingest --file <PATH>` or `lorectl ingest --catch-up`.
pub fn run(invocation: &Invocation) -> Result<u8, CliError> {
    if invocation.file.is_some() == invocation.catch_up {
        return Err(CliError::Usage(
            "`lorectl ingest` needs exactly one of --file <PATH> or --catch-up".into(),
        ));
    }
    let archive_dir = invocation.archive_dir()?;
    if !available(&archive_dir) {
        return Err(CliError::Storage(StorageError::ArchiveMissing));
    }
    if let Some(file) = &invocation.file {
        let file = if file.is_absolute() {
            file.clone()
        } else {
            std::env::current_dir()
                .map_err(|_| CliError::Storage(StorageError::Io))?
                .join(file)
        };
        enqueue(&archive_dir, &file).map_err(|_| CliError::Storage(StorageError::Io))?;
    }
    let lock = take_lock(&archive_dir)?;
    let report = work(&archive_dir, invocation.catch_up)?;
    let status = write_status(&archive_dir, &report);
    drop(lock);
    if invocation.catch_up {
        if let Err(error) = reconcile_vault(&archive_dir) {
            eprintln!("lorectl: note reconciliation deferred: {error}");
        }
        if let Err(error) = maintain_archive(&archive_dir) {
            eprintln!("lorectl: archive maintenance deferred: {error}");
        }
    }
    let mut stdout = std::io::stdout().lock();
    let text = if invocation.json {
        status.to_string()
    } else {
        text_report(&archive_dir, &report, &status)
    };
    let _ = writeln!(stdout, "{text}");
    Ok(exit::OK)
}

fn reconcile_vault(archive: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use lore_memory::vault::{self, Vault};
    let Some(vault) = vault::resolve_dir(None)
        .ok()
        .and_then(|dir| Vault::open(&dir).ok())
    else {
        return Ok(());
    };
    let db = storage::open_read_only(&archive.join(ARCHIVE_DB_FILENAME))?;
    lore_memory::contest::apply_verified(&vault, &db)?;
    if lore_memory::policy_store::configured(&vault)? {
        let now = time::OffsetDateTime::now_utc();
        lore_memory::policy_log::recover(&vault, now)?;
        lore_memory::policy_log::expire(&vault, now)?;
    }
    Ok(())
}

fn maintain_archive(archive: &Path) -> Result<(), Box<dyn std::error::Error>> {
    const HOUR: i64 = 3_600_000;
    const KEY: &str = "maintenance.headless.completed_ms";
    let recent = |conn: &rusqlite::Connection| -> Result<bool, Box<dyn std::error::Error>> {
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

/// Queue `transcript` (when given) and start a detached catch-up worker, for
/// a hook. Does nothing, and writes nothing, when the archive is absent.
pub fn wake(invocation: &Invocation, transcript: Option<&Path>) {
    let Ok(archive_dir) = invocation.archive_dir() else {
        return;
    };
    if !available(&archive_dir) {
        return;
    }
    if let Some(transcript) = transcript.filter(|path| path.is_absolute()) {
        let _ = enqueue(&archive_dir, transcript);
    }
    spawn_worker(invocation);
}

/// Whether the archive database exists, which is what makes the archive
/// directory safe to write into.
pub fn available(archive_dir: &Path) -> bool {
    archive_dir.join(ARCHIVE_DB_FILENAME).is_file()
}

/// Start `lorectl ingest --catch-up` in its own process group with no standard
/// streams, so the host can exit, and a hangup sent to the host's terminal
/// group never reaches it.
#[allow(
    clippy::zombie_processes,
    reason = "the hook exits right after, and the worker's exit is reaped by init"
)]
fn spawn_worker(invocation: &Invocation) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(exe);
    if let Some(archive) = &invocation.archive {
        command.arg("--archive").arg(archive);
    }
    command
        .args(["ingest", "--catch-up"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let _ = command.spawn();
}

/// One queue entry: its file, and the transcript it names.
#[derive(Debug, Clone)]
struct Entry {
    file: PathBuf,
    transcript: PathBuf,
}

/// Write one entry naming `transcript` to the archive's queue: a temporary
/// file, flushed, then renamed into place and the directory flushed.
pub fn enqueue(archive_dir: &Path, transcript: &Path) -> std::io::Result<()> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = archive_dir.join(QUEUE_DIRNAME);
    match fs::create_dir(&dir) {
        Ok(()) => fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(
        "{nanos:020}-{:010}-{:04}.json",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = dir.join(format!(".tmp-{name}"));
    let body = json!({
        "transcript_path": transcript.to_string_lossy(),
        "queued_at_ms": lore_core::now_ms(),
    });
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(body.to_string().as_bytes())?;
    rustix::fs::fsync(&file)?;
    drop(file);
    fs::rename(&tmp, dir.join(&name))?;
    rustix::fs::fsync(File::open(&dir)?)?;
    Ok(())
}

/// The queue's entries, newest first. An unreadable or malformed entry is
/// removed; so is a temporary file a crashed writer left behind.
fn entries(archive_dir: &Path) -> Vec<Entry> {
    let dir = archive_dir.join(QUEUE_DIRNAME);
    let Ok(read) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        let path = item.path();
        if name.starts_with(".tmp-") {
            let old = item
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age > STALE_TMP);
            if old {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if !name.ends_with(".json") {
            continue;
        }
        let transcript = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|v| v["transcript_path"].as_str().map(PathBuf::from));
        match transcript {
            Some(transcript) => found.push((
                name,
                Entry {
                    file: path,
                    transcript,
                },
            )),
            None => {
                let _ = fs::remove_file(&path);
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, entry)| entry).collect()
}

/// Take the writer lock, waiting out a holder for a bounded time.
fn take_lock(archive_dir: &Path) -> Result<ScanLock, CliError> {
    let waits = std::iter::once(0).chain(LOCK_BACKOFF_MS);
    for wait in waits {
        std::thread::sleep(Duration::from_millis(wait));
        match ScanLock::acquire(archive_dir) {
            Ok(lock) => return Ok(lock),
            Err(LockError::Held) => {}
            Err(other) => return Err(other.into()),
        }
    }
    Err(LockError::Held.into())
}

/// A transcript that could not be ingested, and why.
#[derive(Debug, Clone)]
struct Failure {
    transcript: PathBuf,
    reason: String,
}

/// What one worker run did.
#[derive(Debug, Default)]
struct Report {
    recovered: usize,
    drained: DrainSummary,
    failures: Vec<Failure>,
    previous_failures: Vec<Value>,
    queued_left: usize,
    reconcile_left: usize,
    reconciled_through_ms: Option<i64>,
}

impl Report {
    fn add(&mut self, batch: &DrainSummary) {
        let total = &mut self.drained;
        total.ingested += batch.ingested;
        total.skipped += batch.skipped;
        total.failed += batch.failed;
        total.requeued += batch.requeued;
        total.enriched += batch.enriched;
        total.enrich_failed += batch.enrich_failed;
        total.reverified += batch.reverified;
    }
}

/// Drain the queue, then reconcile in bounded batches, with the writer lock
/// held by the caller.
fn work(archive_dir: &Path, reconcile: bool) -> Result<Report, CliError> {
    let db_path = archive_dir.join(ARCHIVE_DB_FILENAME);
    let conn = storage::open(&db_path)?;
    let blobs = BlobStore::open(archive_dir.join(BLOBS_DIRNAME))?;
    let registry = AdapterRegistry::v0();
    let config = source_roots::discovery_config(&conn, &registry)?;
    let worker = worker::open_worker(
        &db_path,
        AdapterRegistry::v0(),
        blobs,
        config,
        WorkerConfig {
            drain_batch: 1,
            ..WorkerConfig::default()
        },
    )?;
    let mut report = Report {
        recovered: worker.recover()?,
        ..Report::default()
    };
    let deadline = Instant::now() + RUN_BUDGET;

    drain_queue(archive_dir, &worker, &mut report)?;
    if reconcile {
        // A copied or restored transcript may already be older than the last
        // successful run. The pipeline coalesces unchanged job payloads.
        let started_ms = lore_core::now_ms();
        worker.enqueue_scan_since(&NullSink, None)?;
        while Instant::now() < deadline {
            let mut drained = false;
            for _ in 0..RECOVERY_BATCH {
                let batch = worker.drain_batch(&NullSink)?;
                report.add(&batch);
                if batch.processed() == 0 && batch.requeued == 0 {
                    drained = true;
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            drain_queue(archive_dir, &worker, &mut report)?;
            if drained {
                settings::set(&conn, RECONCILED_KEY, &started_ms.to_string())?;
                settings::record_scan_completed(&conn, lore_core::now_ms())?;
                break;
            }
        }
    }

    report.queued_left = entries(archive_dir).len();
    report.reconcile_left = worker.queue_depth()?.pending;
    report.reconciled_through_ms = read_ms(&conn, RECONCILED_KEY);
    report.previous_failures = fs::read_to_string(archive_dir.join(STATUS_FILENAME))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v["failures"].as_array().cloned())
        .unwrap_or_default();
    report.previous_failures.retain(|old| {
        let Some(path) = old["transcript_path"].as_str().map(Path::new) else {
            return false;
        };
        refusal(&worker, path).is_some()
            || !matches!(worker.source_job(path), Ok(Some(job)) if job.state == JobState::Done)
    });
    drop(worker);
    storage::checkpoint(&conn);
    Ok(report)
}

fn read_ms(conn: &rusqlite::Connection, key: &str) -> Option<i64> {
    settings::get(conn, key)
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_i64())
}

/// Ingest what the queue names, newest first, and remove each entry whose
/// ingest committed or was refused for good. Entries that arrive meanwhile
/// wait for the next round.
fn drain_queue(archive_dir: &Path, worker: &Worker, report: &mut Report) -> Result<(), CliError> {
    for _ in 0..QUEUE_ROUNDS {
        let queued = entries(archive_dir);
        if queued.is_empty() {
            return Ok(());
        }
        let mut wanted: Vec<PathBuf> = Vec::new();
        let mut refused: BTreeMap<PathBuf, String> = BTreeMap::new();
        for entry in &queued {
            let path = &entry.transcript;
            if wanted.contains(path) || refused.contains_key(path) {
                continue;
            }
            match refusal(worker, path) {
                Some(reason) => {
                    refused.insert(path.clone(), reason);
                }
                None => wanted.push(path.clone()),
            }
        }
        // A queued event is a fresh reason to try a source whose last attempt
        // failed, such as one that was unreadable then.
        for path in &wanted {
            worker.retry_failed(path)?;
        }
        worker.enqueue_paths(&wanted)?;
        let budget = wanted.len() * 4 + 16;
        for _ in 0..budget {
            let waiting = wanted.iter().any(|path| {
                matches!(
                    state(worker, path),
                    Ok(Some(JobState::Pending | JobState::Running))
                )
            });
            if !waiting {
                break;
            }
            let batch = worker.drain_batch(&NullSink)?;
            report.add(&batch);
            if batch.processed() == 0 && batch.requeued == 0 {
                break;
            }
        }

        let mut finished: Vec<&Entry> = Vec::new();
        let mut failed: BTreeMap<PathBuf, String> = refused;
        for entry in &queued {
            let path = &entry.transcript;
            if failed.contains_key(path) {
                finished.push(entry);
                continue;
            }
            match worker.source_job(path)? {
                Some(job) if job.state == JobState::Done => finished.push(entry),
                Some(job) if job.state == JobState::Failed => {
                    let kind = job.error_kind.unwrap_or_else(|| "failed".into());
                    failed.insert(path.clone(), format!("ingest failed ({kind})"));
                    finished.push(entry);
                }
                Some(_) => {}
                None => {
                    failed.insert(
                        path.clone(),
                        "outside the configured transcript roots".into(),
                    );
                    finished.push(entry);
                }
            }
        }
        for (transcript, reason) in failed {
            report.failures.push(Failure { transcript, reason });
        }
        fault("after-commit");
        let removed = finished.len();
        for entry in finished {
            let _ = fs::remove_file(&entry.file);
        }
        if removed == 0 {
            return Ok(());
        }
    }
    Ok(())
}

/// The job state for `path`.
fn state(worker: &Worker, path: &Path) -> Result<Option<JobState>, CliError> {
    Ok(worker.source_job(path)?.map(|job| job.state))
}

/// Why `path` cannot be ingested now, or `None` when it can be tried.
fn refusal(worker: &Worker, path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return Some("not an absolute path".into());
    }
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == ErrorKind::NotFound => return Some("missing".into()),
        Err(_) => return Some("unreadable".into()),
    };
    if !metadata.is_file() {
        return Some("not a file".into());
    }
    if !worker.owns(path) {
        return Some("outside the configured transcript roots".into());
    }
    if File::open(path).is_err() {
        return Some("unreadable".into());
    }
    None
}

/// Test-only crash point, compiled out of release builds: with
/// `LORE_TEST_INGEST_FAULT=<point>` the worker aborts there.
fn fault(point: &str) {
    if cfg!(debug_assertions) && std::env::var("LORE_TEST_INGEST_FAULT").is_ok_and(|at| at == point)
    {
        std::process::abort();
    }
}

/// Write the run's report beside the database, keeping earlier failures for
/// transcripts not retried since, and return it.
fn write_status(archive_dir: &Path, report: &Report) -> Value {
    let path = archive_dir.join(STATUS_FILENAME);
    let now = lore_core::now_ms();
    let mut failures: Vec<Value> = report
        .failures
        .iter()
        .map(|f| {
            json!({
                "transcript_path": f.transcript.to_string_lossy(),
                "reason": f.reason,
                "at_ms": now,
            })
        })
        .collect();
    for old in &report.previous_failures {
        let same = |f: &Value| f["transcript_path"] == old["transcript_path"];
        if !failures.iter().any(same) {
            failures.push(old.clone());
        }
    }
    failures.truncate(FAILURES_KEPT);
    let status = json!({
        "archive": archive_dir.to_string_lossy(),
        "updated_at_ms": now,
        "recovered": report.recovered,
        "ingested": report.drained.ingested,
        "skipped": report.drained.skipped,
        "failed": report.drained.failed,
        "requeued": report.drained.requeued,
        "queue_waiting": report.queued_left,
        "reconcile_waiting": report.reconcile_left,
        "reconciled_through_ms": report.reconciled_through_ms,
        "failures": failures,
    });
    let tmp = archive_dir.join(format!(".{STATUS_FILENAME}.tmp"));
    if fs::write(&tmp, status.to_string()).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
    status
}

fn text_report(archive_dir: &Path, report: &Report, status: &Value) -> String {
    let d = &report.drained;
    let mut text = format!(
        "archive {}\ningested {}  skipped {}  failed {}\nwaiting: {} queued, {} to reconcile",
        archive_dir.display(),
        d.ingested,
        d.skipped,
        d.failed,
        report.queued_left,
        report.reconcile_left,
    );
    if report.recovered > 0 {
        text.push_str(&format!(
            "\nrecovered {} interrupted job(s)",
            report.recovered
        ));
    }
    let failures = status["failures"].as_array().into_iter().flatten();
    let lines: Vec<String> = failures
        .filter_map(|f| {
            let path = f["transcript_path"].as_str()?;
            let reason = f["reason"].as_str()?;
            Some(format!("\n  {path} ({reason})"))
        })
        .collect();
    if !lines.is_empty() {
        text.push_str("\nnot ingested, most recent first:");
        text.push_str(&lines.concat());
    }
    text
}
