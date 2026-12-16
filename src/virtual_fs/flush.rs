use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use xet_data::processing::XetFileInfo;

use crate::error::{Error, Result};
use crate::hub_api::{BatchOp, HubOps};
use crate::xet::XetOps;

use super::inode::InodeTable;
use super::staging::StagingCoordinator;

enum FlushSignal {
    /// Flush a dirty inode.
    Dirty(u64),
    /// Wake the loop to drain pending remote deletes (no dirty inode attached).
    WakeDeletes,
    /// Close the batch being collected now (periodic flush), instead of
    /// waiting for the debounce to expire.
    Tick,
}

/// An upload batch still running after this logs an error: the mount is not
/// persisting, and writers to these files wait on their staging locks.
const UPLOAD_SLOW_AFTER: Duration = Duration::from_secs(60);
/// Bound on one `upload_files` call: above xet-core's own retry budget
/// (6 min), plus the batch size at `UPLOAD_MIN_RATE`, so a request that never
/// answers cannot stall every later flush, and a large batch still has time.
#[cfg(not(test))]
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
#[cfg(test)]
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(2);
const UPLOAD_MIN_RATE: u64 = 1024 * 1024;

async fn upload_with_timeout(
    xet_sessions: &dyn XetOps,
    staging_paths: &[&Path],
    bytes: u64,
) -> Result<Vec<XetFileInfo>> {
    let timeout = UPLOAD_TIMEOUT + Duration::from_secs(bytes / UPLOAD_MIN_RATE);
    let upload = xet_sessions.upload_files(staging_paths);
    tokio::pin!(upload);
    let slow_after = UPLOAD_SLOW_AFTER.min(timeout);
    if let Ok(result) = tokio::time::timeout(slow_after, &mut upload).await {
        return result;
    }
    error!(
        "Batch upload of {} file(s) still running after {:?}, flushes are blocked",
        staging_paths.len(),
        slow_after
    );
    tokio::time::timeout(timeout - slow_after, upload)
        .await
        .unwrap_or_else(|_| Err(Error::Xet(format!("upload timed out after {timeout:?}"))))
}

/// Remote deletes not committed yet: the queued paths, plus how many were
/// sent to the Hub in a batch that has not been answered (so status and
/// unmount still count them while they are in flight).
#[derive(Default)]
pub(crate) struct DeleteQueue {
    queued: Vec<String>,
    in_flight: usize,
}

// ── FlushManager ──────────────────────────────────────────────────────

pub(crate) struct FlushManager {
    tx: Mutex<Option<mpsc::UnboundedSender<FlushSignal>>>,
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    errors: Arc<Mutex<HashMap<u64, String>>>,
    /// Queued remote delete paths. Shared with flush_loop, flushed in batch cycle and shutdown.
    pending_deletes: Arc<Mutex<DeleteQueue>>,
    hub_client: Arc<dyn HubOps>,
    /// Ensures shutdown runs exactly once. Subsequent calls are no-ops.
    shutdown_once: Once,
}

impl FlushManager {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        xet_sessions: Arc<dyn XetOps>,
        staging: Arc<StagingCoordinator>,
        hub_client: Arc<dyn HubOps>,
        inodes: Arc<RwLock<InodeTable>>,
        runtime: &tokio::runtime::Handle,
        debounce: Duration,
        max_batch_window: Duration,
        interval: Duration,
    ) -> Self {
        let errors = Arc::new(Mutex::new(HashMap::new()));
        let pending_deletes = Arc::new(Mutex::new(DeleteQueue::default()));

        let (tx, rx) = mpsc::unbounded_channel::<FlushSignal>();
        let bg_errors = errors.clone();
        let bg_deletes = pending_deletes.clone();
        let bg_hub = hub_client.clone();
        let handle = runtime.spawn(flush_loop(
            rx,
            xet_sessions,
            staging,
            bg_hub,
            inodes,
            bg_errors,
            debounce,
            max_batch_window,
            interval,
            bg_deletes,
        ));

        Self {
            tx: Mutex::new(Some(tx)),
            handle: Mutex::new(Some(handle)),
            errors,
            pending_deletes,
            hub_client,
            shutdown_once: Once::new(),
        }
    }

    /// Enqueue a dirty inode for flush.
    pub(crate) fn enqueue(&self, ino: u64) {
        if let Some(tx) = self.tx.lock().expect("flush_tx poisoned").as_ref()
            && tx.send(FlushSignal::Dirty(ino)).is_err()
        {
            error!("Flush channel closed, cannot enqueue ino={}", ino);
        }
    }

    pub(crate) fn check_error(&self, ino: u64) -> Option<String> {
        self.errors.lock().expect("flush_errors poisoned").remove(&ino)
    }

    /// Number of inodes whose last flush attempt failed (not consumed).
    pub(crate) fn error_count(&self) -> usize {
        self.errors.lock().expect("flush_errors poisoned").len()
    }

    /// Number of remote deletes not yet committed (queued or in flight).
    pub(crate) fn pending_delete_count(&self) -> usize {
        let q = self.pending_deletes.lock().expect("pending_deletes poisoned");
        q.queued.len() + q.in_flight
    }

    /// Paths of the queued remote deletes (not those in flight).
    pub(crate) fn pending_delete_paths(&self) -> Vec<String> {
        self.pending_deletes
            .lock()
            .expect("pending_deletes poisoned")
            .queued
            .clone()
    }

    /// Wake the flush loop to retry queued remote deletes.
    pub(crate) fn wake_deletes(&self) {
        if let Some(tx) = self.tx.lock().expect("flush_tx poisoned").as_ref() {
            let _ = tx.send(FlushSignal::WakeDeletes);
        }
    }

    // ── Remote delete queue ─────────────────────────────────────────

    /// Queue a path for batched remote deletion (flushed in next flush_loop cycle).
    pub(crate) fn enqueue_delete(&self, path: String) {
        self.pending_deletes
            .lock()
            .expect("pending_deletes poisoned")
            .queued
            .push(path);
        // Wake flush_loop so it drains pending_deletes even without dirty inodes.
        if let Some(tx) = self.tx.lock().expect("flush_tx poisoned").as_ref() {
            let _ = tx.send(FlushSignal::WakeDeletes);
        }
    }

    /// Cancel a queued delete (e.g. when a new file is created at the same path).
    pub(crate) fn cancel_delete(&self, path: &str) {
        let mut q = self.pending_deletes.lock().expect("pending_deletes poisoned");
        if !q.queued.is_empty() {
            q.queued.retain(|p| p != path);
        }
    }

    /// Cancel all queued deletes under a directory prefix (e.g. `rm -rf dir && mv newdir dir`).
    pub(crate) fn cancel_delete_prefix(&self, prefix: &str) {
        let mut q = self.pending_deletes.lock().expect("pending_deletes poisoned");
        if !q.queued.is_empty() {
            q.queued.retain(|p| !p.starts_with(prefix));
        }
    }

    /// Flush all queued remote deletes in a single batch API call.
    pub(crate) async fn flush_deletes(&self) {
        flush_pending_deletes(&self.pending_deletes, &*self.hub_client).await;
    }

    // ── Shutdown ────────────────────────────────────────────────────

    /// Graceful shutdown drain, **bounded by `timeout`**.
    ///
    /// On SIGTERM the sidecar drives this to persist dirty data before the
    /// process exits. The drain MUST be bounded: if the Hub/CAS upload backend
    /// is slow or hung, an unbounded wait keeps the process alive past the pod's
    /// termination grace period, the FUSE fd never closes, the kernel never
    /// tears down the connection, and any process touching the mount stays
    /// blocked in uninterruptible (`D`-state) I/O — which strands the pod
    /// (kubelet `FailedKillPod`) and leaks the node. On timeout we abandon the
    /// remaining dirty data and return so the caller can exit; losing unflushed
    /// data is strictly better than wedging the pod indefinitely.
    pub(crate) fn shutdown(&self, dirty_inos: Vec<u64>, runtime: &tokio::runtime::Handle, timeout: Duration) {
        // Run shutdown exactly once. Subsequent calls (e.g. signal handler
        // racing with destroy()) are no-ops.
        self.shutdown_once.call_once(|| {
            let dirty_count = dirty_inos.len();
            // Enqueue all remaining dirty files
            if let Some(tx) = self.tx.lock().expect("flush_tx poisoned").as_ref() {
                for ino in dirty_inos {
                    let _ = tx.send(FlushSignal::Dirty(ino));
                }
            }
            // Drop the sender to signal the flush loop to drain and exit
            self.tx.lock().expect("flush_tx poisoned").take();

            // Single deadline shared across both drain phases so total shutdown
            // time is bounded by `timeout`, not 2×`timeout`.
            let deadline = Instant::now() + timeout;

            // Take the handle then drop the guard before blocking.
            let handle = self.handle.lock().expect("flush_handle poisoned").take();
            if let Some(mut handle) = handle {
                // Use block_in_place so this is safe even when called from within
                // the tokio runtime (e.g. NFS shutdown path).
                run_blocking(|| {
                    runtime.block_on(async {
                        match tokio::time::timeout(timeout, &mut handle).await {
                            Ok(Ok(())) => {},
                            Ok(Err(err)) if err.is_cancelled() => {},
                            Ok(Err(err)) => error!("Flush task panicked: {}", err),
                            Err(_) => {
                                warn!(
                                    "Flush drain exceeded shutdown timeout ({:?}); abandoning ~{} dirty inode(s) so the process can exit and the FUSE connection is torn down. Unflushed data for this mount is lost.",
                                    timeout, dirty_count
                                );
                                handle.abort();
                                // Let the cancelled task unwind, so a delete
                                // batch it had in flight is queued again
                                // before the caller reads what is left.
                                let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
                            },
                        }
                    });
                });
            }
            // Flush remaining queued deletes within whatever time is left.
            let remaining = deadline.saturating_duration_since(Instant::now());
            run_blocking(|| {
                runtime.block_on(async {
                    if tokio::time::timeout(remaining, self.flush_deletes()).await.is_err() {
                        warn!("Remote-delete flush exceeded shutdown timeout; abandoning queued deletes.");
                    }
                });
            });
        });
    }
}

/// Run a blocking closure, using `block_in_place` when called from within the
/// Tokio runtime (e.g. NFS shutdown) and directly otherwise (e.g. FUSE destroy).
pub(super) fn run_blocking<F: FnOnce()>(f: F) {
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::block_in_place(f);
    } else {
        f();
    }
}

// ── Background tasks ──────────────────────────────────────────────────

async fn next_signal(
    rx: &mut mpsc::UnboundedReceiver<FlushSignal>,
    ticker: &mut Option<tokio::time::Interval>,
) -> Option<FlushSignal> {
    let Some(ticker) = ticker else { return rx.recv().await };
    if rx.is_closed() {
        return rx.recv().await;
    }
    tokio::select! {
        signal = rx.recv() => signal,
        _ = ticker.tick() => Some(FlushSignal::Tick),
    }
}

#[allow(clippy::too_many_arguments)]
async fn flush_loop(
    mut rx: mpsc::UnboundedReceiver<FlushSignal>,
    xet_sessions: Arc<dyn XetOps>,
    staging: Arc<StagingCoordinator>,
    hub_client: Arc<dyn HubOps>,
    inodes: Arc<RwLock<InodeTable>>,
    flush_errors: Arc<Mutex<HashMap<u64, String>>>,
    debounce: Duration,
    max_batch_window: Duration,
    interval: Duration,
    pending_deletes: Arc<Mutex<DeleteQueue>>,
) {
    // The consumer owns the timer. A stalled upload cannot queue a copy
    // of every dirty inode per tick, or replay a burst when it resumes.
    let mut ticker = (!interval.is_zero()).then(|| {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticks
    });
    while let Some(mut signal) = next_signal(&mut rx, &mut ticker).await {
        let mut dirty_inos = Vec::new();
        let mut wake_deletes = false;
        let window_deadline = tokio::time::Instant::now() + max_batch_window;
        loop {
            match signal {
                FlushSignal::Dirty(ino) => dirty_inos.push(ino),
                FlushSignal::WakeDeletes => wake_deletes = true,
                FlushSignal::Tick => {
                    let dirty = inodes.read().expect("inodes poisoned").periodic_dirty_inos();
                    dirty_inos.extend(dirty);
                    break;
                }
            }
            let remaining = window_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let timeout = debounce.min(remaining);
            match tokio::time::timeout(timeout, next_signal(&mut rx, &mut ticker)).await {
                Ok(Some(next)) => signal = next,
                _ => break, // debounce expired or sender gone
            }
        }
        if dirty_inos.is_empty() && !wake_deletes {
            continue;
        }
        flush_pending_deletes(&pending_deletes, &*hub_client).await;

        if !dirty_inos.is_empty()
            || !inodes
                .read()
                .expect("inodes poisoned")
                .abandoned_rename_deletes
                .is_empty()
        {
            info!("Flushing batch of {} dirty file(s)", dirty_inos.len());
            flush_batch(
                dirty_inos,
                &*xet_sessions,
                &staging,
                &*hub_client,
                &inodes,
                &flush_errors,
            )
            .await;
        }
    }
}

/// Drain delete queue and send as a single batch_operations call.
/// Re-queues paths on transient failure.
///
/// A queued delete already sent to the Hub cannot be cancelled by
/// `cancel_delete`. Dirty uploads use a separate namespace reservation.
async fn flush_pending_deletes(queue: &Mutex<DeleteQueue>, hub_client: &dyn HubOps) {
    let mut batch = {
        let mut pending = queue.lock().expect("pending_deletes poisoned");
        if pending.queued.is_empty() {
            return;
        }
        let paths = std::mem::take(&mut pending.queued);
        pending.in_flight += paths.len();
        InFlightDeletes {
            queue,
            paths,
            committed: false,
        }
    };
    let count = batch.paths.len();
    let ops: Vec<BatchOp> = batch
        .paths
        .iter()
        .map(|path| BatchOp::DeleteFile { path: path.clone() })
        .collect();
    info!("Flushing {count} queued remote deletes");
    match hub_client.batch_operations(&ops).await {
        Ok(()) => batch.committed = true,
        Err(e) => {
            error!("Batch remote delete failed: {}", e);
            warn!("{count} remote delete(s) re-queued for retry");
        }
    }
}

/// A delete batch sent to the Hub. Dropping it before the batch committed
/// (Hub error, or the flush abandoned at a shutdown deadline) puts its paths
/// back in the queue, so they are retried or reported as not done.
struct InFlightDeletes<'a> {
    queue: &'a Mutex<DeleteQueue>,
    paths: Vec<String>,
    committed: bool,
}

impl Drop for InFlightDeletes<'_> {
    fn drop(&mut self) {
        let mut pending = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        pending.in_flight -= self.paths.len();
        if !self.committed {
            pending.queued.append(&mut self.paths);
        }
    }
}

struct FlushItem {
    ino: u64,
    full_path: String,
    staging_path: PathBuf,
    has_pending_deletes: bool,
    dirty_generation: u64,
    size: u64,
    /// Hash from the last successful commit, used to skip redundant Hub commits
    /// when the CAS upload produces the same hash (content unchanged).
    prev_xet_hash: Option<String>,
}

/// Cap on files held by one flush wave, matching the old sequential chunk
/// bound so parallel uploads cannot multiply open staging files/FDs.
const MAX_UPLOAD_FILES: usize = 500;
const MAX_UPLOADS: usize = 8;
const MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;
// Split the file budget across the upload sessions so small files still
// upload in parallel without exceeding MAX_UPLOAD_FILES in flight.
const UPLOAD_CHUNK_SIZE: usize = MAX_UPLOAD_FILES / MAX_UPLOADS;

async fn upload_chunks(xet: &dyn XetOps, items: &[FlushItem]) -> Result<Vec<XetFileInfo>> {
    let mut results = Vec::with_capacity(items.len());
    let mut chunks = items.chunks(UPLOAD_CHUNK_SIZE).peekable();
    while chunks.peek().is_some() {
        let mut uploads = Vec::new();
        let mut bytes = 0u64;
        let mut files = 0usize;
        while uploads.len() < MAX_UPLOADS
            && let Some(&chunk) = chunks.peek()
        {
            let size: u64 = chunk.iter().map(|item| item.size).sum();
            // Always admit the first chunk, even when it exceeds a budget.
            if !uploads.is_empty()
                && (bytes.saturating_add(size) > MAX_UPLOAD_BYTES
                    || files.saturating_add(chunk.len()) > MAX_UPLOAD_FILES)
            {
                break;
            }
            chunks.next();
            bytes += size;
            files += chunk.len();
            uploads.push(async move {
                let paths: Vec<_> = chunk.iter().map(|item| item.staging_path.as_path()).collect();
                let files = upload_with_timeout(xet, &paths, size).await?;
                if files.len() != chunk.len() {
                    return Err(Error::Xet(format!(
                        "upload returned {} results for {} files",
                        files.len(),
                        chunk.len()
                    )));
                }
                Ok(files)
            });
        }
        // Keep input order and finish all active reads before releasing staging locks on error.
        for files in futures::future::join_all(uploads).await {
            results.extend(files?);
        }
    }
    Ok(results)
}

/// Reserve the batch under the same lock as rename validation. Staging
/// locks protect file bytes only; the names must also cover the Hub RPC.
/// Cancellation and both upload/commit errors release this reservation.
struct FlushMark<'a>(&'a RwLock<InodeTable>);

impl<'a> FlushMark<'a> {
    async fn acquire(inodes: &'a RwLock<InodeTable>, batch: HashSet<u64>) -> Self {
        loop {
            let wait = {
                let mut table = inodes.write().expect("inodes poisoned");
                if !table.overlaps_namespace_write(&batch) {
                    debug_assert!(table.flushing.is_empty()); // one flush_loop per mount
                    table.flushing = batch;
                    return Self(inodes);
                }
                table.names_changed.clone().notified_owned()
            };
            wait.await;
        }
    }

    async fn reserve_deletes(&self, items: &[FlushItem], adds: &[BatchOp]) -> Vec<BatchOp> {
        if !items.iter().any(|item| item.has_pending_deletes)
            && self
                .0
                .read()
                .expect("inodes poisoned")
                .abandoned_rename_deletes
                .is_empty()
        {
            return Vec::new();
        }
        let added: HashSet<_> = adds
            .iter()
            .filter_map(|op| match op {
                BatchOp::AddFile { path, .. } => Some(path.as_str()),
                BatchOp::DeleteFile { .. } => None,
            })
            .collect();
        loop {
            let wait = {
                let mut table = self.0.write().expect("inodes poisoned");
                // Re-read after uploading: a newer publication may have already
                // consumed an old name. An add in this batch consumes it too.
                let paths: HashSet<_> = items
                    .iter()
                    .filter_map(|item| table.get(item.ino))
                    .flat_map(|entry| &entry.pending_deletes)
                    .chain(&table.abandoned_rename_deletes)
                    .filter(|p| !added.contains(p.as_str()))
                    .cloned()
                    .collect();
                if paths.iter().all(|p| !table.in_namespace_write(p)) {
                    let ops = paths.iter().map(|p| BatchOp::DeleteFile { path: p.clone() }).collect();
                    table.flushing_deletes = paths;
                    return ops;
                }
                table.names_changed.clone().notified_owned()
            };
            wait.await;
        }
    }
}

impl Drop for FlushMark<'_> {
    fn drop(&mut self) {
        let mut table = self.0.write().expect("inodes poisoned");
        table.flushing = HashSet::new();
        table.flushing_deletes = HashSet::new();
        table.names_changed.notify_waiters();
    }
}

#[allow(clippy::too_many_arguments)]
async fn flush_batch(
    pending: Vec<u64>,
    xet_sessions: &dyn XetOps,
    staging: &StagingCoordinator,
    hub_client: &dyn HubOps,
    inodes: &RwLock<InodeTable>,
    flush_errors: &Mutex<HashMap<u64, String>>,
) {
    let staging_dir = staging.dir().expect("flush_batch requires staging directory");
    // Walk backwards so the last request per ino wins, then reverse in-place.
    let mut seen = HashSet::new();
    let mut deduped: Vec<u64> = pending.into_iter().rev().filter(|ino| seen.insert(*ino)).collect();
    deduped.reverse();

    debug!("flush_batch: deduped inos = {:?}", deduped);

    // Wait for earlier moves before taking any staging locks. Unlink
    // releases its own lock before waiting for a reservation to end.
    let names = FlushMark::acquire(inodes, seen).await;

    // Hold per-inode staging locks across snapshot + upload so concurrent
    // O_TRUNC (open_advanced_write, setattr) and unlink/rename → drop_staging
    // can't truncate or remove the file xet-core is reading. Acquired before the
    // snapshot to also catch unlink that races between snapshot and upload.
    // Acquired in deduped order, which is consistent across concurrent callers.
    let mut _staging_guards: Vec<tokio::sync::OwnedMutexGuard<()>> = Vec::with_capacity(deduped.len());
    for ino in &deduped {
        _staging_guards.push(staging.lock(*ino).lock_owned().await);
    }

    // Snapshot dirty_generation so we only clear dirty if no concurrent writer advanced it.
    let to_flush: Vec<FlushItem> = {
        let inode_table = inodes.read().expect("inodes poisoned");
        deduped
            .into_iter()
            .filter_map(|ino| {
                let entry = match inode_table.get(ino) {
                    Some(e) => e,
                    None => {
                        debug!("flush: ino={} not found in inode table, skipping", ino);
                        return None;
                    }
                };
                if entry.nlink == 0 {
                    debug!("flush: ino={} unlinked, skipping", ino);
                    return None;
                }
                if !entry.is_dirty() {
                    debug!("flush: ino={} path={} not dirty, skipping", ino, entry.full_path);
                    return None;
                }
                let staging_path = staging_dir.path(ino);
                if !staging_path.exists() {
                    let msg = format!("staging file missing for {}", entry.full_path);
                    error!("flush: ino={} {}, skipping", ino, msg);
                    flush_errors.lock().expect("flush_errors poisoned").insert(ino, msg);
                    return None;
                }
                Some(FlushItem {
                    ino,
                    full_path: entry.full_path.to_string(),
                    staging_path,
                    has_pending_deletes: !entry.pending_deletes.is_empty(),
                    dirty_generation: entry.dirty_generation,
                    size: entry.size,
                    prev_xet_hash: (entry.remote_file == super::inode::RemoteFile::MatchesHash)
                        .then(|| entry.xet_hash.clone())
                        .flatten(),
                })
            })
            .collect()
    };

    let upload_results = match upload_chunks(xet_sessions, &to_flush).await {
        Ok(files) => files,
        Err(e) => {
            error!("Batch upload failed, aborting flush: {}", e);
            let msg = format!("upload failed: {e}");
            let mut errs = flush_errors.lock().expect("flush_errors poisoned");
            for item in &to_flush {
                errs.insert(item.ino, msg.clone());
            }
            return;
        }
    };

    // Uploads are done — drop the staging locks so unlink/truncate and the
    // gc() calls below (which acquire the same per-inode locks) can proceed.
    drop(_staging_guards);

    let mtime_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    // Hub API requires all adds before all deletes.
    let mut ops = Vec::new();
    let mut unchanged = vec![false; to_flush.len()];

    for (i, (item, file_info)) in to_flush.iter().zip(upload_results.iter()).enumerate() {
        if !item.has_pending_deletes && item.prev_xet_hash.as_deref() == Some(file_info.hash()) {
            debug!(
                "flush_batch: unchanged ino={} path={} (hash {})",
                item.ino,
                item.full_path,
                file_info.hash()
            );
            unchanged[i] = true;
            continue;
        }
        info!(
            "Uploaded file ino={} path={} xet_hash={} size={}",
            item.ino,
            item.full_path,
            file_info.hash(),
            file_info.file_size().expect("upload returned XetFileInfo without size")
        );
        ops.push(BatchOp::AddFile {
            path: item.full_path.clone(),
            xet_hash: file_info.hash().to_string(),
            mtime: mtime_ms,
            content_type: None,
        });
    }

    // Clear dirty on unchanged files without waiting for the Hub round-trip.
    {
        let mut inode_table = inodes.write().expect("inodes poisoned");
        for (i, (item, file_info)) in to_flush.iter().zip(upload_results.iter()).enumerate() {
            if unchanged[i]
                && let Some(entry) = inode_table.get_mut(item.ino)
            {
                entry.apply_commit(
                    file_info.hash(),
                    file_info.file_size().expect("upload returned XetFileInfo without size"),
                    item.dirty_generation,
                );
            }
        }
    }

    // Staging locks are already released. A publisher that owns an old name
    // can finish before we decide whether cleanup is still required.
    let delete_ops = names.reserve_deletes(&to_flush, &ops).await;
    ops.extend(delete_ops);

    if ops.is_empty() {
        drop(names);
        let gc_count = staging.gc(inodes).await;
        info!(
            "Batch flush: all {} file(s) unchanged, no Hub commit needed, {} staging file(s) reclaimed",
            to_flush.len(),
            gc_count
        );
        return;
    }

    if let Err(e) = hub_client.batch_operations(&ops).await {
        error!("Batch commit failed: {}", e);
        let msg = format!("commit failed: {e}");
        let mut errs = flush_errors.lock().expect("flush_errors poisoned");
        for (i, item) in to_flush.iter().enumerate() {
            if !unchanged[i] {
                errs.insert(item.ino, msg.clone());
            }
        }
        return;
    }

    {
        let mut inode_table = inodes.write().expect("inodes poisoned");
        // Hub operations are acknowledged independently of data generations.
        inode_table.retire_rename_deletes(&ops);
        for (i, (item, file_info)) in to_flush.iter().zip(upload_results.iter()).enumerate() {
            if !unchanged[i]
                && let Some(entry) = inode_table.get_mut(item.ino)
            {
                entry.apply_commit(
                    file_info.hash(),
                    file_info.file_size().expect("upload returned XetFileInfo without size"),
                    item.dirty_generation,
                );
            }
        }
    }

    drop(names);
    let gc_count = staging.gc(inodes).await;

    let changed_count = unchanged.iter().filter(|u| !**u).count();
    let unchanged_count = unchanged.len() - changed_count;
    info!(
        "Batch flush completed: {} file(s) committed, {} unchanged, {} staging file(s) reclaimed",
        changed_count, unchanged_count, gc_count
    );
}

#[tokio::test]
async fn upload_chunks_preserves_order_and_limits_parallel_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    std::fs::write(&path, b"x").unwrap();
    let mut items: Vec<_> = (0..=MAX_UPLOAD_FILES as u64)
        .map(|ino| FlushItem {
            ino,
            full_path: ino.to_string(),
            staging_path: path.clone(),
            has_pending_deletes: false,
            dirty_generation: 1,
            size: 1,
            prev_xet_hash: None,
        })
        .collect();

    let chunk = UPLOAD_CHUNK_SIZE as u64;
    for (first_size, two_first, two_last) in [
        // Chunk two fits next to chunk one, so it finishes while chunk one waits.
        (1u64, 1u64, chunk),
        // Chunk one alone exceeds the byte budget, so chunk two starts after it.
        (MAX_UPLOAD_BYTES, chunk + 1, 2 * chunk),
    ] {
        items[0].size = first_size;
        let xet = crate::test_mocks::MockXet::new();
        let gate = xet.install_upload_gate();
        let mut upload = std::pin::pin!(upload_chunks(xet.as_ref(), &items));
        // Block chunk one. Chunk two can finish first only if it fits the budget.
        assert!(futures::poll!(&mut upload).is_pending());
        gate.release.notify_one();
        let files = upload.await.unwrap();
        assert_eq!(files.len(), items.len());
        // Chunk two's results stay at their input positions whether they finish
        // before chunk one or after it.
        let two_start = UPLOAD_CHUNK_SIZE;
        let two_end = 2 * UPLOAD_CHUNK_SIZE - 1;
        assert_eq!(files[two_start].hash(), format!("mock_hash_{two_first}"));
        assert_eq!(files[two_end].hash(), format!("mock_hash_{two_last}"));
    }
}

#[tokio::test(start_paused = true)]
async fn periodic_flush_after_idle_and_stall_preserves_new_generations() {
    use crate::test_mocks::{MockHub, MockXet};
    use crate::virtual_fs::inode::{InodeKind, ROOT_INODE};
    use crate::xet::StagingDir;

    let hub = MockHub::new();
    let xet = MockXet::new();
    let temp = tempfile::tempdir().unwrap();
    let dir = StagingDir::new(temp.path(), 0);
    let mut table = InodeTable::default();
    let ino = table.insert(
        ROOT_INODE,
        "log".into(),
        "log".into(),
        InodeKind::File,
        2,
        UNIX_EPOCH,
        None,
        0o644,
        0,
        0,
    );
    std::fs::write(dir.path(ino), b"ok").unwrap();
    let table = Arc::new(RwLock::new(table));
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(flush_loop(
        rx,
        xet.clone(),
        Arc::new(StagingCoordinator::new(Some(dir))),
        hub.clone(),
        table.clone(),
        Default::default(),
        Duration::from_secs(5),
        Duration::from_secs(20),
        Duration::from_millis(10),
        Default::default(),
    ));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(30)).await;
    tokio::task::yield_now().await;
    assert!(table.read().unwrap().periodic_dirty_inos().is_empty());
    let first = xet.install_upload_gate();
    table.write().unwrap().get_mut(ino).unwrap().set_dirty();
    first.entered.notified().await;
    tokio::time::advance(Duration::from_millis(200)).await;
    assert!(hub.take_batch_log().is_empty());
    table.write().unwrap().get_mut(ino).unwrap().set_dirty();
    let second = xet.install_upload_gate();
    first.release.notify_one();
    second.entered.notified().await;
    assert_eq!(hub.take_batch_log().len(), 1);
    assert_eq!(table.read().unwrap().periodic_dirty_inos(), [ino]);
    second.release.notify_one();
    drop(tx);
    task.await.unwrap();
    assert_eq!(hub.take_batch_log().len(), 1);
    assert!(table.read().unwrap().dirty_inos().is_empty());
}
