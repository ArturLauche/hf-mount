use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tracing::{debug, error, info, warn};
use xet_data::processing::XetFileInfo;

use crate::file_cache::FileCache;
use crate::hub_api::{BatchOp, HubOps};
use crate::overlay::OverlayBacking;

mod flush;
pub mod inode;
mod namespace;
mod poll;
mod remote_reader;
mod revalidate;
mod staging;
use crate::xet::{StagingDir, StreamingWriterOps, XetOps};
use inode::{InodeEntry, InodeKind, InodeTable, RemoteFile};
use namespace::{MountedOverlay, OverlaySnapshot};
use remote_reader::{ReadAheadBudget, RemoteReader};
use revalidate::FileRevalidation;
use staging::StagingCoordinator;

// ── Constants ──────────────────────────────────────────────────────────

/// Block size reported in stat(2) for `st_blocks` calculation.
const BLOCK_SIZE: u32 = 512;
/// Maximum entries in the negative-lookup cache (parent_path/name → Instant).
/// Prevents repeated Hub API calls for paths known to not exist. Each entry
/// holds an owned `String` key, so this cache is the dominant cost of the
/// negative-cache pool. 1k is enough to absorb bursts; older entries roll
/// over and a real lookup absorbs the cost on miss.
const NEG_CACHE_CAPACITY: usize = 1_000;
/// `notify_inval_entry` is a blocking syscall that takes the parent dir's
/// `i_rwsem` in the kernel and walks the dcache. Issuing thousands per sweep
/// starves concurrent FUSE ops (lookup/readdir wait on the same lock) and
/// can leave a worker in `D` state for seconds. Cap the batch and pause
/// between batches so the kernel can drain.
const INVAL_BATCH_SIZE: usize = 64;
const INVAL_BATCH_PAUSE: Duration = Duration::from_millis(10);

/// What to drop when invalidating a cached inode.
///
/// `Pages` issues a full kernel page-cache invalidation (`inval_inode` with a
/// non-negative offset), which in-kernel walks `invalidate_inode_pages2_range`
/// and *blocks on per-folio locks*. If a concurrent `read()` holds a folio lock
/// while waiting for the daemon to fill it, that blocking writev deadlocks
/// against the in-flight read (see #195). `AttrOnly` issues `inval_inode` with a
/// negative offset, which the kernel gates so it drops only cached attributes
/// and never touches pages — so it can never wait on a folio. Use `AttrOnly`
/// for any inode with open handles (an in-flight read may be holding its
/// folios); use `Pages` only when no handle is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalKind {
    /// Drop attributes and the full page cache (blocking; safe only with no open handles).
    Pages,
    /// Drop cached attributes only; never touches pages (non-blocking).
    AttrOnly,
}

impl InvalKind {
    /// The `(offset, len)` pair to pass to `notify_inval_inode`. The kernel
    /// gates page invalidation on `offset >= 0`, so a negative offset
    /// (`AttrOnly`) drops attributes only and never waits on a folio, while
    /// `Pages` (`offset = 0, len = -1`) invalidates the whole page cache. This
    /// `(-1, 0)` vs `(0, -1)` contract is load-bearing for the #195 fix —
    /// inverting it would reintroduce the deadlock — so it is unit-tested.
    /// Only the FUSE backend issues `notify_inval_inode`; NFS ignores the kind.
    #[cfg(feature = "fuse")]
    pub(crate) fn offset_len(self) -> (i64, i64) {
        match self {
            InvalKind::Pages => (0, -1),
            InvalKind::AttrOnly => (-1, 0),
        }
    }
}

type InvalidatorFn = Box<dyn Fn(u64, InvalKind) + Send + Sync>;
/// `(parent, name) -> Ok/Err` maps to `fuse_notify_inval_entry`. Returns
/// false when the FUSE notify channel is saturated (EAGAIN/ENOMEM) so the
/// sweep can back off instead of burning CPU on a full queue. Separate
/// from `InvalidatorFn` because cgroup-bound memory pressure doesn't
/// propagate to the host's dentry shrinker, so the LRU sweep has to push
/// dentry drops instead of waiting for the kernel to pull them.
type EntryInvalidatorFn = Box<dyn Fn(u64, &str) -> bool + Send + Sync>;
type Invalidator = Arc<OnceLock<InvalidatorFn>>;
type EntryInvalidator = Arc<OnceLock<EntryInvalidatorFn>>;

type CommitHookTx = tokio::sync::watch::Sender<Option<Result<(), i32>>>;
type CommitHookRx = tokio::sync::watch::Receiver<Option<Result<(), i32>>>;

/// Returns `true` for OS-generated junk files that should not be synced to remote storage.
fn is_os_junk(name: &str) -> bool {
    matches!(
        name,
        ".DS_Store" | ".Spotlight-V100" | ".Trashes" | ".fseventsd" | "__MACOSX" | "Thumbs.db" | "desktop.ini"
    ) || name.starts_with("._")
}

// ── VirtualFs ──────────────────────────────────────────────────────────

/// Configuration for [`VirtualFs`], grouping all tunable options.
pub struct VfsConfig {
    pub read_only: bool,
    pub advanced_writes: bool,
    pub uid: u32,
    pub gid: u32,
    /// Mode reported for directories listed from the remote (no POSIX metadata upstream).
    pub dir_mode: u16,
    /// Mode reported for files listed from the remote.
    pub file_mode: u16,
    pub poll_interval_secs: u64,
    /// Maximum concurrent tree-listing requests per poll round.
    /// Must be >= 1.
    pub poll_listing_concurrency: usize,
    /// Subscribe to the Hub's bucket live-follow event stream (SSE) so remote
    /// changes are applied as they happen, skipping the periodic probe +
    /// fan-out while the stream is healthy. Falls back to interval polling
    /// automatically when the Hub doesn't serve the feed (older deployments,
    /// repo sources); with polling disabled too, remote changes are then
    /// only seen through per-file revalidation.
    pub live_follow: bool,
    pub metadata_ttl: Duration,
    /// How long a lookup miss is remembered before the path is re-probed.
    pub negative_ttl: Duration,
    pub serve_lookup_from_cache: bool,
    pub filter_os_files: bool,
    pub direct_io: bool,
    pub flush_debounce: Duration,
    pub flush_max_batch_window: Duration,
    /// Advanced writes: periodic flush of open dirty files. Zero disables.
    pub flush_interval: Duration,
    /// Max time the SIGTERM shutdown drain may spend flushing dirty data before
    /// abandoning it to guarantee the process exits within the pod's termination
    /// grace period. Must be < terminationGracePeriodSeconds, otherwise a slow
    /// Hub/CAS backend wedges the FUSE connection and strands the pod.
    pub flush_shutdown_timeout: Duration,
    /// Longest wait of a remote fetch for its next chunk of data. A stalled
    /// fetch is retried, then the reads that wait for it fail with EIO
    /// instead of hanging. `Duration::ZERO` disables the bound (legacy
    /// behaviour).
    pub read_fetch_timeout: Duration,
    /// Read-ahead memory shared by the remote readers of all open handles.
    pub read_ahead_bytes: u64,
    /// 0 disables the LRU evictor.
    pub inode_soft_limit: usize,
    pub lru_sweep_interval: Duration,
}

/// Lock ordering (acquire in this order to prevent deadlocks):
///
///   dir_loading_locks\[ino\]      (tokio::sync::Mutex, per-directory)
///     → overlay namespace       (optional, Tokio RwLock)
///       → inode_table           (RwLock, read or write)
///
///   staging.lock(ino)           (tokio::sync::Mutex, per-inode — also
///                                serializes streaming writer creation,
///                                streaming commits (flush/link/release),
///                                and non-overlay unlink)
///     → inode_table             (RwLock, read or write)
///         → open_files          (RwLock, read only — via has_open_handles)
///         → negative_cache      (RwLock, write — in poll_remote_changes)
///
///   StreamingChannel.commit_hook (Mutex)
///     → pending_commits          (Mutex)
///
/// Synchronous locks never cross await points. Overlay operations acquire
/// the namespace gate before opening local paths or taking a staging lock.
/// Cached inode reads and operations on existing descriptors skip the gate.
///
/// Exception: setattr(truncate) holds inode_table.write() across File::create
/// / set_len syscalls (microseconds) to prevent write() from updating
/// inode.size between the file truncation and the metadata update.
pub struct VirtualFs {
    runtime: tokio::runtime::Handle,
    /// Upper bound on the SIGTERM flush drain (see `VfsConfig`).
    flush_shutdown_timeout: Duration,
    /// Upper bound on a single remote chunk fetch during a read (see `VfsConfig`).
    read_fetch_timeout: Duration,
    hub_client: Arc<dyn HubOps>,
    xet_sessions: Arc<dyn XetOps>,
    /// Staging area + per-inode locks. The per-inode locks are always
    /// present (used even in simple mode to serialize streaming writer
    /// creation); the staging directory is `None` outside advanced writes.
    /// Shared via `Arc` so flush-path subsystems can take the same per-inode
    /// lock as `open_advanced_write`.
    staging: Arc<StagingCoordinator>,
    /// Overlay backing fd. When `Some`, writes stay local under the pre-mount
    /// directory accessed via this fd, and remote mutations are skipped.
    overlay_mount: Option<MountedOverlay>,
    read_only: bool,
    advanced_writes: bool,
    /// Max concurrent tree-listing requests, shared by the poll loop and the
    /// directory-rename subtree preload (see `VfsConfig::poll_listing_concurrency`).
    listing_concurrency: usize,
    inode_table: Arc<RwLock<InodeTable>>,
    /// Maps file_handle → OpenFile (local fd or lazy remote reference).
    open_files: Arc<RwLock<HashMap<u64, OpenFile>>>,
    next_file_handle: AtomicU64,
    uid: u32,
    gid: u32,
    dir_mode: u16,
    file_mode: u16,
    /// Negative lookup cache: paths known to not exist (TTL-based).
    negative_cache: Arc<RwLock<HashMap<String, Instant>>>,
    /// Per-directory loading locks: serializes concurrent ensure_children_loaded() calls
    /// for the same directory so only one HTTP request is made (prevents thundering herd
    /// when Finder/Spotlight send many lookups on mount).
    ///
    /// Stored as `Weak` so entries self-clean once no loader holds the Arc — without this,
    /// long-lived mounts over churning directory trees (e.g. CI doc buckets with PR dirs)
    /// would accumulate one entry per inode ever loaded.
    dir_loading_locks: Mutex<HashMap<u64, Weak<tokio::sync::Mutex<()>>>>,
    /// Per-inode pending commit receivers. release() publishes the commit result here;
    /// open() awaits it instead of blindly blocking on staging_lock.
    pending_commits: Mutex<HashMap<u64, CommitHookRx>>,
    /// Batched flush pipeline: dirty file writes + remote delete queue.
    /// Only present in advanced_writes mode.
    flush_manager: Option<flush::FlushManager>,
    /// shutdown() is called multiple times by design (FUSE destroy, post-join
    /// safety net, sidecar SIGTERM); the sequence runs once. In particular a
    /// streaming drain aborted by its timeout leaves handles in open_files —
    /// a second drain would wait another full timeout, doubling the
    /// advertised shutdown deadline.
    shutdown_once: std::sync::Once,
    /// Background poll task handle, aborted in shutdown().
    poll_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// True while polling or the live-follow feed keeps directory listings in
    /// sync. When false, a listing is only trusted for `metadata_ttl`: nothing
    /// else would ever show a remotely added or removed entry.
    remote_sync: Arc<AtomicBool>,
    /// Kernel cache invalidation callback. Set via `set_invalidator()` after mount.
    /// The poll loop calls this to actively invalidate stale inodes when remote changes
    /// are detected, allowing the kernel page cache to be used instead of DIRECT_IO.
    /// Callers pass [`InvalKind`] to pick a blocking page-drop vs a non-blocking
    /// attribute-only drop: an inode with open handles must use `AttrOnly`, since a
    /// full page invalidation would deadlock against an in-flight `read()` holding
    /// the same folio lock (#195).
    invalidator: Invalidator,
    entry_invalidator: EntryInvalidator,
    /// Set once a SIGTERM/shutdown begins. The kernel-cache invalidator
    /// closures check this and become no-ops, so the poll loop / revalidate
    /// path stop issuing synchronous `inval_inode` writevs to /dev/fuse during
    /// teardown. Those writevs can otherwise block uninterruptibly in
    /// `folio_wait_bit_common` (a folio under writeback the dying server can no
    /// longer complete), leaving an unreapable D-state thread that `exit_group`
    /// can't kill — an unkillable pod. See the CSI driver's connection-abort
    /// for the kernel-level backstop covering any already-in-flight writev.
    shutting_down: Arc<AtomicBool>,
    /// Background LRU evictor handle, aborted in `shutdown()`.
    lru_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// How long a file's metadata is trusted before re-checking via HEAD.
    /// Matches the kernel metadata TTL so HEAD is called at most once per TTL window.
    metadata_ttl: Duration,
    /// How long a negative-lookup entry stays valid. Caps HEAD traffic for
    /// repeatedly-probed missing paths; also the longest a remotely-added
    /// file stays hidden from a client that probed it before it existed.
    negative_ttl: Duration,
    /// When false (minimal mode), every lookup triggers a HEAD request regardless
    /// of `last_revalidated`.
    /// When true, lookups within the metadata TTL window skip HEAD.
    serve_lookup_from_cache: bool,
    /// When true, reject creation of OS junk files (.DS_Store, Thumbs.db, etc.).
    filter_os_files: bool,
    /// When true, remote readers drop blocks once read (forward-only, no re-read cache).
    direct_io: bool,
    /// Read-ahead memory shared by the remote readers of all open handles.
    read_ahead_budget: Arc<ReadAheadBudget>,
    /// A miss starts a background fill. The same handle can use the completed
    /// file on later reads without waiting for another open.
    file_cache: Option<Arc<FileCache>>,
}

impl VirtualFs {
    pub fn new(
        runtime: tokio::runtime::Handle,
        hub_client: Arc<dyn HubOps>,
        xet_sessions: Arc<dyn XetOps>,
        staging_dir: Option<StagingDir>,
        file_cache: Option<Arc<FileCache>>,
        overlay_backing: Option<OverlayBacking>,
        config: VfsConfig,
    ) -> Arc<Self> {
        let inodes = Arc::new(RwLock::new(InodeTable::new(config.inode_soft_limit > 0)));
        let negative_cache = Arc::new(RwLock::new(HashMap::new()));

        let staging = Arc::new(StagingCoordinator::new(staging_dir));
        let overlay = overlay_backing.is_some();

        // Staging GC orders eviction by `last_touched`. When the inode evictor
        // is off (`soft_limit==0`) the touch hook is a no-op, so arm it
        // explicitly when a staging budget is configured — otherwise the GC
        // would fall back to arbitrary HashMap order.
        if staging.dir().is_some_and(|sd| sd.has_budget()) {
            inodes.read().expect("inodes poisoned").enable_touch_tracking();
        }

        // Overlay mode keeps writes local: skip the flush pipeline entirely.
        let flush_manager = if !config.read_only && config.advanced_writes && !overlay {
            staging.dir().expect("--advanced-writes requires a staging directory");
            Some(flush::FlushManager::new(
                xet_sessions.clone(),
                staging.clone(),
                hub_client.clone(),
                inodes.clone(),
                &runtime,
                config.flush_debounce,
                config.flush_max_batch_window,
                config.flush_interval,
            ))
        } else {
            None
        };

        // Create open_files before poll task so we can share with it
        let open_files: Arc<RwLock<HashMap<u64, OpenFile>>> = Arc::new(RwLock::new(HashMap::new()));

        // Spawn the remote change task when either sync mechanism is on:
        // interval polling (interval > 0) or the live-follow feed.
        let invalidator: Invalidator = Arc::new(OnceLock::new());
        let remote_sync_on = config.poll_interval_secs > 0 || config.live_follow;
        let remote_sync = Arc::new(AtomicBool::new(remote_sync_on));
        let poll_handle = if remote_sync_on {
            let bg_hub = hub_client.clone();
            let bg_inodes = inodes.clone();
            let bg_neg_cache = negative_cache.clone();
            let bg_invalidator = invalidator.clone();
            let interval = (config.poll_interval_secs > 0).then(|| Duration::from_secs(config.poll_interval_secs));
            // Clamp to >= 1 in case a caller (library use) constructs VfsConfig directly.
            let listing_concurrency = config.poll_listing_concurrency.max(1);

            let poll = Self::poll_remote_changes(
                bg_hub,
                bg_inodes,
                bg_neg_cache,
                bg_invalidator,
                interval,
                listing_concurrency,
                config.live_follow,
            );
            let bg_remote_sync = remote_sync.clone();
            Some(runtime.spawn(async move {
                poll.await;
                // Only returns when the live-follow feed is unusable and polling is disabled.
                bg_remote_sync.store(false, Ordering::Relaxed);
            }))
        } else {
            None
        };

        let entry_invalidator: EntryInvalidator = Arc::new(OnceLock::new());
        let vfs = Arc::new_cyclic(|owner| Self {
            runtime,
            flush_shutdown_timeout: config.flush_shutdown_timeout,
            shutdown_once: std::sync::Once::new(),
            read_fetch_timeout: config.read_fetch_timeout,
            hub_client,
            xet_sessions,
            staging,
            overlay_mount: overlay_backing.map(|backing| MountedOverlay::new(backing, owner.clone())),
            read_only: config.read_only,
            // Overlay implies advanced_writes (random writes via local backing file).
            advanced_writes: config.advanced_writes || overlay,
            listing_concurrency: config.poll_listing_concurrency.max(1),
            inode_table: inodes,
            open_files,
            next_file_handle: AtomicU64::new(1),
            uid: config.uid,
            gid: config.gid,
            dir_mode: config.dir_mode,
            file_mode: config.file_mode,
            negative_cache,
            dir_loading_locks: Mutex::new(HashMap::new()),
            pending_commits: Mutex::new(HashMap::new()),
            flush_manager,
            poll_handle: Mutex::new(poll_handle),
            remote_sync,
            invalidator,
            entry_invalidator,
            shutting_down: Arc::new(AtomicBool::new(false)),
            lru_handle: Mutex::new(None),
            metadata_ttl: config.metadata_ttl,
            negative_ttl: config.negative_ttl,
            serve_lookup_from_cache: config.serve_lookup_from_cache,
            filter_os_files: config.filter_os_files,
            direct_io: config.direct_io,
            read_ahead_budget: ReadAheadBudget::new(config.read_ahead_bytes),
            file_cache,
        });

        // Set root inode mtime and ownership (repos use the last commit date).
        {
            let mut inodes = vfs.inode_table.write().expect("inodes poisoned");
            if let Some(root) = inodes.get_mut(inode::ROOT_INODE) {
                root.mtime = vfs.hub_client.default_mtime();
                root.atime = root.mtime;
                root.uid = vfs.uid;
                root.gid = vfs.gid;
                root.mode = vfs.dir_mode;
            }
        }

        // Pre-load root directory so `ls /mount` is instant. The LRU cap is
        // armed at `InodeTable::new(soft_limit)` above, so a flat root with
        // thousands of direct children won't blow past the budget here.
        // Subdirectories are lazy-loaded on first access.
        if let Err(e) = vfs.runtime.block_on(vfs.ensure_children_loaded(inode::ROOT_INODE)) {
            error!("Failed to pre-load root directory: errno={}", e);
        }

        // Spawn LRU evictor. `Weak` so the task exits when the outer Arc is
        // dropped; still aborted in shutdown() for determinism.
        if config.inode_soft_limit > 0 {
            let weak = Arc::downgrade(&vfs);
            let soft_limit = config.inode_soft_limit;
            let sweep_interval = config.lru_sweep_interval;
            let handle = vfs
                .runtime
                .spawn(Self::lru_sweep_loop(weak, soft_limit, sweep_interval));
            *vfs.lru_handle.lock().expect("lru_handle poisoned") = Some(handle);
            info!(
                "LRU evictor enabled: soft_limit={} inodes, sweep every {:?}",
                soft_limit, sweep_interval
            );
        }

        vfs
    }
    /// True when the VFS is in overlay mode (writes stay local, no remote
    /// mutations). Derived from the presence of an overlay backing.
    fn overlay(&self) -> bool {
        self.overlay_mount.is_some()
    }

    /// Splice local overlay entries into the inode table for `parent_ino`,
    /// overriding remote entries on name conflict (kind mismatch removes the
    /// remote inode first, then re-inserts as local). No-op when not in
    /// overlay mode.
    fn merge_overlay_entries(&self, inodes: &mut InodeTable, parent_ino: u64, snapshot: OverlaySnapshot) {
        if snapshot.entries.is_empty() {
            return;
        }
        let dir_path = inodes.get(parent_ino).expect("validated parent").full_path.clone();
        for entry in snapshot.entries {
            if entry.is_symlink || (self.filter_os_files && is_os_junk(&entry.name)) {
                continue;
            }
            let kind = if entry.is_dir {
                InodeKind::Directory
            } else {
                InodeKind::File
            };
            let full_path = inode::child_path(&dir_path, &entry.name);
            // If existing entry has a different kind (e.g. remote file vs
            // local dir), remove it first so local wins cleanly.
            if let Some(current) = inodes.lookup_child(parent_ino, &entry.name) {
                if current.dirty_generation > snapshot.generation {
                    continue;
                }
                if current.kind != kind {
                    let old_ino = current.inode;
                    inodes.remove(old_ino);
                }
            }
            let ino = inodes.insert(
                parent_ino,
                entry.name,
                full_path,
                kind,
                entry.size,
                entry.mtime,
                None,
                entry.mode,
                self.uid,
                self.gid,
            );
            // Local overrides remote: clear remote identity, mark dirty.
            if let Some(e) = inodes.get_mut(ino) {
                if !e.is_dirty() || e.size != entry.size || e.mtime != entry.mtime || e.mode != entry.mode {
                    self.mark_local_dirty(e);
                }
                e.size = entry.size;
                e.mtime = entry.mtime;
                e.mode = entry.mode;
                e.xet_hash = None;
                e.etag = None;
                if kind == InodeKind::Directory {
                    e.children_loaded_at = None;
                }
            }
        }
    }

    /// In overlay mode, signal that `full_path` exists locally and a remote
    /// HEAD/list probe must be skipped to preserve local-overrides-remote.
    /// On hit, re-runs `merge_overlay_entries` on the parent so the entry
    /// shows up in the inode table even when it was added to the backing
    /// after the parent's listing was loaded.
    async fn overlay_lookup_takes_precedence(
        &self,
        parent: &DirectoryPath,
        full_path: &str,
    ) -> DirectoryReadResult<bool> {
        let Some(overlay) = &self.overlay_mount else {
            return Ok(false);
        };
        let _namespace = self.overlay_read_guard().await;
        parent.current(&self.inode_table.read().expect("inodes poisoned"))?;
        let Some(entries) = overlay
            .entries(parent.path.to_string(), Some(full_path.to_owned()))
            .await?
        else {
            return Ok(false);
        };
        let mut inodes = self.inode_table.write().expect("inodes poisoned");
        parent.current(&inodes)?;
        self.merge_overlay_entries(&mut inodes, parent.ino, entries);
        Ok(true)
    }

    /// True if the entry is a clean remote entry that overlay mode treats as immutable.
    fn is_overlay_immutable(&self, entry: &inode::InodeEntry) -> bool {
        self.overlay() && !entry.is_dirty()
    }

    /// Set the kernel cache invalidation callback. Called after mount setup
    /// so the poll loop can actively invalidate stale inodes on remote changes.
    /// First call wins; later calls are no-ops.
    pub fn set_invalidator(&self, f: InvalidatorFn) {
        let _ = self.invalidator.set(f);
    }

    /// First call wins; later calls are no-ops.
    pub fn set_entry_invalidator(&self, f: EntryInvalidatorFn) {
        let _ = self.entry_invalidator.set(f);
    }

    /// Shared shutdown flag. Cloned into the invalidator closures so they can
    /// short-circuit once teardown starts — without holding an `Arc<VirtualFs>`
    /// (which would form a reference cycle with the closure stored in the
    /// `OnceLock`).
    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        self.shutting_down.clone()
    }

    /// Mark teardown as started so the invalidator closures stop issuing FUSE
    /// notifies. Idempotent; called early from the SIGTERM handler and again at
    /// the top of `shutdown()`.
    pub fn signal_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    async fn lru_sweep_loop(weak: std::sync::Weak<Self>, soft_limit: usize, interval: Duration) {
        loop {
            tokio::time::sleep(interval).await;
            let Some(vfs) = weak.upgrade() else { return };
            let table_len = vfs.inode_table.read().expect("inodes poisoned").len();
            let evicted = vfs.lru_evict_sweep(soft_limit).await;
            if evicted > 0 || table_len > soft_limit {
                info!(
                    "lru_sweep: table={} soft_limit={} evicted={}",
                    table_len, soft_limit, evicted
                );
            }
        }
    }

    /// Candidates are collected under a read lock, then released before
    /// invoking `cb` — `cb` writes to the FUSE notify channel and returns
    /// `false` on EAGAIN/ENOMEM, which acts as the natural batch throttle.
    ///
    /// After `inval_entry`, we also evict our own table entry if `evict_if_safe`
    /// lets us: when the inode was materialized from a readdir the kernel
    /// never cached a dentry for it (nlookup stays at 0), so no `forget()`
    /// will ever come back. Waiting on one leaks the entry forever.
    ///
    /// The invalidation loop runs on `spawn_blocking` in chunks of
    /// `INVAL_BATCH_SIZE` with a `INVAL_BATCH_PAUSE` between chunks so the
    /// kernel's reverse-notify path doesn't starve concurrent FUSE ops.
    async fn lru_evict_sweep(&self, soft_limit: usize) -> usize {
        if self.entry_invalidator.get().is_none() {
            return 0;
        }
        let candidates = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            let len = inodes.len();
            if len <= soft_limit {
                return 0;
            }
            inodes.lru_candidates(len - soft_limit)
        };
        if candidates.is_empty() {
            return 0;
        }
        let mut to_evict = Vec::with_capacity(candidates.len());
        let mut iter = candidates.into_iter();
        loop {
            let chunk: Vec<(u64, u64, Arc<str>)> = iter.by_ref().take(INVAL_BATCH_SIZE).collect();
            if chunk.is_empty() {
                break;
            }
            // A short chunk means the iterator was exhausted while filling
            // it — no need to pause after, there is nothing more to process.
            let is_last = chunk.len() < INVAL_BATCH_SIZE;
            let invalidator = self.entry_invalidator.clone();
            let result = tokio::task::spawn_blocking(move || {
                let Some(invalidate_entry) = invalidator.get() else {
                    return (Vec::new(), true);
                };
                let mut evicted = Vec::with_capacity(chunk.len());
                for (ino, parent, name) in chunk {
                    // `invalidate_entry` returns false when the FUSE notify
                    // channel is saturated (EAGAIN/ENOMEM) — backpressure,
                    // stop the sweep.
                    if !invalidate_entry(parent, &name) {
                        return (evicted, true);
                    }
                    evicted.push(ino);
                }
                (evicted, false)
            })
            .await;
            let stop = match result {
                Ok((mut chunk_inos, stop)) => {
                    to_evict.append(&mut chunk_inos);
                    stop
                }
                Err(e) => {
                    warn!("lru_sweep: invalidation batch joined with error: {e}");
                    true
                }
            };
            if stop || is_last {
                break;
            }
            // Pause so the kernel can drain reverse-notify and concurrent
            // FUSE ops can make progress.
            tokio::time::sleep(INVAL_BATCH_PAUSE).await;
        }

        if to_evict.is_empty() {
            return 0;
        }
        // Evict in chunks so the write lock is released between batches —
        // a single huge batch could hold it for hundreds of ms, stalling
        // every concurrent lookup / readdir / forget. `evict_batch_if_safe`
        // also collapses the per-eviction `parent.children.retain()` into
        // one pass per touched parent, which matters when many evicted
        // siblings share the same dir.
        const EVICT_CHUNK: usize = 4096;
        let mut total_evicted = 0;
        for chunk in to_evict.chunks(EVICT_CHUNK) {
            let evicted_inos = {
                let mut inodes = self.inode_table.write().expect("inodes poisoned");
                inodes.evict_batch_if_safe(chunk)
            };
            // Reclaim per-inode staging files, mirroring forget()/release().
            for ino in &evicted_inos {
                self.drop_staging(*ino);
            }
            total_evicted += evicted_inos.len();
        }
        total_evicted
    }

    /// Graceful shutdown: abort polling, drain flush queue, wait for completion.
    pub fn shutdown(&self) {
        self.shutdown_once.call_once(|| {
            info!("Shutting down VFS, flushing pending writes...");
            // Stop the invalidator closures first: any further `inval_inode` writev
            // to /dev/fuse during teardown risks an unkillable D-state wedge.
            self.signal_shutting_down();
            // Abort background tasks.
            if let Some(handle) = self.poll_handle.lock().expect("poll_handle poisoned").take() {
                handle.abort();
            }
            if let Some(handle) = self.lru_handle.lock().expect("lru_handle poisoned").take() {
                handle.abort();
            }
            // Flush all dirty files + queued deletes.
            if let Some(fm) = &self.flush_manager {
                let (dirty, abandoned_deletes) = {
                    let table = self.inode_table.read().expect("inodes poisoned");
                    (table.dirty_inos(), !table.abandoned_rename_deletes.is_empty())
                };
                if abandoned_deletes {
                    fm.wake_deletes();
                }
                fm.shutdown(dirty, &self.runtime, self.flush_shutdown_timeout);
            } else if !self.read_only {
                self.drain_streaming_writes();
            }
            info!("Flush loop finished, VFS shut down.");
        });
    }

    /// Streaming mode has no flush manager, but an application killed by the
    /// same SIGTERM may still have open write handles with data already
    /// accepted by write(). Commit them (parity with the advanced-mode drain
    /// in `shutdown`) instead of exiting and silently dropping the bytes —
    /// the exit closes /dev/fuse, which aborts the FUSE connection under the
    /// writer. Goes through `flush` + `release` so the normal commit-state
    /// bookkeeping applies (already-committed handles are no-ops, failures
    /// revert the inode), mirroring the NFS shutdown drain.
    fn drain_streaming_writes(&self) {
        let streaming: Vec<(u64, u64)> = {
            let files = self.open_files.read().expect("open_files poisoned");
            files
                .iter()
                .filter_map(|(fh, f)| match f {
                    OpenFile::Streaming { ino, .. } => Some((*ino, *fh)),
                    _ => None,
                })
                .collect()
        };
        let deadline = self.flush_shutdown_timeout;
        flush::run_blocking(|| {
            self.runtime.block_on(async {
                let drain = async {
                    if !streaming.is_empty() {
                        info!(
                            "Draining {} in-flight streaming write(s) before shutdown (timeout {:?})",
                            streaming.len(),
                            deadline
                        );
                    }
                    // Handles are independent (one worker + CAS session each):
                    // drain them concurrently so N handles fit the same deadline
                    // as one.
                    futures::future::join_all(streaming.iter().map(|&(ino, fh)| async move {
                        if let Err(errno) = self.flush(ino, fh, None).await {
                            error!("Shutdown drain flush failed for ino={}: errno {}", ino, errno);
                        }
                        if let Err(errno) = self.release(fh).await {
                            error!("Shutdown drain release failed for fh={}: errno {}", fh, errno);
                        }
                    }))
                    .await;
                    // A normal release() racing the shutdown removes its handle
                    // from open_files before committing, so the snapshot above
                    // misses it; its commit hook in pending_commits is how we
                    // wait for it instead of exiting under the commit.
                    let in_flight: Vec<u64> = self
                        .pending_commits
                        .lock()
                        .expect("pending_commits poisoned")
                        .keys()
                        .copied()
                        .collect();
                    if !in_flight.is_empty() {
                        info!(
                            "Waiting for {} in-flight release commit(s) before shutdown",
                            in_flight.len()
                        );
                    }
                    futures::future::join_all(in_flight.iter().map(|&ino| self.await_pending_commit(ino))).await;
                };
                if tokio::time::timeout(deadline, drain).await.is_err() {
                    warn!(
                        "Streaming drain exceeded shutdown timeout ({:?}); \
                         abandoning remaining in-flight write(s). Unflushed data is lost.",
                        deadline
                    );
                }
            });
        });
    }

    // ── Helpers ─────────────────────────────────────────────────────────

    fn make_vfs_attr(&self, entry: &InodeEntry) -> VirtualFsAttr {
        let perm = if self.read_only {
            match entry.kind {
                InodeKind::File => 0o444,
                InodeKind::Directory => 0o555,
                InodeKind::Symlink => 0o777,
            }
        } else {
            match entry.kind {
                InodeKind::Symlink => 0o777,
                _ => entry.mode,
            }
        };

        VirtualFsAttr {
            ino: entry.inode,
            size: entry.size,
            blocks: entry.size.div_ceil(BLOCK_SIZE as u64),
            mtime: entry.mtime,
            atime: entry.atime,
            ctime: entry.ctime,
            kind: entry.kind,
            perm,
            nlink: entry.nlink,
            uid: entry.uid,
            gid: entry.gid,
        }
    }

    /// Ensure children of a directory inode are loaded from the Hub API.
    /// Fetch remote children for `parent_ino` if not already loaded.
    /// Uses a per-directory lock to prevent thundering herd: concurrent callers
    /// for the same directory wait on the lock rather than making duplicate HTTP calls.
    /// Returns ENOENT if the inode doesn't exist, ENOTDIR if it's not a directory.
    /// Returns `true` when THIS call fetched and installed the listing:
    /// `false` means it short-circuited on a listing loaded earlier (or
    /// concurrently), which may predate a recent remote commit.
    async fn ensure_children_loaded(&self, parent_ino: u64) -> VirtualFsResult<bool> {
        // Fast path: already loaded (no lock needed).
        {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            match inodes.get(parent_ino) {
                Some(e) if e.kind != InodeKind::Directory => return Err(libc::ENOTDIR),
                Some(e) if self.listing_is_fresh(e) => return Ok(false),
                None => return Err(libc::ENOENT),
                _ => {}
            }
        }

        // Serialize concurrent loads for the same directory.
        let dir_lock = self.dir_loading_lock(parent_ino);
        let _guard = dir_lock.lock().await;
        retry_directory_read(|| self.load_children_once(parent_ino)).await
    }

    async fn load_children_once(&self, parent_ino: u64) -> DirectoryReadResult<bool> {
        // Re-check: another task may have loaded while we waited.
        let directory = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            let entry = inodes.get(parent_ino).ok_or(libc::ENOENT)?;
            if self.listing_is_fresh(entry) {
                return Ok(false);
            }
            DirectoryPath::new(entry)
        };

        let prefix = directory.path.as_ref();
        let entries = match self.hub_client.list_tree(prefix).await {
            Ok(entries) => entries,
            Err(e) => {
                directory.current(&self.inode_table.read().expect("inodes poisoned"))?;
                error!("Failed to list tree for prefix '{}': {}", prefix, e);
                // Preserve the error semantics: a 429 after client-side retries
                // must surface as EAGAIN (transient), not EIO — EIO reads as
                // hard data loss and aborts whole distributed jobs on a single
                // rate-limited stat().
                return Err(e.to_errno().into());
            }
        };

        let _namespace = self.overlay_read_guard().await;
        let local_entries = match &self.overlay_mount {
            Some(overlay) => overlay.entries(prefix.to_string(), None).await,
            None => Ok(None),
        };
        let mut inodes = self.inode_table.write().expect("inodes poisoned");
        let parent = directory.current(&inodes)?;
        if self.listing_is_fresh(parent) {
            return Ok(false);
        }
        let local_entries = local_entries?;
        // Only pre-existing names can go stale. Share their strings with
        // the inode table; a cold listing needs no second copy of its names.
        let mut missing = parent.child_index.clone();
        let mut seen_dirs = std::collections::HashSet::new();
        // Entries skipped for a rename in flight: the listing stays stale, so
        // the next lookup after the rename re-lists and sees them.
        let mut skipped_rename = false;

        for entry in entries {
            // A rename in flight committed this path: its local move inserts it.
            if inodes.in_namespace_write(&entry.path) {
                skipped_rename = true;
                continue;
            }
            // Convert absolute bucket path to path relative to current directory.
            // e.g. prefix="models" → "models/bert/config.json" → "bert/config.json"
            let rel_path = if prefix.is_empty() {
                entry.path.as_str()
            } else {
                match crate::hub_api::strict_descendant_rel(&entry.path, prefix) {
                    Some(rel) => rel,
                    // list_tree guarantees strict descendants; skip defensively.
                    None => continue,
                }
            };

            // A local file can shadow a remote directory (and conversely).
            // Its kind and metadata come from the backing snapshot below.
            let nested = rel_path.split_once('/');
            if self.overlay()
                && inodes
                    .lookup_child(parent_ino, nested.map_or(rel_path, |(dir, _)| dir))
                    .is_some_and(|child| child.is_dirty())
            {
                continue;
            }

            if let Some((dir_name, _)) = nested {
                // Nested path → create the immediate subdirectory only (lazy-loaded later)
                if !seen_dirs.contains(dir_name) {
                    seen_dirs.insert(dir_name.to_string());
                    missing.remove(dir_name);
                    let dir_full_path = if prefix.is_empty() {
                        dir_name.to_string()
                    } else {
                        format!("{}/{}", prefix, dir_name)
                    };
                    inodes.insert(
                        parent_ino,
                        dir_name.to_string(),
                        dir_full_path,
                        InodeKind::Directory,
                        0,
                        self.hub_client.default_mtime(),
                        None,
                        self.dir_mode,
                        self.uid,
                        self.gid,
                    );
                }
            } else {
                let kind = if entry.entry_type == "directory" {
                    InodeKind::Directory
                } else {
                    InodeKind::File
                };
                let size = entry.size.unwrap_or(0);
                let mtime = entry
                    .mtime
                    .as_deref()
                    .map(crate::hub_api::mtime_from_str)
                    .unwrap_or_else(|| self.hub_client.default_mtime());
                let default_mode = if kind == InodeKind::Directory {
                    self.dir_mode
                } else {
                    self.file_mode
                };

                missing.remove(rel_path);
                let ino = inodes.insert(
                    parent_ino,
                    rel_path.to_string(),
                    entry.path,
                    kind,
                    size,
                    mtime,
                    entry.xet_hash,
                    default_mode,
                    self.uid,
                    self.gid,
                );
                if let Some(oid) = entry.oid
                    && let Some(e) = inodes.get_mut(ino)
                {
                    e.etag = Some(oid);
                }
            }
        }

        // Remove stale children: entries that existed locally but are no longer
        // in the Hub listing. Skip dirty files (local writes take precedence),
        // files with open handles (in-flight reads/writes), and directories
        // created locally (an empty directory has no Hub object to be listed).
        let stale: Vec<_> = missing
            .into_values()
            .filter(|&ino| {
                inodes.get(ino).is_some_and(|e| !e.created_locally)
                    && !inodes.has_dirty_or_open_descendants(ino)
                    && !inodes.has_locally_created_descendants(ino)
            })
            .collect();
        inodes.detach_children_for_removal(parent_ino, &stale);
        for ino in stale {
            inodes.remove(ino);
        }

        if let Some(snapshot) = local_entries {
            self.merge_overlay_entries(&mut inodes, parent_ino, snapshot);
        }

        inodes.finish_remote_listing(parent_ino, skipped_rename);
        Ok(true)
    }

    /// Load all descendants of a directory so in-memory state is complete.
    /// Used before directory rename to build accurate remote ops.
    ///
    /// Uses a work-queue crawler: discovered child directories feed a shared
    /// queue and are loaded with up to `listing_concurrency` requests in
    /// flight, replacing the previous depth-first serial recursion. The total
    /// list_tree call count is unchanged; only wall time improves, bounded by
    /// tree width (not depth) at any level of the tree.
    ///
    /// Abort-before-mutation is preserved: any listing error aborts the crawl
    /// before rename_validate runs and before any remote mutation. When
    /// several in-flight listings fail concurrently, which errno surfaces is
    /// nondeterministic (POSIX does not specify); this is a conscious choice.
    ///
    /// Skip propagation: a listing skipped by an in_namespace_write mark (a
    /// concurrent rename holds the path) withholds the freshness stamp in
    /// finish_remote_listing. The serial code silently validated incomplete
    /// state; here the skip is detected and EAGAIN is returned before
    /// validate, so the caller can retry once the concurrent rename settles.
    async fn ensure_subtree_loaded(&self, ino: u64) -> VirtualFsResult<()> {
        let concurrency = self.listing_concurrency.max(1);
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(ino);
        let mut in_flight: FuturesUnordered<futures::future::BoxFuture<'_, (u64, VirtualFsResult<()>)>> =
            FuturesUnordered::new();

        loop {
            // Fill in-flight slots from the work queue.
            while in_flight.len() < concurrency && !queue.is_empty() {
                let dir_ino = queue.pop_front().expect("queue not empty");
                in_flight.push(Box::pin(async move {
                    let result = self.ensure_children_loaded(dir_ino).await.map(|_| ());
                    (dir_ino, result)
                }));
            }
            if in_flight.is_empty() {
                break;
            }
            let (dir_ino, result) = in_flight.next().await.expect("in_flight not empty");
            // Abort-before-mutation: propagate the first error immediately.
            // Remaining in-flight listings are cancelled on drop; any inode
            // updates they already applied are atomic under the table lock.
            result?;

            // Skip detection: a listing skipped by an in_namespace_write mark
            // withholds the freshness stamp. Fail before validate instead of
            // silently building remote ops from incomplete state.
            {
                let inodes = self.inode_table.read().expect("inodes poisoned");
                if !inodes.get(dir_ino).is_some_and(|e| e.children_loaded()) {
                    return Err(libc::EAGAIN);
                }
            }

            // Discover child directories and feed them into the work queue.
            let child_dirs: Vec<u64> = {
                let inodes = self.inode_table.read().expect("inodes poisoned");
                match inodes.get(dir_ino) {
                    Some(entry) => entry
                        .children
                        .iter()
                        .filter(|c| inodes.get(c.ino).is_some_and(|e| e.kind == InodeKind::Directory))
                        .map(|c| c.ino)
                        .collect(),
                    None => Vec::new(),
                }
            };
            queue.extend(child_dirs);
        }
        Ok(())
    }

    pub fn alloc_file_handle(&self) -> u64 {
        self.next_file_handle.fetch_add(1, Ordering::Relaxed)
    }

    /// Check the type and pin the directory under one table lock, so a
    /// concurrent eviction cannot intervene between the two.
    #[cfg(feature = "fuse")]
    pub(crate) fn pin_directory(&self, ino: u64) -> VirtualFsResult<()> {
        let inodes = self.inode_table.read().expect("inodes poisoned");
        if inodes.get(ino).ok_or(libc::ENOENT)?.kind != InodeKind::Directory {
            return Err(libc::ENOTDIR);
        }
        inodes.touch(ino);
        inodes.bump_open_handles(ino);
        Ok(())
    }

    /// Release a directory pin after the last in-flight read of its handle.
    #[cfg(feature = "fuse")]
    pub(crate) fn drop_open_handles(&self, ino: u64) {
        self.inode_table.read().expect("inodes poisoned").drop_open_handles(ino);
    }

    /// Check if any open file handle references the given inode.
    fn has_open_handles(&self, ino: u64) -> bool {
        self.inode_table.read().expect("inodes poisoned").has_open_handles(ino)
    }

    /// Whether the children listing of `entry` can be trusted without listing again.
    fn listing_is_fresh(&self, entry: &InodeEntry) -> bool {
        entry.children_loaded_at.is_some_and(|loaded_at| {
            self.remote_sync.load(Ordering::Relaxed) || loaded_at.elapsed() < self.metadata_ttl
        })
    }

    /// Get or create a per-directory lock for serializing ensure_children_loaded().
    fn dir_loading_lock(&self, ino: u64) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.dir_loading_locks.lock().expect("dir_loading_locks poisoned");
        if let Some(weak) = locks.get(&ino)
            && let Some(arc) = weak.upgrade()
        {
            return arc;
        }
        locks.retain(|_, w| w.strong_count() > 0);
        let arc = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(ino, Arc::downgrade(&arc));
        arc
    }

    fn local_backing_exists(&self, ino: u64, full_path: &str) -> std::io::Result<bool> {
        match self.overlay_backing() {
            Some(overlay) => overlay.exists(full_path),
            None => Ok(self
                .staging
                .path(ino)
                .expect("staging directory required for local backing")
                .exists()),
        }
    }

    fn open_local_backing_file(
        &self,
        ino: u64,
        full_path: &str,
        read: bool,
        write: bool,
        create: bool,
        truncate: bool,
    ) -> std::io::Result<File> {
        match self.overlay_backing() {
            Some(overlay) => {
                // Overlay paths are hierarchical; parents may exist as inodes
                // (from a remote listing) without being materialized locally.
                // Staging is flat ino-keyed, so this branch never applies.
                if create {
                    overlay.create_parent_dirs(full_path)?;
                }
                overlay.open_file(full_path, read, write, create, truncate)
            }
            None => {
                let path = self
                    .staging
                    .path(ino)
                    .expect("staging directory required for local backing");
                let mut opts = OpenOptions::new();
                opts.read(read).write(write);
                if create {
                    opts.create(true);
                }
                if truncate {
                    opts.truncate(true);
                }
                opts.open(&path)
            }
        }
    }

    fn set_local_backing_mode(&self, full_path: &str, mode: u16, unlinked_file: Option<&File>) -> std::io::Result<()> {
        if let Some(file) = unlinked_file {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                return file.set_permissions(std::fs::Permissions::from_mode(u32::from(mode)));
            }
            #[cfg(not(unix))]
            {
                let _ = file;
                return Ok(());
            }
        }
        match self.overlay_backing() {
            Some(overlay) => overlay.set_mode(full_path, mode),
            None => Ok(()),
        }
    }

    /// Install a pending commit watch hook on a streaming channel.
    /// Called in flush() before commit or deferral so open() can await the result.
    /// No-op if a hook is already installed (prevents replacing a receiver that
    /// an open() caller may already be awaiting).
    /// Install the commit hook for `channel` (idempotent: an existing hook is
    /// kept). Terminal-safe: a channel that already reached Committed/Failed
    /// gets the hook fulfilled on the spot — nothing else would ever fulfill
    /// it (release fast-paths terminal channels) and its pending_commits entry
    /// would wedge every later open of the inode. Both racers may fulfill;
    /// fulfill_commit_hook take()s the sender, so the second call is a no-op.
    fn install_commit_hook(&self, ino: u64, channel: &StreamingChannel) {
        {
            let mut hook = channel.commit_hook.lock().expect("commit_hook poisoned");
            if hook.is_none() {
                let (tx, rx) = tokio::sync::watch::channel(None);
                *hook = Some(tx);
                // Register the receiver only if the ino has none yet: a stale
                // writer's deferred flush racing an O_TRUNC supersede must not
                // replace the ACTIVE writer's receiver (fulfilled hooks remove
                // their own entry, so an existing entry always belongs to a
                // live hook). An unregistered hook is harmless: its fulfill
                // sends to no waiter and the ownership check skips the map
                // removal.
                self.pending_commits
                    .lock()
                    .expect("pending_commits poisoned")
                    .entry(ino)
                    .or_insert(rx);
            }
        }
        if let Some(result) = terminal_result(channel) {
            self.fulfill_commit_hook(ino, channel, result);
        }
    }

    /// Fulfill the pending commit hook with a result, then clean up the map —
    /// but only the entry that belongs to THIS channel's hook. A replacement
    /// writer (O_TRUNC supersede) may have installed its own hook under the
    /// same ino between this channel's install and its fulfill; removing the
    /// replacement's receiver would let later opens bypass its in-flight
    /// commit.
    fn fulfill_commit_hook(&self, ino: u64, channel: &StreamingChannel, result: Result<(), i32>) {
        if let Some(tx) = channel.commit_hook.lock().expect("commit_hook poisoned").take() {
            let _ = tx.send(Some(result));
            let mut pending = self.pending_commits.lock().expect("pending_commits poisoned");
            if pending.get(&ino).is_some_and(|rx| rx.same_channel(&tx.subscribe())) {
                pending.remove(&ino);
            }
        }
    }

    /// Wait for any in-flight streaming commit on this inode to complete.
    /// Returns Ok(()) if no pending commit or commit succeeded, Err(errno) if it failed.
    async fn await_pending_commit(&self, ino: u64) -> VirtualFsResult<()> {
        let pending_rx = self
            .pending_commits
            .lock()
            .expect("pending_commits poisoned")
            .get(&ino)
            .cloned();

        if let Some(mut rx) = pending_rx {
            while rx.borrow().is_none() {
                if rx.changed().await.is_err() {
                    // Sender dropped without publishing a result — treat as failure.
                    error!("await_pending_commit: sender dropped for ino={}", ino);
                    return Err(libc::EIO);
                }
            }
            if let Some(Err(e)) = &*rx.borrow() {
                debug!("await_pending_commit: commit failed for ino={}: errno={}", ino, e);
                // Inode was reverted — not an error for the caller, just informational.
            }
        }
        Ok(())
    }

    /// Set up a new streaming writer + channel. Returns (file_handle, channel).
    /// Used by both create() and open(O_TRUNC) in simple mode.
    async fn setup_streaming_writer(
        &self,
        pid: Option<u32>,
        snapshot: InodeSnapshot,
        dirty_generation_at_open: u64,
    ) -> VirtualFsResult<(u64, Arc<StreamingChannel>)> {
        let streaming_writer = self.xet_sessions.create_streaming_writer().await.map_err(|e| {
            error!("Failed to create streaming writer: {}", e);
            libc::EIO
        })?;

        // Bounded channel provides backpressure so a fast writer doesn't queue
        // unbounded memory. Slots are sized by the negotiated FUSE max_write
        // (16 MiB, see fuse.rs set_max_write), NOT the typical ~128KB write:
        // 8 slots × 16 MiB = 128 MiB ceiling per open write handle. Keep this
        // small — under a stalled CAS the daemon's RSS is this backlog plus
        // xet-core's in-flight xorbs. blocking_send is safe here: FUSE
        // threads are not tokio workers.
        let (tx, rx) = tokio::sync::mpsc::channel::<WriteMsg>(8);
        let error: Arc<std::sync::Mutex<Option<crate::error::Error>>> = Arc::new(std::sync::Mutex::new(None));
        self.runtime
            .spawn(streaming_worker(streaming_writer, rx, error.clone()));

        let channel = Arc::new(StreamingChannel {
            tx,
            bytes_written: AtomicU64::new(0),
            error,
            state: std::sync::Mutex::new(CommitState::Writing),
            pending_info: std::sync::Mutex::new(None),
            open_pid: pid,
            snapshot,
            dirty_generation_at_open: AtomicU64::new(dirty_generation_at_open),
            commit_hook: std::sync::Mutex::new(None),
        });

        let file_handle = self.alloc_file_handle();
        Ok((file_handle, channel))
    }

    /// Open a local file as read-only and return the file handle.
    fn open_local_readonly(&self, ino: u64, path: &PathBuf, kind: LocalHandleKind) -> VirtualFsResult<u64> {
        match File::open(path) {
            Ok(file) => self.install_local_handle(ino, Arc::new(file), kind),
            Err(e) => {
                error!("Failed to open file {:?}: {}", path, e);
                Err(libc::EIO)
            }
        }
    }

    /// Keep a descriptor alive across replacement or cache eviction, and
    /// record which operations can safely target its underlying file.
    fn install_local_handle(&self, ino: u64, file: Arc<File>, kind: LocalHandleKind) -> VirtualFsResult<u64> {
        let file_handle = self.alloc_file_handle();
        {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            inodes.bump_open_handles(ino);
            inodes.touch(ino);
        }
        self.open_files
            .write()
            .expect("open_files poisoned")
            .insert(file_handle, OpenFile::Local { ino, file, kind });
        Ok(file_handle)
    }

    /// Only speculative fills are bounded. The lazy CAS handle remains
    /// available independently of queue pressure and download failures.
    fn spawn_populate_file_cache(&self, xet_hash: String, file_size: u64) {
        let Some(fc) = &self.file_cache else { return };
        let xet = self.xet_sessions.clone();
        let hash_for_dl = xet_hash.clone();
        if let Some(fill) = fc.prepare_populate(&xet_hash, Some(file_size), false, move |dest| async move {
            xet.download_to_file(&hash_for_dl, file_size, &dest).await
        }) {
            self.runtime.spawn(fill);
        }
    }

    /// Check if a path is in the negative cache (and not expired).
    fn negative_cache_check(&self, path: &str) -> bool {
        let cache = self.negative_cache.read().expect("negative_cache poisoned");
        matches!(cache.get(path), Some(inserted) if inserted.elapsed() < self.negative_ttl)
    }

    /// Remove a path from the negative cache (e.g. after create/rename).
    fn negative_cache_remove(&self, path: &str) {
        self.negative_cache.write().expect("neg_cache poisoned").remove(path);
    }

    /// Expire up to 128 misses at a single point in time. When none
    /// expired, avoid a clock read per entry in the full cache.
    fn negative_cache_insert(&self, path: String) {
        let mut cache = self.negative_cache.write().expect("neg_cache poisoned");
        let now = Instant::now();
        if cache.len() >= NEG_CACHE_CAPACITY {
            cache
                .extract_if(|_, ts| now.saturating_duration_since(*ts) >= self.negative_ttl)
                .take(128)
                .for_each(drop);
            // If still full after evicting expired, drop the oldest sampled entry.
            if cache.len() >= NEG_CACHE_CAPACITY
                && let Some(oldest_key) = cache
                    .iter()
                    .take(128)
                    .min_by_key(|(_, ts)| **ts)
                    .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest_key);
            }
        }
        cache.insert(path, now);
    }

    // ── VFS operations ─────────────────────────────────────────────────

    pub async fn lookup(&self, parent: u64, name: &str) -> VirtualFsResult<VirtualFsAttr> {
        debug!("lookup: parent={}, name={}", parent, name);

        retry_directory_read(|| self.lookup_once(parent, name)).await
    }

    async fn lookup_once(&self, parent: u64, name: &str) -> DirectoryReadResult<VirtualFsAttr> {
        enum Lookup {
            Revalidate(FileRevalidation),
            Probe { full_path: String, listed: bool },
        }
        let (directory, lookup) = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            let entry = inodes.get(parent).ok_or(libc::ENOENT)?;
            if entry.kind != InodeKind::Directory {
                return Err(libc::ENOTDIR.into());
            }

            let lookup = match inodes.lookup_child(parent, name) {
                Some(child) if child.kind == InodeKind::File => {
                    let fresh = self.serve_lookup_from_cache
                        && child
                            .last_revalidated
                            .is_some_and(|last| last.elapsed() < self.metadata_ttl);
                    if child.is_dirty() || fresh {
                        return Ok(self.make_vfs_attr(child));
                    }
                    Lookup::Revalidate(FileRevalidation::new(child))
                }
                child => {
                    let listed = self.listing_is_fresh(entry);
                    if listed {
                        if let Some(child) = child {
                            return Ok(self.make_vfs_attr(child));
                        }
                        // A locally created directory has no remote names to discover.
                        if !entry.children_from_remote {
                            return Err(libc::ENOENT.into());
                        }
                    }
                    let full_path = inode::child_path(&entry.full_path, name);
                    if self.negative_cache_check(&full_path) {
                        return Err(libc::ENOENT.into());
                    }
                    Lookup::Probe { full_path, listed }
                }
            };
            (DirectoryPath::new(entry), lookup)
        };

        let (full_path, listed) = match lookup {
            Lookup::Revalidate(check) => {
                check.run(self).await;
                // An open descriptor can outlive a remote unlink. Resolve the name again.
                let inodes = self.inode_table.read().expect("inodes poisoned");
                directory.current(&inodes)?;
                return inodes
                    .lookup_child(parent, name)
                    .map(|e| self.make_vfs_attr(e))
                    .ok_or(libc::ENOENT.into());
            }
            Lookup::Probe { full_path, listed } => (full_path, listed),
        };

        // A file added to the backing after the listing still shadows the remote.
        if self.overlay_lookup_takes_precedence(&directory, &full_path).await? {
            if !listed {
                self.ensure_children_loaded(parent).await?;
            }
            let inodes = self.inode_table.read().expect("inodes poisoned");
            directory.current(&inodes)?;
            return inodes
                .lookup_child(parent, name)
                .map(|e| self.make_vfs_attr(e))
                .ok_or(libc::ENOENT.into());
        }

        let head = match self.head_probe(&full_path).await {
            HeadProbe::File(head) => return self.insert_file_from_head(&directory, name, &full_path, head).await,
            other => other,
        };

        // A cached listing can predate a remote commit. A single child proves
        // the missing name is a directory, even if its full listing spans pages.
        let authoritative = if listed {
            if let HeadProbe::Transient(e) = head {
                directory.current(&self.inode_table.read().expect("inodes poisoned"))?;
                return Err(e.to_errno().into());
            }
            match self.hub_client.has_children(&full_path).await {
                Ok(true) => return self.insert_dir(&directory, name, &full_path).await,
                Ok(false) => true,
                Err(e) if e.status() == Some(404) => true,
                Err(e) => {
                    directory.current(&self.inode_table.read().expect("inodes poisoned"))?;
                    debug!("list miss-probe {} failed: {}", full_path, e);
                    return Err(e.to_errno().into());
                }
            }
        } else {
            self.ensure_children_loaded(parent).await?
        };

        let inodes = self.inode_table.read().expect("inodes poisoned");
        directory.current(&inodes)?;
        if let Some(child) = inodes.lookup_child(parent, name) {
            return Ok(self.make_vfs_attr(child));
        }
        if authoritative {
            // Keep the path stable until its negative cache entry has been published.
            self.negative_cache_insert(full_path);
        } else if let HeadProbe::Transient(e) = head {
            // Another caller's older listing cannot overrule a rate-limited HEAD.
            return Err(e.to_errno().into());
        }
        Err(libc::ENOENT.into())
    }

    /// HEAD-probe `full_path` for a remotely-added file; both lookup miss
    /// paths start here. A sized hit resolves the file directly. A 404 (also
    /// what the file-only resolve endpoint returns for directories), a
    /// sizeless hit (only the tree listing has the authoritative size — with
    /// 0, `open_readonly` would take the empty-file shortcut), or a permanent
    /// failure are inconclusive: the caller defers to a listing. A transient
    /// failure (429 rate limit, 5xx, network) is handed back so the caller
    /// returns its errno — swallowing it into ENOENT would cache a false
    /// negative that hides a freshly committed path (e.g. a `_READY` marker)
    /// for NEG_CACHE_TTL even after the Hub recovers.
    async fn head_probe(&self, full_path: &str) -> HeadProbe {
        match self.hub_client.head_file(full_path).await {
            Ok(Some(head)) if head.size.is_some() => HeadProbe::File(head),
            Ok(_) => HeadProbe::Inconclusive,
            Err(e) if e.is_transient() => HeadProbe::Transient(e),
            Err(e) => {
                debug!(
                    "HEAD probe {} failed permanently, deferring to listing: {}",
                    full_path, e
                );
                HeadProbe::Inconclusive
            }
        }
    }

    /// Insert a file inode resolved via HEAD, without touching its siblings.
    /// Used by the lookup slow path to avoid listing the whole parent dir
    /// when only one file is needed. The parent's `children_loaded` stays
    /// `false` so a later `readdir` still triggers a full listing.
    async fn insert_file_from_head(
        &self,
        directory: &DirectoryPath,
        name: &str,
        full_path: &str,
        head: crate::hub_api::HeadFileInfo,
    ) -> DirectoryReadResult<VirtualFsAttr> {
        let size = head.size.unwrap_or(0);
        let mtime = head
            .last_modified
            .as_deref()
            .map(crate::hub_api::mtime_from_http_date)
            .unwrap_or_else(|| self.hub_client.default_mtime());

        let _namespace = self.overlay_read_guard().await;
        let mut inodes = self.inode_table.write().expect("inodes poisoned");
        directory.current(&inodes)?;
        let parent = directory.ino;
        if let Some(existing) = inodes.lookup_child(parent, name) {
            // A concurrent HEAD lookup may have just inserted the same file —
            // return its attr instead of redoing the work.
            if existing.kind == InodeKind::File || (self.overlay() && existing.is_dirty()) {
                return Ok(self.make_vfs_attr(existing));
            }
            // The cached entry is a directory but HEAD just confirmed the
            // remote path is a file: the dir was replaced. Evict the stale
            // subtree, unless dirty/open descendants would be lost — in that
            // case keep serving the stale dir (the next sweep / explicit
            // close will eventually clear the way).
            let stale_ino = existing.inode;
            if inodes.has_dirty_or_open_descendants(stale_ino) {
                return Ok(self.make_vfs_attr(existing));
            }
            inodes.remove(stale_ino);
        }
        let ino = inodes.insert(
            parent,
            name.to_string(),
            full_path.to_string(),
            InodeKind::File,
            size,
            mtime,
            head.xet_hash,
            self.file_mode,
            self.uid,
            self.gid,
        );
        if let Some(etag) = head.etag
            && let Some(entry) = inodes.get_mut(ino)
        {
            entry.etag = Some(etag);
        }
        match inodes.get(ino) {
            Some(entry) => Ok(self.make_vfs_attr(entry)),
            None => Err(libc::EIO.into()),
        }
    }

    /// Insert a directory inode discovered via a targeted listing, without
    /// touching siblings. Mirrors `insert_file_from_head` for the dir case.
    /// Parent's `children_loaded` stays as-is so a later `readdir` still
    /// triggers a full listing.
    async fn insert_dir(
        &self,
        directory: &DirectoryPath,
        name: &str,
        full_path: &str,
    ) -> DirectoryReadResult<VirtualFsAttr> {
        let _namespace = self.overlay_read_guard().await;
        let mut inodes = self.inode_table.write().expect("inodes poisoned");
        directory.current(&inodes)?;
        let parent = directory.ino;
        if let Some(existing) = inodes.lookup_child(parent, name) {
            return Ok(self.make_vfs_attr(existing));
        }
        let ino = inodes.insert(
            parent,
            name.to_string(),
            full_path.to_string(),
            InodeKind::Directory,
            0,
            self.hub_client.default_mtime(),
            None,
            self.dir_mode,
            self.uid,
            self.gid,
        );
        match inodes.get(ino) {
            Some(entry) => Ok(self.make_vfs_attr(entry)),
            None => Err(libc::EIO.into()),
        }
    }

    pub fn default_uid(&self) -> u32 {
        self.uid
    }

    pub fn default_gid(&self) -> u32 {
        self.gid
    }

    /// Schedule a debounced flush for a dirty inode.
    /// Used by NFS (which has no close/flush RPC) to ensure writes
    /// eventually get committed to the Hub.
    pub fn schedule_flush(&self, ino: u64) {
        if let Some(fm) = &self.flush_manager {
            fm.enqueue(ino);
        }
    }

    /// Local changes not yet committed to the Hub, for status reporting.
    /// Only advanced-writes mounts defer uploads; other modes report zero.
    pub fn pending_uploads(&self) -> PendingUploads {
        let Some(fm) = &self.flush_manager else {
            return PendingUploads::default();
        };
        let (dirty_files, abandoned_deletes) = {
            let table = self.inode_table.read().expect("inodes poisoned");
            (table.dirty_file_count(), table.abandoned_rename_deletes.len())
        };
        PendingUploads {
            dirty_files,
            pending_deletes: fm.pending_delete_count() + abandoned_deletes,
            failed_files: fm.error_count(),
        }
    }

    /// Whether `ino` has local writes that have not been committed yet.
    pub fn is_dirty(&self, ino: u64) -> bool {
        self.inode_table
            .read()
            .expect("inodes poisoned")
            .get(ino)
            .is_some_and(|e| e.is_dirty())
    }

    /// Take (and clear) the error of the last failed background flush of `ino`.
    pub fn take_flush_error(&self, ino: u64) -> Option<String> {
        self.flush_manager.as_ref().and_then(|fm| fm.check_error(ino))
    }

    /// Remote path and local staging file of every file with uncommitted
    /// writes, so a host tearing a mount down after a failed final flush can
    /// preserve the data instead of letting the staging directory be deleted.
    /// Empty in overlay mode (overlay data already lives in the user's directory).
    pub fn dirty_files(&self) -> Vec<(String, PathBuf)> {
        if self.overlay() {
            return Vec::new();
        }
        let inodes = self.inode_table.read().expect("inodes poisoned");
        inodes
            .dirty_inos()
            .into_iter()
            .filter_map(|ino| {
                let entry = inodes.get(ino)?;
                let staging = self.staging.path(ino)?;
                Some((entry.full_path.to_string(), staging))
            })
            .collect()
    }

    /// Re-enqueue every dirty inode and the queued remote deletes, e.g. to
    /// retry uploads that failed while the network was down. Returns how many
    /// changes were queued.
    pub fn requeue_dirty(&self) -> usize {
        let Some(fm) = &self.flush_manager else { return 0 };
        let (dirty, abandoned_deletes) = {
            let table = self.inode_table.read().expect("inodes poisoned");
            (table.dirty_inos(), table.abandoned_rename_deletes.len())
        };
        for ino in &dirty {
            fm.enqueue(*ino);
        }
        let deletes = fm.pending_delete_count() + abandoned_deletes;
        if deletes > 0 {
            fm.wake_deletes();
        }
        dirty.len() + deletes
    }

    /// Remote paths whose deletion was queued but not committed to the Hub
    /// (e.g. after [`shutdown`](Self::shutdown) gave up on a failing Hub).
    pub fn unfinished_deletes(&self) -> Vec<String> {
        let Some(fm) = &self.flush_manager else {
            return Vec::new();
        };
        let mut paths = fm.pending_delete_paths();
        paths.extend(
            self.inode_table
                .read()
                .expect("inodes poisoned")
                .abandoned_rename_deletes
                .iter()
                .cloned(),
        );
        paths
    }

    /// Keep the staging directory on disk when this filesystem is dropped,
    /// because it holds data that could not be uploaded or saved elsewhere.
    /// Returns its path.
    pub fn keep_staging(&self) -> Option<PathBuf> {
        self.staging.dir().map(|dir| {
            dir.keep();
            dir.root().to_path_buf()
        })
    }

    /// Enqueues the inode for background flush rather than blocking on a
    /// synchronous Hub upload. Data is already durable in the local staging
    /// file after write(); the background flush loop commits to Hub.
    ///
    /// - Streaming handles: no-op (committed synchronously on close).
    /// - Advanced-writes handles: enqueues for background flush.
    /// - Read-only / lazy handles: no-op.
    pub async fn fsync(&self, ino: u64, file_handle: u64, _pid: Option<u32>) -> VirtualFsResult<()> {
        let overlay_file = {
            let files = self.open_files.read().expect("open_files poisoned");
            match files.get(&file_handle) {
                Some(OpenFile::Streaming { .. }) => return Ok(()),
                // Overlay: sync local fd for durability, skip remote upload.
                Some(OpenFile::Local { file, kind, .. })
                    if self.overlay()
                        && !matches!(kind, LocalHandleKind::CachedRead | LocalHandleKind::FileCacheRead) =>
                {
                    Some(Arc::clone(file))
                }
                _ => None,
            }
        };
        if let Some(file) = overlay_file {
            return file.sync_all().map_err(|e| {
                error!("Overlay fsync failed for ino={}: {}", ino, e);
                libc::EIO
            });
        }
        self.schedule_flush(ino);
        Ok(())
    }

    /// The path of `ino` relative to the mount root ("" for the root).
    pub fn full_path(&self, ino: u64) -> Option<Arc<str>> {
        let inodes = self.inode_table.read().expect("inodes poisoned");
        inodes.get(ino).map(|entry| entry.full_path.clone())
    }

    pub fn getattr(&self, ino: u64) -> VirtualFsResult<VirtualFsAttr> {
        debug!("getattr: ino={}", ino);

        let inodes = self.inode_table.read().expect("inodes poisoned");
        match inodes.get(ino) {
            Some(entry) => {
                inodes.touch(ino);
                Ok(self.make_vfs_attr(entry))
            }
            None => Err(libc::ENOENT),
        }
    }

    /// Must be called after every `reply.entry()` / `reply.created()`, or
    /// the kernel and our `nlookup` will drift and a later `forget()` will
    /// underflow. Also touches for LRU so actively-looked-up inodes aren't
    /// immediately evicted.
    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn bump_nlookup(&self, ino: u64) {
        let inodes = self.inode_table.read().expect("inodes poisoned");
        inodes.bump_nlookup(ino);
        inodes.touch(ino);
    }

    /// Handle a FUSE `forget(ino, nlookup)`: drop the refcount by `nlookup`,
    /// and evict the inode if it's now safe (kernel no longer holds the
    /// dentry, no open handles, nothing dirty). Eviction keeps `InodeTable`
    /// bounded — without it the table grows for every file ever looked up.
    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn forget(&self, ino: u64, nlookup: u64) {
        debug!("forget: ino={} nlookup={}", ino, nlookup);

        // Shared lock for the hot path: dropping the refcount is an atomic op,
        // so readers (lookup/getattr/read) aren't blocked on the common case
        // where the refcount stays > 0.
        let reached_zero = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            inodes.drop_nlookup(ino, nlookup)
        };
        if !reached_zero {
            return;
        }

        // A racing open() would insert into `open_files` before calling
        // `bump_nlookup`, so checking handles here (after the refcount hit 0)
        // is safe: any concurrent lookup will re-bump the count, and any
        // concurrent read/write holds an open handle we'll see.
        if self.has_open_handles(ino) {
            // The kernel has given up the dentry but our handle keeps the
            // inode alive. Mark it so `release()` finishes the eviction
            // once the last handle closes — otherwise it would leak.
            self.inode_table
                .read()
                .expect("inodes poisoned")
                .mark_evict_pending(ino);
            return;
        }

        let evicted = {
            let mut inodes = self.inode_table.write().expect("inodes poisoned");
            inodes.evict_if_safe(ino)
        };
        if evicted {
            self.drop_staging(ino);
        }
    }

    /// Remove any on-disk staging file for `ino`. Safe to call for inodes that
    /// never had a staging file — NotFound is ignored. Keeps `StagingDir`'s
    /// byte budget accurate via `try_remove`.
    fn drop_staging(&self, ino: u64) {
        if let Some(sd) = self.staging.dir() {
            sd.try_remove(ino);
        }
    }

    pub async fn readdir(&self, ino: u64) -> VirtualFsResult<Vec<VirtualFsDirEntry>> {
        self.collect_dir_entries(ino, ToString::to_string).await
    }

    /// Inspect a current listing without materializing a directory page.
    /// The callback holds the table read lock and must not perform I/O.
    #[cfg(any(windows, test))]
    pub(crate) async fn inspect_directory<R>(
        &self,
        ino: u64,
        inspect: impl FnOnce(&InodeTable, &InodeEntry) -> R,
    ) -> VirtualFsResult<R> {
        self.ensure_children_loaded(ino).await?;
        let inodes = self.inode_table.read().expect("inodes poisoned");
        Ok(inspect(&inodes, inodes.get(ino).ok_or(libc::ENOENT)?))
    }

    /// Snapshot one directory under a single inode-table read lock, letting
    /// the caller build its own entries from the inode, shared name and
    /// attributes. NFS uses this to cache a paginated enumeration without a
    /// getattr lock hop per returned entry or an intermediate entry vector.
    #[cfg(feature = "nfs")]
    pub(crate) async fn collect_dir_entries_mapped<T>(
        &self,
        ino: u64,
        mut make: impl FnMut(usize, u64, Arc<str>, Option<VirtualFsAttr>) -> T,
    ) -> VirtualFsResult<Vec<T>> {
        debug!("readdir mapped: ino={}", ino);

        self.ensure_children_loaded(ino).await?;

        let inodes = self.inode_table.read().expect("inodes poisoned");
        let entry = inodes.get(ino).ok_or(libc::ENOENT)?;
        let mut entries = Vec::with_capacity(2 + entry.children.len());
        entries.push(make(
            0,
            ino,
            Arc::from("."),
            inodes.get(ino).map(|e| self.make_vfs_attr(e)),
        ));
        entries.push(make(
            1,
            entry.parent,
            Arc::from(".."),
            inodes.get(entry.parent).map(|e| self.make_vfs_attr(e)),
        ));
        for child_ref in &entry.children {
            if let Some(child) = inodes.get(child_ref.ino) {
                let index = entries.len();
                entries.push(make(
                    index,
                    child.inode,
                    child_ref.name.clone(),
                    Some(self.make_vfs_attr(child)),
                ));
            }
        }
        Ok(entries)
    }

    /// Full-list callers own their names. A long-lived FUSE listing can
    /// instead share the immutable names already stored in the inode table.
    pub(crate) async fn collect_dir_entries<Name: From<&'static str>>(
        &self,
        ino: u64,
        copy_name: impl Fn(&Arc<str>) -> Name,
    ) -> VirtualFsResult<Vec<DirectoryEntry<Name>>> {
        debug!("readdir: ino={}", ino);

        self.ensure_children_loaded(ino).await?;

        let inodes = self.inode_table.read().expect("inodes poisoned");
        let entry = inodes.get(ino).ok_or(libc::ENOENT)?;

        let mut entries = Vec::with_capacity(2 + entry.children.len());
        entries.push(DirectoryEntry {
            ino,
            kind: InodeKind::Directory,
            name: ".".into(),
        });
        entries.push(DirectoryEntry {
            ino: entry.parent,
            kind: InodeKind::Directory,
            name: "..".into(),
        });

        for child_ref in &entry.children {
            if let Some(child) = inodes.get(child_ref.ino) {
                entries.push(DirectoryEntry {
                    ino: child.inode,
                    kind: child.kind,
                    name: copy_name(&child_ref.name),
                });
            }
        }

        Ok(entries)
    }

    pub async fn open(&self, ino: u64, writable: bool, truncate: bool, pid: Option<u32>) -> VirtualFsResult<u64> {
        debug!(
            "open: ino={}, writable={}, truncate={}, pid={:?}",
            ino, writable, truncate, pid
        );

        if writable && self.read_only {
            return Err(libc::EROFS);
        }

        let mut file_entry = self.get_file_entry(ino)?;
        // A local pathname can be reused between the inode snapshot and open.
        // Acquire the overlay gate only for opens that need that pathname.
        let _namespace = if self.overlay() && (writable || file_entry.is_dirty) {
            let guard = self.overlay_read_guard().await;
            file_entry = self.get_file_entry(ino)?;
            guard
        } else {
            None
        };
        let staging_path = self.staging.path(ino);

        if writable && self.advanced_writes {
            // Staging file + async flush (supports random writes and seek)
            self.open_advanced_write(
                ino,
                &file_entry.full_path,
                &file_entry.xet_hash,
                file_entry.size,
                truncate,
            )
            .await
        } else if writable && truncate {
            // Simple streaming write (append-only, synchronous commit on close)
            self.open_streaming_write(ino, pid).await
        } else if writable {
            // Simple mode without O_TRUNC: random writes not supported
            Err(libc::EPERM)
        } else {
            self.open_readonly(ino, file_entry, staging_path).await
        }
    }

    /// Advanced writes: prepare a staging file and open it for read-write.
    async fn open_advanced_write(
        &self,
        ino: u64,
        full_path: &str,
        xet_hash: &str,
        size: u64,
        truncate: bool,
    ) -> VirtualFsResult<u64> {
        // Serialize staging preparation per inode (prevents concurrent download races)
        let staging_mutex = self.staging.lock(ino);
        let _staging_guard = staging_mutex.lock().await;

        // Reuse the staging file when either (a) it has pending dirty writes,
        // or (b) it's a clean cache flagged as current. In both cases its
        // content is the right starting point for this open.
        let (is_dirty, staging_is_current) = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            let entry = inodes.get(ino).ok_or(libc::ENOENT)?;
            (entry.is_dirty(), entry.staging_is_current)
        };
        let local_exists = self.local_backing_exists(ino, full_path).map_err(|e| {
            error!("Failed to check local backing file for ino={}: {}", ino, e);
            libc::EIO
        })?;
        // Overlay never downloads from remote — only existing local files (or dirty drafts) are writable.
        if self.overlay() && !is_dirty && !local_exists {
            return Err(libc::EPERM);
        }

        let can_reuse_staging = !truncate && (is_dirty || staging_is_current) && local_exists;

        if !can_reuse_staging {
            // Clear the flag before touching disk so a partial failure (e.g.
            // mid-download CAS error, async cancel) never leaves the cache
            // reusable.
            if let Some(entry) = self.inode_table.write().expect("inodes poisoned").get_mut(ino) {
                entry.staging_is_current = false;
            }
            // GC accounting only matters for non-overlay (overlay files live
            // in user dir, so file_size returns 0 here on miss).
            let old_size = self.staging.dir().map(|sd| sd.file_size(ino)).unwrap_or(0);
            let needs_download = !self.overlay() && !truncate && !xet_hash.is_empty() && size > 0;
            let new_size = if needs_download {
                let staging_path = self
                    .staging
                    .path(ino)
                    .expect("staging directory required for advanced writes");
                self.xet_sessions
                    .download_to_file(xet_hash, size, &staging_path)
                    .await
                    .map_err(|e| {
                        error!("Failed to download file for write: {}", e);
                        libc::EIO
                    })?;
                size
            } else {
                self.open_local_backing_file(ino, full_path, true, true, true, true)
                    .map_err(|e| {
                        error!("Failed to create local backing file: {}", e);
                        libc::EIO
                    })?;
                0
            };
            if !self.overlay()
                && let Some(sd) = self.staging.dir()
            {
                sd.resize_bytes(old_size, new_size);
            }
            // Flag the cache as current only when the staging actually mirrors
            // the remote. Cases to exclude:
            // - truncated hashed file: empty staging, non-empty xet_hash.
            // - non-Xet file with `size > 0` and no xet_hash: File::create
            //   leaves empty staging, which does not match the remote.
            // - race with poll: `xet_hash` moved between `open()` reading the
            //   inode and here, so the downloaded hash is now stale — detected
            //   by the `entry.xet_hash == xet_hash` post-check.
            // Skip in overlay mode: there's no remote materialization concept.
            let materializes_remote = !self.overlay() && (needs_download || (xet_hash.is_empty() && size == 0));
            if materializes_remote
                && let Some(entry) = self.inode_table.write().expect("inodes poisoned").get_mut(ino)
                && entry.xet_hash.as_deref().unwrap_or("") == xet_hash
            {
                entry.staging_is_current = true;
            }
        }
        let file = self
            .open_local_backing_file(ino, full_path, true, true, false, false)
            .map_err(|e| {
                error!("Failed to open staging file: {}", e);
                libc::EIO
            })?;

        // Re-check inode still exists before committing the open
        {
            let mut inodes = self.inode_table.write().expect("inodes poisoned");
            let entry = inodes.get_mut(ino).ok_or(libc::ENOENT)?;
            self.mark_local_dirty(entry);
            if truncate {
                entry.size = 0;
                // POSIX: O_TRUNC must update mtime and ctime
                let now = SystemTime::now();
                entry.mtime = now;
                entry.ctime = now;
            }
        }

        self.install_local_handle(ino, Arc::new(file), LocalHandleKind::BackingWrite)
    }

    /// Simple streaming write: truncate existing file and set up a new streaming writer.
    async fn open_streaming_write(&self, ino: u64, pid: Option<u32>) -> VirtualFsResult<u64> {
        // Wait for any in-flight commit to complete before starting a new writer.
        self.await_pending_commit(ino).await?;

        let staging_mutex = self.staging.lock(ino);
        let _staging_guard = staging_mutex.lock().await;

        // Capture inode snapshot before mutation (for revert on commit failure).
        // When superseding an active writer, inherit ITS snapshot: the inode
        // is already dirty (xet_hash stripped by the old writer's open), so
        // snapshotting it now would make a later failed commit revert to a
        // hashless ghost state instead of the last committed one. The
        // per-inode lock held across this whole function keeps the active
        // channel stable between this lookup and the supersede below.
        let active = self.streaming_channel_for(ino);
        let snapshot = match &active {
            Some(active) => active.snapshot.clone(),
            None => {
                let inodes = self.inode_table.read().expect("inodes poisoned");
                let entry = inodes.get(ino).ok_or(libc::ENOENT)?;
                InodeSnapshot {
                    xet_hash: entry.xet_hash.clone(),
                    size: entry.size,
                    mtime: entry.mtime,
                    pending_deletes: entry.pending_deletes.clone(),
                    existed_before: true,
                }
            }
        };

        let (file_handle, channel) = self.setup_streaming_writer(pid, snapshot, 0).await?;

        // The replacement writer is ready — supersede the active writer
        // (only after setup succeeded: failing the old writer for a stillborn
        // replacement would strand its acknowledged bytes for nothing). The
        // generation bump below makes the old channel's bytes uncommittable
        // (streaming_commit skips superseded channels), so fail it loudly
        // NOW: its writes and flush must return EIO instead of acknowledging
        // bytes that would be silently discarded. Fulfilling the hook
        // unblocks any open() already waiting on the old channel's deferred
        // commit.
        if let Some(old) = active {
            *old.state.lock().expect("state poisoned") = CommitState::Failed("superseded by O_TRUNC reopen".into());
            self.fulfill_commit_hook(ino, &old, Err(libc::EIO));
        }

        {
            let mut inodes = self.inode_table.write().expect("inodes poisoned");
            if let Some(entry) = inodes.get_mut(ino) {
                entry.set_dirty();
                entry.size = 0;
                entry.xet_hash = None;
                channel
                    .dirty_generation_at_open
                    .store(entry.dirty_generation, Ordering::Relaxed);
            }
        }

        self.inode_table.read().expect("inodes poisoned").bump_open_handles(ino);
        self.open_files
            .write()
            .expect("open_files poisoned")
            .insert(file_handle, OpenFile::Streaming { ino, channel });
        Ok(file_handle)
    }

    /// Open a file for reading. Dispatches based on where the content lives.
    async fn open_readonly(&self, ino: u64, fe: FileEntry, staging_path: Option<PathBuf>) -> VirtualFsResult<u64> {
        // For dirty-staging reads, hold the per-inode staging lock across
        // both the existence check and the open so the flush-path GC can't
        // unlink the file in between (it takes the same lock in gc_one).
        let _staging_guard = if fe.is_dirty && staging_path.is_some() {
            Some(self.staging.lock(ino).lock_owned().await)
        } else {
            None
        };

        // Overlay mode: dirty file is in the overlay backing, not the staging path.
        if fe.is_dirty && self.overlay() {
            let local_exists = self.local_backing_exists(ino, &fe.full_path).map_err(|e| {
                error!("Failed to check local backing file for {}: {}", fe.full_path, e);
                libc::EIO
            })?;
            if local_exists {
                let file = self
                    .open_local_backing_file(ino, &fe.full_path, true, false, false, false)
                    .map_err(|e| {
                        error!("Failed to open local backing file {:?}: {}", fe.full_path, e);
                        libc::EIO
                    })?;
                return self.install_local_handle(ino, Arc::new(file), LocalHandleKind::BackingRead);
            }
            error!("Dirty overlay file ino={} has missing local backing file", ino);
            return Err(libc::EIO);
        }

        // If the dirty snapshot pointed at a now-missing staging file, the
        // flush-path GC may have raced before we took the lock above: the
        // inode was flushed clean and its staging reclaimed between the
        // snapshot and here. Re-read the entry so we dispatch on current
        // state instead of returning EIO.
        let fe = match (fe.is_dirty, &staging_path) {
            (true, Some(p)) if !p.exists() => self.get_file_entry(ino)?,
            _ => fe,
        };
        match (fe.is_dirty, &staging_path) {
            // Advanced write in progress — read from local staging file.
            (true, Some(path)) if path.exists() => self.open_local_readonly(ino, path, LocalHandleKind::BackingRead),

            // Dirty file but staging file is missing — should not happen.
            (true, Some(_)) => {
                error!("Dirty file ino={} has missing staging file", ino);
                Err(libc::EIO)
            }

            // Dirty without staging path — committed since the snapshot read.
            // Re-fetch entry and dispatch on the now-clean state.
            (true, None) => {
                let fe = self.get_file_entry(ino)?;
                if !fe.xet_hash.is_empty() {
                    return self.open_lazy(ino, fe.xet_hash, fe.size);
                }
                self.open_lazy(ino, String::new(), 0)
            }

            // Remote xet-backed file — try the whole-file cache first, then
            // fall back to lazy CAS range reads.
            _ if !fe.xet_hash.is_empty() => {
                if let Some(fc) = &self.file_cache {
                    if let Some(file) = fc.try_open(&fe.xet_hash).await {
                        return self.install_local_handle(ino, file, LocalHandleKind::FileCacheRead);
                    }
                    self.spawn_populate_file_cache(fe.xet_hash.clone(), fe.size);
                }
                self.open_lazy(ino, fe.xet_hash, fe.size)
            }

            // Non-Xet file — HTTP download to staging cache.
            //
            // TODO(staging-gc): http_<hash> files are not counted in
            // StagingDir::bytes_used and not picked up by try_remove(ino), so
            // a repo with large non-Xet files can exceed --max-staging-size
            // without the GC noticing. Either resize_bytes() after download +
            // index http_* paths in StagingCoordinator, or document that the
            // budget covers writes only.
            _ if fe.size > 0 => {
                let staging = self.staging.dir().ok_or_else(|| {
                    error!("No staging dir for HTTP download of ino={}", ino);
                    libc::EIO
                })?;
                let path_hash = {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    self.hub_client.source().to_string().hash(&mut h);
                    fe.full_path.hash(&mut h);
                    h.finish()
                };
                let dest = staging.root().join(format!("http_{:x}", path_hash));
                {
                    let lock = self.staging.lock(ino);
                    let _guard = lock.lock().await;
                    // download_file_http uses ETag-based conditional requests,
                    // so this is cheap when the cached file is still valid (304).
                    self.hub_client
                        .download_file_http(&fe.full_path, &dest)
                        .await
                        .map_err(|e| {
                            error!("HTTP download failed for {}: {}", fe.full_path, e);
                            libc::EIO
                        })?;
                }
                self.open_local_readonly(ino, &dest, LocalHandleKind::CachedRead)
            }

            // Empty file (size=0, no hash).
            _ => self.open_lazy(ino, String::new(), 0),
        }
    }

    /// Allocate a lazy file handle that fetches remote data on demand.
    fn open_lazy(&self, ino: u64, xet_hash: String, size: u64) -> VirtualFsResult<u64> {
        let reader = RemoteReader::new(
            xet_hash,
            size,
            self.xet_sessions.clone(),
            self.read_fetch_timeout,
            self.direct_io,
            self.read_ahead_budget.clone(),
            self.file_cache.as_ref().filter(|fc| fc.fits(size)).cloned(),
        );
        let file_handle = self.alloc_file_handle();
        self.inode_table.read().expect("inodes poisoned").bump_open_handles(ino);
        self.open_files
            .write()
            .expect("open_files poisoned")
            .insert(file_handle, OpenFile::Lazy { ino, reader });
        Ok(file_handle)
    }

    /// Keep a handle reference alive across concurrent release, but never
    /// hold the open-files lock during I/O.
    fn read_target(&self, file_handle: u64) -> VirtualFsResult<ReadTarget> {
        let files = self.open_files.read().expect("open_files poisoned");
        match files.get(&file_handle) {
            Some(OpenFile::Local { file, kind, .. }) => Ok(ReadTarget::LocalFd(
                file.clone(),
                *kind == LocalHandleKind::FileCacheRead,
            )),
            Some(OpenFile::Lazy { reader, .. }) => Ok(ReadTarget::Remote(reader.clone())),
            Some(OpenFile::Streaming { .. }) | None => Err(libc::EBADF),
        }
    }

    fn read_local(&self, file: &File, from_cache: bool, offset: u64, out: &mut [u8]) -> VirtualFsResult<(usize, bool)> {
        let n = read_at(file, out, offset).map_err(|e| crate::error::io_errno(&e))?;
        if from_cache && let Some(fc) = &self.file_cache {
            fc.stats.served(n as u64);
        }
        Ok((n, n < out.len()))
    }

    /// Read data from an open file. Returns (data, eof).
    pub async fn read(&self, file_handle: u64, offset: u64, size: u32) -> VirtualFsResult<(Bytes, bool)> {
        debug!("read: fh={}, offset={}, size={}", file_handle, offset, size);
        match self.read_target(file_handle)? {
            ReadTarget::LocalFd(file, cached) => {
                let mut buf = BytesMut::zeroed(size as usize);
                let (n, eof) = self.read_local(&file, cached, offset, &mut buf)?;
                buf.truncate(n);
                Ok((buf.freeze(), eof))
            }
            ReadTarget::Remote(reader) => reader.read(offset, size).await,
        }
    }

    /// WinFsp already owns a destination buffer. Read local files directly
    /// into it; remote reads still use the shared block and read-ahead path.
    #[cfg(any(windows, test))]
    pub(crate) async fn read_into(
        &self,
        file_handle: u64,
        offset: u64,
        out: &mut [u8],
    ) -> VirtualFsResult<(usize, bool)> {
        debug!("read: fh={}, offset={}, size={}", file_handle, offset, out.len());
        match self.read_target(file_handle)? {
            ReadTarget::LocalFd(file, cached) => self.read_local(&file, cached, offset, out),
            ReadTarget::Remote(reader) => {
                let size = u32::try_from(out.len()).map_err(|_| libc::EINVAL)?;
                let (data, eof) = reader.read(offset, size).await?;
                out[..data.len()].copy_from_slice(&data);
                Ok((data.len(), eof))
            }
        }
    }

    pub fn write(&self, ino: u64, file_handle: u64, offset: u64, data: &[u8]) -> VirtualFsResult<u32> {
        debug!(
            "write: ino={}, fh={}, offset={}, len={}",
            ino,
            file_handle,
            offset,
            data.len()
        );

        if self.read_only {
            return Err(libc::EROFS);
        }

        // Resolve write target: Local = staging file on disk (--advanced-writes),
        // Streaming = append-only channel to CAS (default mode).
        // Clone out of the map so we release the RwLock before doing I/O.
        enum WriteTarget {
            Local { file: Arc<File>, ino: u64 },
            Streaming { ino: u64, channel: Arc<StreamingChannel> },
        }

        let target = {
            let files = self.open_files.read().expect("open_files poisoned");
            match files.get(&file_handle) {
                Some(OpenFile::Local {
                    ino,
                    file,
                    kind: LocalHandleKind::BackingWrite,
                }) => WriteTarget::Local {
                    file: file.clone(),
                    ino: *ino,
                },
                Some(OpenFile::Streaming { ino, channel }) => WriteTarget::Streaming {
                    ino: *ino,
                    channel: channel.clone(),
                },
                // Read-only handle, lazy handle, or unknown fh
                _ => return Err(libc::EBADF),
            }
        };

        match target {
            WriteTarget::Local { file, ino: handle_ino } => match write_at(&file, data, offset) {
                Err(e) => Err(crate::error::io_errno(&e)),
                Ok(n) => {
                    let written = n as u32;
                    let new_end = offset + written as u64;
                    let mut inodes = self.inode_table.write().expect("inodes poisoned");
                    if let Some(entry) = inodes.get_mut(handle_ino) {
                        if new_end > entry.size {
                            if let Some(sd) = self.staging.dir() {
                                sd.resize_bytes(entry.size, new_end);
                            }
                            entry.size = new_end;
                        }
                        self.mark_local_dirty(entry);
                    }
                    inodes.touch(handle_ino);
                    Ok(written)
                }
            },
            WriteTarget::Streaming {
                ino: handle_ino,
                channel,
            } => {
                // Check for previous worker error
                if let Some(err) = channel.error.lock().expect("error poisoned").as_ref() {
                    return Err(err.to_errno());
                }

                // Enforce append-only: offset must match bytes written so far
                let expected = channel.bytes_written.load(Ordering::Relaxed);
                if offset != expected {
                    debug!(
                        "streaming write: non-sequential offset={} (expected {}), ino={}",
                        offset, expected, handle_ino
                    );
                    return Err(libc::EINVAL);
                }

                let len = data.len();
                // Reserve the channel slot BEFORE taking the state mutex: the
                // backpressure wait (32-slot channel, worker draining at
                // network speed) must not run while holding the lock every
                // commit path contends on. permit.send() cannot block, so the
                // state check and the enqueue below stay atomic under the
                // mutex streaming_commit() flips to Committing under: either
                // this Data lands ahead of Finish (and joins the commit), or
                // the write observes Committing/Committed and fails loudly
                // instead of being silently dropped behind Finish.
                let closed = || {
                    error!("streaming channel closed for ino={}", handle_ino);
                    libc::EIO
                };
                let permit = match channel.tx.try_reserve() {
                    Ok(permit) => permit,
                    Err(tokio::sync::mpsc::error::TrySendError::Full(())) => {
                        self.runtime.block_on(channel.tx.reserve()).map_err(|_| closed())?
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => return Err(closed()),
                };
                {
                    let state = channel.state.lock().expect("state poisoned");
                    match &*state {
                        CommitState::Writing | CommitState::Deferred => {}
                        _ => {
                            debug!("streaming write after commit rejected for ino={}", handle_ino);
                            return Err(libc::EIO);
                        }
                    }
                    permit.send(WriteMsg::Data(data.to_vec()));
                }
                channel.bytes_written.fetch_add(len as u64, Ordering::Relaxed);

                let new_size = offset + len as u64;
                let mut inodes = self.inode_table.write().expect("inodes poisoned");
                if let Some(entry) = inodes.get_mut(handle_ino) {
                    entry.size = new_size;
                }

                Ok(len as u32)
            }
        }
    }

    pub async fn flush(&self, ino: u64, file_handle: u64, pid: Option<u32>) -> VirtualFsResult<()> {
        debug!("flush: ino={}, fh={}, pid={:?}", ino, file_handle, pid);

        // Check if this is a streaming handle → synchronous upload + commit
        let streaming_channel = {
            let files = self.open_files.read().expect("open_files poisoned");
            match files.get(&file_handle) {
                Some(OpenFile::Streaming { channel, .. }) => Some(channel.clone()),
                _ => None,
            }
        };

        if let Some(channel) = streaming_channel {
            // Check for worker errors first.
            if let Some(err) = channel.error.lock().expect("error poisoned").as_ref() {
                return Err(err.to_errno());
            }

            // Check current commit state.
            {
                let state = channel.state.lock().expect("state poisoned");
                match &*state {
                    CommitState::Committed => return Ok(()),
                    CommitState::Failed(msg) => {
                        debug!("flush: already failed for ino={}: {}", ino, msg);
                        return Err(libc::EIO);
                    }
                    CommitState::Writing | CommitState::Deferred | CommitState::Committing => {}
                }
            }

            // PID-aware deferral: if the flushing process isn't the opener,
            // this is a dup'd fd (e.g. shell redirection) — defer to release().
            if let (Some(open_pid), Some(flush_pid)) = (channel.open_pid, pid)
                && !same_process(open_pid, flush_pid)
            {
                debug!(
                    "flush: deferring commit for ino={} (open_pid={}, flush_pid={})",
                    ino, open_pid, flush_pid
                );
                self.defer_commit(ino, &channel);
                return Ok(());
            }

            // Secondary gate: skip commit if no data was written (covers NFS
            // and zero-write cases like `touch`). release() will handle it.
            if channel.bytes_written.load(Ordering::Relaxed) == 0 {
                self.defer_commit(ino, &channel);
                return Ok(());
            }

            return self.commit_streaming_now(ino, &channel).await;
        }

        // Advanced writes mode: check if a previous async flush failed
        if let Some(fm) = &self.flush_manager
            && let Some(err_msg) = fm.check_error(ino)
        {
            error!("Deferred flush error for ino={}: {}", ino, err_msg);
            return Err(libc::EIO);
        }
        Ok(())
    }

    pub async fn release(&self, file_handle: u64) -> VirtualFsResult<()> {
        debug!("release: fh={}", file_handle);

        // Hand the commit over under the same lock that drops the handle: the
        // shutdown drain finds in-flight releases through pending_commits, so
        // there must be no window where a committing handle is in neither map.
        // (Already-committed closes, the common case, skip the install.)
        let removed = {
            let mut files = self.open_files.write().expect("open_files poisoned");
            let removed = files.remove(&file_handle);
            if let Some(OpenFile::Streaming { ino, channel }) = &removed
                && !channel_is_terminal(channel)
            {
                self.install_commit_hook(*ino, channel);
            }
            removed
        };

        let released_ino = match &removed {
            Some(OpenFile::Local { ino, .. })
            | Some(OpenFile::Lazy { ino, .. })
            | Some(OpenFile::Streaming { ino, .. }) => Some(*ino),
            _ => None,
        };

        let mut release_error: Option<i32> = None;

        match removed {
            Some(OpenFile::Local {
                ino,
                kind: LocalHandleKind::BackingWrite,
                ..
            }) => {
                // Advanced writes: enqueue for async flush (skip unlinked files —
                // user deleted the file, no point uploading it to remote).
                let is_unlinked = self
                    .inode_table
                    .read()
                    .expect("inodes poisoned")
                    .get(ino)
                    .is_some_and(|e| e.nlink == 0);
                if !is_unlinked && let Some(fm) = &self.flush_manager {
                    fm.enqueue(ino);
                }
            }
            Some(OpenFile::Streaming { ino, channel }) if !channel_is_terminal(&channel) => {
                // (Terminal states never regress, so the unlocked fast-path
                // check above safely skips the per-inode lock — which another
                // handle may hold across a whole commit — on the common
                // already-committed close.)
                //
                // Serialize against an in-flight flush()/link() commit: without
                // the lock, release() would observe `Committing`, re-run the
                // commit against the in-flight one, and fail with a spurious
                // EIO plus an inode revert racing the successful commit.
                let staging_mutex = self.staging.lock(ino);
                let _commit_guard = staging_mutex.lock().await;
                let needs_commit = {
                    let state = channel.state.lock().expect("state poisoned");
                    // Committing under the lock: an earlier flush()/link()
                    // commit failed mid-flight (pending_info parked) —
                    // release retries it.
                    matches!(
                        &*state,
                        CommitState::Writing | CommitState::Deferred | CommitState::Committing
                    )
                };
                if needs_commit {
                    let result = match self.streaming_commit(ino, &channel).await {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            // Retry only if CAS upload succeeded but Hub commit failed
                            // (pending_info is preserved). If the worker itself died,
                            // there's nothing to retry -- the data is gone.
                            if channel.pending_info.lock().expect("pending_info poisoned").is_some() {
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                self.streaming_commit(ino, &channel).await
                            } else {
                                Err(e)
                            }
                        }
                    };

                    match &result {
                        Ok(()) => {
                            *channel.state.lock().expect("state poisoned") = CommitState::Committed;
                        }
                        Err(e) => {
                            let is_unlinked = self
                                .inode_table
                                .read()
                                .expect("inodes poisoned")
                                .get(ino)
                                .is_none_or(|entry| entry.nlink == 0);
                            if is_unlinked {
                                debug!("streaming commit failed for unlinked ino={} (expected)", ino);
                            } else {
                                error!("DATA LOSS: streaming commit failed for ino={}: errno={}", ino, e);
                            }
                            self.revert_inode(ino, &channel.snapshot);
                            *channel.state.lock().expect("state poisoned") =
                                CommitState::Failed("commit failed".into());
                            release_error = Some(*e);
                        }
                    }

                    self.fulfill_commit_hook(ino, &channel, result);
                }
            }
            _ => {}
        }

        if let Some(ino) = released_ino {
            // Decrement the handle count only after the commit section above:
            // a release() parked on the per-inode lock behind an in-flight
            // link() commit must keep the inode "open", or a concurrent
            // unlink of the dirty file passes its open-handles guard and the
            // source AddFile then resurrects the just-removed path on the
            // Hub.
            self.inode_table.read().expect("inodes poisoned").drop_open_handles(ino);

            if !self.has_open_handles(ino) {
                self.reap_on_last_release(ino).await;
            }

            // Reclaim the per-inode lock entry once nothing else holds its
            // Arc (strong_count check inside — a held or awaited lock is
            // never removed, so serialization is preserved). Without this,
            // create-heavy streaming workloads grow the map by one entry per
            // file created for the life of the mount (unlink handles the
            // delete-heavy counterpart).
            self.staging.forget_lock_if_unused(ino);
        }

        match release_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Last close can reclaim inode-keyed staging. An unlinked overlay name
    /// may already belong to another file, so only unlink or rename may remove it.
    async fn reap_on_last_release(&self, ino: u64) {
        let (removed, is_clean) = {
            let mut inodes = self.inode_table.write().expect("inodes poisoned");
            let orphan = inodes.remove_orphan(ino);
            let evicted = inodes.take_evict_pending(ino) && inodes.evict_if_safe(ino);
            let removed = orphan || evicted;
            let is_clean = !removed && inodes.get(ino).is_some_and(|entry| !entry.is_dirty());
            (removed, is_clean)
        };
        if removed {
            self.drop_staging(ino);
        } else if is_clean && self.staging.gc_one(ino, &self.inode_table).await {
            debug!("staging GC: removed ino={} on release", ino);
        }
    }

    /// Revert an inode to its pre-write state after a failed streaming commit.
    fn revert_inode(&self, ino: u64, snapshot: &InodeSnapshot) {
        let mut inodes = self.inode_table.write().expect("inodes poisoned");
        if !snapshot.existed_before {
            // File was created in this session — remove it entirely.
            inodes.remove(ino);
            info!("Reverted ino={}: removed (was newly created)", ino);
        } else if let Some(entry) = inodes.get_mut(ino) {
            // Overwrite — restore to pre-truncate state.
            entry.xet_hash = snapshot.xet_hash.clone();
            entry.size = snapshot.size;
            entry.mtime = snapshot.mtime;
            entry.pending_deletes = snapshot.pending_deletes.clone();
            entry.dirty_generation = 0;
            info!(
                "Reverted ino={}: restored (hash={:?}, size={})",
                ino, snapshot.xet_hash, snapshot.size
            );
        }
    }

    /// Finalize a streaming write: send Finish to the worker, await CAS upload, commit to Hub.
    async fn streaming_commit(&self, ino: u64, channel: &StreamingChannel) -> Result<(), i32> {
        assert!(!self.overlay(), "overlay forces advanced_writes; streaming unreachable");

        // Unlinked files (nlink=0) must not be re-committed on close — user
        // deleted the file, uploading would resurrect it. A superseded
        // channel (a newer O_TRUNC writer bumped the dirty generation, and
        // may have committed already) must not commit either: its AddFile
        // would roll the remote back over the successor's bytes. Both checks
        // run under the per-inode staging lock held by every commit driver,
        // so they cannot go stale before the Hub call.
        let skip_commit = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            match inodes.get(ino) {
                Some(entry) => entry.nlink == 0 || !channel.owns_generation(entry.dirty_generation),
                None => true,
            }
        };
        if skip_commit {
            debug!("streaming_commit: skipping unlinked or superseded ino={}", ino);
            return Ok(());
        }

        // Flip to Committing under the state mutex BEFORE enqueueing Finish:
        // write() enqueues Data under the same mutex, so a racing write either
        // lands ahead of Finish or observes Committing and is rejected instead
        // of being silently dropped behind Finish.
        {
            let mut state = channel.state.lock().expect("state poisoned");
            if matches!(&*state, CommitState::Writing | CommitState::Deferred) {
                *state = CommitState::Committing;
            }
        }

        let file_info = {
            let pending = channel.pending_info.lock().expect("pending_info poisoned").take();
            if let Some(info) = pending {
                info
            } else {
                let (result_tx, result_rx) = tokio::sync::oneshot::channel();
                if channel.tx.send(WriteMsg::Finish(result_tx)).await.is_err() {
                    // Channel closed: only treat as success if already committed.
                    // If the worker died from an error, this is a real failure.
                    let already_committed =
                        matches!(&*channel.state.lock().expect("state poisoned"), CommitState::Committed);
                    if already_committed {
                        debug!("streaming_commit: channel closed but already committed for ino={}", ino);
                        return Ok(());
                    }
                    error!("streaming_commit: channel closed with no prior commit for ino={}", ino);
                    return Err(libc::EIO);
                }
                match result_rx.await {
                    Ok(Ok(info)) => info,
                    Ok(Err(e)) => {
                        error!("Streaming upload failed for ino={}: {}", ino, e);
                        return Err(e.to_errno());
                    }
                    Err(_) => {
                        error!("Streaming worker dropped for ino={}", ino);
                        return Err(libc::EIO);
                    }
                }
            }
        };

        // Commit to Hub
        let (full_path, pending_deletes) = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            let entry = inodes.get(ino).ok_or(libc::ENOENT)?;
            (entry.full_path.to_string(), entry.pending_deletes.clone())
        };

        let mtime_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let mut ops: Vec<BatchOp> = vec![BatchOp::AddFile {
            path: full_path.clone(),
            xet_hash: file_info.hash().to_string(),
            mtime: mtime_ms,
            content_type: None,
        }];
        for old_path in &pending_deletes {
            ops.push(BatchOp::DeleteFile { path: old_path.clone() });
        }

        if let Err(e) = self.hub_client.batch_operations(&ops).await {
            error!("Failed to commit file {}: {}", full_path, e);
            // CAS upload succeeded — preserve file_info for retry in release()
            *channel.pending_info.lock().expect("pending_info poisoned") = Some(file_info);
            return Err(e.to_errno());
        }

        let mut inodes = self.inode_table.write().expect("inodes poisoned");
        if let Some(entry) = inodes.get_mut(ino) {
            entry.apply_commit(
                file_info.hash(),
                file_info.file_size().expect("upload returned XetFileInfo without size"),
                channel.dirty_generation_at_open.load(Ordering::Relaxed),
            );
        }

        debug!(
            "Committed file: {} (hash={}, size={})",
            full_path,
            file_info.hash(),
            file_info.file_size().expect("upload returned XetFileInfo without size"),
        );

        // Transition to Committed while still holding the commit lock, so a
        // waiting concurrent caller observes it. Callers re-set it after we
        // return (harmless) — they cannot do it under the lock.
        *channel.state.lock().expect("state poisoned") = CommitState::Committed;

        Ok(())
    }

    fn register_created_local_file(
        &self,
        inodes: &InodeTable,
        ino: u64,
        file: File,
    ) -> VirtualFsResult<(VirtualFsAttr, u64)> {
        let attr = self.make_vfs_attr(inodes.get(ino).ok_or(libc::ENOENT)?);
        let fh = self.alloc_file_handle();
        inodes.bump_open_handles(ino);
        self.open_files.write().expect("open_files poisoned").insert(
            fh,
            OpenFile::Local {
                ino,
                file: Arc::new(file),
                kind: LocalHandleKind::BackingWrite,
            },
        );
        Ok((attr, fh))
    }

    pub async fn create(
        &self,
        parent: u64,
        name: &str,
        mode: u16,
        caller_uid: u32,
        caller_gid: u32,
        pid: Option<u32>,
    ) -> VirtualFsResult<(VirtualFsAttr, u64)> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        if self.filter_os_files && is_os_junk(name) {
            debug!("create: rejecting OS junk file: {}", name);
            return Err(libc::EACCES);
        }

        debug!("create: parent={}, name={}", parent, name);

        // Fetch remote children so we can detect name collisions (also validates parent)
        self.ensure_children_loaded(parent).await?;

        let name = name.to_owned();
        let (created, namespace) = self
            .change_namespace(move |vfs| vfs.create_entry(parent, name, InodeKind::File, mode, caller_uid, caller_gid))
            .await?;
        let ino = created.ino;
        if let Some(file) = created.overlay_file {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            return self.register_created_local_file(&inodes, ino, file);
        }
        drop(namespace);
        let full_path = created.path;
        let dirty_gen = created.dirty_generation;
        if self.advanced_writes {
            // Non-overlay staging files are keyed by inode and may be opened outside the namespace lock.
            match self.open_local_backing_file(ino, &full_path, true, true, true, true) {
                Ok(file) => {
                    let inodes = self.inode_table.read().expect("inodes poisoned");
                    self.register_created_local_file(&inodes, ino, file)
                }
                Err(e) => {
                    error!("Failed to create staging file: {}", e);
                    self.inode_table.write().expect("inodes poisoned").remove(ino);
                    Err(libc::EIO)
                }
            }
        } else {
            // Simple mode: streaming writer with channel-based decoupling.
            let snapshot = InodeSnapshot {
                xet_hash: None,
                size: 0,
                mtime: SystemTime::now(),
                pending_deletes: Vec::new(),
                existed_before: false,
            };
            let (file_handle, channel) = match self.setup_streaming_writer(pid, snapshot, dirty_gen).await {
                Ok(r) => r,
                Err(e) => {
                    self.inode_table.write().expect("inodes poisoned").remove(ino);
                    return Err(e);
                }
            };

            let inodes = self.inode_table.read().expect("inodes poisoned");
            inodes.bump_open_handles(ino);
            self.open_files
                .write()
                .expect("open_files poisoned")
                .insert(file_handle, OpenFile::Streaming { ino, channel });

            let attr = self.make_vfs_attr(inodes.get(ino).ok_or(libc::ENOENT)?);
            Ok((attr, file_handle))
        }
    }

    pub async fn mkdir(
        &self,
        parent: u64,
        name: &str,
        mode: u16,
        caller_uid: u32,
        caller_gid: u32,
    ) -> VirtualFsResult<VirtualFsAttr> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        if self.filter_os_files && is_os_junk(name) {
            debug!("mkdir: rejecting OS junk directory: {}", name);
            return Err(libc::EACCES);
        }

        debug!("mkdir: parent={}, name={}", parent, name);

        // Fetch remote children so we can detect name collisions (also validates parent)
        self.ensure_children_loaded(parent).await?;

        let name = name.to_owned();
        let (created, _namespace) = self
            .change_namespace(move |vfs| {
                vfs.create_entry(parent, name, InodeKind::Directory, mode, caller_uid, caller_gid)
            })
            .await?;
        self.getattr(created.ino)
    }

    /// Phase-1a source read for `link()`: `Ok(None)` means the source exists
    /// but has no committed hash yet (dirty, or created and never flushed).
    fn link_source(&self, ino: u64) -> VirtualFsResult<Option<LinkSource>> {
        let inodes = self.inode_table.read().expect("inodes poisoned");
        let source = inodes.get(ino).ok_or(libc::ENOENT)?;
        if source.kind != InodeKind::File {
            return Err(libc::EPERM);
        }
        if source.is_dirty() {
            return Ok(None);
        }
        let Some(hash) = source.xet_hash.as_ref().filter(|hash| !hash.is_empty()).cloned() else {
            return Ok(None);
        };
        Ok(Some(LinkSource {
            path: source.full_path.clone(),
            xet_hash: hash,
            size: source.size,
            mode: source.mode,
            uid: source.uid,
            gid: source.gid,
        }))
    }

    /// Find the open streaming channel that owns `ino`'s current dirty bytes:
    /// non-terminal state, and `dirty_generation_at_open` matching the
    /// inode's current dirty generation (the same token streaming_commit
    /// uses for clear_dirty_if). Multiple streaming handles can coexist on
    /// one inode (a flushed-but-still-open handle plus a newer O_TRUNC
    /// writer), and HashMap iteration order is arbitrary — a stale channel
    /// must not shadow the active writer. The state filter matters because
    /// generations are reused: a successful commit resets the inode's
    /// generation to 0, so a committed-but-open generation-1 channel and the
    /// next O_TRUNC writer would both match generation 1.
    fn streaming_channel_for(&self, ino: u64) -> Option<Arc<StreamingChannel>> {
        let current_generation = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            inodes.get(ino)?.dirty_generation
        };
        let files = self.open_files.read().expect("open_files poisoned");
        files.values().find_map(|open| match open {
            OpenFile::Streaming { ino: open_ino, channel }
                if *open_ino == ino
                    && channel.owns_generation(current_generation)
                    && !matches!(
                        &*channel.state.lock().expect("state poisoned"),
                        CommitState::Committed | CommitState::Failed(_)
                    ) =>
            {
                Some(Arc::clone(channel))
            }
            _ => None,
        })
    }

    /// Defer a streaming channel's commit to release(): install the hook so
    /// concurrent open() can wait on the outcome, then demote the state.
    /// Only a channel still in `Writing` is demoted: overwriting `Committing`
    /// would reopen the lost-write race the state exists to close (a write()
    /// could pass the Writing|Deferred gate and enqueue bytes behind an
    /// in-flight Finish), and Committed/Failed are terminal.
    ///
    /// Deferral runs without the per-inode staging lock, so an O_TRUNC
    /// supersede can flip the channel to Failed between flush()'s state check
    /// and this call; install_commit_hook fulfills the hook on the spot in
    /// that case.
    fn defer_commit(&self, ino: u64, channel: &StreamingChannel) {
        self.install_commit_hook(ino, channel);
        let mut state = channel.state.lock().expect("state poisoned");
        if matches!(&*state, CommitState::Writing) {
            *state = CommitState::Deferred;
        }
    }

    /// Terminal streaming-commit sequence, shared by `flush()` and `link()`:
    /// per-inode lock → error check → state check → install hook → commit →
    /// mark Committed → fulfill hook. On error the hook stays active and
    /// pending_info is preserved so release() retries and publishes the final
    /// outcome; concurrent open(O_TRUNC) waits on the hook instead of racing
    /// the retry. The per-inode staging lock serializes every streaming
    /// commit driver (flush/link/release) plus writer creation and unlink:
    /// without it, a release() racing a link()-initiated commit would observe
    /// `Committing`, re-run the commit against the in-flight one, and fail
    /// with a spurious EIO (plus an inode revert racing the successful
    /// commit).
    async fn commit_streaming_now(&self, ino: u64, channel: &Arc<StreamingChannel>) -> VirtualFsResult<()> {
        let staging_mutex = self.staging.lock(ino);
        let _commit_guard = staging_mutex.lock().await;
        if let Some(err) = channel.error.lock().expect("error poisoned").as_ref() {
            return Err(err.to_errno());
        }
        {
            let state = channel.state.lock().expect("state poisoned");
            match &*state {
                CommitState::Committed => return Ok(()),
                CommitState::Failed(msg) => {
                    debug!("streaming commit already failed for ino={}: {}", ino, msg);
                    return Err(libc::EIO);
                }
                CommitState::Writing | CommitState::Deferred | CommitState::Committing => {}
            }
        }
        // Install hook before commit so concurrent open() can wait on us.
        self.install_commit_hook(ino, channel);
        self.streaming_commit(ino, channel).await?;
        *channel.state.lock().expect("state poisoned") = CommitState::Committed;
        self.fulfill_commit_hook(ino, channel, Ok(()));
        Ok(())
    }

    /// Hard-link `ino` at `newparent/newname` as a server-side copy: a new Hub
    /// file entry referencing the source's xet hash, so no bytes move through
    /// CAS. The alias gets its own inode (writes to one path never affect the
    /// other), which diverges from POSIX same-inode semantics but matches what
    /// link() callers like the *arr import pipelines need: an instant,
    /// storage-free copy. Re-uploading the content instead would shred its
    /// layout (dedup against the existing xorbs runs into xet-core's defrag
    /// prevention, re-storing a large share of the bytes in fragments).
    ///
    /// Sources without a committed hash (dirty, or created and never flushed)
    /// return ENOTSUP so callers fall back to a regular copy.
    pub async fn link(&self, ino: u64, newparent: u64, newname: &str) -> VirtualFsResult<VirtualFsAttr> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        // Overlay keeps writes local; committing an alias to the Hub would
        // mutate the remote behind the overlay's back.
        if self.overlay() {
            return Err(libc::ENOTSUP);
        }
        if self.filter_os_files && is_os_junk(newname) {
            debug!("link: rejecting OS junk name: {}", newname);
            return Err(libc::EACCES);
        }

        debug!("link: ino={}, newparent={}, newname={}", ino, newparent, newname);

        // Phase 1a: validate the source under a read lock, before loading the
        // destination's remote children. A rejected source (dirty or hashless,
        // the routine *arr link-then-copy fallback) must not pay for a
        // list_tree it would throw away.
        //
        // A dirty source with an open streaming handle gets one synchronous
        // commit (same sequence as flush()): object_store-based writers
        // (Lance, Delta) emulate atomic rename as write → hard_link → unlink
        // → close, so their link() arrives before the close-time commit. The
        // commit itself waits until the destination has validated — a link
        // that fails EEXIST/ENOTDIR must not leave remote mutation behind.
        let source = self.link_source(ino)?;
        let dirty_channel = if source.is_none() {
            // Dirty with no committable handle (the routine *arr
            // link-then-copy fallback): reject before paying for the
            // destination list_tree below.
            Some(self.streaming_channel_for(ino).ok_or(libc::ENOTSUP)?)
        } else {
            None
        };

        // Load remote children so the EEXIST check below also sees files that
        // exist remotely but were never looked up (also validates newparent).
        self.ensure_children_loaded(newparent).await?;

        // A server-side copy can reuse a former name while a flush is
        // deleting it. Reserve the destination atomically with validation.
        let (new_full_path, _publishing) = loop {
            let wait = {
                let mut inodes = self.inode_table.write().expect("inodes poisoned");
                let parent = inodes.get(newparent).ok_or(libc::ENOENT)?;
                if parent.kind != InodeKind::Directory {
                    return Err(libc::ENOTDIR);
                }
                let path = inode::child_path(&parent.full_path, newname);
                if inodes.lookup_child(newparent, newname).is_some() {
                    return Err(libc::EEXIST);
                }
                if !inodes.flushing_deletes.contains(path.as_str()) {
                    let mark = self
                        .flush_manager
                        .as_ref()
                        .map(|_| NamespaceWrite::begin(&self.inode_table, &mut inodes, None, path.clone()));
                    break (path, mark);
                }
                inodes.names_changed.clone().notified_owned()
            };
            wait.await;
        };

        let source = match dirty_channel {
            Some(channel) => {
                self.commit_streaming_now(ino, &channel).await?;
                self.link_source(ino)?.ok_or(libc::ENOTSUP)?
            }
            None => source.ok_or(libc::ENOTSUP)?,
        };

        // Phase 2: commit the alias to the Hub.
        let now = SystemTime::now();
        let mtime_ms = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let ops = [BatchOp::AddFile {
            path: new_full_path.clone(),
            xet_hash: source.xet_hash.clone(),
            mtime: mtime_ms,
            content_type: None,
        }];
        if let Err(e) = self.hub_client.batch_operations(&ops).await {
            error!(
                "link: failed to commit {} as alias of {}: {}",
                new_full_path, source.path, e
            );
            return Err(e.to_errno());
        }

        self.negative_cache_remove(&new_full_path);
        // Cancel any queued remote delete for the destination path (rm b && ln a b).
        if let Some(fm) = &self.flush_manager {
            fm.cancel_delete(&new_full_path);
        }

        // Phase 3: publish the inode and retire any deferred delete now
        // satisfied by this acknowledged replacement.
        let mut inodes = self.inode_table.write().expect("inodes poisoned");
        inodes.retire_rename_delete(&new_full_path);
        if inodes.get(newparent).is_none() {
            return Err(libc::ENOENT);
        }
        // A concurrent create may have won the race since phase 1; the remote
        // add already landed, but locally the newer entry owns the name.
        // Accepted TOCTOU: in this narrow window a failed link leaves the
        // alias (and, for a dirty source, the source commit) on the Hub —
        // same trade-off as pre-existing clean-source links. Deterministic
        // validation failures (EEXIST/ENOTDIR/ENOENT in phase 1b) commit
        // nothing.
        if inodes.lookup_child(newparent, newname).is_some() {
            return Err(libc::EEXIST);
        }
        debug!("Linked {} -> {} (server-side copy)", source.path, new_full_path);
        let new_ino = inodes.insert(
            newparent,
            newname.to_string(),
            new_full_path,
            InodeKind::File,
            source.size,
            now,
            Some(source.xet_hash),
            source.mode,
            source.uid,
            source.gid,
        );
        inodes.touch_parent(newparent, now);
        inodes.touch(new_ino);

        Ok(self.make_vfs_attr(inodes.get(new_ino).ok_or(libc::EIO)?))
    }

    pub async fn unlink(&self, parent: u64, name: &str) -> VirtualFsResult<()> {
        if self.read_only {
            return Err(libc::EROFS);
        }

        debug!("unlink: parent={}, name={}", parent, name);

        self.ensure_children_loaded(parent).await?;

        // In streaming mode, serialize against in-flight streaming commits
        // AND writer creation (both hold the same per-inode staging lock)
        // before snapshotting: a commit landing between the snapshot and the
        // local removal would flip the file to committed-with-hash after
        // needs_remote_delete was computed as false, leaving the freshly
        // committed remote file undeleted — and a writer created after a
        // per-channel check would dodge a channel-scoped lock entirely.
        // Lock-then-revalidate loop: a concurrent rename can replace
        // `parent/name` with a different inode between the lookup and the
        // lock acquisition, and holding the OLD inode's lock would leave the
        // replacement unserialized. Advanced writes take the same lock
        // to exclude new snapshots and wait for an outstanding Hub commit.
        let (ino, full_path, needs_remote_delete, dirty, commit_guard) = loop {
            let (locked_ino, commit_guard) = if !self.overlay() {
                let target_ino = {
                    let inodes = self.inode_table.read().expect("inodes poisoned");
                    match inodes.lookup_child(parent, name) {
                        Some(entry) if entry.kind != InodeKind::Directory => entry.inode,
                        Some(_) => return Err(libc::EISDIR),
                        None => return Err(libc::ENOENT),
                    }
                };
                let staging_mutex = self.staging.lock(target_ino);
                let guard = staging_mutex.lock_owned().await;
                let wait = self.flush_manager.as_ref().and_then(|_| {
                    let table = self.inode_table.read().expect("inodes poisoned");
                    table
                        .flushing
                        .contains(&target_ino)
                        .then(|| table.names_changed.clone().notified_owned())
                });
                if let Some(wait) = wait {
                    drop(guard);
                    wait.await;
                    continue;
                }
                (Some(target_ino), Some(guard))
            } else {
                (None, None)
            };

            let inodes = self.inode_table.read().expect("inodes poisoned");
            let entry = match inodes.lookup_child(parent, name) {
                Some(entry) if entry.kind != InodeKind::Directory => entry,
                Some(_) => return Err(libc::EISDIR),
                None => return Err(libc::ENOENT),
            };
            // The name changed owners while we were acquiring the lock —
            // release it (scope end) and re-serialize on the new inode.
            if let Some(locked_ino) = locked_ino
                && entry.inode != locked_ino
            {
                continue;
            }
            // Overlay: cannot delete clean remote entries (no whiteout support).
            // Deleting dirty (local) entries is allowed; remote reappears on remount.
            if self.is_overlay_immutable(entry) {
                return Err(libc::EPERM);
            }
            // Remote delete only when last link is removed and file exists on the hub.
            // Skipped in overlay mode (writes never propagate to remote).
            let remote_present = if self.flush_manager.is_some() {
                entry.has_remote_file()
            } else {
                entry.xet_hash.is_some()
            };
            let needs_remote = !self.overlay() && remote_present && entry.nlink <= 1;
            break (
                entry.inode,
                entry.full_path.to_string(),
                needs_remote,
                entry.is_dirty(),
                commit_guard,
            );
        };

        // In streaming mode, block unlink while the file has open handles AND
        // uncommitted changes: deleting out from under an editor mid-rewrite
        // (vim can't rewrite in place in streaming mode and may fall back to
        // unlink + recreate) would silently lose the un-committed bytes. Same
        // approach as mountpoint-s3.
        //
        // Clean inodes get POSIX unlink-while-open semantics instead: the
        // entry goes away now and open handles keep reading via the committed
        // hash / staging file until release() reaps the orphan. This is what
        // object_store-based writers (Lance, Delta) rely on for staging
        // cleanup and recursive dataset deletes.
        if !self.advanced_writes && dirty && self.has_open_handles(ino) {
            debug!(
                "unlink: blocked for ino={} (dirty with open handles in streaming mode)",
                ino
            );
            return Err(libc::EPERM);
        }

        // Advanced writes: queue delete for batched flush in the flush_loop.
        // Simple mode: delete synchronously (one HTTP call per unlink).
        if needs_remote_delete {
            if let Some(fm) = &self.flush_manager {
                fm.enqueue_delete(full_path.clone());
            } else if let Err(e) = self
                .hub_client
                .batch_operations(&[BatchOp::DeleteFile {
                    path: full_path.clone(),
                }])
                .await
            {
                error!("Remote delete failed for {}: {}", full_path, e);
                return Err(e.to_errno());
            }
        }

        // Remote succeeded (or no remote needed) — now unlink locally.
        // unlink_one decrements nlink; the inode stays in the table with nlink=0
        // so open file handles can still fstat() it.
        let name = name.to_owned();
        let path = full_path.clone();
        let (inode_fully_removed, namespace) = self
            .change_namespace(move |vfs| {
                let mut inodes = vfs.inode_table.write().expect("inodes poisoned");
                let entry = inodes.lookup_child(parent, &name).ok_or(libc::ENOENT)?;
                if entry.inode != ino || entry.full_path.as_ref() != path {
                    return Err(libc::ENOENT);
                }
                if let Some(overlay) = &vfs.overlay_mount {
                    if vfs.is_overlay_immutable(entry) {
                        return Err(libc::EPERM);
                    }
                    (inodes, ()) = vfs.overlay_io(inodes, &[parent], || {
                        namespace::allow_missing(overlay.backing.remove_file(&path))
                    })?;
                }
                let last_link = inodes.unlink_one(parent, &name).is_some_and(|(last, _)| last);
                if last_link
                    && let Some(fm) = &vfs.flush_manager
                    && inodes.abandon_rename_deletes(ino)
                {
                    fm.wake_deletes();
                }
                inodes.touch_parent(parent, SystemTime::now());
                // Open descriptors keep their orphan until release().
                let removed = last_link && !inodes.has_open_handles(ino) && inodes.remove_orphan(ino);
                drop(inodes);
                vfs.negative_cache_insert(path);
                Ok(removed)
            })
            .await?;
        drop(namespace);

        // The commit/creation serialization is complete (remote delete and
        // local unlink both done); release the per-inode lock before
        // drop_locked re-acquires it below, then evict the lock-map entry if
        // unused — mass deletes (Lance drop_table) would otherwise grow the
        // map by one entry per deleted file for the life of the mount.
        if commit_guard.is_some() {
            drop(commit_guard);
            self.staging.forget_lock_if_unused(ino);
        }

        // Clean up staging file only when the inode is actually gone. With an
        // open fd, drop_staging waits until release() so writes through the
        // surviving fd can still update bytes_used coherently.
        if inode_fully_removed {
            self.staging.drop_locked(ino).await;
        }

        debug!("Deleted file: {}", full_path);
        Ok(())
    }

    pub async fn symlink(
        &self,
        parent: u64,
        name: &str,
        target: &str,
        mode: u16,
        caller_uid: u32,
        caller_gid: u32,
    ) -> VirtualFsResult<VirtualFsAttr> {
        if self.read_only {
            return Err(libc::EROFS);
        }

        debug!("symlink: parent={}, name={}, target={}", parent, name, target);

        self.ensure_children_loaded(parent).await?;

        let _namespace = self.overlay_read_guard().await;
        let now = SystemTime::now();
        let (ino, full_path) = {
            let mut inodes = self.inode_table.write().expect("inodes poisoned");
            let parent_entry = match inodes.get(parent) {
                Some(e) if e.kind == InodeKind::Directory => e,
                Some(_) => return Err(libc::ENOTDIR),
                None => return Err(libc::ENOENT),
            };
            let full_path = inode::child_path(&parent_entry.full_path, name);
            if inodes.lookup_child(parent, name).is_some() {
                return Err(libc::EEXIST);
            }
            let ino = inodes.insert(
                parent,
                name.to_string(),
                full_path.clone(),
                InodeKind::Symlink,
                target.len() as u64,
                now,
                None,
                mode,
                caller_uid,
                caller_gid,
            );
            if let Some(entry) = inodes.get_mut(ino) {
                entry.symlink_target = Some(target.to_string());
            }
            inodes.touch_parent(parent, now);
            (ino, full_path)
        };

        self.negative_cache_remove(&full_path);
        let inodes = self.inode_table.read().expect("inodes poisoned");
        Ok(self.make_vfs_attr(inodes.get(ino).ok_or(libc::ENOENT)?))
    }

    pub fn readlink(&self, ino: u64) -> VirtualFsResult<String> {
        let inodes = self.inode_table.read().expect("inodes poisoned");
        match inodes.get(ino) {
            Some(entry) if entry.kind == InodeKind::Symlink => entry.symlink_target.clone().ok_or(libc::EINVAL),
            Some(_) => Err(libc::EINVAL),
            None => Err(libc::ENOENT),
        }
    }

    pub async fn rmdir(&self, parent: u64, name: &str) -> VirtualFsResult<()> {
        if self.read_only {
            return Err(libc::EROFS);
        }

        debug!("rmdir: parent={}, name={}", parent, name);

        // Flush any queued remote deletes (e.g. from rm -rf that unlinked
        // files before calling rmdir on the now-empty directory).
        if let Some(fm) = &self.flush_manager {
            fm.flush_deletes().await;
        }

        self.ensure_children_loaded(parent).await?;

        let (ino, full_path) = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            match inodes.lookup_child(parent, name) {
                Some(entry) if entry.kind == InodeKind::Directory => {
                    // Overlay: cannot remove clean remote directories.
                    if self.is_overlay_immutable(entry) {
                        return Err(libc::EPERM);
                    }
                    if !entry.children.is_empty() {
                        return Err(libc::ENOTEMPTY);
                    }
                    (entry.inode, entry.full_path.to_string())
                }
                Some(_) => return Err(libc::ENOTDIR),
                None => return Err(libc::ENOENT),
            }
        };

        // Load remote children so we don't miss any before the emptiness check
        self.ensure_children_loaded(ino).await?;

        let name = name.to_owned();
        self.change_namespace(move |vfs| {
            let mut inodes = vfs.inode_table.write().expect("inodes poisoned");
            let entry = inodes.lookup_child(parent, &name).ok_or(libc::ENOENT)?;
            if entry.inode != ino || entry.full_path.as_ref() != full_path {
                return Err(libc::ENOENT);
            }
            if !entry.children.is_empty() {
                return Err(libc::ENOTEMPTY);
            }
            if let Some(overlay) = &vfs.overlay_mount {
                if vfs.is_overlay_immutable(entry) {
                    return Err(libc::EPERM);
                }
                (inodes, ()) = vfs.overlay_io(inodes, &[parent, ino], || {
                    namespace::allow_missing(overlay.backing.remove_dir(&full_path))
                })?;
            }
            inodes.remove(ino);
            inodes.touch_parent(parent, SystemTime::now());
            drop(inodes);
            vfs.negative_cache_insert(full_path);
            Ok(())
        })
        .await?;
        Ok(())
    }

    pub async fn rename(
        &self,
        parent: u64,
        name: &str,
        newparent: u64,
        newname: &str,
        no_replace: bool,
    ) -> VirtualFsResult<()> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        if self.filter_os_files && is_os_junk(newname) {
            debug!("rename: rejecting rename to OS junk name: {}", newname);
            return Err(libc::EACCES);
        }

        debug!(
            "rename: parent={}, name={}, newparent={}, newname={}",
            parent, name, newparent, newname
        );

        // Noop: renaming to same location
        if parent == newparent && name == newname {
            return Ok(());
        }

        self.ensure_children_loaded(parent).await?;
        if parent != newparent {
            self.ensure_children_loaded(newparent).await?;
        }

        // Overlay: cannot rename clean remote entries (no whiteout for old path).
        if let Some(src) = self
            .inode_table
            .read()
            .expect("inodes poisoned")
            .lookup_child(parent, name)
            && self.is_overlay_immutable(src)
        {
            return Err(libc::EPERM);
        }

        // Pre-load lazy directories before the sync validate phase:
        // - Source subtree: so descendant_files is complete for remote rename ops
        // - Destination dir (if exists): so children.is_empty() check is accurate
        let (src_dir, dst_dir) = {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            let src = inodes
                .lookup_child(parent, name)
                .filter(|e| e.kind == InodeKind::Directory)
                .map(|e| e.inode);
            let dst = inodes
                .lookup_child(newparent, newname)
                .filter(|e| e.kind == InodeKind::Directory)
                .map(|e| e.inode);
            (src, dst)
        };
        if let Some(src_ino) = src_dir {
            self.ensure_subtree_loaded(src_ino).await?;
            // Overlay shadow guard: a local dir that shares its name with a
            // remote dir is dirty (set by merge_overlay_entries), so the
            // top-level immutable check above lets it through. After loading
            // the subtree we can spot remote descendants — moving them
            // locally without a remote rename would leave them dangling on
            // the new local path while the remote tree keeps the old one.
            if self.overlay()
                && self
                    .inode_table
                    .read()
                    .expect("inodes poisoned")
                    .has_clean_descendants(src_ino)
            {
                return Err(libc::EPERM);
            }
        }
        if let Some(dst_ino) = dst_dir {
            self.ensure_children_loaded(dst_ino).await?;
        }

        // Phase 1: validate and reserve both names atomically with the
        // flush snapshot. Re-read state after every wait: the Hub may have
        // committed a first upload or rejected it, or a name changed owners.
        let (info, renaming) = loop {
            let wait = {
                let mut inodes = self.inode_table.write().expect("inodes poisoned");
                let subtree = inodes
                    .lookup_child(parent, name)
                    .is_some_and(|src| src.kind == InodeKind::Directory);
                if !inodes.in_flush(parent, name, subtree) && !inodes.in_flush(newparent, newname, subtree) {
                    let info = Self::rename_validate(
                        &inodes,
                        parent,
                        name,
                        newparent,
                        newname,
                        no_replace,
                        self.flush_manager.is_some(),
                    )?;
                    let mark = NamespaceWrite::begin(
                        &self.inode_table,
                        &mut inodes,
                        Some(info.old_path.clone()),
                        info.new_full_path.clone(),
                    );
                    break (info, mark);
                }
                inodes.names_changed.clone().notified_owned()
            };
            wait.await;
        };

        // POSIX: rename(a, b) where a and b are hard links to the same inode is a no-op.
        // Check before remote sync to avoid spurious backend mutations.
        {
            let inodes = self.inode_table.read().expect("inodes poisoned");
            if inodes
                .lookup_child(newparent, newname)
                .is_some_and(|e| e.inode == info.ino)
            {
                return Ok(());
            }
        }

        // Phase 2: sync to remote (add + delete ops). Skipped in overlay mode
        // since writes never propagate beyond the local backing.
        let remote_mutated = if self.overlay() {
            false
        } else {
            self.rename_remote(&info).await?
        };
        let old_path = info.old_path.clone();

        // Phase 3: apply to local inode table under write lock.
        // If Phase 2 mutated the remote and Phase 3 fails with ENOENT (source
        // concurrently unlinked), swallow the error and let poll reconcile.
        // Destination-conflict errors (EEXIST, EISDIR, etc.) are propagated
        // since poll may not fix a dirty local inode at the destination path.
        let name = name.to_owned();
        let newname = newname.to_owned();
        let applied = self
            .change_namespace(move |vfs| {
                let _renaming = renaming;
                let replaced = vfs.rename_apply_local(info, parent, &name, newparent, &newname, no_replace)?;
                vfs.negative_cache_insert(old_path);
                Ok(replaced)
            })
            .await;
        match applied {
            Ok((replaced_staging_ino, namespace)) => {
                drop(namespace);
                if let Some(ino) = replaced_staging_ino {
                    self.staging.drop_locked(ino).await;
                }
                Ok(())
            }
            Err(libc::ENOENT) if remote_mutated => {
                warn!("rename: source gone after rename; next dir load will reconcile");
                // Invalidate parents so the next lookup re-fetches from remote
                // instead of trusting the stale children_loaded state.
                let mut inodes = self.inode_table.write().expect("inodes poisoned");
                inodes.invalidate_children(parent);
                if parent != newparent {
                    inodes.invalidate_children(newparent);
                }
                Ok(())
            }
            Err(errno) => Err(errno),
        }
    }

    /// Phase 1: validate rename and collect everything needed for phases 2+3.
    fn rename_validate(
        inodes: &InodeTable,
        parent: u64,
        name: &str,
        newparent: u64,
        newname: &str,
        no_replace: bool,
        defer_dirty: bool,
    ) -> VirtualFsResult<RenameInfo> {
        let src = inodes.lookup_child(parent, name).ok_or(libc::ENOENT)?;

        // Destination parent must exist
        let new_parent_entry = inodes.get(newparent).ok_or(libc::ENOENT)?;
        let new_full_path = inode::child_path(&new_parent_entry.full_path, newname);

        // Prevent moving a directory into its own subtree (would create a cycle)
        if src.kind == InodeKind::Directory {
            let mut ancestor = newparent;
            while ancestor != 1 {
                if ancestor == src.inode {
                    return Err(libc::EINVAL);
                }
                ancestor = match inodes.get(ancestor) {
                    Some(e) => e.parent,
                    None => break,
                };
            }
        }

        // Check destination conflicts
        if let Some(existing) = inodes.lookup_child(newparent, newname) {
            if no_replace {
                return Err(libc::EEXIST);
            }
            match (src.kind, existing.kind) {
                (InodeKind::File | InodeKind::Symlink, InodeKind::Directory) => return Err(libc::EISDIR),
                (InodeKind::Directory, InodeKind::File | InodeKind::Symlink) => return Err(libc::ENOTDIR),
                (InodeKind::Directory, InodeKind::Directory) if !existing.children.is_empty() => {
                    return Err(libc::ENOTEMPTY);
                }
                _ => {}
            }
        }

        // Clean descendants move synchronously; dirty published descendants
        // keep their old copy until the later upload commits the new name.
        let mut dirty_descendants = Vec::new();
        let descendant_files = if src.kind == InodeKind::Directory {
            let mut files = Vec::new();
            let mut stack = vec![src.inode];
            debug!(
                "rename_validate: dir ino={} children_loaded={} children_count={}",
                src.inode,
                inodes.is_children_loaded(src.inode),
                src.children.len(),
            );
            while let Some(dir_ino) = stack.pop() {
                if let Some(entry) = inodes.get(dir_ino) {
                    for child_ref in &entry.children {
                        if let Some(child) = inodes.get(child_ref.ino) {
                            debug!(
                                "rename_validate: child ino={} path={} dirty={} xet_hash={:?}",
                                child_ref.ino,
                                child.full_path,
                                child.is_dirty(),
                                child.xet_hash.as_deref()
                            );
                            match child.kind {
                                InodeKind::File if !child.is_dirty() && child.xet_hash.is_some() => {
                                    files.push((
                                        child.full_path.to_string(),
                                        child.xet_hash.clone().expect("checked is_some above"),
                                    ));
                                }
                                InodeKind::File if defer_dirty && child.is_dirty() && child.has_remote_file() => {
                                    dirty_descendants.push((child.inode, child.full_path.clone()));
                                }
                                InodeKind::Directory => stack.push(child_ref.ino),
                                _ => {}
                            }
                        }
                    }
                }
            }
            files
        } else {
            Vec::new()
        };

        let info = RenameInfo {
            ino: src.inode,
            old_path: src.full_path.to_string(),
            kind: src.kind,
            xet_hash: src.xet_hash.clone(),
            is_dirty: src.is_dirty(),
            new_full_path,
            descendant_files,
            dirty_descendants,
        };
        Ok(info)
    }

    /// Phase 2: send batch rename ops to the Hub (add new paths + delete old ones).
    /// Returns true if remote operations were actually sent, false if skipped
    /// (e.g. dirty file with no remote presence).
    async fn rename_remote(&self, info: &RenameInfo) -> VirtualFsResult<bool> {
        let mtime_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let ops: Vec<BatchOp> = if info.kind == InodeKind::File
            && !info.is_dirty
            && let Some(ref hash) = info.xet_hash
        {
            vec![
                BatchOp::AddFile {
                    path: info.new_full_path.clone(),
                    xet_hash: hash.clone(),
                    mtime: mtime_ms,
                    content_type: None,
                },
                BatchOp::DeleteFile {
                    path: info.old_path.clone(),
                },
            ]
        } else if info.kind == InodeKind::Directory && !info.descendant_files.is_empty() {
            // Hub batch API requires all adds before all deletes
            let mut ops = Vec::with_capacity(info.descendant_files.len() * 2);
            let mut deletes = Vec::with_capacity(info.descendant_files.len());
            for (child_old_path, child_hash) in &info.descendant_files {
                let suffix = child_old_path.strip_prefix(&info.old_path).unwrap_or(child_old_path);
                let child_new_path = format!("{}{}", info.new_full_path, suffix);
                ops.push(BatchOp::AddFile {
                    path: child_new_path,
                    xet_hash: child_hash.clone(),
                    mtime: mtime_ms,
                    content_type: None,
                });
                deletes.push(BatchOp::DeleteFile {
                    path: child_old_path.clone(),
                });
            }
            ops.append(&mut deletes);
            ops
        } else {
            return Ok(false);
        };

        debug!(
            "rename_remote: {} -> {} ops={}",
            info.old_path,
            info.new_full_path,
            ops.len()
        );
        if let Err(e) = self.hub_client.batch_operations(&ops).await {
            error!("Failed to rename {} -> {}: {}", info.old_path, info.new_full_path, e);
            return Err(e.to_errno());
        }
        if self.flush_manager.is_some() {
            self.inode_table
                .write()
                .expect("inodes poisoned")
                .retire_rename_deletes(&ops);
        }
        Ok(true)
    }

    /// Phase 3: apply rename to local inode table under write lock.
    /// Returns `Ok(Some(ino))` when a staging file for a replaced target needs
    /// to be dropped; the caller must do that asynchronously under the
    /// per-inode staging lock to serialize with in-flight flush uploads.
    fn rename_apply_local(
        &self,
        info: RenameInfo,
        parent: u64,
        oldname: &str,
        newparent: u64,
        newname: &str,
        no_replace: bool,
    ) -> VirtualFsResult<Option<u64>> {
        self.negative_cache_remove(&info.new_full_path);
        // Cancel any queued remote delete for the destination path (e.g. rm a && mv b a).
        // For directories, also cancel descendant deletes (e.g. rm -rf dir && mv newdir dir).
        if let Some(fm) = &self.flush_manager {
            fm.cancel_delete(&info.new_full_path);
            if info.kind == InodeKind::Directory {
                fm.cancel_delete_prefix(&format!("{}/", info.new_full_path));
            }
        }

        let mut inodes = self.inode_table.write().expect("inodes poisoned");

        // Re-validate source still exists (could have been unlinked concurrently)
        if !inodes
            .lookup_child(parent, oldname)
            .is_some_and(|entry| entry.inode == info.ino && entry.full_path.as_ref() == info.old_path)
        {
            return Err(libc::ENOENT);
        }

        // Re-check destination under write lock (a concurrent create could have
        // inserted one between phase 1 read-lock and this write-lock).
        let replace_target = if let Some(existing) = inodes.lookup_child(newparent, newname) {
            // POSIX: rename(a, b) where a and b are hard links to the same inode is a no-op
            if existing.inode == info.ino {
                return Ok(None);
            }
            if no_replace {
                return Err(libc::EEXIST);
            }
            match (info.kind, existing.kind) {
                // POSIX: non-directory cannot replace directory
                (InodeKind::File | InodeKind::Symlink, InodeKind::Directory) => return Err(libc::EISDIR),
                // POSIX: directory cannot replace non-directory
                (InodeKind::Directory, InodeKind::File | InodeKind::Symlink) => return Err(libc::ENOTDIR),
                (InodeKind::Directory, InodeKind::Directory) if !existing.children.is_empty() => {
                    return Err(libc::ENOTEMPTY);
                }
                _ => {}
            }
            Some((existing.inode, existing.kind, existing.has_remote_file()))
        } else {
            None
        };
        if let Some(overlay) = &self.overlay_mount {
            let dest_parent = inodes.get(newparent).ok_or(libc::ENOENT)?;
            if inode::child_path(&dest_parent.full_path, newname) != info.new_full_path {
                return Err(libc::ENOENT);
            }
            if info.kind == InodeKind::Directory && inodes.has_clean_descendants(info.ino) {
                return Err(libc::EPERM);
            }
            (inodes, ()) = self.overlay_io(inodes, &[parent, newparent], || {
                let backing = &overlay.backing;
                if !backing.exists(&info.old_path).map_err(|e| crate::error::io_errno(&e))? {
                    return Err(libc::EPERM);
                }
                backing
                    .create_parent_dirs(&info.new_full_path)
                    .and_then(|()| backing.rename(&info.old_path, &info.new_full_path))
                    .map_err(|e| crate::error::io_errno(&e))
            })?;
        }
        let mut replaced_staging_ino: Option<u64> = None;
        if let Some((existing_ino, existing_kind, _)) = replace_target {
            if existing_kind == InodeKind::Directory {
                // Directories can't be hard-linked, so remove() is correct
                // (remove() adjusts parent nlink for directories)
                inodes.remove(existing_ino);
            } else {
                let last_link = inodes.unlink_one(newparent, newname).is_some_and(|(last, _)| last);
                if last_link
                    && let Some(fm) = &self.flush_manager
                    && inodes.abandon_rename_deletes(existing_ino)
                {
                    fm.wake_deletes();
                }
                if !inodes.has_open_handles(existing_ino) && inodes.remove_orphan(existing_ino) {
                    replaced_staging_ino = Some(existing_ino);
                }
            }
        }

        if self.flush_manager.is_some() && info.is_dirty && info.kind == InodeKind::File {
            if inodes.get(info.ino).is_some_and(InodeEntry::has_remote_file) {
                inodes.defer_rename_delete(info.ino, info.old_path.clone());
            }
            if let Some(entry) = inodes.get_mut(info.ino) {
                entry.remote_file = if replace_target.is_some_and(|(_, _, remote)| remote) {
                    RemoteFile::Present
                } else {
                    RemoteFile::Absent
                };
            }
        }

        // A clean child already moved on the Hub, even if a local write
        // made it dirty during the rename RPC. Only defer the old copies the
        // synchronous rename did not handle.
        for (ino, old_path) in info.dirty_descendants {
            if let Some(child) = inodes.get_mut(ino)
                && Arc::ptr_eq(&child.full_path, &old_path)
            {
                child.remote_file = RemoteFile::Absent;
                inodes.defer_rename_delete(ino, old_path.to_string());
            }
        }

        // Remove old path mapping for the renamed entry
        inodes.remove_path(&info.old_path);

        inodes.move_child(info.ino, parent, oldname, newparent, newname);
        inodes.update_subtree_paths(info.ino, info.new_full_path);

        // Update parent mtime/ctime for both old and new parents (POSIX: directories modified)
        let now = SystemTime::now();
        inodes.touch_parent(parent, now);
        if parent != newparent {
            inodes.touch_parent(newparent, now);
        }
        // Update source ctime (POSIX: inode metadata changed)
        if let Some(e) = inodes.get_mut(info.ino) {
            e.ctime = now;
        }
        drop(inodes);

        Ok(replaced_staging_ino)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn setattr(
        &self,
        ino: u64,
        size: Option<u64>,
        mode: Option<u16>,
        uid: Option<u32>,
        gid: Option<u32>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
    ) -> VirtualFsResult<VirtualFsAttr> {
        debug!("setattr: ino={}, size={:?}", ino, size);

        // EROFS check blocks all changes on RO mounts
        if self.read_only {
            return Err(libc::EROFS);
        }

        let changes_metadata = mode.is_some() || uid.is_some() || gid.is_some() || atime.is_some() || mtime.is_some();
        if size.is_none() && !changes_metadata {
            return self.getattr(ino);
        }
        let _namespace = self.overlay_read_guard().await;
        let unlinked_file = self.unlinked_overlay_handle(ino, size.is_some())?;

        if let Some(new_size) = size {
            // Validate inode exists and is a file before any side effects
            let full_path = {
                let inodes = self.inode_table.read().expect("inodes poisoned");
                match inodes.get(ino) {
                    Some(e) if e.kind != InodeKind::File => return Err(libc::EISDIR),
                    Some(e) => e.full_path.clone(),
                    None => return Err(libc::ENOENT),
                }
            };

            if !self.advanced_writes {
                // Simple mode: ftruncate via setattr is silently ignored.
                // Real truncation goes through open(O_TRUNC) which is handled separately.
            } else {
                // Advanced mode: truncation is applied to the staging file on disk
                let staging_mutex = self.staging.lock(ino);
                let _staging_guard = staging_mutex.lock().await;

                let local_exists = unlinked_file.is_some()
                    || self.local_backing_exists(ino, &full_path).map_err(|e| {
                        error!("Failed to check local backing file for ino={}: {}", ino, e);
                        crate::error::io_errno(&e)
                    })?;

                if self.overlay() && !local_exists {
                    return Err(libc::EPERM);
                }

                // GC accounting (non-overlay only): snapshot staging bytes before
                // any mutation so the size delta is applied correctly at the end.
                let old_staging_size = self
                    .staging
                    .dir()
                    .filter(|_| !self.overlay())
                    .map(|sd| sd.file_size(ino))
                    .unwrap_or(0);

                if !local_exists {
                    if new_size > 0 {
                        let staging_path = self
                            .staging
                            .path(ino)
                            .expect("staging directory required for advanced writes");
                        let (xet_hash, file_size) = {
                            let inodes = self.inode_table.read().expect("inodes poisoned");
                            let entry = inodes.get(ino).ok_or(libc::ENOENT)?;
                            (entry.xet_hash.clone().unwrap_or_default(), entry.size)
                        };
                        if !xet_hash.is_empty() && file_size > 0 {
                            if let Err(e) = self
                                .xet_sessions
                                .download_to_file(&xet_hash, file_size, &staging_path)
                                .await
                            {
                                error!("Failed to download file for truncate: {}", e);
                                return Err(libc::EIO);
                            }
                        } else if let Err(e) = self.open_local_backing_file(ino, &full_path, true, true, true, true) {
                            error!("Failed to create staging file for truncate: {}", e);
                            return Err(libc::EIO);
                        }
                    } else if let Err(e) = self.open_local_backing_file(ino, &full_path, true, true, true, true) {
                        error!("Failed to create local backing file for truncate: {}", e);
                        return Err(libc::EIO);
                    }
                }

                // Apply the size change under the same write lock so write() cannot
                // race between the local truncate and inode metadata update.
                let mut inodes = self.inode_table.write().expect("inodes poisoned");
                let size_result = if let Some(file) = &unlinked_file {
                    file.set_len(new_size)
                } else if new_size == 0 {
                    self.open_local_backing_file(ino, &full_path, true, true, true, true)
                        .map(|_| ())
                } else {
                    self.open_local_backing_file(ino, &full_path, false, true, false, false)
                        .and_then(|file| file.set_len(new_size))
                };
                if let Err(e) = size_result {
                    error!("Failed to set local backing file length: {}", e);
                    return Err(libc::EIO);
                }
                if !self.overlay()
                    && let Some(sd) = self.staging.dir()
                {
                    sd.resize_bytes(old_staging_size, sd.file_size(ino));
                }
                if let Some(entry) = inodes.get_mut(ino) {
                    entry.size = new_size;
                    entry.mtime = SystemTime::now();
                    entry.ctime = entry.mtime;
                    self.mark_local_dirty(entry);
                    if new_size == 0 {
                        entry.xet_hash = None;
                    }
                }
                drop(inodes);

                // Schedule flush so the truncation is committed to CAS/bucket
                if let Some(fm) = &self.flush_manager {
                    fm.enqueue(ino);
                }
            }
        }

        // Apply metadata-only changes (mode, uid, gid, atime, mtime)
        if changes_metadata {
            if self.overlay() {
                let full_path = {
                    let inodes = self.inode_table.read().expect("inodes poisoned");
                    inodes.get(ino).ok_or(libc::ENOENT)?.full_path.clone()
                };
                // Reject any metadata-only mutation on a clean remote entry:
                // there is no local backing to record it on, and the change
                // would silently disappear at the next remote refresh.
                let local_exists = unlinked_file.is_some()
                    || self.local_backing_exists(ino, &full_path).map_err(|e| {
                        error!("Failed to check local backing file for ino={}: {}", ino, e);
                        crate::error::io_errno(&e)
                    })?;
                if !local_exists {
                    return Err(libc::EPERM);
                }
                if let Some(new_mode) = mode {
                    self.set_local_backing_mode(&full_path, new_mode, unlinked_file.as_deref())
                        .map_err(|e| {
                            error!("Failed to update local backing mode for ino={}: {}", ino, e);
                            crate::error::io_errno(&e)
                        })?;
                }
            }

            let mut inodes = self.inode_table.write().expect("inodes poisoned");
            if let Some(entry) = inodes.get_mut(ino) {
                if let Some(m) = mode {
                    entry.mode = m;
                }
                if let Some(u) = uid {
                    entry.uid = u;
                }
                if let Some(g) = gid {
                    entry.gid = g;
                }
                if let Some(a) = atime {
                    entry.atime = a;
                }
                if let Some(m) = mtime {
                    entry.mtime = m;
                }
                if self.overlay() {
                    self.mark_local_dirty(entry);
                }
                entry.ctime = SystemTime::now();
            }
        }

        let inodes = self.inode_table.read().expect("inodes poisoned");
        match inodes.get(ino) {
            Some(entry) => Ok(self.make_vfs_attr(entry)),
            None => Err(libc::ENOENT),
        }
    }

    /// Read a file inode's fields into a `FileEntry` snapshot.
    fn get_file_entry(&self, ino: u64) -> VirtualFsResult<FileEntry> {
        let inodes = self.inode_table.read().expect("inodes poisoned");
        let entry = match inodes.get(ino) {
            Some(e) if e.kind == InodeKind::File && (!self.overlay() || e.nlink != 0) => e,
            _ => return Err(libc::ENOENT),
        };
        Ok(FileEntry {
            xet_hash: entry.xet_hash.clone().unwrap_or_default(),
            size: entry.size,
            is_dirty: entry.is_dirty(),
            full_path: entry.full_path.to_string(),
        })
    }
}

/// Positional read: `pread` on Unix, `ReadFile` with an explicit offset on
/// Windows. Neither moves a shared cursor that another thread relies on.
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(file, buf, offset)
    }
}

/// Positional write: `pwrite` on Unix, `WriteFile` with an explicit offset on Windows.
fn write_at(file: &File, data: &[u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::write_at(file, data, offset)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_write(file, data, offset)
    }
}

// ── VFS types ──────────────────────────────────────────────────────────
pub type VirtualFsError = i32;
pub type VirtualFsResult<T> = std::result::Result<T, VirtualFsError>;

#[derive(Debug)]
pub struct VirtualFsAttr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub mtime: SystemTime,
    pub atime: SystemTime,
    pub ctime: SystemTime,
    pub kind: InodeKind,
    pub perm: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
}

/// See [`VirtualFs::pending_uploads`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PendingUploads {
    /// Files with local writes not yet committed to the Hub.
    pub dirty_files: usize,
    /// Remote deletes queued but not yet committed.
    pub pending_deletes: usize,
    /// Files whose last upload attempt failed (they stay dirty and are retried).
    pub failed_files: usize,
}

/// An entry returned by the public full-directory listing.
pub type VirtualFsDirEntry = DirectoryEntry<String>;

/// A directory entry with either an owned name or one shared with the inode table.
#[derive(Debug)]
pub struct DirectoryEntry<Name> {
    pub ino: u64,
    pub kind: InodeKind,
    pub name: Name,
}

/// Snapshot of rename state collected under read lock (phase 1),
/// consumed by remote sync (phase 2) and local apply (phase 3).
struct RenameInfo {
    ino: u64,
    old_path: String,
    kind: InodeKind,
    xet_hash: Option<String>,
    is_dirty: bool,
    new_full_path: String,
    /// Descendant clean files to rename on the remote (dir renames only):
    /// old path and xet hash.
    descendant_files: Vec<(String, String)>,
    dirty_descendants: Vec<(u64, Arc<str>)>,
}

/// Keep the synchronous Hub mutation marked through local publication, also
/// clearing the mark on unwind/cancellation.
struct NamespaceWrite {
    inode_table: Arc<RwLock<InodeTable>>,
    old_path: Option<String>,
    new_path: String,
}

impl NamespaceWrite {
    fn begin(
        inode_table: &Arc<RwLock<InodeTable>>,
        inodes: &mut InodeTable,
        old_path: Option<String>,
        new_path: String,
    ) -> Self {
        inodes.add_namespace_write(old_path.clone(), new_path.clone());
        Self {
            inode_table: Arc::clone(inode_table),
            old_path,
            new_path,
        }
    }
}

impl Drop for NamespaceWrite {
    fn drop(&mut self) {
        self.inode_table
            .write()
            .expect("inodes poisoned")
            .end_namespace_write(self.old_path.as_deref(), &self.new_path);
    }
}

// ── Internal types ─────────────────────────────────────────────────────

/// Snapshot of file inode fields captured under a short-lived read lock.
struct FileEntry {
    xet_hash: String,
    size: u64,
    is_dirty: bool,
    full_path: String,
}

/// Message sent from the write() caller to the background streaming worker.
enum WriteMsg {
    Data(Vec<u8>),
    Finish(tokio::sync::oneshot::Sender<crate::error::Result<XetFileInfo>>),
}

/// Snapshot of inode state captured when a streaming writer is opened.
/// Used to revert the inode on commit failure (data loss recovery).
#[derive(Clone)]
struct InodeSnapshot {
    xet_hash: Option<String>,
    size: u64,
    mtime: SystemTime,
    pending_deletes: Vec<String>,
    /// false for create() (new file), true for open(O_TRUNC) (overwrite).
    existed_before: bool,
}

/// Lifecycle state of a streaming write channel's commit.
enum CommitState {
    /// Streaming writes in progress. Worker is running.
    Writing,
    /// flush() deferred commit (dup'd fd or zero writes). release() will handle it.
    Deferred,
    /// A commit is in flight: Finish is (about to be) enqueued. Writes are
    /// rejected from this point — they would land behind Finish and be
    /// silently dropped by the exiting worker.
    Committing,
    /// Commit completed successfully.
    Committed,
    /// Unrecoverable error — inode has been reverted.
    Failed(String),
}

/// Channel-based streaming handle. Decouples the sync write() caller from the
/// async add_data() pipeline: writes enqueue data into a bounded channel
/// (avoids deadlock when tokio worker threads are saturated by FUSE block_on calls),
/// a background tokio task drains it and feeds the CAS cleaner.
struct StreamingChannel {
    tx: tokio::sync::mpsc::Sender<WriteMsg>,
    bytes_written: AtomicU64,
    /// Set by the background worker if add_data() fails. Shared with worker via Arc.
    /// Holds the structured error so its HTTP status survives to errno mapping.
    error: Arc<std::sync::Mutex<Option<crate::error::Error>>>,
    /// Commit lifecycle state machine.
    state: std::sync::Mutex<CommitState>,
    /// CAS upload succeeded but Hub commit failed — stored for retry.
    pending_info: std::sync::Mutex<Option<XetFileInfo>>,
    /// PID of the process that opened this file (for dup'd fd detection).
    open_pid: Option<u32>,
    /// Pre-write inode snapshot for revert on commit failure.
    snapshot: InodeSnapshot,
    /// Dirty generation at open time, used by streaming_commit to avoid
    /// clobbering concurrent writers via clear_dirty_if. AtomicU64 so it
    /// can be updated after Arc construction (set after inode mutation).
    dirty_generation_at_open: AtomicU64,
    /// Watch sender for the pending commit hook. Created in flush() on deferral,
    /// fulfilled in release() when the commit completes (or fails).
    commit_hook: std::sync::Mutex<Option<CommitHookTx>>,
}

/// Committed source attributes read under lock for `link()`.
struct LinkSource {
    path: Arc<str>,
    xet_hash: String,
    size: u64,
    mode: u16,
    uid: u32,
    gid: u32,
}

impl StreamingChannel {
    /// True when this channel owns the inode's current dirty bytes: its
    /// generation-at-open matches the inode's dirty generation (the same
    /// token streaming_commit hands to clear_dirty_if). False once a newer
    /// O_TRUNC writer bumped the generation, or after commit/revert reset it.
    fn owns_generation(&self, inode_dirty_generation: u64) -> bool {
        self.dirty_generation_at_open.load(Ordering::Relaxed) == inode_dirty_generation
    }
}

/// A rename replaces the path Arc, even when an ancestor moves away and back.
/// Keep the allocation alive until a path-based read publishes its result.
struct DirectoryPath {
    ino: u64,
    path: Arc<str>,
}

impl DirectoryPath {
    fn new(entry: &InodeEntry) -> Self {
        Self {
            ino: entry.inode,
            path: entry.full_path.clone(),
        }
    }

    fn current<'a>(&self, table: &'a InodeTable) -> DirectoryReadResult<&'a InodeEntry> {
        let entry = table.get(self.ino).ok_or(libc::ENOENT)?;
        if Arc::ptr_eq(&self.path, &entry.full_path) {
            Ok(entry)
        } else {
            Err(DirectoryReadError::Moved)
        }
    }
}

enum DirectoryReadError {
    Moved,
    Errno(i32),
}

impl From<i32> for DirectoryReadError {
    fn from(errno: i32) -> Self {
        Self::Errno(errno)
    }
}

type DirectoryReadResult<T> = Result<T, DirectoryReadError>;

async fn retry_directory_read<T, F: Future<Output = DirectoryReadResult<T>>>(
    mut read: impl FnMut() -> F,
) -> VirtualFsResult<T> {
    loop {
        match read().await {
            Ok(value) => return Ok(value),
            Err(DirectoryReadError::Errno(errno)) => return Err(errno),
            Err(DirectoryReadError::Moved) => tokio::task::yield_now().await,
        }
    }
}

/// Outcome of `VirtualFs::head_probe`.
enum HeadProbe {
    File(crate::hub_api::HeadFileInfo),
    Inconclusive,
    Transient(crate::error::Error),
}

/// The channel's final commit outcome once it reached a terminal state
/// (Committed or Failed). Terminal states never regress, so an unlocked read
/// is stable.
fn terminal_result(channel: &StreamingChannel) -> Option<Result<(), i32>> {
    match &*channel.state.lock().expect("state poisoned") {
        CommitState::Committed => Some(Ok(())),
        CommitState::Failed(_) => Some(Err(libc::EIO)),
        _ => None,
    }
}

fn channel_is_terminal(channel: &StreamingChannel) -> bool {
    terminal_result(channel).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalHandleKind {
    BackingRead,
    BackingWrite,
    /// A downloaded remote file may be shared by other inodes or mounts.
    CachedRead,
    /// Opened from the whole-file cache: reads count as cache hit bytes.
    FileCacheRead,
}

/// An open file handle — either a local fd, lazy remote reference, or streaming writer.
enum OpenFile {
    /// A staging, overlay, or cache file.
    Local {
        ino: u64,
        file: Arc<File>,
        kind: LocalHandleKind,
    },
    /// Lazy remote: data fetched on demand, with read-ahead.
    Lazy { ino: u64, reader: Arc<RemoteReader> },
    /// Streaming append-only writer (default write mode).
    Streaming { ino: u64, channel: Arc<StreamingChannel> },
}

/// Check whether two PIDs belong to the same process.
/// On Linux, compares thread-group IDs via /proc to handle PID namespaces.
/// On macOS (no /proc), falls back to direct PID comparison.
fn same_process(pid_a: u32, pid_b: u32) -> bool {
    if pid_a == pid_b {
        return true;
    }

    #[cfg(target_os = "linux")]
    {
        fn read_tgid(pid: u32) -> Option<u32> {
            let path = format!("/proc/{}/status", pid);
            let status = std::fs::read_to_string(path).ok()?;
            for line in status.lines() {
                if let Some(val) = line.strip_prefix("Tgid:\t") {
                    return val.trim().parse().ok();
                }
            }
            None
        }
        match (read_tgid(pid_a), read_tgid(pid_b)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Background task: drains the write channel and feeds data into the CAS streaming writer.
/// Runs until a Finish message is received or the channel is dropped.
async fn streaming_worker(
    mut writer: Box<dyn StreamingWriterOps>,
    mut rx: tokio::sync::mpsc::Receiver<WriteMsg>,
    error: Arc<std::sync::Mutex<Option<crate::error::Error>>>,
) {
    let mut failed = false;
    while let Some(msg) = rx.recv().await {
        match msg {
            WriteMsg::Data(data) => {
                if failed {
                    continue; // drain remaining messages
                }
                if let Err(e) = writer.write(&data).await {
                    *error.lock().expect("error poisoned") = Some(e);
                    failed = true;
                }
            }
            WriteMsg::Finish(reply) => {
                let result = if failed {
                    // Surface the real error captured on the failing write() instead of a
                    // hardcoded generic. Keeping the structured Error preserves its HTTP
                    // status (e.g. 413/507 on a quota reject), which both logs the real
                    // cause and lets streaming_commit map it to a meaningful errno.
                    Err(error
                        .lock()
                        .expect("error poisoned")
                        .take()
                        .unwrap_or_else(|| crate::error::Error::hub("streaming write failed: unknown error")))
                } else {
                    writer.finish_boxed().await
                };
                let _ = reply.send(result);
                return;
            }
        }
    }
    // Channel closed without Finish → data is lost (same as close-without-flush)
}

/// What to do in read() after releasing the open_files lock.
enum ReadTarget {
    /// Hold an Arc<File> so the FD stays alive even if release() runs concurrently.
    /// The flag is set for handles opened from the whole-file cache.
    LocalFd(Arc<File>, bool),
    Remote(Arc<RemoteReader>),
}

#[cfg(test)]
mod tests;
