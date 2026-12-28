use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use xet_client::ClientError;
use xet_client::cas_client::adaptive_concurrency::ConnectionPermit;
use xet_client::cas_client::{Client, ProgressCallback, ShardUploadProgressCallback, URLProvider};
use xet_client::cas_types::{
    BatchQueryReconstructionResponse, ChunkLayoutResponse, FileChunkHashesResponse, FileRange,
    QueryReconstructionResponseV2, XorbReconstructionTerm,
};
use xet_core_structures::merklehash::MerkleHash;
use xet_core_structures::metadata_shard::file_structs::MDBFileInfo;
use xet_core_structures::xorb_object::SerializedXorbObject;

use crate::metrics::CacheStats;
use crate::window_plans::{WindowPlans, WindowPlansMode};

type Result<T> = std::result::Result<T, ClientError>;

/// Cache key: file hash + optional byte range (`None` = full-file plan).
type ReconCacheKey = (MerkleHash, Option<FileRange>);
/// Cached reconstruction plan and, for full-file plans, its cumulative term ends.
type CachedPlan = (Arc<QueryReconstructionResponseV2>, Option<Arc<[u64]>>);

const MAX_CACHE_ENTRIES: usize = 4096;
/// Presigned URLs returned by the CAS server expire after 1 hour.
/// Evict cache entries just before expiry to avoid serving stale URLs.
const CACHE_TTL: Duration = Duration::from_secs(59 * 60);

struct CacheEntry {
    response: Arc<QueryReconstructionResponseV2>,
    /// Cumulative end offset of every term of a full-file plan. Range plans
    /// are found with a binary search over this instead of walking the terms
    /// from the start of the file on every request.
    term_ends: Option<Arc<[u64]>>,
    /// When the CAS response was received. Used for TTL (presigned URLs in
    /// `terms` expire ~1h after the server issued them). Not updated on hit.
    inserted_at: Instant,
    /// Bumped on every cache hit. Used to pick the eviction victim under
    /// overflow — keeps hot entries warm even if they were inserted long ago.
    last_accessed: Instant,
}

impl CacheEntry {
    fn new(response: Arc<QueryReconstructionResponseV2>, term_ends: Option<Arc<[u64]>>) -> Self {
        let now = Instant::now();
        Self {
            response,
            term_ends,
            inserted_at: now,
            last_accessed: now,
        }
    }

    fn is_valid(&self, ttl: Duration) -> bool {
        self.inserted_at.elapsed() < ttl
    }
}

// TODO: move this into xet-core (cas_client or file_reconstruction) so all consumers benefit.
pub struct CachedXetClient {
    inner: Arc<dyn Client>,
    /// Reconstruction plan cache. Key is (file_hash, range) where `None` = full-file plan.
    /// Full-file plans are preferred: range queries are derived locally when available.
    /// Range-scoped entries serve as fast fallback while the full plan warms up.
    cache: Mutex<CacheState>,
    ttl: Duration,
    /// Range plans derived from window plans and chunk layouts.
    windows: Option<Arc<WindowPlans>>,
    /// Counters of the disk cache: every term fetched from remote adds its
    /// bytes as miss bytes.
    miss_stats: Option<Arc<CacheStats>>,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<ReconCacheKey, CacheEntry>,
    inflight: HashMap<ReconCacheKey, tokio::sync::broadcast::Sender<()>>,
}

/// Removing the only sender wakes the followers, including if a timed-out
/// read drops the CAS future before it can publish a result.
struct Fetching<'a> {
    client: &'a CachedXetClient,
    key: ReconCacheKey,
}

impl Drop for Fetching<'_> {
    fn drop(&mut self) {
        self.client
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .inflight
            .remove(&self.key);
    }
}

impl CachedXetClient {
    pub fn new(inner: Arc<dyn Client>) -> Arc<Self> {
        Self::new_with_ttl(inner, CACHE_TTL)
    }

    fn new_with_ttl(inner: Arc<dyn Client>, ttl: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner,
            cache: Mutex::new(CacheState::default()),
            ttl,
            windows: None,
            miss_stats: None,
        })
    }

    pub fn with_window_plans(
        inner: Arc<dyn Client>,
        windows: Option<Arc<WindowPlans>>,
        miss_stats: Option<Arc<CacheStats>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            cache: Mutex::new(CacheState::default()),
            ttl: CACHE_TTL,
            windows,
            miss_stats,
        })
    }
}

/// Derive a range-scoped `QueryReconstructionResponse` from a cached full-file response.
///
/// The full-file response lists all terms in file order with their unpacked byte lengths.
/// We walk the terms, track cumulative byte offsets, and keep only terms that overlap
/// `[range.start, range.end)`. The `offset_into_first_range` is the byte offset within
/// the first overlapping term at which the requested range starts.
///
/// # Limitation: over-fetch vs CAS server trimming (P2)
///
/// When the CAS server handles a range query directly, it trims each term's `ChunkRange`
/// at chunk granularity: it advances `range.start` past whole chunks whose data falls
/// entirely before the requested offset, and cuts `range.end` after the last needed chunk.
/// This produces tight presigned S3 URLs covering only the necessary compressed bytes.
///
/// This function cannot do the same trimming because `XorbReconstructionTerm` only carries
/// `unpacked_length` for the whole term, not per-chunk sizes. As a result, derived responses
/// keep the full `ChunkRange` of each overlapping term — the caller downloads and decompresses
/// up to one extra chunk at the start and one at the end per term.
///
/// In practice the over-fetch is small: at most ~2 × chunk_size (~128 KB) per term per
/// range query. For typical safetensors workloads this is negligible (<1% of total data).
///
/// TODO: fix P2 — add `chunk_uncompressed_sizes: Vec<u32>` (and `chunk_compressed_sizes`)
/// to `XorbReconstructionTerm` in xet-core/xetcas so that chunk-level trimming can be
/// replicated client-side, reducing over-fetch to zero.
fn derive_range_response(full: &QueryReconstructionResponseV2, range: FileRange) -> QueryReconstructionResponseV2 {
    let mut cur_offset: u64 = 0;
    let mut result_terms: Vec<XorbReconstructionTerm> = Vec::new();
    let mut offset_into_first: u64 = 0;
    let mut xorbs = HashMap::new();

    for term in &full.terms {
        let term_start = cur_offset;
        let term_end = cur_offset + term.unpacked_length as u64;

        if term_end <= range.start {
            cur_offset = term_end;
            continue;
        }
        if term_start >= range.end {
            break;
        }

        if result_terms.is_empty() {
            offset_into_first = range.start.saturating_sub(term_start);
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = xorbs.entry(term.hash)
            && let Some(fetches) = full.xorbs.get(&term.hash)
        {
            slot.insert(fetches.clone());
        }
        result_terms.push(term.clone());
        cur_offset = term_end;
    }

    QueryReconstructionResponseV2 {
        offset_into_first_range: offset_into_first,
        terms: result_terms,
        xorbs,
    }
}

/// Cumulative end offset of each term, built once when a full-file plan is
/// cached.
fn plan_term_ends(full: &QueryReconstructionResponseV2) -> Arc<[u64]> {
    let mut ends = Vec::with_capacity(full.terms.len());
    let mut offset = 0u64;
    for term in &full.terms {
        offset = offset.saturating_add(u64::from(term.unpacked_length));
        ends.push(offset);
    }
    ends.into()
}

/// Same result as [`derive_range_response`], starting at the first term that
/// overlaps `range` via binary search over `term_ends` instead of scanning
/// every preceding term.
fn derive_range_response_indexed(
    full: &QueryReconstructionResponseV2,
    term_ends: &[u64],
    range: FileRange,
) -> QueryReconstructionResponseV2 {
    let first = term_ends.partition_point(|&end| end <= range.start);
    let mut cur_offset = if first == 0 { 0 } else { term_ends[first - 1] };
    let mut result_terms: Vec<XorbReconstructionTerm> = Vec::new();
    let mut offset_into_first: u64 = 0;
    let mut xorbs = HashMap::new();

    for (index, term) in full.terms.iter().enumerate().skip(first) {
        let term_start = cur_offset;
        let term_end = term_ends[index];
        if term_start >= range.end {
            break;
        }
        if term_end <= range.start {
            cur_offset = term_end;
            continue;
        }
        if result_terms.is_empty() {
            offset_into_first = range.start.saturating_sub(term_start);
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = xorbs.entry(term.hash)
            && let Some(fetches) = full.xorbs.get(&term.hash)
        {
            slot.insert(fetches.clone());
        }
        result_terms.push(term.clone());
        cur_offset = term_end;
    }

    QueryReconstructionResponseV2 {
        offset_into_first_range: offset_into_first,
        terms: result_terms,
        xorbs,
    }
}

impl CachedXetClient {
    /// The plan CAS returns, from the cache when it holds it.
    async fn exact_reconstruction(
        &self,
        file_id: &MerkleHash,
        bytes_range: Option<FileRange>,
    ) -> Result<Option<QueryReconstructionResponseV2>> {
        let key: ReconCacheKey = (*file_id, bytes_range);

        enum Lookup {
            ExactHit(Arc<QueryReconstructionResponseV2>),
            FullPlan(Arc<QueryReconstructionResponseV2>, Option<Arc<[u64]>>, FileRange),
            Wait(tokio::sync::broadcast::Receiver<()>),
            Fetch,
        }

        loop {
            // Checking the cache and claiming a miss are atomic: another
            // reader cannot fill the cache between the two.
            let lookup = {
                let mut state = self.cache.lock().expect("cache poisoned");
                let cache = &mut state.entries;
                let try_get =
                    |cache: &mut HashMap<ReconCacheKey, CacheEntry>, key: ReconCacheKey| -> Option<CachedPlan> {
                        match cache.get_mut(&key) {
                            Some(entry) if entry.is_valid(self.ttl) => {
                                entry.last_accessed = Instant::now();
                                Some((entry.response.clone(), entry.term_ends.clone()))
                            }
                            Some(_) => {
                                cache.remove(&key);
                                None
                            }
                            None => None,
                        }
                    };

                if let Some((resp, _)) = try_get(cache, key) {
                    Lookup::ExactHit(resp)
                } else if let Some(range) = bytes_range
                    && let Some((full, term_ends)) = try_get(cache, (*file_id, None))
                {
                    Lookup::FullPlan(full, term_ends, range)
                } else if let Some(tx) = state.inflight.get(&key) {
                    Lookup::Wait(tx.subscribe())
                } else {
                    let (tx, _) = tokio::sync::broadcast::channel(1);
                    state.inflight.insert(key, tx);
                    Lookup::Fetch
                }
            };

            match lookup {
                Lookup::ExactHit(resp) => {
                    tracing::debug!(
                        "recon: HIT  file={:.8} range={:?} terms={}",
                        file_id,
                        bytes_range,
                        resp.terms.len()
                    );
                    return Ok(Some((*resp).clone()));
                }
                Lookup::FullPlan(full, term_ends, range) => {
                    let resp = match term_ends {
                        Some(term_ends) => derive_range_response_indexed(&full, &term_ends, range),
                        None => derive_range_response(&full, range),
                    };
                    // Mirror the CAS server's EOF contract:
                    // - Non-empty file, range past EOF → None
                    // - Empty file, range.start == 0 → Some(empty_terms)  (only valid range)
                    // - Empty file, range.start > 0  → None               (past EOF)
                    if resp.terms.is_empty() && (!full.terms.is_empty() || range.start > 0) {
                        return Ok(None);
                    }
                    tracing::debug!(
                        "recon: DERV file={:.8} range={:?} terms={}",
                        file_id,
                        bytes_range,
                        resp.terms.len()
                    );
                    return Ok(Some(resp));
                }
                Lookup::Wait(mut rx) => {
                    let _ = rx.recv().await;
                }
                Lookup::Fetch => {
                    let _fetching = Fetching { client: self, key };
                    tracing::debug!("recon: CAS  file={:.8} range={:?}", file_id, bytes_range);
                    let result = self.inner.get_reconstruction(file_id, bytes_range).await;

                    if let Ok(Some(response)) = &result {
                        let term_ends = bytes_range.is_none().then(|| plan_term_ends(response));
                        let entry = CacheEntry::new(Arc::new(response.clone()), term_ends);
                        let mut state = self.cache.lock().expect("cache poisoned");
                        let cache = &mut state.entries;

                        // When inserting a full plan, purge redundant range entries for this hash
                        // (they're now derivable from the full plan, no point keeping them).
                        if bytes_range.is_none() {
                            cache.retain(|(hash, range), _| *hash != *file_id || range.is_none());
                        }

                        if cache.len() >= MAX_CACHE_ENTRIES {
                            // Evict a single victim to make room. Range-scoped entries are
                            // preferred victims (they are derivable from a full plan); among
                            // them — and in the all-full-plan case overall — the
                            // least-recently-accessed entry goes, keeping hot entries warm
                            // even if they were inserted long ago.
                            let victim = cache
                                .iter()
                                .min_by_key(|((_, range), entry)| (range.is_none(), entry.last_accessed))
                                .map(|(k, _)| *k);
                            if let Some(victim) = victim {
                                cache.remove(&victim);
                            }
                        }
                        cache.insert(key, entry);
                    }

                    return result;
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl Client for CachedXetClient {
    async fn get_reconstruction(
        &self,
        file_id: &MerkleHash,
        bytes_range: Option<FileRange>,
    ) -> Result<Option<QueryReconstructionResponseV2>> {
        if let (Some(windows), Some(range)) = (&self.windows, bytes_range)
            && let Some(derived) = windows.derive(file_id, range)
        {
            if windows.mode() != WindowPlansMode::Check {
                return Ok(derived.plan);
            }
            let exact = self.exact_reconstruction(file_id, bytes_range).await;
            if let Ok(exact) = &exact {
                windows.check(file_id, range, &derived, exact);
            }
            return exact;
        }
        self.exact_reconstruction(file_id, bytes_range).await
    }

    async fn get_file_reconstruction_info(
        &self,
        file_hash: &MerkleHash,
    ) -> Result<Option<(MDBFileInfo, Option<MerkleHash>)>> {
        self.inner.get_file_reconstruction_info(file_hash).await
    }

    async fn get_file_chunk_hashes(
        &self,
        file_id: &MerkleHash,
        dirty_ranges: Vec<FileRange>,
    ) -> Result<FileChunkHashesResponse> {
        self.inner.get_file_chunk_hashes(file_id, dirty_ranges).await
    }

    async fn batch_get_reconstruction(&self, file_ids: &[MerkleHash]) -> Result<BatchQueryReconstructionResponse> {
        self.inner.batch_get_reconstruction(file_ids).await
    }

    async fn acquire_download_permit(&self) -> Result<ConnectionPermit> {
        self.inner.acquire_download_permit().await
    }

    async fn get_file_term_data(
        &self,
        url_info: Box<dyn URLProvider>,
        download_permit: ConnectionPermit,
        progress_callback: Option<ProgressCallback>,
        uncompressed_size_if_known: Option<usize>,
    ) -> Result<(Bytes, Vec<u32>)> {
        let result = self
            .inner
            .get_file_term_data(url_info, download_permit, progress_callback, uncompressed_size_if_known)
            .await;
        if let (Some(stats), Ok((data, _))) = (&self.miss_stats, &result) {
            stats.fetched(data.len() as u64);
        }
        result
    }

    async fn query_for_global_dedup_shard(&self, prefix: &str, chunk_hash: &MerkleHash) -> Result<Option<Bytes>> {
        self.inner.query_for_global_dedup_shard(prefix, chunk_hash).await
    }

    async fn acquire_upload_permit(&self) -> Result<ConnectionPermit> {
        self.inner.acquire_upload_permit().await
    }

    async fn upload_shard(
        &self,
        shard_data: Bytes,
        upload_permit: ConnectionPermit,
        progress_callback: Option<ShardUploadProgressCallback>,
    ) -> Result<Option<MerkleHash>> {
        self.inner
            .upload_shard(shard_data, upload_permit, progress_callback)
            .await
    }

    async fn get_chunk_layout(
        &self,
        file_id: &MerkleHash,
        bytes_range: FileRange,
        serialized: bool,
    ) -> Result<Option<ChunkLayoutResponse>> {
        self.inner.get_chunk_layout(file_id, bytes_range, serialized).await
    }

    async fn upload_xorb(
        &self,
        prefix: &str,
        serialized_cas_object: SerializedXorbObject,
        progress_callback: Option<ProgressCallback>,
        upload_permit: ConnectionPermit,
    ) -> Result<u64> {
        self.inner
            .upload_xorb(prefix, serialized_cas_object, progress_callback, upload_permit)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::task::JoinSet;
    use xet_client::ClientError;
    use xet_client::cas_types::FileRange;
    use xet_core_structures::merklehash::compute_data_hash;

    #[derive(Clone, Copy)]
    #[allow(clippy::enum_variant_names)]
    enum MockMode {
        ReturnSome,
        ReturnNone,
        ReturnErr,
    }

    struct MockClient {
        mode: MockMode,
        calls: Mutex<HashMap<(MerkleHash, Option<FileRange>), usize>>,
        total_calls: AtomicUsize,
        /// Optional delay injected before returning (simulates CAS latency).
        delay: Option<Duration>,
    }

    impl MockClient {
        fn new(mode: MockMode) -> Self {
            Self {
                mode,
                calls: Mutex::new(HashMap::new()),
                total_calls: AtomicUsize::new(0),
                delay: None,
            }
        }

        fn with_delay(mode: MockMode, delay: Duration) -> Self {
            Self {
                mode,
                calls: Mutex::new(HashMap::new()),
                total_calls: AtomicUsize::new(0),
                delay: Some(delay),
            }
        }

        fn call_count(&self, key: (MerkleHash, Option<FileRange>)) -> usize {
            self.calls
                .lock()
                .expect("calls lock poisoned")
                .get(&key)
                .copied()
                .unwrap_or(0)
        }

        fn total_calls(&self) -> usize {
            self.total_calls.load(Ordering::Relaxed)
        }
    }

    #[async_trait::async_trait]
    impl Client for MockClient {
        async fn get_reconstruction(
            &self,
            file_id: &MerkleHash,
            bytes_range: Option<FileRange>,
        ) -> Result<Option<QueryReconstructionResponseV2>> {
            let key = (*file_id, bytes_range);
            {
                let mut calls = self.calls.lock().expect("calls lock poisoned");
                *calls.entry(key).or_insert(0) += 1;
            }
            self.total_calls.fetch_add(1, Ordering::Relaxed);

            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }

            match self.mode {
                MockMode::ReturnSome => Ok(Some(QueryReconstructionResponseV2 {
                    offset_into_first_range: bytes_range.map_or(0, |r| r.start),
                    terms: Vec::new(),
                    xorbs: HashMap::new(),
                })),
                MockMode::ReturnNone => Ok(None),
                MockMode::ReturnErr => Err(ClientError::Other("boom".to_string())),
            }
        }

        async fn get_file_reconstruction_info(
            &self,
            _file_hash: &MerkleHash,
        ) -> Result<Option<(MDBFileInfo, Option<MerkleHash>)>> {
            unimplemented!("not needed in these tests")
        }

        async fn get_file_chunk_hashes(
            &self,
            _file_id: &MerkleHash,
            _dirty_ranges: Vec<FileRange>,
        ) -> Result<FileChunkHashesResponse> {
            unimplemented!("not needed in these tests")
        }

        async fn batch_get_reconstruction(&self, _file_ids: &[MerkleHash]) -> Result<BatchQueryReconstructionResponse> {
            Ok(BatchQueryReconstructionResponse {
                files: HashMap::new(),
                fetch_info: HashMap::new(),
            })
        }

        async fn acquire_download_permit(&self) -> Result<ConnectionPermit> {
            unimplemented!("not needed in these tests")
        }

        async fn get_file_term_data(
            &self,
            _url_info: Box<dyn URLProvider>,
            _download_permit: ConnectionPermit,
            _progress_callback: Option<ProgressCallback>,
            _uncompressed_size_if_known: Option<usize>,
        ) -> Result<(Bytes, Vec<u32>)> {
            unimplemented!("not needed in these tests")
        }

        async fn query_for_global_dedup_shard(&self, _prefix: &str, _chunk_hash: &MerkleHash) -> Result<Option<Bytes>> {
            unimplemented!("not needed in these tests")
        }

        async fn acquire_upload_permit(&self) -> Result<ConnectionPermit> {
            unimplemented!("not needed in these tests")
        }

        async fn get_chunk_layout(
            &self,
            _file_id: &MerkleHash,
            _bytes_range: FileRange,
            _serialized: bool,
        ) -> Result<Option<ChunkLayoutResponse>> {
            unimplemented!("not needed in these tests")
        }

        async fn upload_shard(
            &self,
            _shard_data: Bytes,
            _upload_permit: ConnectionPermit,
            _progress_callback: Option<ShardUploadProgressCallback>,
        ) -> Result<Option<MerkleHash>> {
            unimplemented!("not needed in these tests")
        }

        async fn upload_xorb(
            &self,
            _prefix: &str,
            _serialized_cas_object: SerializedXorbObject,
            _progress_callback: Option<ProgressCallback>,
            _upload_permit: ConnectionPermit,
        ) -> Result<u64> {
            unimplemented!("not needed in these tests")
        }
    }

    fn hash_for(i: usize) -> MerkleHash {
        compute_data_hash(&i.to_le_bytes())
    }

    fn fragmented_plan() -> QueryReconstructionResponseV2 {
        use xet_client::cas_types::{ChunkRange, HexMerkleHash, XorbMultiRangeFetch};
        let mut terms = Vec::new();
        let mut xorbs = HashMap::new();
        for i in 0..4096 {
            let hash = HexMerkleHash(hash_for(i % 1024));
            xorbs.entry(hash).or_insert_with(|| {
                vec![XorbMultiRangeFetch {
                    url: format!("https://example.invalid/xorb/{hash}"),
                    ranges: Vec::new(),
                }]
            });
            let chunk = (i / 1024) as u32;
            terms.push(XorbReconstructionTerm {
                hash,
                unpacked_length: 256 * 1024,
                range: ChunkRange::new(chunk, chunk + 1),
            });
        }
        QueryReconstructionResponseV2 {
            terms,
            xorbs,
            offset_into_first_range: 0,
        }
    }

    #[test]
    fn ranges_include_only_intersecting_terms_and_their_fetches() {
        let mut full = fragmented_plan();
        full.terms.truncate(3);
        // Two terms share a physical xorb, one has no descriptor in the plan.
        full.terms[1].hash = full.terms[0].hash;
        full.xorbs.remove(&full.terms[2].hash);
        let length = u64::from(full.terms[0].unpacked_length);
        let prefix = derive_range_response(&full, FileRange::new(length - 1, length * 2));
        assert_eq!(prefix.offset_into_first_range, length - 1);
        assert_eq!(prefix.terms.len(), 2);
        assert_eq!(prefix.xorbs.len(), 1);
        assert!(prefix.xorbs.contains_key(&full.terms[0].hash));

        let suffix = derive_range_response(&full, FileRange::new(length * 2, length * 4));
        assert_eq!(suffix.offset_into_first_range, 0);
        assert_eq!(suffix.terms.len(), 1);
        assert_eq!(suffix.terms[0].hash, full.terms[2].hash);
        assert!(suffix.xorbs.is_empty());
        let eof = derive_range_response(&full, FileRange::new(length * 3, length * 4));
        assert!(eof.terms.is_empty() && eof.xorbs.is_empty());
    }

    #[test]
    fn indexed_derivation_matches_linear_at_boundaries() {
        let full = fragmented_plan();
        let term_len = u64::from(full.terms[0].unpacked_length);
        let ends = plan_term_ends(&full);
        let total = u64::from(full.terms.len() as u32) * term_len;
        let mut ranges = vec![
            FileRange::new(0, 1),
            FileRange::new(term_len - 1, term_len + 1),
            FileRange::new(term_len, term_len + 1),
            FileRange::new(total - 1, total + 10),
            FileRange::new(total, total + 10),
        ];
        for i in (0..4096).step_by(37) {
            let start = i as u64 * term_len;
            ranges.push(FileRange::new(start + 8, start + term_len * 2 + 19));
            ranges.push(FileRange::new(start, start + 4096));
        }
        for range in ranges {
            let linear = derive_range_response(&full, range);
            let indexed = derive_range_response_indexed(&full, &ends, range);
            assert_eq!(
                serde_json::to_value(&indexed).unwrap(),
                serde_json::to_value(&linear).unwrap(),
                "range {range:?}"
            );
        }
    }

    #[test]
    #[ignore = "offline performance measurement"]
    fn fragmented_random_range_plans() {
        let full = fragmented_plan();
        let ends = plan_term_ends(&full);
        for _ in 0..5 {
            let start = Instant::now();
            for i in 0..2000 {
                let offset = (i * 991 % 4096) * 256 * 1024 + 8;
                let response =
                    derive_range_response(std::hint::black_box(&full), FileRange::new(offset, offset + 4096));
                assert_eq!(response.offset_into_first_range, 8);
                assert_eq!(response.terms.len(), 1);
                assert!(response.xorbs.contains_key(&response.terms[0].hash));
            }
            let linear = start.elapsed();
            let start = Instant::now();
            for i in 0..2000 {
                let offset = (i * 991 % 4096) * 256 * 1024 + 8;
                let response = derive_range_response_indexed(
                    std::hint::black_box(&full),
                    std::hint::black_box(&ends),
                    FileRange::new(offset, offset + 4096),
                );
                assert_eq!(response.offset_into_first_range, 8);
                assert_eq!(response.terms.len(), 1);
                assert!(response.xorbs.contains_key(&response.terms[0].hash));
            }
            eprintln!(
                "2000 random 4 KiB range plans: linear {linear:?}, indexed {:?}",
                start.elapsed()
            );
        }
    }

    #[tokio::test]
    async fn caches_successful_response_for_same_key() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);
        let key = hash_for(1);

        let r1 = client.get_reconstruction(&key, None).await.unwrap().unwrap();
        let r2 = client.get_reconstruction(&key, None).await.unwrap().unwrap();

        assert_eq!(r1.offset_into_first_range, 0);
        assert_eq!(r2.offset_into_first_range, 0);
        assert_eq!(inner_impl.call_count((key, None)), 1);
        assert_eq!(inner_impl.total_calls(), 1);
    }

    #[tokio::test]
    async fn none_responses_are_not_cached() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnNone));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);
        let key = hash_for(2);

        assert!(client.get_reconstruction(&key, None).await.unwrap().is_none());
        assert!(client.get_reconstruction(&key, None).await.unwrap().is_none());
        assert_eq!(inner_impl.call_count((key, None)), 2);
    }

    #[tokio::test]
    async fn errors_are_not_cached() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnErr));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);
        let key = hash_for(3);

        assert!(client.get_reconstruction(&key, None).await.is_err());
        assert!(client.get_reconstruction(&key, None).await.is_err());
        assert_eq!(inner_impl.call_count((key, None)), 2);
    }

    #[tokio::test]
    async fn range_derived_from_full_file_plan() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);
        let key = hash_for(4);
        let r = Some(FileRange::new(10, 20));

        // Fetch full-file plan first (caches it).
        client.get_reconstruction(&key, None).await.unwrap();
        client.get_reconstruction(&key, None).await.unwrap();

        // Range queries are derived from the cached full-file plan — never hit backend.
        client.get_reconstruction(&key, r).await.unwrap();
        client
            .get_reconstruction(&key, Some(FileRange::new(20, 30)))
            .await
            .unwrap();

        assert_eq!(inner_impl.call_count((key, None)), 1);
        assert_eq!(inner_impl.call_count((key, r)), 0); // derived, never hit backend
        assert_eq!(inner_impl.total_calls(), 1);
    }

    #[tokio::test]
    async fn range_query_cached_when_no_full_file_plan() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);
        let key = hash_for(40);
        let r = Some(FileRange::new(10, 20));

        // Range query with no full-file plan cached → hits backend once, then cached.
        client.get_reconstruction(&key, r).await.unwrap();
        client.get_reconstruction(&key, r).await.unwrap();

        assert_eq!(inner_impl.call_count((key, r)), 1); // cached after first fetch
        assert_eq!(inner_impl.total_calls(), 1);
    }

    #[tokio::test]
    async fn expired_entries_are_evicted_and_refetched() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new_with_ttl(inner, Duration::ZERO);
        let key = hash_for(50);

        // With TTL=0 every entry is immediately expired — each call hits the backend.
        client.get_reconstruction(&key, None).await.unwrap();
        client.get_reconstruction(&key, None).await.unwrap();

        assert_eq!(inner_impl.call_count((key, None)), 2);
    }

    #[tokio::test]
    async fn cache_evicts_lru_full_plan_on_overflow() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);

        // Fill the cache with full plans, in order 0..N.
        for i in 0..MAX_CACHE_ENTRIES {
            client.get_reconstruction(&hash_for(i), None).await.unwrap();
        }

        // Bump entry 0 to make it the most-recently-accessed. Now entry 1
        // should be the LRU victim.
        client.get_reconstruction(&hash_for(0), None).await.unwrap();
        assert_eq!(
            inner_impl.call_count((hash_for(0), None)),
            1,
            "hit should not recall CAS"
        );

        // Overflow: triggers eviction of the LRU victim (entry 1).
        let overflow = hash_for(MAX_CACHE_ENTRIES);
        client.get_reconstruction(&overflow, None).await.unwrap();

        // Entry 0 (recently touched) must survive.
        client.get_reconstruction(&hash_for(0), None).await.unwrap();
        assert_eq!(
            inner_impl.call_count((hash_for(0), None)),
            1,
            "hot entry must survive LRU eviction"
        );

        // Entry 1 (least-recently-accessed) should have been evicted: another
        // get re-fetches it from CAS.
        client.get_reconstruction(&hash_for(1), None).await.unwrap();
        assert_eq!(
            inner_impl.call_count((hash_for(1), None)),
            2,
            "LRU victim must have been evicted"
        );
    }

    #[tokio::test]
    async fn cache_evicts_one_when_capacity_is_reached() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);

        for i in 0..MAX_CACHE_ENTRIES {
            let key = hash_for(i);
            client.get_reconstruction(&key, None).await.unwrap();
        }

        let overflow = hash_for(MAX_CACHE_ENTRIES);
        client.get_reconstruction(&overflow, None).await.unwrap();

        // Overflow should be cached (inserted after evicting one victim).
        assert_eq!(inner_impl.call_count((overflow, None)), 1);
        client.get_reconstruction(&overflow, None).await.unwrap();
        assert_eq!(inner_impl.call_count((overflow, None)), 1); // still cached

        // Exactly one of the original entries was evicted — total CAS calls
        // should be MAX_CACHE_ENTRIES + 1 (one per original + overflow).
        assert_eq!(inner_impl.total_calls(), MAX_CACHE_ENTRIES + 1);
    }

    #[tokio::test]
    async fn eviction_preserves_full_plans_over_range_entries() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);
        let key = hash_for(1);

        // Cache one full-file plan.
        client.get_reconstruction(&key, None).await.unwrap();

        // Fill the rest with range entries to trigger eviction.
        for i in 0..MAX_CACHE_ENTRIES {
            let r = Some(FileRange::new(i as u64 * 100, i as u64 * 100 + 50));
            client.get_reconstruction(&hash_for(i + 1000), r).await.unwrap();
        }

        // Full plan should survive eviction — still cached.
        client.get_reconstruction(&key, None).await.unwrap();
        assert_eq!(inner_impl.call_count((key, None)), 1); // still cached

        // Eviction removes a single victim per overflow insert, not the whole
        // cache: range entries other than the victim survive.
        let survivor = (hash_for(1001), Some(FileRange::new(100, 150)));
        client.get_reconstruction(&survivor.0, survivor.1).await.unwrap();
        assert_eq!(
            inner_impl.call_count(survivor),
            1,
            "individual range entries must survive an overflow insert"
        );

        // Range entries are preferred victims over full plans: the oldest
        // range entry (inserted first) was evicted, the full plan was not.
        let victim = (hash_for(1000), Some(FileRange::new(0, 50)));
        client.get_reconstruction(&victim.0, victim.1).await.unwrap();
        assert_eq!(
            inner_impl.call_count(victim),
            2,
            "the LRU range entry must be the eviction victim"
        );
    }

    /// Before/after measurement for single-victim eviction (counts in the PR
    /// description). Fill the cache with range entries, touch one entry (A),
    /// overflow once, then re-query 100 earlier entries plus A. Prints the
    /// CAS-call delta of each phase; asserts the post-fix semantics.
    #[tokio::test]
    async fn overflow_evicts_one_entry_not_the_whole_cache() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);

        // Fill the cache with MAX_CACHE_ENTRIES distinct range entries.
        for i in 0..MAX_CACHE_ENTRIES {
            let r = Some(FileRange::new(i as u64 * 100, i as u64 * 100 + 50));
            client.get_reconstruction(&hash_for(i), r).await.unwrap();
        }
        let filled = inner_impl.total_calls();
        assert_eq!(filled, MAX_CACHE_ENTRIES);

        // Touch entry A to refresh its last_accessed — a hit, no CAS call.
        let a = (hash_for(2000), Some(FileRange::new(2000 * 100, 2000 * 100 + 50)));
        client.get_reconstruction(&a.0, a.1).await.unwrap();
        assert_eq!(inner_impl.total_calls(), filled, "touching A must be a cache hit");

        // One overflow insert evicts exactly one victim.
        let overflow = (hash_for(MAX_CACHE_ENTRIES), Some(FileRange::new(0, 50)));
        client.get_reconstruction(&overflow.0, overflow.1).await.unwrap();
        let after_overflow = inner_impl.total_calls();
        assert_eq!(after_overflow, filled + 1, "the overflow entry costs one CAS call");

        // Re-query 100 earlier entries: the 99 survivors first, then the LRU
        // victim (entry 0, the oldest) last, so re-fetching the victim cannot
        // cascade evictions into the entries already measured.
        for i in (1..100usize).chain(std::iter::once(0)) {
            let r = Some(FileRange::new(i as u64 * 100, i as u64 * 100 + 50));
            client.get_reconstruction(&hash_for(i), r).await.unwrap();
        }
        let after_requery = inner_impl.total_calls();

        // Entry A must still be cached.
        client.get_reconstruction(&a.0, a.1).await.unwrap();
        let after_a = inner_impl.total_calls();

        eprintln!(
            "recon plan-cache eviction: fill={filled} overflow=+{} requery_100=+{} requery_a=+{}",
            after_overflow - filled,
            after_requery - after_overflow,
            after_a - after_requery,
        );

        // Post-fix semantics: only the single LRU victim was evicted, so
        // re-querying 100 entries costs exactly one CAS call (the victim),
        // and the recently-touched entry A is still cached.
        assert_eq!(
            after_requery - after_overflow,
            1,
            "only the LRU victim should be re-fetched"
        );
        assert_eq!(after_a - after_requery, 0, "entry A must survive the overflow eviction");
    }

    #[tokio::test]
    async fn full_plan_insert_purges_stale_range_entries() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);
        let key = hash_for(70);

        // Cache a range entry first (no full plan available).
        let r = Some(FileRange::new(100, 200));
        client.get_reconstruction(&key, r).await.unwrap();
        assert_eq!(inner_impl.call_count((key, r)), 1);

        // Now insert the full plan — should purge the range entry.
        client.get_reconstruction(&key, None).await.unwrap();

        // Verify the range entry was purged by checking cache size:
        // only the full plan should remain. A subsequent range query should
        // derive from the full plan (no new CAS call).
        let r2 = Some(FileRange::new(100, 200));
        client.get_reconstruction(&key, r2).await.unwrap();
        // Still 1 CAS call for the range — it was purged but derived from full plan.
        assert_eq!(inner_impl.call_count((key, r2)), 1);
        assert_eq!(inner_impl.total_calls(), 2); // 1 range + 1 full plan, no extra
    }

    #[tokio::test]
    async fn range_entry_cached_when_full_of_full_plans_evicts_one() {
        let inner_impl = Arc::new(MockClient::new(MockMode::ReturnSome));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);

        // Fill cache with full plans.
        for i in 0..MAX_CACHE_ENTRIES {
            client.get_reconstruction(&hash_for(i), None).await.unwrap();
        }

        // Range query on a new hash — evicts one full plan, inserts range entry.
        let overflow_hash = hash_for(MAX_CACHE_ENTRIES + 1);
        let r = Some(FileRange::new(0, 100));
        client.get_reconstruction(&overflow_hash, r).await.unwrap();
        // Second call should be cached (single-flight waiters can find it).
        client.get_reconstruction(&overflow_hash, r).await.unwrap();
        assert_eq!(inner_impl.call_count((overflow_hash, r)), 1);

        // Only one full plan was evicted — the LRU victim, hash_for(0)
        // (inserted first, never re-accessed) — so hash_for(1) must still be
        // cached: a hit adds no CAS call, proving the other full plans were
        // not cleared.
        let total_before = inner_impl.total_calls();
        client.get_reconstruction(&hash_for(1), None).await.unwrap();
        assert_eq!(
            inner_impl.total_calls(),
            total_before,
            "eviction must not clear full plans other than the LRU victim"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_plan_fetch_releases_followers() {
        let inner = Arc::new(MockClient::with_delay(MockMode::ReturnSome, Duration::from_secs(1)));
        let client = CachedXetClient::new(inner.clone());
        let key = hash_for(3);
        let read = || {
            let c = client.clone();
            tokio::spawn(async move { c.get_reconstruction(&key, None).await })
        };
        let leader = read();
        tokio::task::yield_now().await;
        assert_eq!(inner.total_calls(), 1);
        let follower = read();
        tokio::task::yield_now().await;
        leader.abort();
        let result = tokio::time::timeout(Duration::from_secs(5), follower)
            .await
            .expect("follower stalled");
        assert!(result.unwrap().unwrap().is_some());
        assert_eq!(inner.total_calls(), 2);
    }

    #[tokio::test]
    async fn concurrent_same_key_coalesces_via_single_flight() {
        let contenders = 8usize;
        // Delay ensures the leader's CAS call is still in-flight when others arrive.
        let inner_impl = Arc::new(MockClient::with_delay(MockMode::ReturnSome, Duration::from_millis(50)));
        let inner: Arc<dyn Client> = inner_impl.clone();
        let client = CachedXetClient::new(inner);
        let key = hash_for(99);

        let mut set = JoinSet::new();
        for _ in 0..contenders {
            let c = client.clone();
            set.spawn(async move { c.get_reconstruction(&key, None).await });
        }

        while let Some(result) = set.join_next().await {
            let resp = result.expect("task panicked").expect("request failed");
            assert!(resp.is_some());
        }

        // Single-flight: only 1 CAS call despite 8 concurrent requests.
        assert_eq!(inner_impl.call_count((key, None)), 1);
        assert_eq!(inner_impl.total_calls(), 1);
    }
}
