use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

use futures::stream::{self, StreamExt};
use tracing::{debug, info, warn};

use crate::error::Error;
use crate::follow::{FollowChange, FollowEvent, FollowOp};
use crate::hub_api::HubOps;

use super::inode::{InodeKind, InodeTable, ROOT_INODE};
use super::revalidate::{queue_file_invalidation, remove_remote_file};
use super::{InvalKind, Invalidator};

/// A failed listing is not proof of deletion. Its parent must have
/// been polled and the child must be absent as a directory. Parents
/// come first so a confirmed removal can cascade down a vanished tree.
fn confirm_removed_dirs(failed: &mut [String], polled: &mut HashSet<String>, entries: &[crate::hub_api::TreeEntry]) {
    if failed.is_empty() {
        return;
    }
    failed.sort_by_key(|p| p.matches('/').count());
    // Index only failures, not the potentially much larger tree.
    let mut absent: HashSet<_> = failed.iter().map(String::as_str).collect();
    for entry in entries {
        if entry.entry_type == "directory" && absent.remove(entry.path.as_str()) && absent.is_empty() {
            return;
        }
    }
    for path in failed.iter() {
        let parent = path.rsplit_once('/').map_or("", |(p, _)| p);
        if polled.contains(parent) && absent.contains(path.as_str()) {
            debug!("Remote directory deletion detected: {}", path);
            polled.insert(path.clone());
        }
    }
}

/// Exponential backoff shared by the remote-change loops: `base * 2^exp`,
/// with the exponent capped so a Hub that keeps failing with 401 (token
/// expired) or a transient status (429/5xx — polling harder only feeds the
/// storm and starves interactive lookups of quota) is retried at most every
/// `base * 64` (32 min for the 30s poll interval, ~10 min for the 10s
/// live-follow connect retry).
struct Backoff {
    base: Duration,
    exp: u32,
}

impl Backoff {
    const MAX_EXP: u32 = 6;

    fn new(base: Duration) -> Self {
        Self { base, exp: 0 }
    }

    /// Delay for the next attempt at the current level.
    fn delay(&self) -> Duration {
        self.base.saturating_mul(1u32 << self.exp)
    }

    /// Delay to sleep now, then escalate for the attempt after it.
    fn next(&mut self) -> Duration {
        let delay = self.delay();
        self.exp = (self.exp + 1).min(Self::MAX_EXP);
        delay
    }

    /// Ceiling for server-hinted waits in this loop.
    fn max_delay(&self) -> Duration {
        self.base.saturating_mul(1u32 << Self::MAX_EXP)
    }

    fn is_backing_off(&self) -> bool {
        self.exp > 0
    }

    fn reset(&mut self) {
        self.exp = 0;
    }
}

/// A bucket has no directory objects: a directory exists only while a file
/// sits under it. After a remote deletion in `dir_ino`, walk up while the
/// directory may have lost its last file (no file child left, or not listed
/// at all) and drop the listing of each loaded parent, so the next re-list
/// prunes the vanished directory. Stops at the first directory that still
/// holds a file, at a directory created by a local `mkdir`, or at a directory
/// an earlier walk of the same batch already went through (`visited`).
fn invalidate_vanished_dir_parents(
    inode_table: &InodeTable,
    mut dir_ino: u64,
    visited: &mut HashSet<u64>,
    dirs_to_invalidate: &mut HashSet<u64>,
) {
    while dir_ino != ROOT_INODE && visited.insert(dir_ino) {
        let Some(entry) = inode_table.get(dir_ino) else { return };
        if entry.created_locally {
            return;
        }
        if entry.children_loaded() && entry.has_non_dir_child() {
            return;
        }
        if inode_table.is_children_loaded(entry.parent) {
            dirs_to_invalidate.insert(entry.parent);
        }
        dir_ino = entry.parent;
    }
}

/// Outcome of one `poll_round`.
pub(super) struct PollRound {
    /// A listing failed with a status the caller should back off on
    /// (401/transient).
    pub saw_backoff_status: bool,
    /// Every loaded prefix was listed or confirmed deleted, so the inode
    /// table now mirrors the remote for the directories it has loaded.
    pub complete: bool,
}

/// Statuses that should slow the poll loop down: expired token (401) or any
/// transient failure (rate limit / server overload) where re-polling at full
/// rate only makes things worse.
fn should_back_off(e: &Error) -> bool {
    matches!(e.status(), Some(401)) || e.is_transient()
}

/// Forget misses under a changed directory, including a miss for the directory
/// itself. Visit each cached path once even if hundreds of directories changed.
fn invalidate_cached_misses(cache: &mut HashMap<String, Instant>, dirs: &HashSet<&str>) {
    if dirs.contains("") {
        cache.clear();
    } else if dirs.len() == 1 {
        let dir = *dirs.iter().next().expect("one directory");
        cache.retain(|path, _| {
            !path
                .strip_prefix(dir)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
    } else {
        cache.retain(|path, _| {
            !dirs.contains(path.as_str()) && !path.match_indices('/').any(|(slash, _)| dirs.contains(&path[..slash]))
        });
    }
}

impl super::VirtualFs {
    /// Background task: polls Hub API tree listing to detect remote changes.
    ///
    /// `listing_concurrency` caps concurrent tree-listing requests per poll
    /// round. Without this, every loaded directory prefix is fetched in
    /// parallel, which produces a thundering-herd burst against the Hub API
    /// and triggers 504s on large mounts (e.g. transformers/docs). It is also
    /// the main knob to throttle hf-mount's load on the Hub `/api` endpoint
    /// when many mounts share the same upstream (e.g. Spaces).
    pub(super) async fn poll_remote_changes(
        hub_client: Arc<dyn HubOps>,
        inodes: Arc<RwLock<InodeTable>>,
        negative_cache: Arc<RwLock<HashMap<String, Instant>>>,
        invalidator: Invalidator,
        interval: Option<Duration>,
        listing_concurrency: usize,
        live_follow: bool,
    ) {
        // A bucket timestamp also seeds the first live subscription. Repo
        // preloading reads a moving ref, so its first checkpoint must come
        // from a completed listing at the probed commit.
        let is_repo = hub_client.is_repo();
        let mut last_revision = if is_repo {
            None
        } else {
            hub_client.probe_revision().await.ok()
        };

        // Prefer the Hub's bucket live-follow SSE feed: while the stream is
        // healthy, per-file changes are applied as they happen and the
        // probe + fan-out below never runs. `follow_remote_changes` returns
        // only when the feed is unusable for this source (older Hub
        // deployment, repo source, refused subscribe) — then the interval
        // poll below takes over unchanged. The follow loop uses the probe
        // above as its own baseline and doesn't re-probe before the first
        // connect.
        if live_follow && !is_repo {
            Self::follow_remote_changes(
                &hub_client,
                &inodes,
                &negative_cache,
                &invalidator,
                listing_concurrency,
                &mut last_revision,
            )
            .await;
        }
        let Some(interval) = interval else {
            warn!(
                "Live-follow feed unavailable for this source and polling is disabled; remote changes won't be detected"
            );
            return;
        };
        if live_follow {
            info!("Live-follow feed unavailable for this source; using interval polling");
        }

        // Slows the rounds down while the Hub keeps failing (401 or transient
        // statuses); reset as soon as we see a successful round.
        let mut backoff = Backoff::new(interval);
        let mut last_listing_generation = None;
        // High-water mark of listing generations reconciled at the pinned
        // commit. Advanced only on complete rounds; used to skip prefixes
        // whose listing predates the checkpoint when the SHA is unchanged.
        let mut checkpoint_generation: u64 = 0;
        loop {
            tokio::time::sleep(backoff.delay()).await;

            let listing_generation = if is_repo {
                let table = inodes.read().expect("inodes poisoned");
                if !table.has_loaded_directory() {
                    // A pending load can still install a listing from a moving ref.
                    last_revision = None;
                    backoff.reset();
                    continue;
                }
                Some(table.listing_generation)
            } else {
                None
            };
            let probe = if is_repo {
                hub_client.probe_repo_commit().await
            } else {
                hub_client.probe_revision().await.map(Some)
            };
            let revision = match probe {
                Ok(Some(rev))
                    if last_revision.as_ref() == Some(&rev) && listing_generation == last_listing_generation =>
                {
                    debug!("Revision unchanged ({rev}); skipping tree fan-out");
                    backoff.reset();
                    continue;
                }
                Ok(rev) => rev,
                Err(e) => {
                    if should_back_off(&e) {
                        backoff.next();
                        warn!(
                            "Revision probe saw {}; backing off next poll to {:?}",
                            e,
                            backoff.delay()
                        );
                        continue;
                    }
                    warn!("Revision probe failed, falling back to full poll: {e}");
                    None
                }
            };

            let commit = revision.as_deref().filter(|_| is_repo);
            // When the probe returned the checkpointed revision but the
            // generation gate failed, only directories listed after the
            // checkpoint can hold unreconciled state; skip the rest.
            // `None` = full fan-out (SHA moved, probe failed, first round).
            let generation_checkpoint = if is_repo && revision.is_some() && last_revision.as_ref() == revision.as_ref()
            {
                Some(checkpoint_generation)
            } else {
                None
            };
            let round = Self::poll_round(
                &hub_client,
                &inodes,
                &negative_cache,
                &invalidator,
                listing_concurrency,
                commit,
                generation_checkpoint,
            )
            .await;
            // A partial round may already have applied some changes. Neither
            // the old nor the new revision describes that view. Retry even if
            // the ref stays put (or moves back to its previous commit).
            last_revision = if round.complete { revision } else { None };
            if round.complete && is_repo {
                checkpoint_generation = listing_generation.unwrap_or(0);
            }
            // A directory loaded after this snapshot needs its own pinned round.
            last_listing_generation = listing_generation;
            if round.saw_backoff_status {
                backoff.next();
                warn!(
                    "Remote poll saw 401/transient failures; backing off next poll to {:?}",
                    backoff.delay()
                );
            } else if backoff.is_backing_off() {
                info!("Remote poll recovered, resetting backoff");
                backoff.reset();
            }
        }
    }

    /// One full reconcile round: list every loaded directory prefix and diff
    /// the result against the inode table.
    ///
    /// When `generation_checkpoint` is `Some` (repo mode, pinned commit
    /// unchanged since the last complete round), only directories whose last
    /// listing was installed after that generation are listed; at an
    /// unchanged SHA a re-list of an older prefix hits an immutable commit
    /// the previous complete round already reconciled — a byte-identical
    /// response. `None` lists every loaded prefix.
    pub(super) async fn poll_round(
        hub_client: &Arc<dyn HubOps>,
        inodes: &Arc<RwLock<InodeTable>>,
        negative_cache: &Arc<RwLock<HashMap<String, Instant>>>,
        invalidator: &Invalidator,
        listing_concurrency: usize,
        repo_commit: Option<&str>,
        generation_checkpoint: Option<u64>,
    ) -> PollRound {
        // Only poll directories the user has actually visited (children_loaded).
        // This avoids fetching the entire tree for large repos where most
        // directories have never been accessed.
        let prefixes = {
            let table = inodes.read().expect("inodes poisoned");
            match generation_checkpoint {
                Some(checkpoint) => table.loaded_dir_prefixes_since(checkpoint),
                None => table.loaded_dir_prefixes(),
            }
        };
        if repo_commit.is_some() && prefixes.is_empty() {
            // The first poll can race root preloading. An empty round cannot
            // certify the mutable-ref listing that is still in flight.
            return PollRound {
                saw_backoff_status: false,
                complete: false,
            };
        }
        // buffer_unordered yields out of order, so carry the prefix alongside the result.
        let mut listings = stream::iter(prefixes)
            .map(|prefix| {
                let client = hub_client.clone();
                async move {
                    let result = match repo_commit {
                        Some(commit) => client.list_tree_at_commit(&prefix, commit).await,
                        None => client.list_tree(&prefix).await,
                    };
                    (prefix, result)
                }
            })
            .buffer_unordered(listing_concurrency);
        let mut all_entries = Vec::new();
        let mut polled_prefixes = HashSet::new();
        let mut failed_prefixes = Vec::new();
        let mut saw_backoff_status = false;
        while let Some((prefix, result)) = listings.next().await {
            match result {
                Ok(entries) => {
                    polled_prefixes.insert(prefix);
                    all_entries.extend(entries);
                }
                Err(e) => {
                    if should_back_off(&e) {
                        saw_backoff_status = true;
                    }
                    warn!("Remote poll failed for prefix '{prefix}': {e}");
                    failed_prefixes.push(prefix);
                }
            }
        }
        confirm_removed_dirs(&mut failed_prefixes, &mut polled_prefixes, &all_entries);
        // A failed prefix that wasn't confirmed deleted leaves its files
        // unreconciled this round.
        let complete = failed_prefixes.iter().all(|p| polled_prefixes.contains(p));
        // Tradeoff documented: a prefix confirmed deleted by
        // `confirm_removed_dirs` (marked polled without a successful listing)
        // keeps its old `listed_generation` stamp. Under the generation
        // filter it is not re-listed until the user re-loads it or the SHA
        // moves — previously every generation-changing round re-listed it
        // (self-healing). Accepted because a correct confirmation means the
        // directory is gone (re-listing would fail identically), and a false
        // confirmation requires a parent listing that omitted a live child,
        // which self-heals on the next user-driven load or SHA move.
        Self::apply_poll_diff(all_entries, &polled_prefixes, inodes, negative_cache, invalidator);
        PollRound {
            saw_backoff_status,
            complete,
        }
    }

    /// Drive the bucket live-follow SSE feed (see `crate::follow`). Returns
    /// only when the feed is unusable for this source — not served (repo
    /// source, older Hub, non-SSE answer), a bare subscribe refused (400),
    /// or streams that keep ending before `ready` — so the caller can fall
    /// back to interval polling; every other failure retries here with
    /// exponential backoff. While a stream is healthy this fully replaces
    /// the periodic probe + fan-out.
    ///
    /// Resume protocol: reconnect with the last received cursor (the server
    /// resumes strictly after it). Without one, re-probe `updatedAt`: if the
    /// bucket moved since `last_revision`, one full poll round reconciles
    /// (retried until complete), then the subscription starts from the fresh
    /// `updatedAt` (`since=`) so nothing between the round and the
    /// subscription is missed.
    async fn follow_remote_changes(
        hub_client: &Arc<dyn HubOps>,
        inodes: &Arc<RwLock<InodeTable>>,
        negative_cache: &Arc<RwLock<HashMap<String, Instant>>>,
        invalidator: &Invalidator,
        listing_concurrency: usize,
        last_revision: &mut Option<String>,
    ) {
        /// Where the next subscription resumes from.
        enum Resume {
            /// Strictly after this server cursor.
            Cursor(String),
            /// From `last_revision` (`since=`), after a probe + reconcile.
            Since,
            /// Live only: the server refused `since=`. One-shot — the next
            /// session goes back to `Since` so a dropped stream reconciles.
            Live,
        }
        /// Base delay while the feed keeps failing (connect error,
        /// incomplete reconcile, stream dead before `ready`), escalated by
        /// [`Backoff`] and reset by a `ready`.
        const RETRY_BASE: Duration = Duration::from_secs(10);
        /// Minimum pause before any reconnect, server-directed included, so a
        /// pod rotating clients in a tight loop can't drive a hot loop.
        const RECONNECT_FLOOR: Duration = Duration::from_secs(1);
        /// Streams that connect but end without ever sending `ready` (a
        /// buffering proxy hitting the read timeout, a pod closing on accept)
        /// this many times in a row mean the feed is unusable here.
        const MAX_SESSIONS_WITHOUT_READY: u32 = 3;

        let mut resume = Resume::Since;
        // The caller primed `last_revision` right before the first connect;
        // only re-probe there if that priming failed.
        let mut skip_probe = last_revision.is_some();
        let mut backoff = Backoff::new(RETRY_BASE);
        let mut sessions_without_ready: u32 = 0;
        loop {
            if matches!(resume, Resume::Since) && !std::mem::take(&mut skip_probe) {
                match hub_client.probe_revision().await {
                    Ok(rev) => {
                        if last_revision.as_ref() != Some(&rev) {
                            debug!("live-follow: no cursor and revision moved; running a full poll round");
                            let round = Self::poll_round(
                                hub_client,
                                inodes,
                                negative_cache,
                                invalidator,
                                listing_concurrency,
                                None,
                                None,
                            )
                            .await;
                            if !round.complete {
                                let delay = backoff.next();
                                warn!("live-follow: reconcile round incomplete; retrying in {delay:?}");
                                tokio::time::sleep(delay).await;
                                continue;
                            }
                        }
                        *last_revision = Some(rev);
                    }
                    Err(e) => debug!("live-follow: revision probe failed ({e}); resuming from the last known one"),
                }
            }
            let (cursor, since) = match &resume {
                Resume::Cursor(c) => (Some(c.as_str()), None),
                Resume::Since => (None, last_revision.as_deref()),
                Resume::Live => (None, None),
            };
            let mut stream = match hub_client.follow_events(cursor, since).await {
                Ok(Some(stream)) => stream,
                // Repo source, older Hub deployment, or a non-SSE answer: the
                // feed will not appear mid-mount, fall back for good.
                Ok(None) => return,
                // The server refused the request itself. A refused resume
                // point (cursor encoding changed by a deploy, `since` too
                // old/unparseable) is retried one step further back; a bare
                // subscribe refused means the feed isn't usable here.
                Err(e) if e.status() == Some(400) => {
                    resume = match resume {
                        Resume::Cursor(_) => Resume::Since,
                        Resume::Since => Resume::Live,
                        Resume::Live => {
                            warn!("live-follow: subscribe refused ({e}); falling back to polling");
                            return;
                        }
                    };
                    warn!("live-follow: resume point refused ({e}); re-subscribing further back");
                    continue;
                }
                Err(e) => {
                    let delay = e
                        .retry_after()
                        .map(|hint| hint.min(backoff.max_delay()))
                        .unwrap_or_else(|| backoff.next());
                    warn!("live-follow: connect failed ({e}); retrying in {delay:?}");
                    tokio::time::sleep(delay).await;
                    continue;
                }
            };
            // A session is healthy once the server sent `ready`; reset and
            // reconnect are server-directed ends and count as healthy too.
            let mut got_ready = false;
            let healthy = loop {
                match stream.next_event().await {
                    // An absent cursor on ready/reconnect means the feed has
                    // seen no change yet: keep the current resume point.
                    Ok(Some(FollowEvent::Ready { cursor: c })) => {
                        debug!("live-follow: ready (cursor={c:?})");
                        if let Some(c) = c {
                            resume = Resume::Cursor(c);
                        }
                        got_ready = true;
                        backoff.reset();
                        sessions_without_ready = 0;
                    }
                    Ok(Some(FollowEvent::Changes { cursor: c, changes })) => {
                        debug!("live-follow: applying {} change(s)", changes.len());
                        Self::apply_follow_changes(&changes, inodes, negative_cache, invalidator);
                        resume = Resume::Cursor(c);
                    }
                    Ok(Some(FollowEvent::Reset)) => {
                        info!("live-follow: resume point older than the server buffer; re-listing");
                        resume = Resume::Since;
                        break true;
                    }
                    Ok(Some(FollowEvent::Reconnect { cursor: c })) => {
                        debug!("live-follow: server asked to reconnect (cursor={c:?})");
                        if let Some(c) = c {
                            resume = Resume::Cursor(c);
                        }
                        break true;
                    }
                    // Any other end of stream (TCP close, read timeout after
                    // missed pings, transport error) = reconnect with the
                    // last cursor received.
                    Ok(None) => {
                        debug!("live-follow: stream ended; reconnecting");
                        break got_ready;
                    }
                    Err(e) => {
                        warn!("live-follow: stream error ({e}); reconnecting");
                        break got_ready;
                    }
                }
            };
            if matches!(resume, Resume::Live) {
                resume = Resume::Since;
            }
            if healthy {
                tokio::time::sleep(RECONNECT_FLOOR).await;
                continue;
            }
            // Ended before `ready` without the server directing it: the feed
            // isn't healthy. Back off, and give up on it after a few in a row.
            sessions_without_ready += 1;
            if sessions_without_ready >= MAX_SESSIONS_WITHOUT_READY {
                warn!("live-follow: {sessions_without_ready} streams ended before `ready`; falling back to polling");
                return;
            }
            let delay = backoff.next();
            warn!("live-follow: stream ended before `ready`; reconnecting in {delay:?}");
            tokio::time::sleep(delay).await;
        }
    }

    /// Apply one live-follow `changes` batch.
    ///
    /// v1 semantics, mirroring what `apply_poll_diff` derives from a full
    /// re-list — but per changed path instead of per loaded directory:
    /// - Files already materialized in the inode table are updated/removed
    ///   in place through the same mutation primitives as the poll diff
    ///   (including the open-handles `AttrOnly` invalidation rule from #195)
    ///   so content hand-off doesn't wait for a TTL. Dirty inodes are never
    ///   touched — local writes win until flushed.
    /// - Every other path (not materialized, or a directory) drops the
    ///   cached listing of its nearest *loaded* ancestor directory
    ///   (`invalidate_children`), so the next lookup/readdir re-lists just
    ///   that directory. In-place mutations keep the listing consistent, so
    ///   a hot directory isn't re-listed on every batch.
    /// - `add`/`update` clear negative-cache entries for the path and every
    ///   ancestor, so a consumer that probed the path before it existed sees
    ///   it on the next lookup instead of after `--negative-ttl-ms`.
    pub(super) fn apply_follow_changes(
        changes: &[FollowChange],
        inodes: &Arc<RwLock<InodeTable>>,
        negative_cache: &Arc<RwLock<HashMap<String, Instant>>>,
        invalidator: &Invalidator,
    ) {
        let mut inos_to_invalidate: Vec<(u64, InvalKind)> = Vec::new();
        let mut dirs_to_invalidate: HashSet<u64> = HashSet::new();
        // Directories that lost a file: checked once the whole batch is applied.
        let mut emptied_dirs: HashSet<u64> = HashSet::new();
        let mut applied: Vec<(&str, &str)> = Vec::new();
        {
            let mut inode_table = inodes.write().expect("inodes poisoned");
            for change in changes {
                let materialized = inode_table
                    .get_by_path(&change.path)
                    .filter(|e| e.kind == InodeKind::File)
                    .map(|e| (e.inode, e.is_dirty()));
                let Some((ino, is_dirty)) = materialized else {
                    // Not materialized: an entry appeared or vanished in the
                    // nearest existing ancestor directory (possibly behind an
                    // intermediate dir we never listed), so its cached listing
                    // is stale. Unloaded dirs need nothing: their first listing
                    // will be fresh.
                    let (dir_ino, _) = inode_table.nearest_dir_ancestor(&change.path);
                    if inode_table.is_children_loaded(dir_ino) {
                        dirs_to_invalidate.insert(dir_ino);
                    }
                    if change.op == FollowOp::Delete {
                        emptied_dirs.insert(dir_ino);
                    }
                    continue;
                };
                if is_dirty {
                    continue; // local writes take precedence until flushed
                }
                match change.op {
                    FollowOp::Delete => {
                        if let Some(parent_ino) = remove_remote_file(&mut inode_table, ino, &mut inos_to_invalidate) {
                            applied.push(("deletion", &change.path));
                            emptied_dirs.insert(parent_ino);
                        }
                    }
                    FollowOp::Add | FollowOp::Update => {
                        // An update carries only the fields that changed;
                        // absent fields keep their current value (an omitted
                        // xetHash means "unchanged or not readable with this
                        // token", never "cleared").
                        let mtime = change
                            .mtime
                            .as_deref()
                            .or(change.uploaded_at.as_deref())
                            .map(crate::hub_api::mtime_from_str);
                        if inode_table.merge_remote_file(ino, change.xet_hash.clone(), change.size, mtime) {
                            queue_file_invalidation(&inode_table, ino, &mut inos_to_invalidate);
                            applied.push(("update", &change.path));
                        }
                    }
                }
            }

            let mut visited = HashSet::new();
            for dir_ino in emptied_dirs {
                invalidate_vanished_dir_parents(&inode_table, dir_ino, &mut visited, &mut dirs_to_invalidate);
            }
            for dir_ino in &dirs_to_invalidate {
                inode_table.invalidate_children(*dir_ino);
            }
        }
        for (what, path) in applied {
            debug!("live-follow: remote {what} of {path}");
        }

        // An added/updated path must be visible on the next lookup: clear
        // the negative cache for the path and every ancestor dir (any of
        // them may have been probed and cached as missing before existing).
        {
            let mut nc = negative_cache.write().expect("neg_cache poisoned");
            for change in changes.iter().filter(|c| c.op != FollowOp::Delete) {
                if nc.is_empty() {
                    break;
                }
                let mut path: &str = &change.path;
                loop {
                    nc.remove(path);
                    match path.rsplit_once('/') {
                        Some((parent, _)) => path = parent,
                        None => break,
                    }
                }
            }
        }

        // Kernel invalidation outside the lock scope (see apply_poll_diff):
        // directories drop their cached readdir pages so the next readdir
        // re-fetches through the now-invalidated listing.
        if let Some(invalidate) = invalidator.get() {
            for (ino, kind) in &inos_to_invalidate {
                invalidate(*ino, *kind);
            }
            for dir_ino in &dirs_to_invalidate {
                invalidate(*dir_ino, InvalKind::Pages);
            }
        }
    }

    /// Apply a single poll diff: compare remote entries against the inode table,
    /// detect updates/deletions/creations, and invalidate affected directories.
    /// Extracted from the poll loop for testability.
    /// `polled_prefixes`: the set of directory prefixes that were successfully fetched.
    /// Only files under these prefixes are eligible for deletion detection. This prevents
    /// spurious deletions when a prefix fetch fails or when a directory was invalidated
    /// between poll cycles.
    pub(super) fn apply_poll_diff(
        remote_entries: Vec<crate::hub_api::TreeEntry>,
        polled_prefixes: &HashSet<String>,
        inodes: &Arc<RwLock<InodeTable>>,
        negative_cache: &Arc<RwLock<HashMap<String, Instant>>>,
        invalidator: &Invalidator,
    ) {
        // Index every path once. When a listing contains both a file and
        // a directory at a path, retain the file metadata for file diffing.
        let mut remote_by_path = HashMap::with_capacity(remote_entries.len());
        for entry in &remote_entries {
            let file = remote_by_path.entry(entry.path.as_str()).or_insert(None);
            if entry.entry_type == "file" {
                *file = Some(entry);
            }
        }

        // Take snapshot under lock, then release to avoid blocking VFS ops
        let snapshot = inodes.read().expect("inodes poisoned").file_snapshot();

        // Phase 1: Compute diff (no lock held)
        struct Update {
            ino: u64,
            path: Arc<str>,
            hash: Option<String>,
            etag: Option<String>,
            // Absent fields keep the inode's current value, mirroring the
            // merge_remote_file semantics of the live-follow path.
            size: Option<u64>,
            mtime: Option<SystemTime>,
        }
        let mut updates = Vec::new();
        let mut deletions = Vec::new();

        for (ino, path, local_hash, local_etag, local_size, is_dirty) in &snapshot {
            // Skip locally-modified files: local writes take precedence until flushed.
            if *is_dirty {
                continue;
            }
            match remote_by_path.get(path.as_ref()).copied().flatten() {
                Some(remote) => {
                    let remote_hash = remote.xet_hash.as_deref();
                    let remote_oid = remote.oid.as_deref();
                    // Detect changes via xet_hash (preferred) or oid (= etag).
                    let changed = if local_hash.is_some() || remote_hash.is_some() {
                        remote_hash != local_hash.as_deref()
                    } else {
                        remote_oid != local_etag.as_deref()
                    };
                    // An absent size means "keep the current value", never 0:
                    // only a present size can differ from the inode's.
                    let size_changed = remote.size.is_some_and(|size| size != *local_size);

                    if changed || size_changed {
                        updates.push(Update {
                            ino: *ino,
                            path: path.clone(),
                            hash: remote_hash.map(|s| s.to_string()),
                            etag: remote_oid.map(|s| s.to_string()),
                            size: remote.size,
                            mtime: remote.mtime.as_deref().map(crate::hub_api::mtime_from_str),
                        });
                        debug!("Remote update detected: {}", path);
                    }
                }
                None => {
                    // Only treat as deleted if the file's parent directory was
                    // successfully polled. Otherwise the file is simply in a dir
                    // whose fetch failed or that was invalidated between cycles.
                    let parent_prefix = path.rsplit_once('/').map_or("", |(p, _)| p);
                    if polled_prefixes.contains(parent_prefix) {
                        debug!("Remote deletion detected: {}", path);
                        deletions.push((*ino, path.clone()));
                    }
                }
            }
        }

        // Phase 2: Apply mutations under lock, collect inodes to invalidate.
        let mut inos_to_invalidate: Vec<(u64, InvalKind)> = Vec::new();
        let dirs_to_invalidate_kernel: Vec<u64>;
        {
            let mut inode_table = inodes.write().expect("inodes poisoned");

            // The diff was computed from a snapshot: an inode renamed since
            // then sits at another path, which the listing says nothing about.
            let at_path = |table: &InodeTable, ino: u64, path: &Arc<str>| {
                table
                    .get_by_path(path)
                    .is_some_and(|e| e.inode == ino && Arc::ptr_eq(&e.full_path, path))
            };
            for update in updates {
                if !at_path(&inode_table, update.ino, &update.path) {
                    continue;
                }
                // Absent size/mtime keep the inode's current values, read
                // under the write lock so nothing applied since the snapshot
                // is overwritten.
                let (size, mtime) = match inode_table.get(update.ino) {
                    Some(entry) => (update.size.unwrap_or(entry.size), update.mtime.unwrap_or(entry.mtime)),
                    None => continue,
                };
                if inode_table.update_remote_file(update.ino, update.hash, update.etag, size, mtime) {
                    queue_file_invalidation(&inode_table, update.ino, &mut inos_to_invalidate);
                }
            }

            // Re-checked under the write lock by the helper: the inode may
            // have been removed or dirtied since the read-lock snapshot.
            for (ino, path) in &deletions {
                if at_path(&inode_table, *ino, path) {
                    remove_remote_file(&mut inode_table, *ino, &mut inos_to_invalidate);
                }
            }

            // Phase 3: New remote entries (files AND directories) -> invalidate parent dir.
            // Only invalidate directories whose children have been
            // loaded — unloaded dirs contain entries that are simply unexplored, not new.
            let mut dirs_to_invalidate = HashSet::new();
            let mut dir_paths_to_invalidate = HashSet::new();
            for path in remote_by_path.keys() {
                if inode_table.get_by_path(path).is_none() {
                    let (dir_ino, dir_path) = inode_table.nearest_dir_ancestor(path);
                    // Only invalidate if this directory was already loaded.
                    // If not loaded, the "missing" file is just unexplored.
                    if inode_table.is_children_loaded(dir_ino) && dirs_to_invalidate.insert(dir_ino) {
                        dir_paths_to_invalidate.insert(dir_path);
                    }
                }
            }
            // Vanished remote subdirectories: a polled directory still lists a
            // subdirectory its fresh listing no longer has (it lost its last file).
            for prefix in polled_prefixes {
                let Some(dir_ino) = inode_table.get_dir_ino(prefix) else {
                    continue;
                };
                let Some(dir) = inode_table.get(dir_ino) else { continue };
                let lists_vanished_dir = dir.children_loaded()
                    && dir.children.iter().any(|c| {
                        inode_table.get(c.ino).is_some_and(|e| {
                            e.kind == InodeKind::Directory
                                && !e.created_locally
                                && !remote_by_path.contains_key(e.full_path.as_ref())
                        })
                    });
                if lists_vanished_dir && dirs_to_invalidate.insert(dir_ino) {
                    dir_paths_to_invalidate.insert(prefix.as_str());
                }
            }

            // Clear cached children so next readdir re-fetches from Hub API,
            // then invalidate kernel page cache (done outside lock).
            dirs_to_invalidate_kernel = dirs_to_invalidate.into_iter().collect();
            for dir_ino in &dirs_to_invalidate_kernel {
                inode_table.invalidate_children(*dir_ino);
            }

            // Invalidate negative cache entries under changed directories
            if !dir_paths_to_invalidate.is_empty() {
                let mut nc = negative_cache.write().expect("neg_cache poisoned");
                invalidate_cached_misses(&mut nc, &dir_paths_to_invalidate);
            }
        }

        // Phase 4: Invalidate kernel page cache (outside lock scope)
        if let Some(invalidate) = invalidator.get() {
            for (ino, kind) in &inos_to_invalidate {
                invalidate(*ino, *kind);
            }
            // Directories: drop the cached readdir so the next readdir re-fetches.
            // readdir doesn't hold the folio-read locks that make page drops
            // deadlock, so a full invalidation is safe here.
            for dir_ino in &dirs_to_invalidate_kernel {
                invalidate(*dir_ino, InvalKind::Pages);
            }
        }
    }
}

#[cfg(test)]
mod tests;
