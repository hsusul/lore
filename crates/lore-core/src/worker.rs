//! Synchronous archive discovery, job recovery, and bounded ingestion.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use rusqlite::Connection;

use crate::adapters::AdapterRegistry;
use crate::discovery::DiscoveryConfig;
use crate::jobs::{self, QueueDepth, SourceSchedule};
use crate::pipeline::{DrainSummary, Pipeline, ProgressSink};
use crate::storage::blob::BlobStore;

/// Limits for the synchronous archive worker.
#[derive(Debug, Clone, Copy)]
pub struct WorkerConfig {
    /// Backpressure ceiling for runnable (pending + running) jobs.
    pub queue_capacity: usize,
    /// Upper bound on jobs drained per batch, keeping each pass bounded so one
    /// storm cannot monopolize the thread or hold a long transaction.
    pub drain_batch: usize,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 100_000,
            drain_batch: 256,
        }
    }
}

/// How far back a scan counts as recent. A scan reports when every source
/// modified in this window has been read, so a first run can show the last
/// month while older history is still being read.
pub const RECENT_WINDOW: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Archive worker with its own SQLite connection.
/// Holds no long-lived state beyond its collaborators; all durability lives in
/// SQLite, so a crash mid-run is recovered by [`Worker::recover`] on restart.
pub struct Worker {
    conn: Connection,
    registry: AdapterRegistry,
    blobs: BlobStore,
    config: DiscoveryConfig,
    cfg: WorkerConfig,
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
        }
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
        let left = if deadline.is_some() {
            jobs::queue_depth(&self.conn)?.pending
        } else {
            0
        };
        if left > 0 {
            crate::storage::checkpoint(&self.conn);
            return Ok((summary, left));
        }
        // Record a completed scan on the same connection that drained it.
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

    /// Schedule ingest jobs for a batch of paths, resolving each path's
    /// owning adapter. Paths under no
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

    /// Store attachment bodies once and switch the file to incremental
    /// auto-vacuum ([`crate::compact::compact`]). Resumable and a no-op once
    /// done.
    pub fn compact(&self) -> crate::storage::Result<crate::compact::CompactReport> {
        crate::compact::compact(&self.conn, &AtomicBool::new(false))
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
            // One source at a time, so none starts after a deadline.
            if deadline.is_some_and(|at| std::time::Instant::now() >= at) {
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

/// Epoch millis, saturating rather than panicking on a clock before the epoch.
fn now_ms() -> i64 {
    crate::now_ms()
}

/// Convenience: open a dedicated worker connection at `db_path` and build a
/// [`Worker`].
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
    fn worker_queue_depth_empty() {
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
