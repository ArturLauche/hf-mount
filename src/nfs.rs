use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use nfsserve::nfs::{
    fattr3, fileid3, filename3, ftype3, nfs_fh3, nfspath3, nfsstat3, nfsstring, nfstime3, sattr3, set_atime, set_gid3,
    set_mode3, set_mtime, set_size3, set_uid3, specdata3,
};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use tracing::info;

use crate::daemon::DaemonGuard;
use crate::virtual_fs::inode::InodeKind;
use crate::virtual_fs::{VirtualFs, VirtualFsAttr};

/// Cache bounds for directory snapshots. NFSv3 has no opendir/close RPC, so
/// snapshots are retained until idle expiry or LRU eviction instead of being
/// dropped when the adapter reaches the final directory entry: nfsserve's
/// READDIRPLUS handler can truncate a page to its wire size limits and ask
/// for the remainder with a continuation cookie from inside that page.
const DIR_LISTING_TTL: Duration = Duration::from_secs(5 * 60);
const DIR_LISTING_DIRECTORY_LIMIT: usize = 256;
const DIR_LISTINGS_PER_DIRECTORY: usize = 8;
const DIR_LISTING_ENTRY_LIMIT: usize = 250_000;

struct ListingEntry {
    ino: u64,
    name: Arc<str>,
    attr: fattr3,
}

/// One directory enumeration: the immutable entries captured for its first
/// READDIR page. Continuation cookies index this snapshot, so concurrent
/// remote changes cannot shift or repeat entries mid-listing.
struct CachedDirListing {
    entries: Vec<ListingEntry>,
    /// First index of each inode. The NFSv3 cookie is the entry's fileid;
    /// `.` and `..` share the directory's own id in the root, so keeping
    /// the first occurrence matches the previous linear-scan behavior.
    positions: HashMap<fileid3, usize>,
}

impl CachedDirListing {
    fn new(entries: Vec<ListingEntry>) -> Self {
        let mut positions = HashMap::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            positions.entry(entry.ino).or_insert(index);
        }
        Self { entries, positions }
    }

    /// Index to resume at after `start_after`, matching the previous
    /// linear-scan behavior for missing cookies.
    fn skip_after(&self, start_after: fileid3) -> usize {
        if start_after == 0 {
            0
        } else {
            self.positions.get(&start_after).map_or(0, |index| index + 1)
        }
    }
}

struct CachedDirEntry {
    listing: Arc<CachedDirListing>,
    used_at: Instant,
}

type DirectoryListings = HashMap<fileid3, Vec<CachedDirEntry>>;

fn prune_expired_listings(listings: &mut DirectoryListings, now: Instant) {
    listings.retain(|_, entries| {
        entries.retain(|entry| now.saturating_duration_since(entry.used_at) < DIR_LISTING_TTL);
        !entries.is_empty()
    });
}

// A local or multi-block read normally owns the backing allocation.
// Shared range slices still copy. Do not retain a large backing block
// for a short response, e.g. a read near EOF.
fn reply_bytes(bytes: bytes::Bytes) -> Vec<u8> {
    let mut data = Vec::from(bytes);
    if data.capacity() > data.len().saturating_mul(2) {
        data.shrink_to_fit();
    }
    data
}

// ── NFS Adapter ────────────────────────────────────────────────────────

pub struct NFSAdapter {
    virtual_fs: Arc<VirtualFs>,
    handle_pool: Arc<Mutex<HandlePool>>,
    directory_listings: Mutex<DirectoryListings>,
    read_only: bool,
    /// Server start time in ms, stamped in every file handle.
    generation: u64,
    /// Put the file's path in its handles, so a handle of an earlier server
    /// still resolves. Only the Windows client reuses handles across a
    /// remount; elsewhere each mount is a new server on a new port.
    path_handles: bool,
}

impl NFSAdapter {
    pub fn new(virtual_fs: Arc<VirtualFs>, read_only: bool) -> Self {
        Self {
            virtual_fs,
            handle_pool: Arc::new(Mutex::new(HandlePool::new())),
            directory_listings: Mutex::new(HashMap::new()),
            read_only,
            generation: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(1, |elapsed| elapsed.as_millis() as u64),
            path_handles: cfg!(windows),
        }
    }

    /// A directory snapshot for an NFS enumeration. A zero cookie starts a
    /// fresh enumeration (picking up local and remote changes) and adds a
    /// snapshot, so concurrent enumerations of one directory do not replace
    /// each other. Nonzero cookies reuse any retained snapshot containing the
    /// cookie; callers fall back to a fresh snapshot when none does.
    async fn directory_listing(
        &self,
        dirid: fileid3,
        start_after: fileid3,
    ) -> Result<(Arc<CachedDirListing>, usize), nfsstat3> {
        if start_after != 0 {
            let now = Instant::now();
            let cached = {
                let mut listings = self.directory_listings.lock().expect("directory listings poisoned");
                prune_expired_listings(&mut listings, now);
                let entry = listings.get_mut(&dirid).and_then(|entries| {
                    entries
                        .iter_mut()
                        .filter(|entry| entry.listing.positions.contains_key(&start_after))
                        .max_by_key(|entry| entry.used_at)
                });
                entry.map(|entry| {
                    entry.used_at = now;
                    let listing = &entry.listing;
                    (listing.clone(), listing.skip_after(start_after))
                })
            };
            if let Some(found) = cached {
                return Ok(found);
            }
        }
        let entries = self
            .virtual_fs
            .collect_dir_entries_mapped(dirid, |_index, ino, name, attr| ListingEntry {
                ino,
                name,
                attr: attr.map(|attr| vfs_attr_to_nfs(&attr)).unwrap_or_default(),
            })
            .await
            .map_err(errno_to_nfs)?;
        let listing = Arc::new(CachedDirListing::new(entries));
        let skip = listing.skip_after(start_after);
        let now = Instant::now();
        let new_entries = listing.entries.len();
        let mut listings = self.directory_listings.lock().expect("directory listings poisoned");
        prune_expired_listings(&mut listings, now);
        let max_other_entries = DIR_LISTING_ENTRY_LIMIT.saturating_sub(new_entries);
        loop {
            let total_entries: usize = listings
                .values()
                .flatten()
                .map(|entry| entry.listing.entries.len())
                .sum();
            let over_entries = total_entries > max_other_entries;
            let over_directories = !listings.contains_key(&dirid) && listings.len() >= DIR_LISTING_DIRECTORY_LIMIT;
            if !over_entries && !over_directories {
                break;
            }
            let Some((oldest_dir, oldest_index)) = listings
                .iter()
                .flat_map(|(dir, entries)| {
                    entries
                        .iter()
                        .enumerate()
                        .map(move |(index, entry)| (*dir, index, entry.used_at))
                })
                .min_by_key(|(_, _, used_at)| *used_at)
                .map(|(dir, index, _)| (dir, index))
            else {
                break;
            };
            if let Some(entries) = listings.get_mut(&oldest_dir) {
                entries.remove(oldest_index);
                if entries.is_empty() {
                    listings.remove(&oldest_dir);
                }
            }
        }
        let entries = listings.entry(dirid).or_default();
        entries.push(CachedDirEntry {
            listing: listing.clone(),
            used_at: now,
        });
        while entries.len() > DIR_LISTINGS_PER_DIRECTORY {
            let oldest_index = entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.used_at)
                .map(|(index, _)| index)
                .expect("entries is non-empty");
            entries.remove(oldest_index);
        }
        Ok((listing, skip))
    }

    /// Evict a handle: flush dirty data, then release.
    async fn evict_handle(&self, ino: u64, file_handle: u64) {
        // Flush commits any buffered writes to CAS+Hub before releasing.
        let _ = self.virtual_fs.flush(ino, file_handle, None).await;
        if let Err(e) = self.virtual_fs.release(file_handle).await {
            tracing::error!("NFS evict_handle: release failed for ino={}: errno={}", ino, e);
        }
    }

    /// Get or open a pooled read handle with a shared pin. Cold-read races
    /// converge on a single pooled handle so that concurrent NFS readahead
    /// RPCs share one remote reader (its fetched and in-flight blocks)
    /// instead of fetching the same data twice.
    async fn get_or_open_handle(&self, ino: u64) -> Result<u64, nfsstat3> {
        if let Some(handle) = self.acquire_shared(ino) {
            return Ok(handle);
        }
        let file_handle = match self.virtual_fs.open(ino, false, false, None).await {
            Ok(handle) => handle,
            Err(err) => return self.acquire_shared(ino).ok_or_else(|| errno_to_nfs(err)),
        };

        enum Outcome {
            ShareExisting(u64),
            Inserted(InsertResult),
        }
        let outcome = {
            let mut pool = self.handle_pool.lock().expect("handle_pool poisoned");
            if let Some(existing) = pool.acquire_shared(ino) {
                Outcome::ShareExisting(existing)
            } else {
                let result = pool.insert(ino, file_handle);
                pool.acquire_shared(ino);
                Outcome::Inserted(result)
            }
        };
        match outcome {
            Outcome::ShareExisting(existing) => {
                let _ = self.virtual_fs.release(file_handle).await;
                Ok(existing)
            }
            Outcome::Inserted(result) => {
                self.process_insert_result(result).await;
                Ok(file_handle)
            }
        }
    }

    fn acquire_shared(&self, ino: u64) -> Option<u64> {
        self.handle_pool
            .lock()
            .expect("handle_pool poisoned")
            .acquire_shared(ino)
    }

    async fn process_insert_result(&self, result: InsertResult) {
        for (evicted_ino, evicted_handle) in result.evicted {
            self.evict_handle(evicted_ino, evicted_handle).await;
        }
        if let Some(replaced_handle) = result.replaced {
            let _ = self.virtual_fs.release(replaced_handle).await;
        }
    }

    /// Create a file and insert the handle into the pool.
    async fn create_file(
        &self,
        dirid: fileid3,
        filename: &filename3,
        mode: u16,
        uid: u32,
        gid: u32,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = nfs_name(filename)?;
        let (attr, file_handle) = self
            .virtual_fs
            .create(dirid, name, mode, uid, gid, None)
            .await
            .map_err(errno_to_nfs)?;
        let ino = attr.ino;
        let fattr = vfs_attr_to_nfs(&attr);
        self.insert_handle(ino, file_handle).await;
        Ok((ino, fattr))
    }

    /// Insert a writable handle into the pool (used after create).
    async fn insert_handle(&self, ino: u64, file_handle: u64) {
        let result = {
            let mut pool = self.handle_pool.lock().expect("handle_pool poisoned");
            pool.insert(ino, file_handle)
        };
        for (evicted_ino, evicted_handle) in result.evicted {
            self.evict_handle(evicted_ino, evicted_handle).await;
        }
        if let Some(replaced_handle) = result.replaced {
            self.evict_handle(ino, replaced_handle).await;
        }
    }
}

#[async_trait]
impl NFSFileSystem for NFSAdapter {
    fn root_dir(&self) -> fileid3 {
        1
    }

    /// A handle is the generation, the inode number and, with `path_handles`
    /// and when it fits in the 64-byte NFSv3 limit, the file's path. Inode
    /// numbers change when the server restarts, so a handle of an earlier
    /// server is resolved again by its path (a new file at that path takes
    /// it over), and is stale when the path did not fit or is gone.
    fn id_to_fh(&self, id: fileid3) -> nfs_fh3 {
        let mut data = Vec::with_capacity(nfsserve::nfs::NFS3_FHSIZE as usize);
        data.extend_from_slice(&self.generation.to_le_bytes());
        data.extend_from_slice(&id.to_le_bytes());
        if self.path_handles
            && let Some(path) = self.virtual_fs.full_path(id)
            && data.len() + path.len() <= nfsserve::nfs::NFS3_FHSIZE as usize
        {
            data.extend_from_slice(path.as_bytes());
        }
        nfs_fh3 { data }
    }

    fn fh_to_id(&self, fh: &nfs_fh3) -> Result<fileid3, nfsstat3> {
        let Some((generation, rest)) = fh.data.split_first_chunk() else {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        };
        let Some((id, path)) = rest.split_first_chunk() else {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        };
        let (generation, id) = (u64::from_le_bytes(*generation), u64::from_le_bytes(*id));
        if generation == self.generation || id == self.root_dir() {
            return Ok(id);
        }
        // An empty path is a handle whose path did not fit, not the root.
        if path.is_empty() {
            return Err(nfsstat3::NFS3ERR_STALE);
        }
        // fh_to_id is synchronous; resolving may list directories on the Hub.
        let runtime = tokio::runtime::Handle::current();
        tokio::task::block_in_place(|| runtime.block_on(self.path_to_id(path))).map_err(|_| nfsstat3::NFS3ERR_STALE)
    }

    fn capabilities(&self) -> VFSCapabilities {
        if self.read_only {
            VFSCapabilities::ReadOnly
        } else {
            VFSCapabilities::ReadWrite
        }
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = nfs_name(filename).map_err(|_| nfsstat3::NFS3ERR_NOENT)?;
        self.virtual_fs
            .lookup(dirid, name)
            .await
            .map(|a| a.ino)
            .map_err(errno_to_nfs)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        self.virtual_fs
            .getattr(id)
            .map(|a| vfs_attr_to_nfs(&a))
            .map_err(errno_to_nfs)
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        // Share the pooled handle across concurrent readers: its remote
        // reader serves NFS readahead RPCs in parallel, from blocks already
        // fetched or in flight. The shared pin only blocks LRU eviction.
        let file_handle = match self.acquire_shared(id) {
            Some(handle) => handle,
            None => self.get_or_open_handle(id).await?,
        };

        let result = self.virtual_fs.read(file_handle, offset, count).await;
        self.handle_pool.lock().expect("handle_pool poisoned").unpin(id);

        match result {
            Ok((bytes, eof)) => Ok((reply_bytes(bytes), eof)),
            Err(libc::EBADF) => {
                // unlink/rename can remove() a pinned entry while a read is
                // in flight. Drop the stale entry and retry once with a
                // freshly-opened handle outside the pool.
                {
                    let mut pool = self.handle_pool.lock().expect("handle_pool poisoned");
                    if pool.peek(id) == Some(file_handle) {
                        pool.remove(id);
                    }
                }
                let handle = self
                    .virtual_fs
                    .open(id, false, false, None)
                    .await
                    .map_err(errno_to_nfs)?;
                let result = self.virtual_fs.read(handle, offset, count).await;
                let _ = self.virtual_fs.release(handle).await;
                result.map(|(b, eof)| (reply_bytes(b), eof)).map_err(errno_to_nfs)
            }
            Err(err) => Err(errno_to_nfs(err)),
        }
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let (listing, skip) = self.directory_listing(dirid, start_after).await?;
        let end_index = skip.saturating_add(max_entries).min(listing.entries.len());
        let page: Vec<DirEntry> = listing.entries[skip..end_index]
            .iter()
            .map(|entry| DirEntry {
                fileid: entry.ino,
                name: entry.name.as_bytes().to_vec().into(),
                attr: entry.attr,
            })
            .collect();
        let end = end_index >= listing.entries.len();
        Ok(ReadDirResult { entries: page, end })
    }

    // ── Write operations ────────────────────────────────────────────────

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let size = match setattr.size {
            set_size3::size(s) => Some(s),
            set_size3::Void => None,
        };
        let mode = match setattr.mode {
            set_mode3::mode(m) => Some((m & 0o7777) as u16),
            set_mode3::Void => None,
        };
        let uid = match setattr.uid {
            set_uid3::uid(u) => Some(u),
            set_uid3::Void => None,
        };
        let gid = match setattr.gid {
            set_gid3::gid(g) => Some(g),
            set_gid3::Void => None,
        };
        let atime = match setattr.atime {
            set_atime::SET_TO_CLIENT_TIME(t) => Some(nfstime_to_system_time(t)),
            set_atime::SET_TO_SERVER_TIME => Some(SystemTime::now()),
            set_atime::DONT_CHANGE => None,
        };
        let mtime = match setattr.mtime {
            set_mtime::SET_TO_CLIENT_TIME(t) => Some(nfstime_to_system_time(t)),
            set_mtime::SET_TO_SERVER_TIME => Some(SystemTime::now()),
            set_mtime::DONT_CHANGE => None,
        };
        self.virtual_fs
            .setattr(id, size, mode, uid, gid, atime, mtime)
            .await
            .map(|a| vfs_attr_to_nfs(&a))
            .map_err(errno_to_nfs)
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        // Fast path: try the existing pool handle. `virtual_fs.write` is a
        // synchronous `pwrite` with no yield point, so peeking without
        // pinning is safe — the pool can't evict mid-call.
        //
        // The pool may hold a *read-only* handle for this inode from a prior
        // READ RPC. macOS NFS readily issues READs during stat / `ls` to
        // populate its attribute cache, well before any write. Writing to a
        // Lazy/read-only handle returns EBADF, which `errno_to_nfs` maps to
        // `NFS3ERR_STALE`. macOS treats STALE on WRITE as a hard failure and
        // silently drops the pending writes from its buffer — `dd` reports
        // success but the bytes never reach the server. Symptom seen in the
        // wild: `fsync(2)` on the file returns ESTALE.
        //
        // Fix: on EBADF, evict the read-only handle and reopen writable
        // (which materializes the staging file), then retry the write.
        let existing = self.handle_pool.lock().expect("handle_pool poisoned").peek(id);
        if let Some(fh) = existing {
            match self.virtual_fs.write(id, fh, offset, data) {
                Ok(_) => {
                    self.virtual_fs.schedule_flush(id);
                    return self
                        .virtual_fs
                        .getattr(id)
                        .map(|a| vfs_attr_to_nfs(&a))
                        .map_err(errno_to_nfs);
                }
                Err(libc::EBADF) => {
                    // Handle was opened read-only. Evict + remove from pool so
                    // a concurrent caller doesn't peek a freshly-released fh.
                    // Mirrors the analogous EBADF retry in `read()` above.
                    // Guard against removing a different fh: a successful
                    // concurrent upgrader may have already replaced our entry.
                    {
                        let mut pool = self.handle_pool.lock().expect("handle_pool poisoned");
                        if pool.peek(id) == Some(fh) {
                            pool.remove(id);
                        }
                    }
                    self.evict_handle(id, fh).await;
                }
                Err(e) => return Err(errno_to_nfs(e)),
            }
        }

        // Slow path: open a writable handle, run the pwrite, THEN publish the
        // handle to the pool. Two concurrent writers can both reach this
        // branch and open distinct writable handles (open is serialized by
        // VirtualFs's per-inode staging lock, so the calls don't overlap, but
        // they DO produce two distinct fh). If we inserted before the pwrite,
        // the second writer's `insert_handle` would release the first
        // writer's freshly-opened fh as `replaced` — and the first writer's
        // subsequent pwrite would hit EBADF on a closed fh, mapping back to
        // NFS3ERR_STALE (silent data loss, the very symptom this code path
        // exists to avoid). By writing before publishing, the fh stays
        // private to this task until its pwrite completes; nothing else can
        // see it, nothing else can release it.
        let fh = self
            .virtual_fs
            .open(id, true, false, None)
            .await
            .map_err(errno_to_nfs)?;
        if let Err(e) = self.virtual_fs.write(id, fh, offset, data) {
            // Write failed — release the fh we opened so we don't leak it.
            let _ = self.virtual_fs.release(fh).await;
            return Err(errno_to_nfs(e));
        }
        // Publish only on success. Any concurrent writer that reaches this
        // point will release its own fh via the same Err path or replace
        // ours via insert_handle's eviction, but by then our pwrite has
        // committed to the staging file.
        self.insert_handle(id, fh).await;
        // NFS has no close/flush RPC, so schedule a debounced flush after
        // each write to ensure data eventually gets committed to the Hub.
        self.virtual_fs.schedule_flush(id);
        self.virtual_fs
            .getattr(id)
            .map(|a| vfs_attr_to_nfs(&a))
            .map_err(errno_to_nfs)
    }

    async fn create(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let mode = match attr.mode {
            set_mode3::mode(m) => (m & 0o7777) as u16,
            set_mode3::Void => 0o644,
        };
        let uid = match attr.uid {
            set_uid3::uid(u) => u,
            set_uid3::Void => self.virtual_fs.default_uid(),
        };
        let gid = match attr.gid {
            set_gid3::gid(g) => g,
            set_gid3::Void => self.virtual_fs.default_gid(),
        };
        let (ino, fattr) = self.create_file(dirid, filename, mode, uid, gid).await?;
        // Schedule a flush so empty files (e.g. `touch`) get committed to remote.
        self.virtual_fs.schedule_flush(ino);
        Ok((ino, fattr))
    }

    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let (ino, _) = self
            .create_file(
                dirid,
                filename,
                0o644,
                self.virtual_fs.default_uid(),
                self.virtual_fs.default_gid(),
            )
            .await?;
        self.virtual_fs.schedule_flush(ino);
        Ok(ino)
    }

    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = nfs_name(dirname)?;
        let attr = self
            .virtual_fs
            .mkdir(
                dirid,
                name,
                0o755,
                self.virtual_fs.default_uid(),
                self.virtual_fs.default_gid(),
            )
            .await
            .map_err(errno_to_nfs)?;
        Ok((attr.ino, vfs_attr_to_nfs(&attr)))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = nfs_name(filename)?;
        let attr = self.virtual_fs.lookup(dirid, name).await.map_err(errno_to_nfs)?;
        let ino = attr.ino;
        match attr.kind {
            InodeKind::Directory => self.virtual_fs.rmdir(dirid, name).await.map_err(errno_to_nfs)?,
            _ => self.virtual_fs.unlink(dirid, name).await.map_err(errno_to_nfs)?,
        }
        // Evict from handle pool so the FD is released immediately.
        // Without this, deleted files' handles linger until LRU-evicted.
        let evicted = self.handle_pool.lock().expect("handle_pool poisoned").remove(ino);
        if let Some(file_handle) = evicted {
            self.evict_handle(ino, file_handle).await;
        }
        Ok(())
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let from_name = nfs_name(from_filename)?;
        let to_name = nfs_name(to_filename)?;
        // If destination exists and is a different inode from source, it will be
        // unlinked by rename. Evict its stale handle (same reason as remove()).
        // Only resolve source ino when destination exists (the rare overwrite case).
        let dest_ino = self.virtual_fs.lookup(to_dirid, to_name).await.ok().map(|a| a.ino);
        let src_ino = if dest_ino.is_some() {
            self.virtual_fs.lookup(from_dirid, from_name).await.ok().map(|a| a.ino)
        } else {
            None
        };
        self.virtual_fs
            .rename(from_dirid, from_name, to_dirid, to_name, false)
            .await
            .map_err(errno_to_nfs)?;
        // Skip same-inode renames (no-op) to avoid evicting the live handle.
        if let Some(ino) = dest_ino
            && dest_ino != src_ino
        {
            let evicted = self.handle_pool.lock().expect("handle_pool poisoned").remove(ino);
            if let Some(file_handle) = evicted {
                self.evict_handle(ino, file_handle).await;
            }
        }
        Ok(())
    }

    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink: &nfspath3,
        attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = nfs_name(linkname)?;
        let target = std::str::from_utf8(&symlink.0).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let mode = match attr.mode {
            set_mode3::mode(m) => (m & 0o7777) as u16,
            set_mode3::Void => 0o777,
        };
        let uid = match attr.uid {
            set_uid3::uid(u) => u,
            set_uid3::Void => self.virtual_fs.default_uid(),
        };
        let gid = match attr.gid {
            set_gid3::gid(g) => g,
            set_gid3::Void => self.virtual_fs.default_gid(),
        };
        let vfs_attr = self
            .virtual_fs
            .symlink(dirid, name, target, mode, uid, gid)
            .await
            .map_err(errno_to_nfs)?;
        Ok((vfs_attr.ino, vfs_attr_to_nfs(&vfs_attr)))
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        let target = self.virtual_fs.readlink(id).map_err(errno_to_nfs)?;
        Ok(nfsstring(target.into_bytes()))
    }
}

// ── Mount orchestration ────────────────────────────────────────────────

pub async fn mount_nfs(
    virtual_fs: Arc<VirtualFs>,
    mount_point: &Path,
    metadata_ttl_ms: u64,
    read_only: bool,
    daemon_guard: Option<&mut DaemonGuard>,
) -> std::io::Result<()> {
    let vfs_for_shutdown = virtual_fs.clone();
    let adapter = NFSAdapter::new(virtual_fs, read_only);
    let pool_for_shutdown = adapter.handle_pool.clone();

    // When the poll loop detects a remote change on `ino`, drop the pooled
    // file handle. Pooled handles are bound to the xet_hash captured at
    // open() time (see `open_lazy`); without eviction, subsequent NFS reads
    // keep streaming the pre-update content even though `stat()` already
    // reports the new size — see issue #160.
    let pool = pool_for_shutdown.clone();
    let vfs = vfs_for_shutdown.clone();
    let rt = tokio::runtime::Handle::current();
    // NFS has no kernel page cache to invalidate, so the `InvalKind` page-vs-attr
    // distinction (a FUSE-only deadlock guard, #195) doesn't apply here: we always
    // drop the pooled handle so the next read re-opens at the new xet_hash.
    vfs_for_shutdown.set_invalidator(Box::new(move |ino, _kind| {
        let Some(fh) = pool.lock().expect("handle_pool poisoned").remove(ino) else {
            return;
        };
        let vfs = vfs.clone();
        rt.spawn(async move {
            if let Err(e) = vfs.release(fh).await {
                tracing::debug!("NFS invalidator: release ino={} failed: errno={}", ino, e);
            }
        });
    }));

    // Windows mount.exe always asks the portmapper on port 111, so each
    // mount needs a loopback address of its own. Derive it from the mount
    // point so a remount reaches the same address: the Windows client keeps
    // trying the servers it knew, and a new address per start leaves it
    // retrying dead ones, which blocks every later mount.
    #[cfg(windows)]
    let host = {
        // FNV-1a: stable across Rust versions, unlike DefaultHasher.
        let hash = mount_point
            .to_string_lossy()
            .to_ascii_lowercase()
            .bytes()
            .fold(0x811c_9dc5_u32, |hash, byte| {
                (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
            });
        let [b, c, d, _] = hash.to_le_bytes();
        format!("127.{b}.{c}.{}", d.max(2))
    };
    #[cfg(not(windows))]
    let host = "127.0.0.1".to_string();
    let mut listener = NFSTcpListener::bind(&format!("{host}:0"), adapter).await?;
    let port = listener.get_listen_port();
    info!("NFS server listening on {host}:{port}");

    // Register mount/unmount listener: nfsserve sends `false` on UMNT.
    let (mount_tx, mut mount_rx) = tokio::sync::mpsc::channel::<bool>(1);
    listener.set_mount_listener(mount_tx);

    let mount_point_str = mount_point
        .to_str()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid mount path"))?;

    // Start serving NFS requests *before* the mount command, otherwise
    // mount.nfs has nobody to talk to and fails with EIO.
    let server_handle = tokio::spawn(async move {
        if let Err(e) = listener.handle_forever().await {
            tracing::error!("NFS server error: {}", e);
        }
    });

    // Convert ms to seconds (rounding up so 100ms → 1s, not 0s which disables caching entirely)
    let actimeo = metadata_ttl_ms.div_ceil(1000);

    // Platform-specific mount command
    #[cfg(target_os = "macos")]
    {
        // `locallocks` (not `nolocks`): macOS mount_nfs treats `nolocks` as
        // "advisory locking unsupported" and returns ENOTSUP on flock/fcntl,
        // which breaks Python `filelock`, `huggingface_hub`, `datasets`, …
        // `locallocks` keeps lock handling inside the client kernel (no NLM
        // round-trip to the server). `nfsserve` does not implement NLM, so
        // local locking is the only viable option anyway.
        let mut opts = format!("locallocks,vers=3,tcp,rsize=1048576,actimeo={actimeo},port={port},mountport={port}");
        if read_only {
            opts = format!("rdonly,{opts}");
        } else {
            opts = format!("{opts},wsize=1048576");
        }
        let status = std::process::Command::new("mount_nfs")
            .args(["-o", &opts, "127.0.0.1:/", mount_point_str])
            .status()?;
        if !status.success() {
            server_handle.abort();
            return Err(std::io::Error::other(format!("mount command failed with {status}")));
        }
    }

    #[cfg(target_os = "linux")]
    {
        // mount.nfs (nfs-common on Debian/Ubuntu, nfs-utils on RHEL/Fedora/AL2023)
        // is required. It conventionally lives in /sbin or /usr/sbin, which aren't
        // always on PATH for non-login processes, so resolve it explicitly. When it
        // is missing the bare spawn fails with a cryptic "No such file or directory
        // (os error 2)" — see issue #101.
        let Some(mount_nfs) = find_mount_nfs() else {
            server_handle.abort();
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "mount.nfs not found. Install nfs-common (Debian/Ubuntu) or nfs-utils (RHEL/Fedora/AL2023).",
            ));
        };

        let mut mount_opts = format!("nolock,vers=3,tcp,rsize=1048576,actimeo={actimeo},port={port},mountport={port}");
        if !read_only {
            mount_opts = format!("{mount_opts},wsize=1048576");
        }
        let output = if unsafe { libc::getuid() } == 0 {
            std::process::Command::new(&mount_nfs)
                .args(["-o", &mount_opts, "127.0.0.1:/", mount_point_str])
                .output()?
        } else {
            std::process::Command::new("sudo")
                .arg("-n")
                .arg(&mount_nfs)
                .args(["-o", &mount_opts, "127.0.0.1:/", mount_point_str])
                .output()?
        };
        if !output.status.success() {
            server_handle.abort();
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            // mount.nfs exits 32 with EPERM when the kernel mount() syscall is
            // denied — typically a container without CAP_SYS_ADMIN. See issue #101.
            let hint = if stderr.contains("Operation not permitted") {
                "\nhint: the mount syscall was denied. NFS mounts require CAP_SYS_ADMIN; \
                 run the container privileged (e.g. `docker run --privileged` or `--cap-add SYS_ADMIN`) \
                 and ensure seccomp/AppArmor profiles allow the mount syscall."
            } else {
                ""
            };
            return Err(std::io::Error::other(format!(
                "mount.nfs failed with {}: stdout={stdout} stderr={stderr}{hint}",
                output.status
            )));
        }
    }

    // Windows NFS client (Services for NFS / Client for NFS feature).
    // The mount point must be a drive letter (e.g. "Z:") or an empty NTFS dir.
    // Windows mount.exe can't bypass portmapper, so spawn nfsserve's
    // `portmap_listener` on 127.0.0.1:111 to map NFS/MOUNT v3 to the actual
    // server port. Requires Administrator (port 111 is privileged).
    #[cfg(windows)]
    let portmapper_handle = nfsserve::portmap_listener::spawn(
        format!("{host}:111").parse().expect("loopback address"),
        port,
    )
    .await
    .map_err(|e| {
        std::io::Error::other(format!(
            "failed to bind portmapper on {host}:111: {e} (Administrator required, or another portmap is running)"
        ))
    })?;
    let skip_auto_mount = cfg!(windows) && std::env::var_os("HF_MOUNT_SKIP_AUTO_MOUNT").is_some();
    #[cfg(windows)]
    {
        let _ = actimeo; // mount.exe has no actimeo equivalent.
        let mut opts = String::from("nolock,anon,mtype=hard,rsize=32,wsize=32,timeout=60");
        if read_only {
            opts.push_str(",ro");
        }
        let share = format!("\\\\{host}\\!");
        let cmd = format!("mount.exe -o {opts} {share} {mount_point_str}");
        if skip_auto_mount {
            info!(
                "HF_MOUNT_SKIP_AUTO_MOUNT set — server + portmapper running, mount.exe NOT invoked.\n\
                 Run manually in another admin shell:\n  {cmd}"
            );
        } else {
            info!("Running: {cmd}");
            let output = tokio::process::Command::new("mount")
                .args(["-o", &opts, &share, mount_point_str])
                .output()
                .await?;
            if !output.status.success() {
                server_handle.abort();
                portmapper_handle.abort();
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                return Err(std::io::Error::other(format!(
                    "mount.exe failed with {} (is the 'Client for NFS' feature enabled? is the process running as Administrator?): cmd=`{cmd}` stdout={stdout} stderr={stderr}",
                    output.status
                )));
            }
        }
    }

    info!("NFS mount active at {}", mount_point_str);

    // Signal the parent process that the mount is live (daemon mode).
    if let Some(guard) = daemon_guard {
        guard.notify_ready();
    }

    // Wait for unmount signal, server exit, or Ctrl+C.
    // nfsserve sends `true` on MNT and `false` on UMNT — ignore mount events.
    // handle_forever() is an infinite accept() loop that never returns on its own.
    // On Linux, `umount` doesn't always send the UMNT RPC, so we also poll
    // /proc/mounts as a fallback to detect when the mount disappears.
    // SIGTERM future: real signal listener on Unix, never-completing on Windows.
    #[cfg(unix)]
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("Failed to register SIGTERM");
    #[cfg(unix)]
    let sigterm_fut = async move { sigterm.recv().await };
    #[cfg(not(unix))]
    let sigterm_fut = std::future::pending::<Option<()>>();
    tokio::pin!(server_handle, sigterm_fut);
    loop {
        tokio::select! {
            msg = mount_rx.recv() => {
                match msg {
                    Some(true) => continue,  // mount event, keep waiting
                    _ => {
                        info!("NFS unmount detected via UMNT, shutting down");
                        break;
                    }
                }
            }
            _ = &mut server_handle => {
                info!("NFS server exited");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                info!("Received Ctrl+C, unmounting...");
                unmount_nfs(mount_point_str);
                break;
            }
            _ = &mut sigterm_fut => {
                info!("Received SIGTERM, unmounting...");
                unmount_nfs(mount_point_str);
                break;
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                if !skip_auto_mount && !is_mounted(mount_point_str) {
                    info!("NFS mount disappeared, shutting down");
                    break;
                }
            }
        }
    }

    // Stop the NFS server task explicitly (dropping the JoinHandle does not
    // cancel a tokio task — the server would keep accept()ing on its socket).
    server_handle.abort();
    let _ = server_handle.await;
    #[cfg(windows)]
    portmapper_handle.abort();

    // Drain handle pool: flush and release all cached handles before VFS shutdown.
    let entries = pool_for_shutdown.lock().expect("handle_pool poisoned").drain();
    for (ino, file_handle) in entries {
        let _ = vfs_for_shutdown.flush(ino, file_handle, None).await;
        let _ = vfs_for_shutdown.release(file_handle).await;
    }

    vfs_for_shutdown.shutdown();
    Ok(())
}

// ── Handle Pool ────────────────────────────────────────────────────────
//
// NFS v3 is stateless — there is no open/close. Every read arrives with
// just a fileid. Our VFS, however, is stateful: open() allocates a file
// handle that tracks fetched blocks, staging files, etc.
//
// The handle pool bridges the gap: it caches VFS file handles keyed by
// inode, evicting the least-recently-used entry when full. Eviction
// calls flush() then release() — flush commits dirty write data to
// CAS+Hub, release frees the fetched blocks. A subsequent read on an
// evicted file simply re-opens it (cold open, read-ahead restarts).
//
// The remote reader (virtual_fs/remote_reader.rs) caps read-ahead per
// handle and across handles. Each handle also keeps up to 8 MiB of blocks
// already read, so the pool caps those at about capacity × 8 MiB.

const HANDLE_POOL_CAPACITY: usize = 64;

struct InsertResult {
    /// LRU evictions of unpinned entries to bring the pool back to capacity.
    evicted: Vec<(u64, u64)>,
    /// Replaced handle for the same ino (e.g. read -> write upgrade).
    replaced: Option<u64>,
}

struct HandleEntry {
    file_handle: u64,
    /// Number of in-flight operations using this handle. Pinned entries
    /// (pin_count > 0) are skipped during LRU eviction so that concurrent
    /// reads never encounter a released handle.
    pin_count: u32,
}

struct HandlePool {
    handles: HashMap<u64, HandleEntry>, // ino -> entry
    order: VecDeque<u64>,               // ino access order (front = oldest)
}

impl HandlePool {
    fn new() -> Self {
        Self {
            handles: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Increment pin_count and return the handle. Does not touch LRU order.
    fn pin(&mut self, ino: u64) -> Option<u64> {
        let entry = self.handles.get_mut(&ino)?;
        entry.pin_count += 1;
        Some(entry.file_handle)
    }

    fn unpin(&mut self, ino: u64) {
        if let Some(entry) = self.handles.get_mut(&ino) {
            entry.pin_count = entry.pin_count.saturating_sub(1);
        }
    }

    /// Pin and promote to MRU. Concurrent readers stack pins on the same
    /// entry — eviction is blocked until every pin is released.
    fn acquire_shared(&mut self, ino: u64) -> Option<u64> {
        let handle = self.pin(ino)?;
        if self.order.back() != Some(&ino) {
            self.order_remove(ino);
            self.order.push_back(ino);
        }
        Some(handle)
    }

    /// Look up a handle without pinning. Safe only when the caller does not
    /// yield before using the handle.
    fn peek(&self, ino: u64) -> Option<u64> {
        self.handles.get(&ino).map(|e| e.file_handle)
    }

    /// Remove an entry from the pool, returning the file handle if present.
    fn remove(&mut self, ino: u64) -> Option<u64> {
        let entry = self.handles.remove(&ino)?;
        self.order_remove(ino);
        Some(entry.file_handle)
    }

    /// Drain all entries, returning (ino, file_handle) pairs.
    fn drain(&mut self) -> Vec<(u64, u64)> {
        self.order.clear();
        self.handles
            .drain()
            .map(|(ino, entry)| (ino, entry.file_handle))
            .collect()
    }

    fn order_remove(&mut self, ino: u64) {
        if let Some(pos) = self.order.iter().position(|&i| i == ino) {
            self.order.remove(pos);
        }
    }

    /// Insert a handle. Returns evicted entries that the caller must release:
    /// - `evicted`: LRU evictions to bring the pool back to capacity
    /// - `replaced`: old handle for the same ino (e.g. replacing read with write)
    ///
    /// Pinned entries (in-flight reads) are skipped during eviction. If all
    /// entries are pinned the pool grows beyond capacity temporarily but
    /// shrinks back on the next insert after pins are released.
    fn insert(&mut self, ino: u64, file_handle: u64) -> InsertResult {
        let replaced = if let Some(old) = self.handles.remove(&ino) {
            self.order_remove(ino);
            Some(old.file_handle)
        } else {
            None
        };
        // Evict the strict LRU (front of order). If it is pinned, grow the
        // pool rather than evicting a newer unpinned entry — otherwise a
        // freshly-inserted create handle could be released before the client
        // sends its first WRITE.
        let mut evicted = Vec::new();
        while self.handles.len() >= HANDLE_POOL_CAPACITY {
            let lru_ino = match self.order.front() {
                Some(&ino) => ino,
                None => break,
            };
            let pinned = self.handles.get(&lru_ino).is_some_and(|entry| entry.pin_count != 0);
            if pinned {
                break;
            }
            self.order.pop_front();
            if let Some(entry) = self.handles.remove(&lru_ino) {
                evicted.push((lru_ino, entry.file_handle));
            }
        }
        self.handles.insert(
            ino,
            HandleEntry {
                file_handle,
                pin_count: 0,
            },
        );
        self.order.push_back(ino);
        InsertResult { evicted, replaced }
    }
}

// ── Conversions ────────────────────────────────────────────────────────

fn nfs_name(filename: &filename3) -> Result<&str, nfsstat3> {
    std::str::from_utf8(&filename.0).map_err(|_| nfsstat3::NFS3ERR_INVAL)
}

fn errno_to_nfs(e: i32) -> nfsstat3 {
    match e {
        libc::ENOENT => nfsstat3::NFS3ERR_NOENT,
        libc::EIO => nfsstat3::NFS3ERR_IO,
        libc::EACCES => nfsstat3::NFS3ERR_ACCES,
        libc::EEXIST => nfsstat3::NFS3ERR_EXIST,
        libc::ENOTDIR => nfsstat3::NFS3ERR_NOTDIR,
        libc::EISDIR => nfsstat3::NFS3ERR_ISDIR,
        libc::EINVAL => nfsstat3::NFS3ERR_INVAL,
        libc::EROFS => nfsstat3::NFS3ERR_ROFS,
        libc::ENOTEMPTY => nfsstat3::NFS3ERR_NOTEMPTY,
        libc::EBADF => nfsstat3::NFS3ERR_STALE,
        libc::ENOSPC => nfsstat3::NFS3ERR_NOSPC,
        // Transient (rate limit / server overload): NFSv3's "try again later",
        // so clients retry instead of failing hard with I/O error.
        libc::EAGAIN => nfsstat3::NFS3ERR_JUKEBOX,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

fn system_time_to_nfstime(t: SystemTime) -> nfstime3 {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    nfstime3 {
        seconds: d.as_secs().min(u32::MAX as u64) as u32,
        nseconds: d.subsec_nanos(),
    }
}

/// Resolve the `mount.nfs` binary, searching `$PATH` plus the conventional
/// sbin directories (which are often absent from a non-login process's PATH).
/// Returns `None` when `nfs-common`/`nfs-utils` is not installed.
#[cfg(target_os = "linux")]
fn find_mount_nfs() -> Option<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    for fallback in ["/sbin", "/usr/sbin", "/bin", "/usr/bin"] {
        let dir = std::path::PathBuf::from(fallback);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.into_iter()
        .map(|dir| dir.join("mount.nfs"))
        .find(|candidate| candidate.is_file())
}

fn unmount_nfs(mount_point: &str) {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        if let Ok(c_path) = CString::new(mount_point)
            && unsafe { libc::umount2(c_path.as_ptr(), libc::MNT_DETACH) } == 0
        {
            return;
        }
        let result = if unsafe { libc::getuid() } == 0 {
            std::process::Command::new("umount").arg(mount_point).status()
        } else {
            std::process::Command::new("sudo")
                .args(["-n", "umount", mount_point])
                .status()
        };
        if let Err(e) = result {
            tracing::warn!("NFS unmount fallback failed for {}: {}", mount_point, e);
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        if let Ok(c_path) = CString::new(mount_point)
            && unsafe { libc::unmount(c_path.as_ptr(), libc::MNT_FORCE) } == 0
        {
            return;
        }
        if let Err(e) = std::process::Command::new("umount").arg(mount_point).status() {
            tracing::warn!("NFS unmount fallback failed for {}: {}", mount_point, e);
        }
    }

    // `umount.exe` ships with the Windows NFS client. `-f` forces unmount
    // even if handles are still open.
    #[cfg(windows)]
    if let Err(e) = std::process::Command::new("umount").args(["-f", mount_point]).status() {
        tracing::warn!("NFS unmount fallback failed for {}: {}", mount_point, e);
    }
}

/// Check if a path is still an active mount point.
fn is_mounted(path: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read("/proc/mounts")
            .map(|contents| proc_mounts_contains(&contents, path))
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        // Best-effort: the drive letter / mount path disappears from the FS namespace
        // when the NFS mount is torn down. metadata() succeeds while it's live.
        std::fs::metadata(path).is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        // On macOS, check via statfs: a mounted NFS will have f_fstypename = "nfs"
        use std::ffi::CString;
        use std::mem::MaybeUninit;
        let c_path = match CString::new(path) {
            Ok(p) => p,
            Err(_) => return false,
        };
        unsafe {
            let mut buf = MaybeUninit::<libc::statfs>::uninit();
            if libc::statfs(c_path.as_ptr(), buf.as_mut_ptr()) == 0 {
                let buf = buf.assume_init();
                let fstype = std::ffi::CStr::from_ptr(buf.f_fstypename.as_ptr());
                fstype.to_bytes() == b"nfs"
            } else {
                false
            }
        }
    }
}

/// Did the raw `/proc/mounts` table list a mount at exactly `path`? Field 2
/// is the mount point, with whitespace and backslash octal-escaped by the
/// kernel (`\040`, `\011`, `\012`, `\134`). Parsing stays on bytes: a
/// non-UTF-8 byte in any line can neither fail the whole read nor hide a
/// matching entry.
#[cfg(any(target_os = "linux", test))]
fn proc_mounts_contains(contents: &[u8], path: &str) -> bool {
    contents.split(|&b| b == b'\n').any(|line| {
        let mut fields = line.split(|b| b.is_ascii_whitespace());
        let _ = fields.next(); // mount device
        fields
            .next()
            .is_some_and(|field| unescape_mount_field(field).as_slice() == path.as_bytes())
    })
}

/// Octal-unescape one `/proc/mounts` field: a backslash followed by three
/// octal digits decodes to that byte; any other backslash stays literal.
#[cfg(any(target_os = "linux", test))]
fn unescape_mount_field(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        if field[i] == b'\\' && i + 3 < field.len() {
            let digits = &field[i + 1..i + 4];
            if digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
                let value =
                    u16::from(digits[0] - b'0') * 64 + u16::from(digits[1] - b'0') * 8 + u16::from(digits[2] - b'0');
                out.push(value as u8);
                i += 4;
                continue;
            }
        }
        out.push(field[i]);
        i += 1;
    }
    out
}

fn vfs_attr_to_nfs(attr: &VirtualFsAttr) -> fattr3 {
    let ftype = match attr.kind {
        InodeKind::File => ftype3::NF3REG,
        InodeKind::Directory => ftype3::NF3DIR,
        InodeKind::Symlink => ftype3::NF3LNK,
    };
    fattr3 {
        ftype,
        mode: attr.perm as u32,
        nlink: attr.nlink,
        uid: attr.uid,
        gid: attr.gid,
        size: attr.size,
        used: attr.blocks * 512,
        rdev: specdata3 {
            specdata1: 0,
            specdata2: 0,
        },
        fsid: 0,
        fileid: attr.ino,
        atime: system_time_to_nfstime(attr.atime),
        mtime: system_time_to_nfstime(attr.mtime),
        ctime: system_time_to_nfstime(attr.ctime),
    }
}

fn nfstime_to_system_time(t: nfstime3) -> SystemTime {
    let nsec = t.nseconds.min(999_999_999);
    UNIX_EPOCH + std::time::Duration::new(t.seconds as u64, nsec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_mocks::{MockHub, MockXet, TestOpts, make_test_vfs};
    use std::time::{Duration, Instant};

    #[test]
    fn proc_mounts_matches_octal_escaped_mount_point() {
        let contents = b"server:/export /mnt\\040point nfs4 rw,relro 0 0\n";
        assert!(proc_mounts_contains(contents, "/mnt point"));
        assert!(!proc_mounts_contains(contents, "/mntpoint"));
    }

    #[test]
    fn proc_mounts_tolerates_non_utf8_bytes_in_unrelated_lines() {
        let mut contents = b"server:/export /mnt\\040point nfs4 rw 0 0\n".to_vec();
        contents.extend_from_slice(b"server:/export /bad\xff\xfepath nfs4 rw 0 0\n");
        assert!(proc_mounts_contains(&contents, "/mnt point"));
    }

    #[test]
    fn proc_mounts_absent_path_returns_false() {
        let contents = b"server:/export /mnt nfs4 rw 0 0\n";
        assert!(!proc_mounts_contains(contents, "/mnt point"));
        assert!(!proc_mounts_contains(contents, "/other"));
        assert!(!proc_mounts_contains(b"", "/mnt"));
    }

    #[test]
    fn proc_mounts_backslash_escape_round_trips() {
        let contents = b"server:/export /mnt\\134point nfs4 rw 0 0\n";
        assert!(proc_mounts_contains(contents, "/mnt\\point"));
        assert!(!proc_mounts_contains(contents, "/mntpoint"));
    }

    #[test]
    fn read_reply_reuses_owned_payload_but_not_oversized_storage() {
        let owned = bytes::Bytes::from(vec![7; 1 << 20]);
        let ptr = owned.as_ptr();
        let reply = reply_bytes(owned);
        assert_eq!(reply.as_ptr(), ptr);
        let full = bytes::Bytes::from(vec![9; 1 << 20]);
        let mut partial = reply_bytes(full.slice(3..12));
        partial[0] = 2;
        assert_eq!(full[3], 9);
        let slice = full.slice(17..20);
        drop(full);
        let tail = reply_bytes(slice);
        assert_eq!(tail, [9; 3]);
        assert!(tail.capacity() < 1 << 20);
    }

    /// A handle from an earlier server (other inode numbers, other
    /// generation) still names the same file, through the path it carries.
    #[test]
    fn handle_from_earlier_server_resolves_by_path() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let hub = MockHub::new();
        hub.add_file("a.txt", 1, Some("hash_a"), None);
        hub.add_file("dir/b.txt", 1, Some("hash_b"), None);
        let new_adapter = || {
            let vfs = make_test_vfs(hub.clone(), MockXet::new(), TestOpts::default(), &rt);
            let mut adapter = NFSAdapter::new(vfs, true);
            adapter.path_handles = true;
            adapter
        };
        let first = new_adapter();
        // The second server lists more files, so "dir/b.txt" gets another inode.
        hub.add_dir("aaa");
        hub.add_file("aaa/c.txt", 1, Some("hash_c"), None);
        let mut second = new_adapter();
        second.generation = first.generation + 1;

        rt.block_on(async {
            let dir = first.lookup(1, &nfsstring(b"dir".to_vec())).await.unwrap();
            let file = first.lookup(dir, &nfsstring(b"b.txt".to_vec())).await.unwrap();
            let old_handle = first.id_to_fh(file);

            let aaa = second.lookup(1, &nfsstring(b"aaa".to_vec())).await.unwrap();
            second.lookup(aaa, &nfsstring(b"c.txt".to_vec())).await.unwrap();
            let resolved = second.fh_to_id(&old_handle).expect("old handle resolves");
            assert_ne!(file, resolved, "inode numbers differ between servers");
            assert_eq!(second.virtual_fs.full_path(resolved).as_deref(), Some("dir/b.txt"));
        });
    }

    /// Regression: a WRITE that arrives after a prior READ has populated the
    /// pool with a Lazy/read-only handle must NOT surface as `NFS3ERR_STALE`.
    /// Pre-fix, `nfs.rs::write()` peeked the read-only handle, called
    /// `virtual_fs.write()` which returned EBADF, and `errno_to_nfs` mapped
    /// that to STALE — at which point macOS NFS silently discards the write.
    ///
    /// The fix: on EBADF, evict the read-only handle and re-open writable,
    /// then retry. This test exercises that exact sequence.
    #[test]
    fn write_after_read_upgrades_handle_instead_of_returning_stale() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let hub = MockHub::new();
        hub.add_file("file.txt", 11, Some("orig_hash"), None);
        let xet = MockXet::new();
        xet.add_file("orig_hash", b"hello world");

        let vfs = make_test_vfs(
            hub.clone(),
            xet.clone(),
            TestOpts {
                advanced_writes: true,
                ..Default::default()
            },
            &rt,
        );

        // NFS adapter under test (read-write, like a real bucket mount).
        let adapter = NFSAdapter::new(vfs.clone(), false);

        rt.block_on(async {
            // Resolve the ino so we don't hard-code it.
            let name = nfsstring(b"file.txt".to_vec());
            let ino = adapter.lookup(1, &name).await.expect("lookup");

            // Step 1: a READ populates the pool with a read-only (Lazy) handle.
            let (_buf, _eof) = adapter.read(ino, 0, 11).await.expect("read");
            let pooled_fh_after_read = adapter
                .handle_pool
                .lock()
                .expect("poisoned")
                .peek(ino)
                .expect("pool entry");

            // Step 2: the critical operation — WRITE on the same inode.
            // Pre-fix: this returned Err(NFS3ERR_STALE). Post-fix: it must
            // upgrade the handle and succeed.
            let attr = adapter
                .write(ino, 6, b"RUST!")
                .await
                .expect("write must not return STALE");

            // The new attributes reflect the write.
            assert_eq!(attr.size, 11, "file size should be unchanged (in-place edit)");

            // The pool's handle must have been swapped for a writable one
            // (the slow path inserts a fresh handle after the upgrade).
            let pooled_fh_after_write = adapter
                .handle_pool
                .lock()
                .expect("poisoned")
                .peek(ino)
                .expect("pool entry");
            assert_ne!(
                pooled_fh_after_read, pooled_fh_after_write,
                "pool handle must be different after the upgrade (old Lazy → new writable)"
            );
        });
    }

    /// A second WRITE on the same ino reuses the now-writable pool handle
    /// (fast path: no further open/release dance).
    #[test]
    fn second_write_reuses_writable_handle() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let hub = MockHub::new();
        hub.add_file("file.txt", 11, Some("orig_hash"), None);
        let xet = MockXet::new();
        xet.add_file("orig_hash", b"hello world");

        let vfs = make_test_vfs(
            hub.clone(),
            xet.clone(),
            TestOpts {
                advanced_writes: true,
                ..Default::default()
            },
            &rt,
        );
        let adapter = NFSAdapter::new(vfs.clone(), false);

        rt.block_on(async {
            let name = nfsstring(b"file.txt".to_vec());
            let ino = adapter.lookup(1, &name).await.expect("lookup");

            // First read + write triggers the upgrade.
            adapter.read(ino, 0, 11).await.expect("read");
            adapter.write(ino, 0, b"A").await.expect("first write");
            let fh_after_first_write = adapter
                .handle_pool
                .lock()
                .expect("poisoned")
                .peek(ino)
                .expect("pool entry");

            // Second write should take the fast path (no new open).
            adapter.write(ino, 1, b"B").await.expect("second write");
            let fh_after_second_write = adapter
                .handle_pool
                .lock()
                .expect("poisoned")
                .peek(ino)
                .expect("pool entry");

            assert_eq!(
                fh_after_first_write, fh_after_second_write,
                "fast path must reuse the writable handle"
            );
        });
    }

    /// A WRITE on a file that was never opened goes through the slow path
    /// directly (no fast-path EBADF). Verifies the slow path stands alone.
    #[test]
    fn write_without_prior_read_opens_writable_directly() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let hub = MockHub::new();
        hub.add_file("file.txt", 11, Some("orig_hash"), None);
        let xet = MockXet::new();
        xet.add_file("orig_hash", b"hello world");

        let vfs = make_test_vfs(
            hub.clone(),
            xet.clone(),
            TestOpts {
                advanced_writes: true,
                ..Default::default()
            },
            &rt,
        );
        let adapter = NFSAdapter::new(vfs.clone(), false);

        rt.block_on(async {
            let name = nfsstring(b"file.txt".to_vec());
            let ino = adapter.lookup(1, &name).await.expect("lookup");

            // Pool is empty for this ino; write goes straight to slow path.
            assert!(adapter.handle_pool.lock().unwrap().peek(ino).is_none());
            adapter.write(ino, 0, b"X").await.expect("write");
            assert!(
                adapter.handle_pool.lock().unwrap().peek(ino).is_some(),
                "slow path must have inserted a writable handle"
            );
        });
    }

    #[test]
    fn directory_pages_are_stable_and_new_enumeration_refreshes() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let hub = MockHub::new();
        for name in ["a", "b", "c"] {
            hub.add_file(name, 10, None, None);
        }
        let vfs = make_test_vfs(
            hub.clone(),
            MockXet::new(),
            TestOpts {
                metadata_ttl: Duration::ZERO,
                ..Default::default()
            },
            &rt,
        );
        let adapter = NFSAdapter::new(vfs, true);
        let page = |start_after, max_entries| -> (Vec<(u64, String)>, bool) {
            let result = rt
                .block_on(NFSFileSystem::readdir(
                    &adapter,
                    adapter.root_dir(),
                    start_after,
                    max_entries,
                ))
                .unwrap();
            (
                result
                    .entries
                    .into_iter()
                    .map(|entry| (entry.fileid, String::from_utf8(entry.name.0).unwrap()))
                    .collect(),
                result.end,
            )
        };
        let before = hub.list_tree_call_count();
        let (first, end) = page(0, 3);
        assert!(!end);
        assert_eq!(
            first.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
            [".", "..", "a"]
        );
        let cookie = first.last().unwrap().0;

        hub.remove_file("a");
        hub.remove_file("b");
        hub.add_file("renamed", 10, None, None);
        let (continuation, end) = page(cookie, 10);
        assert!(end);
        assert_eq!(
            continuation.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
            ["b", "c"]
        );
        assert_eq!(hub.list_tree_call_count(), before + 1, "continuations never relist");

        let (fresh, end) = page(0, 10);
        assert!(end);
        assert_eq!(
            fresh.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
            [".", "..", "c", "renamed"]
        );
        assert_eq!(hub.list_tree_call_count(), before + 2);
    }

    #[test]
    fn concurrent_directory_enumerations_keep_their_snapshots() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let hub = MockHub::new();
        for name in ["a", "b", "c", "d"] {
            hub.add_file(name, 10, None, None);
        }
        let vfs = make_test_vfs(
            hub.clone(),
            MockXet::new(),
            TestOpts {
                metadata_ttl: Duration::ZERO,
                ..Default::default()
            },
            &rt,
        );
        let adapter = NFSAdapter::new(vfs, true);
        let page = |start_after, max_entries| -> (Vec<(u64, String)>, bool) {
            let result = rt
                .block_on(NFSFileSystem::readdir(
                    &adapter,
                    adapter.root_dir(),
                    start_after,
                    max_entries,
                ))
                .unwrap();
            (
                result
                    .entries
                    .into_iter()
                    .map(|entry| (entry.fileid, String::from_utf8(entry.name.0).unwrap()))
                    .collect(),
                result.end,
            )
        };

        let before = hub.list_tree_call_count();
        let (first, end) = page(0, 3);
        assert!(!end);
        let first_cookie = first.last().unwrap().0;

        // A second zero-cookie enumeration starts while the first is active.
        hub.remove_file("a");
        hub.add_file("z", 10, None, None);
        hub.add_file("y", 10, None, None);
        let (second, end) = page(0, 6);
        assert!(!end);
        assert_eq!(
            second.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
            [".", "..", "b", "c", "d", "z"]
        );
        let second_cookie = second.last().unwrap().0;

        // Both enumerations resume from their own snapshot without re-listing.
        let (old_tail, end) = page(first_cookie, 10);
        assert!(end);
        assert_eq!(
            old_tail.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
            ["b", "c", "d"]
        );
        let (new_tail, end) = page(second_cookie, 10);
        assert!(end);
        assert_eq!(
            new_tail.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
            ["y"]
        );
        assert_eq!(hub.list_tree_call_count(), before + 2);
    }

    #[test]
    fn snapshot_survives_adapter_final_page_for_truncated_reply() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let hub = MockHub::new();
        for name in ["a", "b", "c", "d"] {
            hub.add_file(name, 10, None, None);
        }
        let vfs = make_test_vfs(
            hub.clone(),
            MockXet::new(),
            TestOpts {
                metadata_ttl: Duration::ZERO,
                ..Default::default()
            },
            &rt,
        );
        let adapter = NFSAdapter::new(vfs, true);
        let page = |start_after, max_entries| -> (Vec<(u64, String)>, bool) {
            let result = rt
                .block_on(NFSFileSystem::readdir(
                    &adapter,
                    adapter.root_dir(),
                    start_after,
                    max_entries,
                ))
                .unwrap();
            (
                result
                    .entries
                    .into_iter()
                    .map(|entry| (entry.fileid, String::from_utf8(entry.name.0).unwrap()))
                    .collect(),
                result.end,
            )
        };

        let before = hub.list_tree_call_count();
        let (all, end) = page(0, 10);
        assert!(end);
        assert_eq!(all.len(), 6);
        let transmitted_cookie = all[3].0; // "b" in ".", "..", "a", "b", "c", "d"

        // The transport truncates that reply after "b" and asks for the rest.
        hub.remove_file("c");
        hub.add_file("z", 10, None, None);
        let (tail, end) = page(transmitted_cookie, 10);
        assert!(end);
        assert_eq!(
            tail.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
            ["c", "d"]
        );
        assert_eq!(
            hub.list_tree_call_count(),
            before + 1,
            "truncated continuation must reuse the retained snapshot"
        );
    }

    #[test]
    #[ignore = "release-mode NFS directory paging benchmark"]
    fn bench_nfs_directory_pages() {
        const FILES: usize = 20_000;
        const PAGE: usize = 64;

        /// The previous per-page implementation: re-list and re-copy the
        /// whole directory on every READDIR reply.
        async fn legacy_all(adapter: &NFSAdapter, files: usize) -> usize {
            let mut count = 0;
            let mut start_after = 0;
            loop {
                let entries = adapter.virtual_fs.readdir(adapter.root_dir()).await.unwrap();
                let skip = if start_after > 0 {
                    entries
                        .iter()
                        .position(|entry| entry.ino == start_after)
                        .map(|index| index + 1)
                        .unwrap_or(0)
                } else {
                    0
                };
                let page: Vec<DirEntry> = entries[skip..]
                    .iter()
                    .take(PAGE)
                    .map(|entry| DirEntry {
                        fileid: entry.ino,
                        name: entry.name.clone().into_bytes().into(),
                        attr: adapter
                            .virtual_fs
                            .getattr(entry.ino)
                            .map(|attr| vfs_attr_to_nfs(&attr))
                            .unwrap_or_default(),
                    })
                    .collect();
                let end = skip + page.len() >= entries.len();
                let last = page.last().map(|entry| entry.fileid);
                count += page.len();
                assert!(count <= files + 2);
                if end {
                    return count;
                }
                start_after = last.expect("non-empty page");
            }
        }

        async fn paged_all(adapter: &NFSAdapter) -> usize {
            let mut count = 0;
            let mut start_after = 0;
            loop {
                let result = NFSFileSystem::readdir(adapter, adapter.root_dir(), start_after, PAGE)
                    .await
                    .unwrap();
                let last = result.entries.last().map(|entry| entry.fileid);
                count += result.entries.len();
                if result.end {
                    return count;
                }
                start_after = last.expect("non-empty page");
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let hub = MockHub::new();
        for i in 0..FILES {
            hub.add_file(&format!("file-{i:05}"), 10, None, None);
        }
        let vfs = make_test_vfs(
            hub,
            MockXet::new(),
            TestOpts {
                metadata_ttl: Duration::from_secs(3600),
                ..Default::default()
            },
            &rt,
        );
        let adapter = NFSAdapter::new(vfs, true);
        for _ in 0..3 {
            let legacy = rt.block_on(async {
                let start = Instant::now();
                assert_eq!(legacy_all(&adapter, FILES).await, FILES + 2);
                start.elapsed()
            });
            let paged = rt.block_on(async {
                let start = Instant::now();
                assert_eq!(paged_all(&adapter).await, FILES + 2);
                start.elapsed()
            });
            eprintln!(
                "NFS {FILES} files, {PAGE} entries/reply: legacy full-list {legacy:?}, paged snapshot {paged:?} ({:.1}x)",
                legacy.as_secs_f64() / paged.as_secs_f64()
            );
        }
    }

    #[test]
    fn handle_pool_basic() {
        let mut pool = HandlePool::new();
        assert!(pool.peek(1).is_none());

        let result = pool.insert(1, 100);
        assert!(result.evicted.is_empty());
        assert!(result.replaced.is_none());
        assert_eq!(pool.peek(1), Some(100));
    }

    #[test]
    fn handle_pool_lru_eviction() {
        let mut pool = HandlePool::new();
        for i in 0..HANDLE_POOL_CAPACITY as u64 {
            pool.insert(i, i + 1000);
        }
        // Promote ino=0 to MRU so the LRU is now ino=1.
        pool.acquire_shared(0);
        pool.unpin(0);

        let result = pool.insert(999, 9999);
        assert_eq!(result.evicted.len(), 1);
        assert_eq!(result.evicted[0], (1, 1001));
        assert!(result.replaced.is_none());

        assert!(pool.peek(1).is_none());
        assert_eq!(pool.peek(999), Some(9999));
    }

    #[test]
    fn handle_pool_no_duplicate_on_reinsert() {
        let mut pool = HandlePool::new();
        pool.insert(1, 100);
        pool.insert(2, 200);
        // Re-insert ino=1 with new handle (e.g. replacing read with write)
        let result = pool.insert(1, 101);
        assert_eq!(result.replaced, Some(100), "old handle should be returned for release");
        assert!(result.evicted.is_empty());

        assert_eq!(pool.peek(1), Some(101));
        // order should have exactly 2 entries, not 3
        assert_eq!(pool.order.len(), 2);
    }

    #[test]
    fn handle_pool_remove() {
        let mut pool = HandlePool::new();
        pool.insert(1, 100);
        pool.insert(2, 200);
        pool.insert(3, 300);

        assert_eq!(pool.remove(2), Some(200));
        assert!(pool.peek(2).is_none());
        assert_eq!(pool.order.len(), 2);
        assert_eq!(pool.handles.len(), 2);
        // Remaining entries still work
        assert_eq!(pool.peek(1), Some(100));
        assert_eq!(pool.peek(3), Some(300));
    }

    #[test]
    fn handle_pool_drain() {
        let mut pool = HandlePool::new();
        pool.insert(1, 100);
        pool.insert(2, 200);
        pool.insert(3, 300);

        let entries = pool.drain();
        assert_eq!(entries.len(), 3);
        assert!(pool.handles.is_empty());
        assert!(pool.order.is_empty());
        // Entries contain all inserted pairs
        assert!(entries.contains(&(1, 100)));
        assert!(entries.contains(&(2, 200)));
        assert!(entries.contains(&(3, 300)));
    }

    #[test]
    fn handle_pool_remove_nonexistent() {
        let mut pool = HandlePool::new();
        pool.insert(1, 100);
        assert_eq!(pool.remove(999), None); // no-op
        assert_eq!(pool.peek(1), Some(100));
        assert_eq!(pool.order.len(), 1);
    }

    #[test]
    fn handle_pool_pinned_lru_grows_pool() {
        let mut pool = HandlePool::new();
        // Fill pool to capacity. ino=0 is the LRU entry.
        for i in 0..HANDLE_POOL_CAPACITY as u64 {
            pool.insert(i, i + 1000);
        }
        // Pin ino=0 in place so the LRU is unevictable.
        pool.pin(0);
        assert_eq!(pool.order.front(), Some(&0));

        // Insert one more — the pool grows rather than evicting a newer
        // unpinned entry (which could be a freshly-created file's handle).
        let result = pool.insert(999, 9999);
        assert!(result.evicted.is_empty(), "pinned LRU should not trigger eviction");
        assert_eq!(pool.handles.len(), HANDLE_POOL_CAPACITY + 1);

        // All originals still present.
        for i in 0..HANDLE_POOL_CAPACITY as u64 {
            assert!(pool.handles.contains_key(&i));
        }
        pool.unpin(0);
    }

    #[test]
    fn handle_pool_unpin_allows_eviction() {
        let mut pool = HandlePool::new();
        for i in 0..HANDLE_POOL_CAPACITY as u64 {
            pool.insert(i, i + 1000);
        }
        // Pin in place (no promotion), then unpin so ino=0 is evictable LRU.
        pool.pin(0);
        pool.unpin(0);
        assert_eq!(pool.order.front(), Some(&0));

        // ino=0 is unpinned and at the front of the order, so it evicts.
        let result = pool.insert(999, 9999);
        assert_eq!(result.evicted.len(), 1);
        assert_eq!(result.evicted[0].0, 0, "unpinned LRU should evict normally");
    }

    #[test]
    fn handle_pool_all_pinned_grows_beyond_capacity() {
        let mut pool = HandlePool::new();
        for i in 0..HANDLE_POOL_CAPACITY as u64 {
            pool.insert(i, i + 1000);
            pool.pin(i);
        }
        // All entries pinned — insert should succeed with no eviction
        let result = pool.insert(999, 9999);
        assert!(result.evicted.is_empty(), "no eviction when all entries are pinned");
        assert_eq!(pool.handles.len(), HANDLE_POOL_CAPACITY + 1);

        // Unpin all
        for i in 0..HANDLE_POOL_CAPACITY as u64 {
            pool.unpin(i);
        }

        // Next insert should reclaim overflow entries
        let result = pool.insert(998, 9998);
        // Should evict enough to bring pool back to capacity (evict 2: the
        // overflow entry 999 is MRU, so oldest unpinned entries are evicted)
        assert!(result.evicted.len() >= 2, "pool should shrink after overflow");
        assert!(pool.handles.len() <= HANDLE_POOL_CAPACITY + 1);
    }

    #[test]
    fn handle_pool_acquire_shared_stacks_pins() {
        let mut pool = HandlePool::new();
        assert!(pool.acquire_shared(1).is_none());

        pool.insert(1, 100);
        assert_eq!(pool.acquire_shared(1), Some(100));
        assert_eq!(pool.acquire_shared(1), Some(100));
        assert_eq!(pool.handles[&1].pin_count, 2);

        pool.unpin(1);
        pool.unpin(1);
        assert_eq!(pool.handles[&1].pin_count, 0);
    }
}
