# Runtime performance

Measured on the same Linux x86-64 host with the optimized release build
(`cargo test --release --lib --features fuse,nfs ... -- --ignored --nocapture --test-threads=1`).
Times are medians unless noted.

## Results

| Workload | Before | After | Speedup |
| --- | ---: | ---: | ---: |
| NFS READDIR, 20,000 files in one directory, 64 entries/reply, full listing | 2.31 s | 13.1 ms | ~176x |
| Window plans: 2,000 random 4 KiB ranges in a 2,048-chunk window | 65.6 ms | 1.24 ms | ~53x |
| Cached full-plan range derivation: 2,000 random 4 KiB plans over 4,096 terms | 3.81 ms | 0.63 ms | ~6x |
| Unlink 20,000 files from one directory | 123.2 ms | 28.4 ms | ~4.3x |

The NFS benchmark compares the previous behavior (re-list the whole directory
and call `getattr` for every returned entry on every READDIR reply) with the
paged snapshot path, on the same warm VFS, in the same run:
`nfs::tests::bench_nfs_directory_pages`.

## What changed

- **NFS directory paging** ([src/nfs.rs](../src/nfs.rs),
  [src/virtual_fs/mod.rs](../src/virtual_fs/mod.rs)). NFSv3 has no
  opendir/close, so the old READDIR handler rebuilt the complete directory
  listing on every reply: for `N` entries and `P` entries per reply that is
  `O(N²/P)` entry copies and `O(N)` Hub/table lookups per reply. The adapter
  now captures an immutable snapshot once when a zero cookie starts an
  enumeration, including entry attributes under one inode-table read lock,
  serves continuation cookies from that snapshot, and drops it on the final
  page. Each snapshot keeps a cookie-to-index map, so continuation cookies
  (including the truncated-wire-boundary cookies nfsserve sends) resume in
  O(1) without repeated prefix scans. Snapshots are retained after the final
  adapter page, because nfsserve can truncate a reply below the adapter page
  size and request the rest later. Up to 8 snapshots per directory are kept
  (so concurrent enumerations do not replace each other), with a 5-minute idle
  expiry, a 256-directory cap, and a 250,000-entry total cap evicted LRU.
  A new zero-cookie enumeration still refreshes normally, so local and remote
  changes appear on the next listing.
- **O(1) child removal in the inode table**
  ([src/virtual_fs/inode.rs](../src/virtual_fs/inode.rs)). `children` removal
  used a linear scan for the inode plus `Vec::remove` shifting, making mass
  unlinks and remote-deletion pruning quadratic. A `child_positions` map and
  `swap_remove` make removal O(1); stale children found during a directory
  refresh are collected, verified, and detached in one order-preserving pass.
- **Indexed reconstruction plans**
  ([src/window_plans.rs](../src/window_plans.rs),
  [src/cached_xet_client.rs](../src/cached_xet_client.rs)). Window plans
  previously scanned terms from the start of the window, scanned chunks from
  the start of each term, and summed serialized chunk sizes with a hash lookup
  per chunk on every derived range. Windows now precompute cumulative term
  offsets, chunk offsets, and per-xorb serialized-size prefix sums once, and
  use binary searches per range. Cached full-file plans likewise store their
  cumulative term ends so exact range fallback is `O(log terms)` instead of
  `O(terms)`.
- **Secret-free log fast path** ([src/manager/redact.rs](../src/manager/redact.rs)).
  `redact` now returns immediately with one copy when none of the redaction
  markers (`hf_`, `eyJ`, auth header/scheme words, query separators) occur,
  avoiding four full-string passes and intermediate allocations for ordinary
  log lines.

## Reproduction

```sh
cargo test --release --lib --features fuse,nfs bench_ -- --ignored --nocapture --test-threads=1
cargo test --release --lib --features fuse,nfs fragmented_random_range_plans -- --ignored --nocapture --test-threads=1
cargo test --release --test status_bench -- --ignored --nocapture
```

Correctness validation: `cargo test --release --lib --features fuse,nfs`
passed 612 tests (8 ignored benchmarks/privileged tests). The NFS continuation
test verifies stable paging across remote mutation, zero-cookie refresh, and
that continuations do not re-list; the window-plan tests verify derived plans
are byte-for-byte equal to CAS plans across boundary ranges, and the cached
range test verifies indexed and linear derivation agree at all term
boundaries.
