//! Mock implementations for unit testing VirtualFs.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use reqwest::StatusCode;
use xet_data::processing::XetFileInfo;

use crate::error::{Error, Result};
use crate::follow::{FollowEvent, FollowStreamOps};
use crate::hub_api::{BatchOp, HeadFileInfo, HubOps, SingleFlight, SourceKind, TreeEntry};
use crate::overlay::OverlayBacking;
use crate::xet::{DownloadStreamOps, StagingDir, StreamingWriterOps, XetOps};

/// Serve one JSON response per request and record the actual HTTP request lines and headers.
pub(crate) async fn serve_hub_responses(pages: &[(&str, &str)]) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let mut pages = pages
        .iter()
        .map(|(h, b)| (StatusCode::OK, h.to_string(), b.to_string()))
        .collect::<Vec<_>>()
        .into_iter();
    serve_hub_requests(pages.len(), move |_| pages.next().unwrap()).await
}

pub(crate) async fn serve_hub_requests(
    expected: usize,
    mut respond: impl FnMut(&str) -> (StatusCode, String, String) + Send + 'static,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let requests = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..expected {
            let exchange = async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut input = BufReader::new(socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(input.read_line(&mut request).await.unwrap(), 0);
                }
                let target = request.split_ascii_whitespace().nth(1).unwrap();
                let (status, headers, body) = respond(target);
                let response = format!(
                    "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or(""),
                    body.len()
                );
                input.into_inner().write_all(response.as_bytes()).await.unwrap();
                request
            };
            let request = tokio::time::timeout(Duration::from_secs(10), exchange)
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for HTTP exchange {}", index + 1));
            requests.push(request);
        }
        requests
    });
    (endpoint, requests)
}

// ── MockHub ───────────────────────────────────────────────────────────

/// Suspend a single response after the mock has captured its contents.
#[derive(Default)]
pub struct ReadPause(Mutex<Option<tokio::sync::oneshot::Receiver<()>>>);

impl ReadPause {
    pub fn arm(&self) -> tokio::sync::oneshot::Sender<()> {
        let (resume, paused) = tokio::sync::oneshot::channel();
        assert!(self.0.lock().unwrap().replace(paused).is_none());
        resume
    }

    async fn wait(&self) {
        let paused = self.0.lock().unwrap().take();
        if let Some(paused) = paused {
            paused.await.unwrap();
        }
    }
}

pub struct MockHub {
    tree: Mutex<Vec<TreeEntry>>,
    head_responses: Mutex<HashMap<String, Option<HeadFileInfo>>>,
    pub batch_log: Mutex<Vec<Vec<BatchOp>>>,
    batch_fail_count: AtomicU32,
    batch_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    pub head_pause: ReadPause,
    pub tree_pause: ReadPause,
    /// HTTP status for the next list_tree failure.
    list_tree_fail_status: Mutex<Option<u16>>,
    /// HTTP status for the next head_file failure (used with head_fail).
    head_fail_status: Mutex<Option<u16>>,
    head_fail: AtomicBool,
    download_fail: AtomicBool,
    source: SourceKind,
    list_tree_calls: AtomicU32,
    /// Current number of in-flight list_tree requests (test-only gauge).
    list_tree_in_flight: AtomicU32,
    /// High-water mark of concurrent in-flight list_tree requests.
    list_tree_max_in_flight: AtomicU32,
    /// Per-request delay injected into list_tree (test-only, for wall-time
    /// measurement). Zero disables.
    list_tree_delay: Mutex<Duration>,
    head_file_calls: AtomicU32,
    probe_revision_calls: AtomicU32,
    /// `Ok(rev)` returns the token; `Err((status, msg))` rebuilds an
    /// `Error::Hub` with that status so the poll loop's 401-branch still fires.
    revision: Mutex<std::result::Result<String, (Option<u16>, String)>>,
    /// When false (default), follow_events reports the feed as absent so
    /// callers exercise the poll fallback.
    follow_enabled: AtomicBool,
    /// Scripted items served (in order) by every mock follow stream: an
    /// event, or `None` to end the current stream like a TCP close. When the
    /// script runs dry the stream waits for more items to be pushed — like a
    /// healthy but quiet SSE connection.
    follow_script: Arc<Mutex<VecDeque<Option<FollowEvent>>>>,
    /// Statuses the next follow_events connects fail with, one per connect
    /// (in order); an empty queue means connects succeed.
    follow_connect_failures: Mutex<VecDeque<u16>>,
    /// `(cursor, since)` of every follow_events connect, in order.
    follow_connects: Mutex<Vec<(Option<String>, Option<String>)>>,
    /// When set, committed batch operations update the mock tree and HEAD
    /// responses like the real Hub (sizes come from this mock CAS).
    commit_sink: Mutex<Option<Arc<MockXet>>>,
    /// Single-flight coalescing mirroring `HubApiClient`, so VFS-level tests
    /// observe the production request coalescing through the call counters.
    /// `has_children` rides the list slot via the trait default.
    inflight_head: SingleFlight<Option<HeadFileInfo>>,
    inflight_list: SingleFlight<Vec<TreeEntry>>,
}

impl MockHub {
    fn with_source(source: SourceKind) -> Arc<Self> {
        Arc::new(Self {
            tree: Mutex::new(Vec::new()),
            head_responses: Mutex::new(HashMap::new()),
            batch_log: Mutex::new(Vec::new()),
            batch_fail_count: AtomicU32::new(0),
            batch_barrier: Mutex::new(None),
            head_pause: ReadPause::default(),
            tree_pause: ReadPause::default(),
            list_tree_fail_status: Mutex::new(None),
            head_fail_status: Mutex::new(None),
            head_fail: AtomicBool::new(false),
            download_fail: AtomicBool::new(false),
            source,
            list_tree_calls: AtomicU32::new(0),
            list_tree_in_flight: AtomicU32::new(0),
            list_tree_max_in_flight: AtomicU32::new(0),
            list_tree_delay: Mutex::new(Duration::ZERO),
            head_file_calls: AtomicU32::new(0),
            probe_revision_calls: AtomicU32::new(0),
            revision: Mutex::new(Ok("rev-0".to_string())),
            follow_enabled: AtomicBool::new(false),
            follow_script: Arc::new(Mutex::new(VecDeque::new())),
            follow_connect_failures: Mutex::new(VecDeque::new()),
            follow_connects: Mutex::new(Vec::new()),
            commit_sink: Mutex::new(None),
            inflight_head: SingleFlight::new(),
            inflight_list: SingleFlight::new(),
        })
    }

    /// Make committed `batch_operations` visible to later listings and HEADs,
    /// as on the real Hub. Off by default (most tests assert on the log only).
    pub fn reflect_commits(&self, xet: Arc<MockXet>) {
        *self.commit_sink.lock().unwrap() = Some(xet);
    }

    pub fn new() -> Arc<Self> {
        Self::with_source(SourceKind::Bucket {
            bucket_id: "test-bucket".to_string(),
        })
    }

    pub fn new_repo() -> Arc<Self> {
        Self::with_source(SourceKind::Repo {
            repo_id: "test/repo".to_string(),
            repo_type: crate::hub_api::RepoType::Model,
            revision: "main".to_string(),
        })
    }

    pub fn add_file(&self, path: &str, size: u64, xet_hash: Option<&str>, oid: Option<&str>) {
        self.tree.lock().unwrap().push(TreeEntry {
            path: path.to_string(),
            entry_type: "file".to_string(),
            size: Some(size),
            xet_hash: xet_hash.map(|s| s.to_string()),
            oid: oid.map(|s| s.to_string()),
            mtime: None,
        });
        if let Some(hash) = xet_hash {
            self.head_responses.lock().unwrap().insert(
                path.to_string(),
                Some(HeadFileInfo {
                    xet_hash: Some(hash.to_string()),
                    etag: oid.map(|s| s.to_string()),
                    size: Some(size),
                    last_modified: None,
                }),
            );
        }
    }

    pub fn add_dir(&self, path: &str) {
        self.tree.lock().unwrap().push(TreeEntry {
            path: path.to_string(),
            entry_type: "directory".to_string(),
            size: None,
            xet_hash: None,
            oid: None,
            mtime: None,
        });
    }

    pub fn remove_file(&self, path: &str) {
        self.tree.lock().unwrap().retain(|e| e.path != path);
        self.head_responses.lock().unwrap().remove(path);
    }

    pub fn set_head(&self, path: &str, info: Option<HeadFileInfo>) {
        self.head_responses.lock().unwrap().insert(path.to_string(), info);
    }

    pub fn fail_next_batch(&self, n: u32) {
        self.batch_fail_count.store(n, Ordering::SeqCst);
    }

    pub fn fail_next_head(&self) {
        self.head_fail.store(true, Ordering::SeqCst);
    }

    /// Make the next head_file call fail with the given HTTP status (e.g.
    /// 429 to simulate rate limiting after client-side retries).
    pub fn fail_next_head_with_status(&self, status: u16) {
        *self.head_fail_status.lock().unwrap() = Some(status);
        self.head_fail.store(true, Ordering::SeqCst);
    }

    /// Make the next list_tree call fail with the given HTTP status (e.g.
    /// 429 to simulate rate limiting after client-side retries).
    pub fn fail_next_list_tree_with_status(&self, status: u16) {
        *self.list_tree_fail_status.lock().unwrap() = Some(status);
    }

    pub fn list_tree_call_count(&self) -> u32 {
        self.list_tree_calls.load(Ordering::SeqCst)
    }

    /// High-water mark of concurrent in-flight list_tree requests.
    pub fn list_tree_max_in_flight(&self) -> u32 {
        self.list_tree_max_in_flight.load(Ordering::SeqCst)
    }

    /// Inject a per-request delay into list_tree (for wall-time tests).
    pub fn set_list_tree_delay(&self, delay: Duration) {
        *self.list_tree_delay.lock().unwrap() = delay;
    }

    pub fn head_file_call_count(&self) -> u32 {
        self.head_file_calls.load(Ordering::SeqCst)
    }

    pub fn probe_revision_call_count(&self) -> u32 {
        self.probe_revision_calls.load(Ordering::SeqCst)
    }

    pub fn set_revision(&self, rev: &str) {
        *self.revision.lock().unwrap() = Ok(rev.to_string());
    }

    pub fn fail_revision(&self, status: Option<u16>, message: &str) {
        *self.revision.lock().unwrap() = Err((status, message.to_string()));
    }

    pub fn fail_next_download(&self) {
        self.download_fail.store(true, Ordering::SeqCst);
    }

    pub fn set_batch_barrier(&self, barrier: Arc<tokio::sync::Barrier>) {
        *self.batch_barrier.lock().unwrap() = Some(barrier);
    }

    pub fn take_batch_log(&self) -> Vec<Vec<BatchOp>> {
        std::mem::take(&mut *self.batch_log.lock().unwrap())
    }

    /// Serve the live-follow feed (default: absent → poll fallback).
    pub fn enable_follow(&self) {
        self.follow_enabled.store(true, Ordering::SeqCst);
    }

    /// Append an event to the follow-stream script.
    pub fn push_follow(&self, event: FollowEvent) {
        self.follow_script.lock().unwrap().push_back(Some(event));
    }

    /// End the current follow stream without a server-directed reconnect
    /// (`Ok(None)`, like a TCP close) once the script reaches this point.
    pub fn end_follow_stream(&self) {
        self.follow_script.lock().unwrap().push_back(None);
    }

    /// Fail the next follow_events connect with this status (queued, in
    /// order, one per connect).
    pub fn fail_next_follow_connect(&self, status: u16) {
        self.follow_connect_failures.lock().unwrap().push_back(status);
    }

    /// `(cursor, since)` of every follow_events connect so far.
    pub fn follow_connect_log(&self) -> Vec<(Option<String>, Option<String>)> {
        self.follow_connects.lock().unwrap().clone()
    }

    fn tree_response(&self, prefix: &str) -> Result<Vec<TreeEntry>> {
        self.list_tree_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(status) = self.list_tree_fail_status.lock().unwrap().take() {
            return Err(Error::hub_status(status, "mock list_tree failure"));
        }
        let tree = self.tree.lock().unwrap();
        let prefix_slash = if prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", prefix)
        };

        // Non-recursive: return direct children only, synthesizing directory
        // entries for intermediate paths. Strict descendants only — the raw
        // S3 key-prefix matches of the bucket tree API are filtered out by
        // `HubApiClient::list_tree` before reaching consumers, so the mock
        // honors the same contract.
        let mut result = Vec::new();
        let mut seen_dirs = std::collections::HashSet::new();
        for entry in tree.iter() {
            let relative = if prefix.is_empty() {
                entry.path.as_str()
            } else if let Some(rest) = entry.path.strip_prefix(&prefix_slash) {
                rest
            } else {
                continue;
            };
            if let Some(slash) = relative.find('/') {
                let dir_name = &relative[..slash];
                let dir_path = if prefix.is_empty() {
                    dir_name.to_string()
                } else {
                    format!("{prefix}/{dir_name}")
                };
                if seen_dirs.insert(dir_path.clone()) {
                    result.push(TreeEntry {
                        path: dir_path,
                        entry_type: "directory".to_string(),
                        size: None,
                        xet_hash: None,
                        oid: None,
                        mtime: None,
                    });
                }
            } else {
                result.push(entry.clone());
            }
        }
        Ok(result)
    }

    fn head_response(&self, path: &str) -> Result<Option<HeadFileInfo>> {
        self.head_file_calls.fetch_add(1, Ordering::SeqCst);
        if self.head_fail.swap(false, Ordering::SeqCst) {
            let status = self.head_fail_status.lock().unwrap().take();
            return Err(mock_error(status, "mock head_file failure"));
        }
        let responses = self.head_responses.lock().unwrap();
        match responses.get(path) {
            Some(info) => Ok(info.as_ref().map(|i| HeadFileInfo {
                xet_hash: i.xet_hash.clone(),
                etag: i.etag.clone(),
                size: i.size,
                last_modified: i.last_modified.clone(),
            })),
            None => Ok(None),
        }
    }
}

/// Build a mock Hub error, carrying `status` when one is configured.
fn mock_error(status: Option<u16>, msg: &str) -> Error {
    match status {
        Some(status) => Error::hub_status(status, msg),
        None => Error::hub(msg),
    }
}

#[async_trait::async_trait]
impl HubOps for MockHub {
    async fn probe_repo_commit(&self) -> Result<Option<String>> {
        self.probe_revision().await.map(Some)
    }

    async fn list_tree_at_commit(&self, prefix: &str, _commit: &str) -> Result<Vec<TreeEntry>> {
        self.list_tree(prefix).await
    }

    async fn list_tree(&self, prefix: &str) -> Result<Vec<TreeEntry>> {
        self.inflight_list
            .run(prefix, async {
                // Test-only in-flight gauge: count actual Hub requests, not
                // coalesced waiters, so the high-water mark tracks real load.
                let in_flight = self.list_tree_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.list_tree_max_in_flight.fetch_max(in_flight, Ordering::SeqCst);
                let delay = *self.list_tree_delay.lock().unwrap();
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let result = self.tree_response(prefix);
                self.tree_pause.wait().await;
                self.list_tree_in_flight.fetch_sub(1, Ordering::SeqCst);
                result
            })
            .await
    }

    async fn head_file(&self, path: &str) -> Result<Option<HeadFileInfo>> {
        self.inflight_head
            .run(path, async {
                let result = self.head_response(path);
                self.head_pause.wait().await;
                result
            })
            .await
    }

    async fn batch_operations(&self, ops: &[BatchOp]) -> Result<()> {
        // Await barrier if set (for TOCTOU tests)
        let barrier = self.batch_barrier.lock().unwrap().clone();
        if let Some(b) = barrier {
            b.wait().await;
        }

        let prev = self.batch_fail_count.load(Ordering::SeqCst);
        if prev > 0 {
            self.batch_fail_count.fetch_sub(1, Ordering::SeqCst);
            return Err(Error::hub("mock batch_operations failure"));
        }
        self.batch_log.lock().unwrap().push(ops.to_vec());
        let sink = self.commit_sink.lock().unwrap().clone();
        if let Some(xet) = sink {
            let mut tree = self.tree.lock().unwrap();
            let mut heads = self.head_responses.lock().unwrap();
            for op in ops {
                match op {
                    BatchOp::AddFile { path, xet_hash, .. } => {
                        let size = xet.content_len(xet_hash);
                        tree.retain(|e| &e.path != path);
                        tree.push(TreeEntry {
                            path: path.clone(),
                            entry_type: "file".to_string(),
                            size: Some(size),
                            xet_hash: Some(xet_hash.clone()),
                            oid: None,
                            mtime: None,
                        });
                        heads.insert(
                            path.clone(),
                            Some(HeadFileInfo {
                                xet_hash: Some(xet_hash.clone()),
                                etag: None,
                                size: Some(size),
                                last_modified: None,
                            }),
                        );
                    }
                    BatchOp::DeleteFile { path } => {
                        tree.retain(|e| &e.path != path);
                        heads.remove(path);
                    }
                }
            }
        }
        Ok(())
    }

    async fn download_file_http(&self, _path: &str, dest: &Path) -> Result<()> {
        if self.download_fail.swap(false, Ordering::SeqCst) {
            return Err(Error::hub("mock download failure"));
        }
        // Create an empty file at dest so open_local_readonly can open it.
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        std::fs::write(dest, b"").map_err(Error::Io)?;
        Ok(())
    }

    fn default_mtime(&self) -> SystemTime {
        UNIX_EPOCH
    }

    fn source(&self) -> &SourceKind {
        &self.source
    }

    fn is_repo(&self) -> bool {
        matches!(self.source, SourceKind::Repo { .. })
    }

    async fn probe_revision(&self) -> Result<String> {
        self.probe_revision_calls.fetch_add(1, Ordering::SeqCst);
        match &*self.revision.lock().unwrap() {
            Ok(s) => Ok(s.clone()),
            Err((status, msg)) => Err(mock_error(*status, msg)),
        }
    }

    async fn follow_events(
        &self,
        cursor: Option<&str>,
        since: Option<&str>,
    ) -> Result<Option<Box<dyn FollowStreamOps>>> {
        if !self.follow_enabled.load(Ordering::SeqCst) {
            return Ok(None);
        }
        self.follow_connects
            .lock()
            .unwrap()
            .push((cursor.map(str::to_string), since.map(str::to_string)));
        if let Some(status) = self.follow_connect_failures.lock().unwrap().pop_front() {
            return Err(mock_error(Some(status), "mock: follow connect refused"));
        }
        Ok(Some(Box::new(MockFollowStream {
            script: self.follow_script.clone(),
        })))
    }
}

/// Follow stream serving [`MockHub`]'s shared script. An empty script means
/// "healthy but quiet": the stream polls for new events instead of ending, so
/// tests can drive it incrementally.
struct MockFollowStream {
    script: Arc<Mutex<VecDeque<Option<FollowEvent>>>>,
}

#[async_trait::async_trait]
impl FollowStreamOps for MockFollowStream {
    async fn next_event(&mut self) -> Result<Option<FollowEvent>> {
        loop {
            let item = self.script.lock().unwrap().pop_front();
            match item {
                Some(Some(event)) => return Ok(Some(event)),
                Some(None) => return Ok(None),
                None => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    }
}

// ── MockXet ───────────────────────────────────────────────────────────

pub struct MockXet {
    files: Mutex<HashMap<String, Bytes>>,
    /// Files whose bytes are computed from their offset (see
    /// `generated_byte`), so tests can serve multi-GiB files without memory.
    generated: Mutex<HashMap<String, u64>>,
    pub next_hash: AtomicU64,
    writer_create_fail: AtomicBool,
    upload_fail: AtomicBool,
    download_fail: AtomicBool,
    writer_fail_after: AtomicU64,
    /// Number of range download calls that should fail before succeeding.
    range_fail_count: AtomicU32,
    /// Number of range download calls that should return empty before succeeding.
    range_empty_count: AtomicU32,
    /// When true, opened streams hang on `next()` (simulates a stalled CAS/CDN
    /// connection) so the read-fetch timeout path can be exercised.
    stall_stream: AtomicBool,
    /// Log of (offset, end, cached) passed to download_stream_boxed.
    pub stream_calls: Mutex<Vec<(u64, u64, bool)>>,
    /// Delay before an opened stream yields its first chunk (CAS latency).
    stream_delay: Mutex<Option<Duration>>,
    /// A stream whose range covers this offset waits this long instead.
    slow_offset: Mutex<Option<(u64, Duration)>>,
    /// A stream whose range covers this offset fails to open.
    fail_offset: Mutex<Option<u64>>,
    /// Every opened stream fails after delivering this many bytes.
    stream_fail_after: Mutex<Option<usize>>,
    /// A link of this many bytes per second, delivering chunks of the given
    /// size (whole xet terms), and when it has downloaded all the chunks of
    /// the streams opened so far.
    link: Mutex<Option<(u64, usize)>>,
    link_free_at: Mutex<Option<tokio::time::Instant>>,
    /// Count of download_to_file calls (used to assert staging cache reuse).
    pub download_to_file_calls: AtomicU64,
    /// Test hook to pause `upload_files` mid-call so the test can drive
    /// concurrent unlink/rename/truncate against a file the flush is reading.
    upload_gate: Mutex<Option<UploadGate>>,
    /// Number of `upload_files` calls currently inside the gate (pre-release).
    pub uploads_inflight: AtomicU32,
}

/// One-shot synchronization handle: the next `upload_files` call signals
/// `entered`, then awaits `release` before proceeding.
pub struct UploadGate {
    pub entered: Arc<tokio::sync::Notify>,
    pub release: Arc<tokio::sync::Notify>,
}

impl MockXet {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            files: Mutex::new(HashMap::new()),
            generated: Mutex::new(HashMap::new()),
            next_hash: AtomicU64::new(1),
            writer_create_fail: AtomicBool::new(false),
            upload_fail: AtomicBool::new(false),
            download_fail: AtomicBool::new(false),
            writer_fail_after: AtomicU64::new(u64::MAX),
            range_fail_count: AtomicU32::new(0),
            range_empty_count: AtomicU32::new(0),
            stall_stream: AtomicBool::new(false),
            stream_calls: Mutex::new(Vec::new()),
            stream_delay: Mutex::new(None),
            slow_offset: Mutex::new(None),
            fail_offset: Mutex::new(None),
            stream_fail_after: Mutex::new(None),
            link: Mutex::new(None),
            link_free_at: Mutex::new(None),
            download_to_file_calls: AtomicU64::new(0),
            upload_gate: Mutex::new(None),
            uploads_inflight: AtomicU32::new(0),
        })
    }

    /// Install a one-shot gate: the next `upload_files` call signals
    /// `entered` then awaits `release`. Used to drive race-condition tests.
    pub fn install_upload_gate(&self) -> UploadGate {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.upload_gate.lock().unwrap() = Some(UploadGate {
            entered: entered.clone(),
            release: release.clone(),
        });
        UploadGate { entered, release }
    }

    pub fn add_file(&self, hash: &str, content: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(hash.to_string(), Bytes::copy_from_slice(content));
    }

    /// Size of the content stored under `hash` (0 if unknown).
    pub fn content_len(&self, hash: &str) -> u64 {
        if let Some(size) = self.generated.lock().unwrap().get(hash) {
            return *size;
        }
        self.files
            .lock()
            .unwrap()
            .get(hash)
            .map(|c| c.len() as u64)
            .unwrap_or(0)
    }

    /// Register a file of `size` bytes whose content is `generated_byte(offset)`.
    pub fn add_generated_file(&self, hash: &str, size: u64) {
        self.generated.lock().unwrap().insert(hash.to_string(), size);
    }

    pub fn fail_next_writer_create(&self) {
        self.writer_create_fail.store(true, Ordering::SeqCst);
    }

    pub fn fail_upload(&self) {
        self.upload_fail.store(true, Ordering::SeqCst);
    }

    pub fn fail_writer_after(&self, bytes: u64) {
        self.writer_fail_after.store(bytes, Ordering::SeqCst);
    }

    /// Make the next N range downloads return Err before succeeding.
    pub fn fail_range_downloads(&self, n: u32) {
        self.range_fail_count.store(n, Ordering::SeqCst);
    }

    /// Make the next N range downloads return Ok(empty) before succeeding.
    pub fn empty_range_downloads(&self, n: u32) {
        self.range_empty_count.store(n, Ordering::SeqCst);
    }

    /// Make every opened stream hang on `next()`, simulating a stalled CAS/CDN
    /// connection that neither delivers data nor errors.
    pub fn stall_stream_reads(&self) {
        self.stall_stream.store(true, Ordering::SeqCst);
    }

    /// Make every opened stream wait `delay` before its first chunk.
    pub fn set_stream_delay(&self, delay: Duration) {
        *self.stream_delay.lock().unwrap() = Some(delay);
    }

    /// Make the streams whose range covers `offset` wait `delay` before
    /// their first chunk.
    pub fn set_slow_offset(&self, offset: u64, delay: Duration) {
        *self.slow_offset.lock().unwrap() = Some((offset, delay));
    }

    /// Make the streams whose range covers `offset` fail to open.
    pub fn set_fail_offset(&self, offset: u64) {
        *self.fail_offset.lock().unwrap() = Some(offset);
    }

    /// Make every opened stream fail after delivering `bytes`.
    pub fn fail_streams_after(&self, bytes: usize) {
        *self.stream_fail_after.lock().unwrap() = Some(bytes);
    }

    /// Serve streams over a link of `rate` bytes per second, in chunks of
    /// `chunk` bytes, as xet does: a stream asks for all its chunks (terms)
    /// when it opens, the link downloads the chunks of all streams in the
    /// order they were asked for, and a chunk is delivered once downloaded.
    /// A stream dropped early leaves its chunks downloading.
    pub fn set_link(&self, rate: u64, chunk: usize) {
        *self.link.lock().unwrap() = Some((rate, chunk));
    }

    fn next_hash_string(&self) -> String {
        format!("mock_hash_{}", self.next_hash.fetch_add(1, Ordering::SeqCst))
    }
}

#[async_trait::async_trait]
impl XetOps for MockXet {
    async fn create_streaming_writer(&self) -> Result<Box<dyn StreamingWriterOps>> {
        if self.writer_create_fail.swap(false, Ordering::SeqCst) {
            return Err(Error::Xet("mock writer creation failure".into()));
        }
        let fail_after = self.writer_fail_after.swap(u64::MAX, Ordering::SeqCst);
        Ok(Box::new(MockStreamingWriter {
            data: Vec::new(),
            hash: self.next_hash_string(),
            fail_after,
        }))
    }

    async fn download_to_file(&self, xet_hash: &str, _file_size: u64, dest: &Path) -> Result<()> {
        self.download_to_file_calls.fetch_add(1, Ordering::SeqCst);
        if self.download_fail.swap(false, Ordering::SeqCst) {
            return Err(Error::Xet("mock download failure".into()));
        }
        let files = self.files.lock().unwrap();
        if let Some(content) = files.get(xet_hash) {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            std::fs::write(dest, content).map_err(Error::Io)?;
        }
        Ok(())
    }

    async fn upload_files(&self, paths: &[&Path]) -> Result<Vec<XetFileInfo>> {
        // Test gate: signal entry, then block until released. Lets tests
        // exercise races between an in-flight upload and concurrent
        // unlink/rename/truncate.
        let gate = self.upload_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            self.uploads_inflight.fetch_add(1, Ordering::SeqCst);
            gate.entered.notify_one();
            gate.release.notified().await;
            self.uploads_inflight.fetch_sub(1, Ordering::SeqCst);
        }
        if self.upload_fail.swap(false, Ordering::SeqCst) {
            return Err(Error::Xet("mock upload failure".into()));
        }
        let mut results = Vec::new();
        for path in paths {
            let content = std::fs::read(path).map_err(Error::Io)?;
            let hash = self.next_hash_string();
            let size = content.len() as u64;
            self.files.lock().unwrap().insert(hash.clone(), Bytes::from(content));
            results.push(XetFileInfo::new(hash, size));
        }
        Ok(results)
    }

    async fn warm_reconstruction_cache(&self, _xet_hash: &str) {
        // No-op: warm is disabled (derive_range_response lacks chunk frontiers,
        // making full-plan derivation inefficient for small reads). Will be
        // re-enabled when xet-core adds chunk sizes to XorbReconstructionTerm.
    }

    fn download_stream_boxed(
        &self,
        file_info: &XetFileInfo,
        offset: u64,
        end: u64,
        cached: bool,
    ) -> Result<Box<dyn DownloadStreamOps>> {
        self.stream_calls.lock().unwrap().push((offset, end, cached));

        if self.stall_stream.load(Ordering::SeqCst) {
            return Ok(Box::new(StallingDownloadStream));
        }
        if let Some(at) = *self.fail_offset.lock().unwrap()
            && offset <= at
            && at < end
        {
            return Err(Error::Xet("mock stream open failure at offset".into()));
        }

        let prev_fail = self.range_fail_count.load(Ordering::SeqCst);
        if prev_fail > 0 {
            self.range_fail_count.fetch_sub(1, Ordering::SeqCst);
            return Err(Error::Xet("mock stream open failure".into()));
        }
        let prev_empty = self.range_empty_count.load(Ordering::SeqCst);
        if prev_empty > 0 {
            self.range_empty_count.fetch_sub(1, Ordering::SeqCst);
            return Ok(Box::new(MockDownloadStream {
                data: Bytes::new(),
                offset: 0,
                end: 0,
                chunk_size: 4096,
                delay: None,
                fail_after: None,
                arrivals: VecDeque::new(),
            }));
        }
        if let Some(&size) = self.generated.lock().unwrap().get(file_info.hash()) {
            return Ok(Box::new(GeneratedDownloadStream {
                offset,
                end: end.min(size),
            }));
        }
        let files = self.files.lock().unwrap();
        let content = files.get(file_info.hash()).cloned().unwrap_or_default();
        let link = *self.link.lock().unwrap();
        let mut arrivals = VecDeque::new();
        if let Some((rate, chunk)) = link {
            let mut free_at = self.link_free_at.lock().unwrap();
            let mut at = free_at.map_or(tokio::time::Instant::now(), |free| {
                free.max(tokio::time::Instant::now())
            });
            for start in (offset..end.min(content.len() as u64)).step_by(chunk) {
                let len = (end.min(content.len() as u64) - start).min(chunk as u64);
                at += Duration::from_secs_f64(len as f64 / rate as f64);
                arrivals.push_back(at);
            }
            *free_at = Some(at);
        }
        Ok(Box::new(MockDownloadStream {
            data: content,
            offset: offset as usize,
            end: end as usize,
            chunk_size: link.map_or(4096, |(_, chunk)| chunk),
            delay: match *self.slow_offset.lock().unwrap() {
                Some((at, delay)) if offset <= at && at < end => Some(delay),
                _ => *self.stream_delay.lock().unwrap(),
            },
            fail_after: *self.stream_fail_after.lock().unwrap(),
            arrivals,
        }))
    }
}

// ── MockStreamingWriter ───────────────────────────────────────────────

pub struct MockStreamingWriter {
    data: Vec<u8>,
    hash: String,
    fail_after: u64,
}

#[async_trait::async_trait]
impl StreamingWriterOps for MockStreamingWriter {
    async fn write(&mut self, data: &[u8]) -> Result<()> {
        if self.data.len() as u64 + data.len() as u64 > self.fail_after {
            return Err(Error::Xet("mock writer failure after N bytes".into()));
        }
        self.data.extend_from_slice(data);
        Ok(())
    }

    async fn finish_boxed(self: Box<Self>) -> Result<XetFileInfo> {
        let size = self.data.len() as u64;
        Ok(XetFileInfo::new(self.hash.clone(), size))
    }

    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

// ── MockDownloadStream ────────────────────────────────────────────────

pub struct MockDownloadStream {
    data: Bytes,
    offset: usize,
    /// Upper bound (exclusive) on data this stream will serve.
    end: usize,
    chunk_size: usize,
    /// Wait before the first chunk.
    delay: Option<Duration>,
    /// Bytes left to deliver before the stream fails.
    fail_after: Option<usize>,
    /// When the link delivers each chunk left, over a mock link.
    arrivals: VecDeque<tokio::time::Instant>,
}

#[async_trait::async_trait]
impl DownloadStreamOps for MockDownloadStream {
    async fn next(&mut self) -> Result<Option<Bytes>> {
        if let Some(delay) = self.delay.take() {
            tokio::time::sleep(delay).await;
        }
        if self.offset >= self.end.min(self.data.len()) {
            return Ok(None);
        }
        if self.fail_after == Some(0) {
            return Err(Error::Xet("mock stream failure mid-stream".into()));
        }
        let mut chunk_end = (self.offset + self.chunk_size).min(self.end).min(self.data.len());
        if let Some(left) = self.fail_after {
            chunk_end = chunk_end.min(self.offset + left);
            self.fail_after = Some(left - (chunk_end - self.offset));
        }
        if let Some(at) = self.arrivals.pop_front() {
            tokio::time::sleep_until(at).await;
        }
        let chunk = self.data.slice(self.offset..chunk_end);
        self.offset = chunk_end;
        Ok(Some(chunk))
    }
}

/// Content of a generated mock file at `offset`: deterministic, position
/// dependent (a misplaced read is detected) and not periodic in 4 GiB.
pub fn generated_byte(offset: u64) -> u8 {
    let x = offset.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (offset >> 29);
    (x >> 56) as u8 ^ (offset as u8)
}

/// Serves `generated_byte` content for `[offset, end)`.
pub struct GeneratedDownloadStream {
    offset: u64,
    end: u64,
}

#[async_trait::async_trait]
impl DownloadStreamOps for GeneratedDownloadStream {
    async fn next(&mut self) -> Result<Option<Bytes>> {
        if self.offset >= self.end {
            return Ok(None);
        }
        let chunk_end = (self.offset + 65_536).min(self.end);
        let chunk: Vec<u8> = (self.offset..chunk_end).map(generated_byte).collect();
        self.offset = chunk_end;
        Ok(Some(Bytes::from(chunk)))
    }
}

/// A stream whose `next()` never resolves, modelling a CAS/CDN connection that
/// stalls without delivering data or erroring. Used to exercise the read-fetch
/// timeout: without a bound, the fetch and the reads that wait for its blocks
/// would hang forever.
pub struct StallingDownloadStream;

#[async_trait::async_trait]
impl DownloadStreamOps for StallingDownloadStream {
    async fn next(&mut self) -> Result<Option<Bytes>> {
        std::future::pending::<()>().await;
        unreachable!("pending future never resolves")
    }
}

// ── Test VFS builder ──────────────────────────────────────────────────

pub struct TestOpts {
    pub read_only: bool,
    pub advanced_writes: bool,
    pub overlay: bool,
    pub poll_listing_concurrency: usize,
    pub serve_lookup_from_cache: bool,
    pub metadata_ttl: Duration,
    pub negative_ttl: Duration,
    pub inode_soft_limit: usize,
    pub max_staging_size: u64,
    pub read_fetch_timeout: Duration,
    pub dir_mode: u16,
    pub file_mode: u16,
    pub file_cache: Option<Arc<crate::file_cache::FileCache>>,
}

impl Default for TestOpts {
    fn default() -> Self {
        Self {
            read_only: false,
            advanced_writes: false,
            overlay: false,
            poll_listing_concurrency: 4,
            serve_lookup_from_cache: false,
            metadata_ttl: Duration::from_secs(1),
            negative_ttl: Duration::from_secs(1),
            inode_soft_limit: 0,
            max_staging_size: 0,
            read_fetch_timeout: Duration::from_secs(30),
            dir_mode: 0o755,
            file_mode: 0o644,
            file_cache: None,
        }
    }
}

/// Return value from `make_overlay_test_vfs_with_root`.
/// Includes the overlay root path so tests can pre-populate or inspect local files.
pub struct OverlayTestVfs {
    pub runtime: tokio::runtime::Runtime,
    pub vfs: Arc<crate::virtual_fs::VirtualFs>,
    pub overlay_root: std::path::PathBuf,
}

fn fresh_test_dir(prefix: &str) -> std::path::PathBuf {
    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    loop {
        let unique_suffix = format!(
            "{}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before unix epoch")
                .as_nanos(),
            TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(format!("{prefix}_{unique_suffix}"));
        match std::fs::create_dir(&path) {
            Ok(()) => return path,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => panic!("failed to create temp test dir: {err}"),
        }
    }
}

/// Open a directory handle for `OverlayBacking`. Windows only hands out
/// directory handles to opens with `FILE_FLAG_BACKUP_SEMANTICS`.
fn open_dir(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(path)
    }
}

/// Build a VirtualFs for testing. Must be called from a sync context
/// (not inside #[tokio::test]) because VirtualFs::new() calls block_on internally.
pub fn make_test_vfs(
    hub: Arc<MockHub>,
    xet: Arc<MockXet>,
    opts: TestOpts,
    runtime: &tokio::runtime::Runtime,
) -> Arc<crate::virtual_fs::VirtualFs> {
    let effective_advanced_writes = opts.advanced_writes || opts.overlay;

    let overlay_backing = if opts.overlay {
        let overlay_root = fresh_test_dir("hf_mount_overlay");
        let fd = open_dir(&overlay_root).expect("failed to open overlay root dir");
        Some(OverlayBacking::new(fd))
    } else {
        None
    };

    // Repos need a staging dir for HTTP download cache (open_readonly),
    // even when advanced_writes is disabled (mirrors setup.rs logic).
    let staging_dir = if effective_advanced_writes || hub.is_repo() {
        let path = fresh_test_dir("hf_mount_test");
        Some(StagingDir::new(&path, opts.max_staging_size))
    } else {
        None
    };

    crate::virtual_fs::VirtualFs::new(
        runtime.handle().clone(),
        hub,
        xet,
        staging_dir,
        opts.file_cache,
        overlay_backing,
        crate::virtual_fs::VfsConfig {
            read_only: opts.read_only,
            advanced_writes: opts.advanced_writes,
            uid: 1000,
            gid: 1000,
            dir_mode: opts.dir_mode,
            file_mode: opts.file_mode,
            poll_interval_secs: 0,
            poll_listing_concurrency: opts.poll_listing_concurrency,
            live_follow: false,
            metadata_ttl: opts.metadata_ttl,
            negative_ttl: opts.negative_ttl,
            serve_lookup_from_cache: opts.serve_lookup_from_cache,
            filter_os_files: true,
            direct_io: false,
            flush_debounce: Duration::from_millis(100),
            flush_max_batch_window: Duration::from_secs(1),
            flush_interval: Duration::ZERO,
            flush_shutdown_timeout: Duration::from_secs(5),
            read_fetch_timeout: opts.read_fetch_timeout,
            read_ahead_bytes: 1 << 30,
            inode_soft_limit: opts.inode_soft_limit,
            lru_sweep_interval: Duration::from_millis(50),
        },
    )
}

/// Build a VFS with overlay mode for testing. The given `overlay_root`
/// is used as the overlay directory, allowing tests to pre-populate
/// files before VFS creation.
pub fn make_overlay_test_vfs_with_root(
    hub: Arc<MockHub>,
    xet: Arc<MockXet>,
    overlay_root: std::path::PathBuf,
) -> OverlayTestVfs {
    build_overlay_test_vfs(hub, xet, overlay_root, None)
}

/// Same as [`make_overlay_test_vfs_with_root`], with a whole-file cache
/// attached so clean remote files can be served from `FileCacheRead` handles.
#[cfg(unix)]
pub fn make_overlay_test_vfs_with_root_and_file_cache(
    hub: Arc<MockHub>,
    xet: Arc<MockXet>,
    overlay_root: std::path::PathBuf,
    file_cache: Arc<crate::file_cache::FileCache>,
) -> OverlayTestVfs {
    build_overlay_test_vfs(hub, xet, overlay_root, Some(file_cache))
}

fn build_overlay_test_vfs(
    hub: Arc<MockHub>,
    xet: Arc<MockXet>,
    overlay_root: std::path::PathBuf,
    file_cache: Option<Arc<crate::file_cache::FileCache>>,
) -> OverlayTestVfs {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let cache_dir = fresh_test_dir("hf_mount_test");
    let fd = open_dir(&overlay_root).expect("failed to open overlay root dir");
    let staging_dir = Some(StagingDir::new(&cache_dir, 0));
    let overlay_backing = Some(OverlayBacking::new(fd));

    let vfs = crate::virtual_fs::VirtualFs::new(
        rt.handle().clone(),
        hub,
        xet,
        staging_dir,
        file_cache,
        overlay_backing,
        crate::virtual_fs::VfsConfig {
            read_only: false,
            advanced_writes: false,
            uid: 1000,
            gid: 1000,
            dir_mode: 0o755,
            file_mode: 0o644,
            poll_interval_secs: 0,
            poll_listing_concurrency: 4,
            live_follow: false,
            metadata_ttl: Duration::from_secs(1),
            negative_ttl: Duration::from_secs(1),
            serve_lookup_from_cache: false,
            filter_os_files: true,
            direct_io: false,
            flush_debounce: Duration::from_millis(100),
            flush_max_batch_window: Duration::from_secs(1),
            flush_interval: Duration::ZERO,
            flush_shutdown_timeout: Duration::from_secs(5),
            read_fetch_timeout: Duration::from_secs(30),
            read_ahead_bytes: 1 << 30,
            inode_soft_limit: 0,
            lru_sweep_interval: Duration::from_secs(5),
        },
    );
    OverlayTestVfs {
        runtime: rt,
        vfs,
        overlay_root,
    }
}
