use super::*;
use crate::hub_api::TreeEntry;
use crate::virtual_fs::{NEG_CACHE_CAPACITY, VirtualFs};

#[test]
fn failed_poll_removes_only_confirmed_missing_directories() {
    let entry = |path: &str, kind: &str| TreeEntry {
        path: path.into(),
        entry_type: kind.into(),
        size: None,
        xet_hash: None,
        oid: None,
        mtime: None,
    };
    let entries = [entry("keep", "directory"), entry("replaced", "file")];
    let mut failed = [
        "gone/sub/leaf",
        "keep/sub",
        "gone/sub",
        "unvisited/sub",
        "gone",
        "keep",
        "replaced",
    ]
    .map(String::from);
    let mut polled = HashSet::from([String::new()]);
    confirm_removed_dirs(&mut failed, &mut polled, &entries);
    assert_eq!(
        polled,
        HashSet::from(["", "gone", "gone/sub", "gone/sub/leaf", "replaced"].map(String::from))
    );

    let mut unconfirmed = HashSet::new();
    confirm_removed_dirs(&mut failed, &mut unconfirmed, &entries);
    assert!(unconfirmed.is_empty(), "a failed root cannot confirm a child deletion");
}

/// Reconcile one new file in each of 512 loaded directories while most
/// cached misses belong to unaffected directories. Setup is outside the timer.
#[test]
#[ignore = "release-mode poll reconciliation benchmark"]
fn bench_poll_many_changed_directories() {
    let mut table = InodeTable::new(false);
    let mut dirs = Vec::new();
    let mut entries = Vec::new();
    let mut polled = HashSet::new();
    for n in 0..512 {
        let path = format!("dir-{n}");
        dirs.push(table.insert(
            ROOT_INODE,
            path.clone(),
            path.clone(),
            InodeKind::Directory,
            0,
            SystemTime::UNIX_EPOCH,
            None,
            0o755,
            1000,
            1000,
        ));
        entries.push(TreeEntry {
            path: format!("{path}/added"),
            entry_type: "file".into(),
            size: Some(1),
            xet_hash: None,
            oid: None,
            mtime: None,
        });
        polled.insert(path);
    }
    let inodes = Arc::new(RwLock::new(table));
    let negative = Arc::new(RwLock::new(HashMap::new()));
    let invalidator = Invalidator::default();
    let mut timings = Vec::new();
    for _ in 0..11 {
        {
            let mut table = inodes.write().unwrap();
            for dir in &dirs {
                table.get_mut(*dir).unwrap().children_loaded_at = Some(Instant::now());
            }
            let mut cache = negative.write().unwrap();
            for n in 0..NEG_CACHE_CAPACITY {
                let path = if n % 4 == 0 {
                    format!("dir-{}/missing", n / 4)
                } else {
                    format!("unaffected/{n}")
                };
                cache.insert(path, Instant::now());
            }
        }

        let remote = entries.clone();
        let start = Instant::now();
        VirtualFs::apply_poll_diff(remote, &polled, &inodes, &negative, &invalidator);
        timings.push(start.elapsed());
        assert_eq!(negative.read().unwrap().len(), NEG_CACHE_CAPACITY * 3 / 4);
        assert!(dirs.iter().all(|dir| !inodes.read().unwrap().is_children_loaded(*dir)));
    }
    timings.sort_unstable();
    eprintln!(
        "512 changed directories, {NEG_CACHE_CAPACITY} cached misses: median {:?}",
        timings[timings.len() / 2]
    );
}

#[test]
fn invalidating_misses_respects_directory_boundaries() {
    let paths = [
        "a/b",
        "a/b/c",
        "a/b/c/d",
        "a/bb",
        "a",
        "a/other",
        "é/data",
        "é/data/missing",
    ];
    let original: HashMap<_, _> = paths.iter().map(|p| (p.to_string(), Instant::now())).collect();
    for (changed, keep) in [
        (vec!["a/b"], vec!["a/bb", "a", "a/other", "é/data", "é/data/missing"]),
        (vec!["a/b", "é/data"], vec!["a/bb", "a", "a/other"]),
        (vec!["", "a"], vec![]),
    ] {
        let mut cache = original.clone();
        invalidate_cached_misses(&mut cache, &changed.into_iter().collect());
        assert_eq!(
            cache.keys().map(String::as_str).collect::<HashSet<_>>(),
            keep.into_iter().collect()
        );
    }
}

/// A listing entry that omits `size` means "keep the current value" (the
/// `merge_remote_file` semantics of the live-follow path), never 0.
#[test]
fn poll_diff_absent_size_keeps_the_inode_size() {
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    let mut table = InodeTable::new(false);
    let ino = table.insert(
        ROOT_INODE,
        "file".into(),
        "file".into(),
        InodeKind::File,
        5,
        mtime,
        Some("h1".into()),
        0o644,
        1000,
        1000,
    );
    let inodes = Arc::new(RwLock::new(table));
    let negative = Arc::new(RwLock::new(HashMap::new()));
    let invalidator = Invalidator::default();
    let polled = HashSet::from([String::new()]);
    let entry = |hash: &str| TreeEntry {
        path: "file".into(),
        entry_type: "file".into(),
        size: None,
        xet_hash: Some(hash.into()),
        oid: None,
        mtime: None,
    };

    // Unchanged hash: the absent size must not compare as 0 and push an
    // update that zeroes the inode.
    VirtualFs::apply_poll_diff(vec![entry("h1")], &polled, &inodes, &negative, &invalidator);
    {
        let table = inodes.read().unwrap();
        let file = table.get(ino).unwrap();
        assert_eq!(file.size, 5);
        assert_eq!(file.xet_hash.as_deref(), Some("h1"), "no update was due");
    }

    // Changed hash: the update applies but carries the current size.
    VirtualFs::apply_poll_diff(vec![entry("h2")], &polled, &inodes, &negative, &invalidator);
    let table = inodes.read().unwrap();
    let file = table.get(ino).unwrap();
    assert_eq!(file.xet_hash.as_deref(), Some("h2"), "the update itself applied");
    assert_eq!(file.size, 5, "an absent size keeps the current value");
}

/// A listing entry that omits `mtime` keeps the inode's mtime instead of
/// resetting it to now.
#[test]
fn poll_diff_absent_mtime_keeps_the_inode_mtime() {
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    let mut table = InodeTable::new(false);
    let ino = table.insert(
        ROOT_INODE,
        "file".into(),
        "file".into(),
        InodeKind::File,
        5,
        mtime,
        Some("h1".into()),
        0o644,
        1000,
        1000,
    );
    let inodes = Arc::new(RwLock::new(table));
    let negative = Arc::new(RwLock::new(HashMap::new()));
    let invalidator = Invalidator::default();
    let polled = HashSet::from([String::new()]);

    // The hash changed, so an update is due; the absent mtime must not
    // reset the inode's mtime to now.
    VirtualFs::apply_poll_diff(
        vec![TreeEntry {
            path: "file".into(),
            entry_type: "file".into(),
            size: Some(5),
            xet_hash: Some("h2".into()),
            oid: None,
            mtime: None,
        }],
        &polled,
        &inodes,
        &negative,
        &invalidator,
    );
    let table = inodes.read().unwrap();
    let file = table.get(ino).unwrap();
    assert_eq!(file.xet_hash.as_deref(), Some("h2"), "the update itself applied");
    assert_eq!(file.mtime, mtime, "an absent mtime keeps the current value");
    assert_eq!(file.size, 5);
}

#[tokio::test(start_paused = true)]
async fn incomplete_rounds_back_off_and_retry_the_same_revision() {
    use crate::test_mocks::MockHub;

    async fn advance(secs: u64) {
        tokio::time::advance(Duration::from_secs(secs)).await;
        tokio::task::yield_now().await;
    }

    let hub = MockHub::new_repo();
    let mut table = InodeTable::new(false);
    let file = table.insert(
        ROOT_INODE,
        "file".into(),
        "file".into(),
        InodeKind::File,
        1,
        SystemTime::UNIX_EPOCH,
        Some("old".into()),
        0o644,
        1000,
        1000,
    );
    let inodes = Arc::new(RwLock::new(table));
    let poll = tokio::spawn(VirtualFs::poll_remote_changes(
        hub.clone(),
        inodes.clone(),
        Default::default(),
        Default::default(),
        Some(Duration::from_secs(1)),
        1,
        false,
    ));
    tokio::task::yield_now().await;
    assert_eq!(hub.probe_revision_call_count(), 0);

    // An empty cache needs no probe. Once root loads, a real listing must
    // still complete before the commit can be checkpointed.
    advance(1).await;
    assert_eq!(hub.list_tree_call_count(), 0);
    assert_eq!(hub.probe_revision_call_count(), 0, "no directories to reconcile yet");
    inodes.write().unwrap().get_mut(ROOT_INODE).unwrap().children_loaded_at = Some(Instant::now());
    hub.add_file("file", 2, Some("new"), None);
    hub.fail_next_list_tree_with_status(503);
    advance(1).await;
    assert_eq!(hub.list_tree_call_count(), 1);
    hub.fail_next_list_tree_with_status(429);
    advance(1).await;
    assert_eq!(
        hub.list_tree_call_count(),
        1,
        "first failure delays the retry for two intervals"
    );
    advance(1).await;
    assert_eq!(hub.list_tree_call_count(), 2);
    advance(3).await;
    assert_eq!(
        hub.list_tree_call_count(),
        2,
        "second failure delays the retry for four intervals"
    );
    advance(1).await;
    assert_eq!(hub.list_tree_call_count(), 3);
    assert_eq!(inodes.read().unwrap().get(file).unwrap().size, 2);

    let probes = hub.probe_revision_call_count();
    advance(1).await;
    assert_eq!(
        hub.probe_revision_call_count(),
        probes + 1,
        "successful reconcile resets the interval"
    );
    assert_eq!(hub.list_tree_call_count(), 3, "completed revision now skips listings");
    // Only a child listing remains loaded. It came from the mutable ref
    // after the checkpoint, and needs a pinned poll even at the same SHA.
    let nested = {
        let mut table = inodes.write().unwrap();
        table.invalidate_children(ROOT_INODE);
        let dir = table.insert(
            ROOT_INODE,
            "dir".into(),
            "dir".into(),
            InodeKind::Directory,
            0,
            SystemTime::UNIX_EPOCH,
            None,
            0o755,
            1000,
            1000,
        );
        let nested = table.insert(
            dir,
            "child".into(),
            "dir/child".into(),
            InodeKind::File,
            9,
            SystemTime::UNIX_EPOCH,
            None,
            0o644,
            1000,
            1000,
        );
        table.finish_remote_listing(dir, false);
        nested
    };
    hub.add_file("dir/child", 5, Some("pinned"), None);
    advance(1).await;
    assert_eq!(hub.list_tree_call_count(), 4);
    assert_eq!(inodes.read().unwrap().get(nested).unwrap().size, 5);
    advance(1).await;
    assert_eq!(hub.list_tree_call_count(), 4);
    poll.abort();
    assert!(poll.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn repo_poll_lists_the_probed_commit_while_the_mounted_ref_moves() {
    use crate::hub_api::{HubApiClient, RepoType, SourceKind};
    use crate::test_mocks::serve_hub_requests;

    let mut head = "commit-a";
    let mut probes = 0;
    let (endpoint, requests) = serve_hub_requests(6, move |target| {
        if target.contains("/revision/") {
            let info = format!(r#"{{"id":"org/data","sha":"{head}"}}"#);
            probes += 1;
            if probes == 2 {
                head = "commit-b"; // After the poll probe and before either tree page.
            }
            return (reqwest::StatusCode::OK, String::new(), info);
        }
        let commit = if target.contains("/tree/commit-a?") {
            "commit-a"
        } else {
            head
        };
        let second_page = target.ends_with("?cursor=2");
        let (headers, path) = if second_page {
            head = "commit-a"; // The next probe will see A again.
            ("", "two")
        } else {
            ("Link: <?cursor=2>; rel=next\r\n", "one")
        };
        (
            reqwest::StatusCode::OK,
            headers.into(),
            format!(r#"[{{"path":"{path}","type":"file","size":1,"oid":"{commit}"}}]"#),
        )
    })
    .await;

    let client = HubApiClient::from_source(
        &endpoint,
        None,
        None,
        SourceKind::Repo {
            repo_type: RepoType::Dataset,
            repo_id: "org/data".into(),
            revision: "feature/docs".into(),
        },
        String::new(),
        "test",
    )
    .await
    .unwrap();
    let mut table = InodeTable::new(false);
    for path in ["one", "two"] {
        table.insert(
            ROOT_INODE,
            path.into(),
            path.into(),
            InodeKind::File,
            1,
            SystemTime::UNIX_EPOCH,
            None,
            0o644,
            1000,
            1000,
        );
    }
    table.get_mut(ROOT_INODE).unwrap().children_loaded_at = Some(Instant::now());
    let inodes = Arc::new(RwLock::new(table));
    let poll = tokio::spawn(VirtualFs::poll_remote_changes(
        client,
        inodes.clone(),
        Default::default(),
        Default::default(),
        Some(Duration::from_millis(5)),
        1,
        false,
    ));
    let requests = requests.await.unwrap();
    poll.abort();
    assert!(poll.await.unwrap_err().is_cancelled());

    let info_url = "/api/datasets/org/data/revision/feature%2Fdocs?expand=sha&expand=lastModified";
    let paths: Vec<_> = requests
        .iter()
        .map(|r| r.split_ascii_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            info_url,
            info_url,
            "/api/datasets/org/data/tree/commit-a?limit=1000",
            "/api/datasets/org/data/tree/commit-a?cursor=2",
            info_url,
            info_url,
        ]
    );
    let table = inodes.read().unwrap();
    for path in ["one", "two"] {
        assert_eq!(table.get_by_path(path).unwrap().etag.as_deref(), Some("commit-a"));
    }
}

#[tokio::test]
async fn legacy_repo_skips_unchanged_trees_and_detects_commits_with_identical_timestamps() {
    use crate::hub_api::{HubApiClient, RepoType, SourceKind};
    use crate::test_mocks::serve_hub_responses;

    let metadata = r#"{"id":"org/model","lastModified":"2025-01-01T00:00:00Z"}"#;
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    let head_a = format!(r#"[{{"id":"{a}"}}]"#);
    let head_b = format!(r#"[{{"id":"{b}"}}]"#);
    let (url, requests) = serve_hub_responses(&[
        ("", metadata),
        ("", metadata),
        ("", &head_a),
        ("", "[]"),
        ("", &head_a),
        ("", &head_b),
        ("", "[]"),
        ("", &head_b),
    ])
    .await;
    let client = HubApiClient::from_source(
        &url,
        Some("test"),
        None,
        SourceKind::Repo {
            repo_id: "org/model".into(),
            repo_type: RepoType::Model,
            revision: "feature/docs".into(),
        },
        String::new(),
        "test",
    )
    .await
    .unwrap();
    let mut table = InodeTable::new(false);
    table.get_mut(ROOT_INODE).unwrap().children_loaded_at = Some(Instant::now());
    let poll = tokio::spawn(VirtualFs::poll_remote_changes(
        client,
        Arc::new(RwLock::new(table)),
        Default::default(),
        Default::default(),
        Some(Duration::from_millis(5)),
        1,
        false,
    ));
    let requests = requests.await.unwrap();
    poll.abort();
    assert!(poll.await.unwrap_err().is_cancelled());
    let info = "/api/models/org/model/revision/feature%2Fdocs?expand=sha&expand=lastModified";
    let history = "/api/models/org/model/commits/feature%2Fdocs?limit=1";
    let paths: Vec<_> = requests
        .iter()
        .map(|r| r.split_ascii_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            info,
            info,
            history,
            &format!("/api/models/org/model/tree/{a}?limit=1000"),
            history,
            history,
            &format!("/api/models/org/model/tree/{b}?limit=1000"),
            history
        ]
    );
    assert!(
        requests
            .iter()
            .all(|r| r.to_ascii_lowercase().contains("authorization: bearer test\r\n"))
    );
}

/// A bucket mount with zero loaded directories has nothing to reconcile, so
/// the poll loop must skip the probe entirely — not fire one per round. The
/// repo branch has always gated on `has_loaded_directory()`; this test pins
/// the same gate for buckets. Only the startup priming probe (poll.rs:173)
/// is allowed through.
#[tokio::test(start_paused = true)]
async fn bucket_zero_loaded_dirs_skip_the_probe() {
    use crate::test_mocks::MockHub;

    async fn advance(secs: u64) {
        tokio::time::advance(Duration::from_secs(secs)).await;
        tokio::task::yield_now().await;
    }

    let hub = MockHub::new(); // bucket mode
    let table = InodeTable::new(false); // root.children_loaded_at = None → zero loaded dirs
    let inodes = Arc::new(RwLock::new(table));
    let poll = tokio::spawn(VirtualFs::poll_remote_changes(
        hub.clone(),
        inodes.clone(),
        Default::default(),
        Default::default(),
        Some(Duration::from_secs(1)),
        1,
        false,
    ));
    tokio::task::yield_now().await;
    let startup_probes = hub.probe_revision_call_count();
    assert_eq!(startup_probes, 1, "one startup priming probe before the loop");

    // Five idle rounds in the zero-loaded state: zero probes, zero listings.
    for _ in 0..5 {
        advance(1).await;
    }
    assert_eq!(
        hub.probe_revision_call_count(),
        startup_probes,
        "zero-loaded bucket rounds must not probe the Hub"
    );
    assert_eq!(hub.list_tree_call_count(), 0, "nothing loaded → nothing listed");
    poll.abort();
    assert!(poll.await.unwrap_err().is_cancelled());
}

/// Idle→active transition for a bucket: while zero-loaded the loop skips
/// probing and resets `last_revision` to `None`. The first round after a
/// directory loads must therefore fan out exactly once (1 probe + 1
/// list_tree), then checkpoint — subsequent idle rounds at an unchanged
/// `updatedAt` cost 1 probe and 0 listings, matching today's realistic-mount
/// behavior. This is the same tradeoff the repo gate already accepts.
#[tokio::test(start_paused = true)]
async fn bucket_idle_to_active_transition_relists_once() {
    use crate::test_mocks::MockHub;

    async fn advance(secs: u64) {
        tokio::time::advance(Duration::from_secs(secs)).await;
        tokio::task::yield_now().await;
    }

    // Empty remote tree: a non-empty listing would trigger apply_poll_diff
    // phase-3 invalidation of root (new remote entries not in the inode
    // table), dropping back to the zero-loaded state mid-test.
    let hub = MockHub::new(); // bucket mode
    let table = InodeTable::new(false); // zero loaded dirs
    let inodes = Arc::new(RwLock::new(table));
    let poll = tokio::spawn(VirtualFs::poll_remote_changes(
        hub.clone(),
        inodes.clone(),
        Default::default(),
        Default::default(),
        Some(Duration::from_secs(1)),
        1,
        false,
    ));
    tokio::task::yield_now().await;
    let startup_probes = hub.probe_revision_call_count();
    assert_eq!(startup_probes, 1, "one startup priming probe before the loop");

    // Idle rounds in the zero-loaded state: no probes.
    advance(1).await;
    advance(1).await;
    assert_eq!(hub.probe_revision_call_count(), startup_probes);

    // A directory loads → the next round fans out exactly once.
    inodes.write().unwrap().get_mut(ROOT_INODE).unwrap().children_loaded_at = Some(Instant::now());
    advance(1).await;
    assert_eq!(
        hub.probe_revision_call_count(),
        startup_probes + 1,
        "first active round probes once"
    );
    assert_eq!(
        hub.list_tree_call_count(),
        1,
        "first active round fans out once (last_revision was reset while idle)"
    );

    // Subsequent idle rounds at unchanged updatedAt: 1 probe, 0 listings.
    advance(1).await;
    assert_eq!(hub.probe_revision_call_count(), startup_probes + 2);
    assert_eq!(hub.list_tree_call_count(), 1, "checkpointed revision skips listings");
    advance(1).await;
    assert_eq!(hub.probe_revision_call_count(), startup_probes + 3);
    assert_eq!(hub.list_tree_call_count(), 1);
    poll.abort();
    assert!(poll.await.unwrap_err().is_cancelled());
}

/// Realistic-mount pin: `VirtualFs::new` preloads root unconditionally
/// (mod.rs:405-410), so `has_loaded_directory()` is true from the start and
/// probes continue every round exactly as before the gate was hoisted. This
/// test fails if the zero-loaded skip ever leaks into the preloaded path.
#[tokio::test(start_paused = true)]
async fn bucket_preloaded_root_probes_every_round() {
    use crate::test_mocks::MockHub;

    async fn advance(secs: u64) {
        tokio::time::advance(Duration::from_secs(secs)).await;
        tokio::task::yield_now().await;
    }

    let hub = MockHub::new(); // bucket mode
    hub.add_file("file.txt", 10, Some("h1"), None);
    let mut table = InodeTable::new(false);
    // Root preloaded from the start, as VirtualFs::new does for every mount.
    table.get_mut(ROOT_INODE).unwrap().children_loaded_at = Some(Instant::now());
    let inodes = Arc::new(RwLock::new(table));
    let poll = tokio::spawn(VirtualFs::poll_remote_changes(
        hub.clone(),
        inodes.clone(),
        Default::default(),
        Default::default(),
        Some(Duration::from_secs(1)),
        1,
        false,
    ));
    tokio::task::yield_now().await;
    let startup_probes = hub.probe_revision_call_count();
    assert_eq!(startup_probes, 1);

    // Every round probes, exactly as before the fix. The revision is
    // unchanged so no round fans out.
    for round in 1..=5 {
        advance(1).await;
        assert_eq!(
            hub.probe_revision_call_count(),
            startup_probes + round,
            "preloaded mount must keep probing every round (round {round})"
        );
    }
    assert_eq!(hub.list_tree_call_count(), 0, "unchanged revision → no fan-out");
    poll.abort();
    assert!(poll.await.unwrap_err().is_cancelled());
}
