//! Background ingestion lifecycle: the seam that makes desktop ingestion
//! continuous.
//!
//! The M3 primitives — the debounced [`crate::watcher::SessionWatcher`], the
//! durable coalescing job queue ([`crate::jobs`]), and the bounded
//! [`crate::pipeline::Pipeline`] drain — are each testable in isolation. This
//! module binds them into a running system tied to the application lifecycle:
//!
//! - [`Worker`] owns a **dedicated** SQLite connection plus the adapter
//!   registry, blob store, and discovery config. It never shares the UI's
//!   connection, so background parsing/Git never blocks UI queries or holds the
//!   UI's database lock. Its methods are synchronous and deterministic so tests
//!   drive them without threads or sleeps.
//! - [`spawn`] runs a [`Worker`] on its own OS thread: recover interrupted jobs,
//!   run an initial incremental scan, then loop — poll the watcher, turn
//!   debounced paths into coalesced durable jobs, and drain a bounded batch —
//!   until told to stop. [`WorkerHandle::shutdown`] stops it deterministically
//!   and joins the thread; dropping the handle does the same.
//!
//! Everything the OS watcher callback does stays limited to filtering and
//! buffering (see [`crate::watcher`]); all database, parsing, Git, and progress
//! work happens on the worker thread, never inside an OS callback.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::Connection;

use crate::adapters::AdapterRegistry;
use crate::discovery::DiscoveryConfig;
use crate::jobs::{self, QueueDepth, SourceSchedule};
use crate::pipeline::{DrainSummary, Pipeline, ProgressSink};
use crate::storage::blob::BlobStore;
use crate::watcher::SessionWatcher;

/// Tunables for the background worker. Defaults suit the desktop app; tests
/// override them (e.g. a large `idle_poll` so the loop blocks on the control
/// channel and no wall-clock time passes).
#[derive(Debug, Clone, Copy)]
pub struct WorkerConfig {
    /// Backpressure ceiling for runnable (pending + running) jobs.
    pub queue_capacity: usize,
    /// Upper bound on jobs drained per batch, keeping each pass bounded so one
    /// storm cannot monopolize the thread or hold a long transaction.
    pub drain_batch: usize,
    /// How long an idle loop waits for a control signal before polling the
    /// watcher again. Also bounds how soon a debounced change is drained.
    pub idle_poll: Duration,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 100_000,
            drain_batch: 256,
            idle_poll: Duration::from_millis(400),
        }
    }
}

/// How far back a scan counts as recent. A scan reports when every source
/// modified in this window has been read, so a first run can show the last
/// month while older history is still being read.
pub const RECENT_WINDOW: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Outcome of one [`Worker::run_pending`] pass over discovery/watcher input:
/// how many sources were newly enqueued and the drain tally that followed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WorkPass {
    pub enqueued: usize,
    pub drained: DrainSummary,
}

/// Owns the durable, filesystem-facing side of ingestion for one thread.
///
/// Holds no long-lived state beyond its collaborators; all durability lives in
/// SQLite, so a crash mid-run is recovered by [`Worker::recover`] on restart.
pub struct Worker {
    conn: Connection,
    registry: AdapterRegistry,
    blobs: BlobStore,
    config: DiscoveryConfig,
    cfg: WorkerConfig,
    /// Set by [`WorkerHandle`] on shutdown. A scan checks it between sources,
    /// so quitting never waits for the rest of the archive.
    stop: Arc<AtomicBool>,
}

impl Worker {
    #[must_use]
    pub fn new(
        conn: Connection,
        registry: AdapterRegistry,
        blobs: BlobStore,
        config: DiscoveryConfig,
        cfg: WorkerConfig,
    ) -> Self {
        Self {
            conn,
            registry,
            blobs,
            config,
            cfg,
            stop: Arc::default(),
        }
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn pipeline(&self) -> Pipeline<'_> {
        Pipeline::new(
            &self.conn,
            &self.registry,
            &self.blobs,
            &self.config,
            self.cfg.queue_capacity,
        )
    }

    /// Return jobs left `running` by a terminated process to `pending`. Called
    /// once at startup so a restart resumes interrupted work rather than
    /// abandoning it. Returns the number of jobs recovered.
    pub fn recover(&self) -> jobs::Result<usize> {
        self.pipeline().recover()
    }

    /// Run a discovery pass, schedule an ingest job per discovered source
    /// (coalescing duplicates), then drain the queue in bounded batches until it
    /// is empty. Draining in batches keeps each transaction bounded and lets
    /// results land incrementally.
    pub fn scan(&self, sink: &dyn ProgressSink) -> jobs::Result<DrainSummary> {
        self.scan_since(sink, None)
    }

    /// [`Self::scan`] limited to sources modified at or after `since`, newest
    /// first. A limited scan did not look at everything, so it does not stamp
    /// the archive as scanned.
    pub fn scan_since(
        &self,
        sink: &dyn ProgressSink,
        since: Option<std::time::SystemTime>,
    ) -> jobs::Result<DrainSummary> {
        Ok(self.scan_until(sink, since, None)?.0)
    }

    /// [`Self::scan_since`] that starts no new source after `deadline`. The
    /// sources not reached stay queued for the next scan, newest first, and
    /// their count comes back with the summary. A scan cut short did not look
    /// at everything, so it stamps nothing.
    pub fn scan_until(
        &self,
        sink: &dyn ProgressSink,
        since: Option<std::time::SystemTime>,
        deadline: Option<std::time::Instant>,
    ) -> jobs::Result<(DrainSummary, usize)> {
        let pipeline = self.pipeline();
        pipeline.enqueue_scan_since(sink, since)?;
        let summary = self.drain_to_empty(&pipeline, sink, deadline)?;
        let left = if deadline.is_some() || self.stopping() {
            jobs::queue_depth(&self.conn)?.pending
        } else {
            0
        };
        if left > 0 {
            crate::storage::checkpoint(&self.conn);
            return Ok((summary, left));
        }
        // The scan finished, so record when Lore last looked. Done here rather
        // than in a caller so every scanning surface stamps it: the desktop
        // worker and `lorectl scan` reach this same line, and an archive filled
        // by one must not look unscanned to the other.
        match since {
            None => {
                let _ = crate::settings::record_scan_completed(&self.conn, now_ms());
            }
            Some(since) => {
                let since_ms = since
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
                let _ =
                    crate::settings::record_window_scan_completed(&self.conn, now_ms(), since_ms);
            }
        }

        // The queue is empty and no transaction is open — the one moment a
        // checkpoint can do its job. Ingesting a large source commits more in a
        // single transaction than `wal_autocheckpoint` can act on, so without
        // this the WAL keeps that high-water mark for the life of the process.
        // Re-ingesting replaces a session's rows, so return the pages that
        // freed first, while the same quiet moment lasts.
        crate::compact::reclaim_if_worthwhile(&self.conn);
        crate::storage::checkpoint(&self.conn);
        sink.emit(crate::pipeline::ProgressEvent::ScanFinished);
        Ok((summary, 0))
    }

    /// Schedule an ingest job for every discovered source modified at or after
    /// `since` (every source when `None`) without draining any. The jobs
    /// coalesce with those already queued and drain through
    /// [`Self::drain_batch`], so a caller can bound each pass and resume the
    /// rest later. Returns how many were newly enqueued.
    pub fn enqueue_scan_since(
        &self,
        sink: &dyn ProgressSink,
        since: Option<std::time::SystemTime>,
    ) -> jobs::Result<usize> {
        self.pipeline().enqueue_scan_since(sink, since)
    }

    /// Whether `path` lies under a configured transcript root.
    #[must_use]
    pub fn owns(&self, path: &Path) -> bool {
        self.pipeline().owns(path)
    }

    /// The ingest job for `path`, if one has been scheduled.
    pub fn source_job(&self, path: &Path) -> jobs::Result<Option<jobs::Job>> {
        self.pipeline().source_job(path)
    }

    /// Re-arm the failed ingest job for `path`, so the next drain tries it again.
    pub fn retry_failed(&self, path: &Path) -> jobs::Result<bool> {
        self.pipeline().retry_failed(path)
    }

    /// Schedule ingest jobs for a batch of observed paths (e.g. debounced
    /// watcher output), resolving each path's owning adapter. Paths under no
    /// known root are ignored. Returns how many were newly enqueued (the rest
    /// coalesced onto an existing pending job or flagged a running one to redo).
    pub fn enqueue_paths(&self, paths: &[PathBuf]) -> jobs::Result<usize> {
        let pipeline = self.pipeline();
        let mut enqueued = 0;
        let tx = self.conn.unchecked_transaction()?;
        for path in paths {
            if let Some(SourceSchedule::Enqueued) = pipeline.enqueue_path_conn(&tx, path)? {
                enqueued += 1;
            }
        }
        tx.commit()?;
        Ok(enqueued)
    }

    /// Schedule one coalesced, low-priority re-verification job per recorded
    /// `(worktree, commit)` (I2). Draining happens on the next bounded pass, so
    /// this never blocks transcript reads or search.
    pub fn enqueue_reverify(&self) -> jobs::Result<usize> {
        self.pipeline().enqueue_reverify()
    }

    /// Enqueue `paths` then drain a single bounded batch. This is the per-tick
    /// unit of live ingestion: coalesce observed changes into durable jobs and
    /// make bounded forward progress.
    pub fn run_pending(
        &self,
        paths: &[PathBuf],
        sink: &dyn ProgressSink,
    ) -> jobs::Result<WorkPass> {
        let enqueued = self.enqueue_paths(paths)?;
        let drained = self.pipeline().drain(sink, self.cfg.drain_batch)?;
        // The desktop app ingests through *this* loop, not `scan`, so stamping
        // only in `scan` meant the app never recorded that it had looked — and
        // `status` told the owner "never scanned" about an archive the app had
        // been filling for weeks. Recorded whenever a pass actually did work, so
        // an idle tick does not keep rewriting the row.
        if enqueued > 0 || drained != DrainSummary::default() {
            let _ = crate::settings::record_scan_completed(&self.conn, now_ms());
        }
        if drained != DrainSummary::default() {
            crate::compact::reclaim_if_worthwhile(&self.conn);
        }
        Ok(WorkPass { enqueued, drained })
    }

    /// Store attachment bodies once and switch the file to incremental
    /// auto-vacuum ([`crate::compact::compact`]). Resumable and a no-op once
    /// done; stops between batches when the worker is asked to stop.
    pub fn compact(&self) -> crate::storage::Result<crate::compact::CompactReport> {
        crate::compact::compact(&self.conn, &self.stop)
    }

    /// Drain one bounded batch of already-queued jobs.
    pub fn drain_batch(&self, sink: &dyn ProgressSink) -> jobs::Result<DrainSummary> {
        self.pipeline().drain(sink, self.cfg.drain_batch)
    }

    /// Observable backpressure: current pending/running job counts.
    pub fn queue_depth(&self) -> jobs::Result<QueueDepth> {
        jobs::queue_depth(&self.conn)
    }

    fn drain_to_empty(
        &self,
        pipeline: &Pipeline<'_>,
        sink: &dyn ProgressSink,
        deadline: Option<std::time::Instant>,
    ) -> jobs::Result<DrainSummary> {
        let mut total = DrainSummary::default();
        // Ingest priority is source mtime in epoch millis, so this is the
        // lowest priority still inside the recent window.
        let window = i64::try_from(RECENT_WINDOW.as_millis()).unwrap_or(i64::MAX);
        let recent_since_ms = now_ms().saturating_sub(window);
        let mut recent_done = false;
        loop {
            // One source at a time, so none starts after a deadline or a stop.
            if self.stopping() || deadline.is_some_and(|at| std::time::Instant::now() >= at) {
                break;
            }
            let batch = pipeline.drain(sink, 1)?;
            if !recent_done && !pipeline.ingest_pending_since(recent_since_ms)? {
                recent_done = true;
                sink.emit(crate::pipeline::ProgressEvent::RecentFinished);
            }
            let made_progress = batch.processed() > 0 || batch.requeued > 0;
            total.ingested += batch.ingested;
            total.skipped += batch.skipped;
            total.failed += batch.failed;
            total.requeued += batch.requeued;
            total.enriched += batch.enriched;
            total.enrich_failed += batch.enrich_failed;
            total.reverified += batch.reverified;
            if !made_progress {
                break;
            }
        }
        Ok(total)
    }
}

/// A control signal to the background worker thread.
struct Reconfiguration {
    config: DiscoveryConfig,
    watcher: Option<SessionWatcher>,
}

enum Signal {
    /// Run a full discovery→ingest scan (e.g. the app's manual "Rescan").
    Rescan,
    /// Wake up now and process any pending watcher/queue work.
    Wake,
    /// Schedule a low-priority commit re-verification pass (I2).
    Reverify,
    /// Replace the discovery roots and watcher, then scan the new roots. This
    /// lets the desktop add/remove custom folders without restarting Lore.
    Reconfigure(Box<Reconfiguration>),
    /// Stop after the current bounded step and let the thread exit.
    Shutdown,
}

/// Handle to a running background worker. Dropping it shuts the worker down and
/// joins its thread, so the worker never outlives the handle.
pub struct WorkerHandle {
    tx: Sender<Signal>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    /// Ask the worker to run a full rescan. Non-blocking; returns immediately.
    pub fn trigger_rescan(&self) {
        let _ = self.tx.send(Signal::Rescan);
    }

    /// Nudge the worker to poll the watcher and drain now instead of waiting for
    /// its next idle tick. Non-blocking.
    pub fn wake(&self) {
        let _ = self.tx.send(Signal::Wake);
    }

    /// Ask the worker to schedule a low-priority commit re-verification pass,
    /// drained by the normal bounded loop (I2). Non-blocking.
    pub fn trigger_reverify(&self) {
        let _ = self.tx.send(Signal::Reverify);
    }

    /// Replace the worker's discovery roots and live watcher, then run an
    /// incremental scan. Non-blocking; progress uses the normal content-free
    /// events and all source access remains read-only.
    pub fn reconfigure(&self, config: DiscoveryConfig, watcher: Option<SessionWatcher>) {
        let _ = self.tx.send(Signal::Reconfigure(Box::new(Reconfiguration {
            config,
            watcher,
        })));
    }

    /// Stop the worker and join its thread. Deterministic: the worker finishes
    /// the source it is on, then exits, even mid-scan; the sources not reached
    /// stay queued and interrupted work is recovered on the next start. Safe to
    /// call once.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Signal::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Run `worker` on a dedicated thread and return a handle to control it.
///
/// The thread: recovers interrupted jobs, runs an initial scan, then loops —
/// blocking for a control signal (up to `idle_poll`), polling the watcher, and
/// draining a bounded batch — until shutdown. A `None` watcher means "no live
/// updates" (still useful for the initial scan and manual rescans).
///
/// Errors from any single step are swallowed so one failure never tears down
/// the whole worker; per-source failures are already recorded durably by the
/// pipeline, and infrastructure errors surface on the next pass.
pub fn spawn<S>(mut worker: Worker, mut watcher: Option<SessionWatcher>, sink: S) -> WorkerHandle
where
    S: ProgressSink + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let idle_poll = worker.cfg.idle_poll;
    let stop = Arc::clone(&worker.stop);
    let join = thread::spawn(move || {
        // Startup: recover interrupted work, then an initial incremental scan.
        let _ = worker.recover();
        let _ = worker.scan(&sink);
        // The lowest-priority work there is: it runs only once the startup
        // scan has drained the queue, and resumes on the next launch if the
        // app quits first. There is no caller to return an error to here, so
        // `compact` records it under `compact::ERROR_SETTING` itself.
        let _ = worker.compact();

        loop {
            let signal = rx.recv_timeout(idle_poll);
            match signal {
                Ok(Signal::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(Signal::Rescan) => {
                    let _ = worker.scan(&sink);
                }
                Ok(Signal::Reverify) => {
                    let _ = worker.enqueue_reverify();
                }
                Ok(Signal::Reconfigure(next)) => {
                    let Reconfiguration {
                        config,
                        watcher: next_watcher,
                    } = *next;
                    worker.config = config;
                    watcher = next_watcher;
                    let _ = worker.scan(&sink);
                }
                Ok(Signal::Wake) | Err(RecvTimeoutError::Timeout) => {}
            }
            if worker.stopping() {
                break;
            }
            let ready = poll_ready(watcher.as_mut());
            let _ = worker.run_pending(&ready, &sink);
        }
    });
    WorkerHandle {
        tx,
        stop,
        join: Some(join),
    }
}

/// Epoch millis, saturating rather than panicking on a clock before the epoch.
fn now_ms() -> i64 {
    crate::now_ms()
}

fn poll_ready(watcher: Option<&mut SessionWatcher>) -> Vec<PathBuf> {
    watcher.map(|w| w.poll().ready_paths).unwrap_or_default()
}

/// Convenience: open a dedicated worker connection at `db_path` and build a
/// [`Worker`]. The connection is independent of any UI connection to the same
/// file; WAL lets them read/write concurrently.
pub fn open_worker(
    db_path: &Path,
    registry: AdapterRegistry,
    blobs: BlobStore,
    config: DiscoveryConfig,
    cfg: WorkerConfig,
) -> crate::storage::Result<Worker> {
    let conn = crate::storage::open(db_path)?;
    Ok(Worker::new(conn, registry, blobs, config, cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::NullSink;

    #[test]
    fn default_config_is_bounded() {
        let cfg = WorkerConfig::default();
        assert!(cfg.drain_batch > 0);
        assert!(cfg.queue_capacity >= cfg.drain_batch);
    }

    #[test]
    fn drain_to_empty_on_no_work_is_a_noop() {
        let conn = crate::storage::open_in_memory().unwrap();
        let worker = Worker::new(
            conn,
            AdapterRegistry::v0(),
            BlobStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
            DiscoveryConfig::new(),
            WorkerConfig::default(),
        );
        let summary = worker.drain_batch(&NullSink).unwrap();
        assert_eq!(summary, DrainSummary::default());
        assert_eq!(worker.queue_depth().unwrap(), QueueDepth::default());
    }

    #[test]
    fn spawned_worker_handles_signals_and_shuts_down_cleanly() {
        let conn = crate::storage::open_in_memory().unwrap();
        // Explicit empty roots, not `DiscoveryConfig::new()`. An empty
        // `DiscoveryRoots` means "use the adapter's documented defaults", which
        // is the developer's real `~/.claude` — so this test used to scan the
        // machine it ran on, taking minutes and violating TESTING.md's
        // fixtures-only rule. It also made the test depend on environment
        // variables that other tests in this binary mutate.
        let roots = tempfile::tempdir().unwrap();
        let confined = || {
            let mut config = DiscoveryConfig::new();
            for agent in ["claude-code", "codex"] {
                config.set_roots(
                    agent,
                    crate::adapters::DiscoveryRoots::new(vec![roots.path().to_path_buf()]),
                );
            }
            config
        };
        let config = confined();
        let blobs = tempfile::tempdir().unwrap();
        let worker = Worker::new(
            conn,
            AdapterRegistry::v0(),
            BlobStore::open(blobs.path()).unwrap(),
            config,
            WorkerConfig {
                idle_poll: Duration::from_millis(50),
                ..WorkerConfig::default()
            },
        );

        let handle = spawn(worker, None, NullSink);
        handle.wake();
        handle.trigger_rescan();
        handle.trigger_reverify();
        // Confined again, not `DiscoveryConfig::new()`. Reconfiguring to empty
        // roots would hand the running worker the adapter defaults — the real
        // `~/.claude` — and the rescan below would then walk the developer's
        // machine. That was the actual cause of this test hanging.
        handle.reconfigure(confined(), None);
        handle.shutdown();
    }

    #[test]
    fn worker_enqueue_paths_skips_unowned_and_nonexistent_paths() {
        let conn = crate::storage::open_in_memory().unwrap();
        let worker = Worker::new(
            conn,
            AdapterRegistry::v0(),
            BlobStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
            DiscoveryConfig::new(),
            WorkerConfig::default(),
        );

        let unowned = vec![
            PathBuf::from("/nonexistent/random/file.txt"),
            PathBuf::from("/tmp/unrelated.jsonl"),
        ];
        let enqueued = worker.enqueue_paths(&unowned).unwrap();
        assert_eq!(enqueued, 0);

        let pass = worker.run_pending(&unowned, &NullSink).unwrap();
        assert_eq!(pass.enqueued, 0);
        assert_eq!(pass.drained, DrainSummary::default());
    }

    #[test]
    fn work_pass_and_worker_config_clones_and_equality() {
        let cfg = WorkerConfig {
            queue_capacity: 500,
            drain_batch: 50,
            idle_poll: Duration::from_millis(100),
        };
        let cfg2 = cfg;
        assert_eq!(cfg.queue_capacity, cfg2.queue_capacity);
        assert_eq!(cfg.drain_batch, cfg2.drain_batch);
        assert_eq!(cfg.idle_poll, cfg2.idle_poll);

        let pass = WorkPass::default();
        let pass2 = pass.clone();
        assert_eq!(pass, pass2);
        assert_eq!(pass.enqueued, 0);
    }

    #[test]
    fn worker_queue_depth_and_enqueue_reverify_empty() {
        let conn = crate::storage::open_in_memory().unwrap();
        let worker = Worker::new(
            conn,
            AdapterRegistry::v0(),
            BlobStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
            DiscoveryConfig::new(),
            WorkerConfig::default(),
        );

        let depth = worker.queue_depth().unwrap();
        assert_eq!(depth.pending, 0);
        assert_eq!(depth.running, 0);
        assert_eq!(depth.active(), 0);

        let reverified = worker.enqueue_reverify().unwrap();
        assert_eq!(reverified, 0);
    }

    #[test]
    fn worker_recover_and_drain_batch_empty_database() {
        let conn = crate::storage::open_in_memory().unwrap();
        let worker = Worker::new(
            conn,
            AdapterRegistry::v0(),
            BlobStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
            DiscoveryConfig::new(),
            WorkerConfig::default(),
        );

        assert_eq!(worker.recover().unwrap(), 0);
        let summary = worker.drain_batch(&NullSink).unwrap();
        assert_eq!(summary, DrainSummary::default());
    }

    #[test]
    fn worker_enqueue_empty_and_unowned_paths() {
        let conn = crate::storage::open_in_memory().unwrap();
        let worker = Worker::new(
            conn,
            AdapterRegistry::v0(),
            BlobStore::open(tempfile::tempdir().unwrap().path()).unwrap(),
            DiscoveryConfig::new(),
            WorkerConfig::default(),
        );

        assert_eq!(worker.enqueue_paths(&[]).unwrap(), 0);
        assert_eq!(
            worker
                .enqueue_paths(&[PathBuf::from("/nonexistent/random/path.jsonl")])
                .unwrap(),
            0
        );
    }
}
