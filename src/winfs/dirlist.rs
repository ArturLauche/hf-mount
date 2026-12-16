//! Directory enumeration order and WinFsp marker handling.
//!
//! WinFsp enumerates a directory in pages. Each page after the first carries
//! a *marker*: the name of the last entry already returned, and the file
//! system must continue with the entries strictly after it in its own,
//! stable order. We present `.` and `..` first (non-root directories only),
//! then the remaining names sorted by Unicode code point.

/// Shell probes must use the current parent listing, never a separate
/// HEAD request. Only copy a matched name, not the whole directory.
#[cfg(any(windows, test))]
pub(crate) async fn listed_child(
    vfs: &crate::virtual_fs::VirtualFs,
    parent: u64,
    name: &str,
    exact: bool,
    case_fallback: bool,
) -> crate::virtual_fs::VirtualFsResult<Option<(u64, String)>> {
    use super::names;

    vfs.inspect_directory(parent, |table, dir| {
        if exact && let Some(hit) = table.lookup_child(parent, name) {
            return Some((hit.inode, name.to_string()));
        }
        if !case_fallback {
            return None;
        }
        // Validate only names that can match. A hidden symlink still
        // participates in ambiguity detection, as in the full listing.
        let mut matches = dir.children.iter().filter(|child| {
            names::eq_ignore_case(name, &child.name)
                && names::is_representable(&child.name)
                && table.get(child.ino).is_some()
        });
        let hit = matches.next()?;
        matches.next().is_none().then(|| (hit.ino, hit.name.to_string()))
    })
    .await
}

/// A sorted listing of one directory, captured when an enumeration starts.
#[derive(Debug, Clone)]
pub struct DirSnapshot<T> {
    entries: Vec<(String, T)>,
}

/// What a page starting after `marker` contains.
#[derive(Debug)]
pub struct Page<'a, T> {
    pub dot: bool,
    pub dot_dot: bool,
    pub entries: &'a [(String, T)],
}

impl<T> DirSnapshot<T> {
    /// Build a snapshot. Duplicate names keep their first occurrence.
    pub fn new(mut entries: Vec<(String, T)>) -> Self {
        entries.retain(|(name, _)| name != "." && name != "..");
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries.dedup_by(|a, b| a.0 == b.0);
        Self { entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(n, _)| n.as_str())
    }

    pub fn get(&self, name: &str) -> Option<&T> {
        self.entries
            .binary_search_by(|(n, _)| n.as_str().cmp(name))
            .ok()
            .map(|i| &self.entries[i].1)
    }

    /// Entries to return after `marker`. `with_dots` is false for the root
    /// directory, which has no `.`/`..` entries on Windows.
    pub fn page_after(&self, marker: Option<&str>, with_dots: bool) -> Page<'_, T> {
        match marker {
            None => Page {
                dot: with_dots,
                dot_dot: with_dots,
                entries: &self.entries,
            },
            Some(".") => Page {
                dot: false,
                dot_dot: with_dots,
                entries: &self.entries,
            },
            Some("..") => Page {
                dot: false,
                dot_dot: false,
                entries: &self.entries,
            },
            Some(marker) => {
                let start = self.entries.partition_point(|(n, _)| n.as_str() <= marker);
                Page {
                    dot: false,
                    dot_dot: false,
                    entries: &self.entries[start..],
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_lookup_preserves_exact_precedence_ambiguity_and_freshness() {
        use crate::test_mocks::{MockHub, MockXet, TestOpts, make_test_vfs};
        use crate::virtual_fs::inode::ROOT_INODE;
        use std::time::Duration;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let hub = MockHub::new();
        for path in ["Thumbs.db", "THUMBS.DB", "Ärger", "nul", "folder/item"] {
            hub.add_file(path, 5, None, None);
        }
        let opts = TestOpts {
            metadata_ttl: Duration::from_secs(3600),
            ..Default::default()
        };
        let vfs = make_test_vfs(hub.clone(), MockXet::new(), opts, &rt);
        rt.block_on(async {
            let lookup = |name, exact, fold| listed_child(&vfs, ROOT_INODE, name, exact, fold);
            let hit = lookup("Thumbs.db", true, true).await.unwrap().unwrap();
            assert_eq!(hit.1, "Thumbs.db");
            assert!(lookup("thumbs.DB", true, true).await.unwrap().is_none());
            assert!(lookup("ÄRGER", true, false).await.unwrap().is_none());
            assert_eq!(lookup("ÄRGER", false, true).await.unwrap().unwrap().1, "Ärger");
            assert!(lookup("NUL", false, true).await.unwrap().is_none());
            assert!(lookup("desktop.ini", true, false).await.unwrap().is_none());
            assert_eq!(hub.list_tree_call_count(), 1);
            assert_eq!(hub.head_file_call_count(), 0);
            let dir = lookup("folder", true, false).await.unwrap().unwrap().0;
            hub.fail_next_list_tree_with_status(429);
            assert_eq!(listed_child(&vfs, dir, "item", true, false).await, Err(libc::EAGAIN));
            assert!(listed_child(&vfs, dir, "item", true, false).await.unwrap().is_some());
            assert_eq!(listed_child(&vfs, hit.0, "x", true, false).await, Err(libc::ENOTDIR));
        });
        hub.remove_file("THUMBS.DB");
        let vfs = make_test_vfs(
            hub.clone(),
            MockXet::new(),
            TestOpts {
                metadata_ttl: Duration::ZERO,
                ..Default::default()
            },
            &rt,
        );
        hub.add_file("desktop.ini", 1, None, None);
        let fresh = rt
            .block_on(listed_child(&vfs, ROOT_INODE, "DESKTOP.INI", true, true))
            .unwrap();
        assert_eq!(fresh.unwrap().1, "desktop.ini");
        assert_eq!(hub.head_file_call_count(), 0);
    }

    fn snap(names: &[&str]) -> DirSnapshot<()> {
        DirSnapshot::new(names.iter().map(|n| (n.to_string(), ())).collect())
    }

    fn page_names<T>(page: &Page<'_, T>) -> Vec<String> {
        let mut out = Vec::new();
        if page.dot {
            out.push(".".to_string());
        }
        if page.dot_dot {
            out.push("..".to_string());
        }
        out.extend(page.entries.iter().map(|(n, _)| n.clone()));
        out
    }

    #[test]
    fn sorted_with_dots_first() {
        let s = snap(&["b", "!bang", "A", "a", ".hidden", "..", "."]);
        assert_eq!(
            page_names(&s.page_after(None, true)),
            vec![".", "..", "!bang", ".hidden", "A", "a", "b"]
        );
        assert_eq!(
            page_names(&s.page_after(None, false)),
            vec!["!bang", ".hidden", "A", "a", "b"]
        );
    }

    #[test]
    fn markers_continue_strictly_after() {
        let s = snap(&["a", "b", "c"]);
        assert_eq!(page_names(&s.page_after(Some("."), true)), vec!["..", "a", "b", "c"]);
        assert_eq!(page_names(&s.page_after(Some(".."), true)), vec!["a", "b", "c"]);
        assert_eq!(page_names(&s.page_after(Some("a"), true)), vec!["b", "c"]);
        assert_eq!(page_names(&s.page_after(Some("c"), true)), Vec::<String>::new());
        // A marker that was deleted in between still resumes at the right spot.
        assert_eq!(page_names(&s.page_after(Some("aa"), true)), vec!["b", "c"]);
    }

    #[test]
    fn paging_visits_every_entry_once() {
        let names: Vec<String> = (0..1000).map(|i| format!("file-{i:04}")).collect();
        let s = DirSnapshot::new(names.iter().map(|n| (n.clone(), ())).collect());
        let mut seen = Vec::new();
        let mut marker: Option<String> = None;
        loop {
            let page = s.page_after(marker.as_deref(), true);
            let mut batch = page_names(&page);
            batch.truncate(7); // simulate a small buffer
            if batch.is_empty() {
                break;
            }
            marker = batch.last().cloned();
            seen.extend(batch);
        }
        assert_eq!(seen.len(), 1002);
        assert_eq!(&seen[..2], &[".".to_string(), "..".to_string()]);
        assert_eq!(&seen[2..], names.as_slice());
    }

    #[test]
    fn lookup_and_dedup() {
        let s = DirSnapshot::new(vec![("x".to_string(), 1), ("y".to_string(), 2), ("x".to_string(), 3)]);
        assert_eq!(s.len(), 2);
        assert_eq!(s.get("y"), Some(&2));
        assert_eq!(s.get("z"), None);
    }
}
