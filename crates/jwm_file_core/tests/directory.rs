use jwm_file_core::{
    Cancellation, FileKind, FileProvider, ListError, ListOptions, LocalProvider, Location,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let dir = std::env::temp_dir().join(format!(
                "jwm-files-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create test directory: {e}"),
            }
        }
    }

    fn location(&self) -> Location {
        Location::Local(self.0.clone())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn lists_directories_first_and_keeps_unicode_paths_and_sizes() {
    let root = Fixture::new();
    fs::create_dir(root.0.join("项目")).unwrap();
    fs::write(root.0.join(".hidden"), b"secret").unwrap();
    fs::write(root.0.join("a.txt"), b"abc").unwrap();
    fs::write(root.0.join("备忘录🐕.md"), b"notes").unwrap();
    let snapshot = LocalProvider
        .list(
            &root.location(),
            ListOptions::default(),
            &Cancellation::default(),
        )
        .unwrap();
    assert_eq!(snapshot.location, root.location());
    assert_eq!(snapshot.skipped_entries, 0);
    assert_eq!(
        snapshot
            .entries
            .iter()
            .map(|e| e.name.to_str().unwrap())
            .collect::<Vec<_>>(),
        ["项目", "a.txt", "备忘录🐕.md"]
    );
    assert_eq!(snapshot.entries[0].kind, FileKind::Directory);
    assert_eq!(snapshot.entries[0].bytes, None);
    assert_eq!(snapshot.entries[1].bytes, Some(3));
    assert_eq!(
        snapshot.entries[2].location,
        Location::Local(root.0.join("备忘录🐕.md"))
    );

    let all = LocalProvider
        .list(
            &root.location(),
            ListOptions { show_hidden: true },
            &Cancellation::default(),
        )
        .unwrap();
    assert_eq!(all.entries[1].name, ".hidden");
}

#[cfg(unix)]
#[test]
fn keeps_symlinks_distinct_and_does_not_descend_into_cycles() {
    use std::os::unix::fs::symlink;
    let root = Fixture::new();
    fs::create_dir(root.0.join("dir")).unwrap();
    symlink(".", root.0.join("loop")).unwrap();
    symlink("not-present", root.0.join("broken")).unwrap();
    let snapshot = LocalProvider
        .list(
            &root.location(),
            ListOptions::default(),
            &Cancellation::default(),
        )
        .unwrap();
    assert_eq!(snapshot.entries.len(), 3);
    assert_eq!(snapshot.entries[0].kind, FileKind::Directory);
    for entry in &snapshot.entries[1..] {
        assert_eq!(entry.kind, FileKind::Symlink);
        assert_ne!(entry.identity, snapshot.entries[0].identity);
    }
}

#[cfg(unix)]
#[test]
fn preserves_non_utf8_names_and_hard_link_identity_without_collapsing_rows() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let root = Fixture::new();
    let bad = OsString::from_vec(vec![b'a', 0xff]);
    fs::write(root.0.join(&bad), b"x").unwrap();
    fs::hard_link(root.0.join(&bad), root.0.join("alias")).unwrap();
    let snapshot = LocalProvider
        .list(
            &root.location(),
            ListOptions::default(),
            &Cancellation::default(),
        )
        .unwrap();
    assert_eq!(snapshot.entries.len(), 2);
    assert!(snapshot.entries.iter().any(|e| e.name == bad));
    assert!(snapshot.entries[0].identity.is_some());
    assert_eq!(snapshot.entries[0].identity, snapshot.entries[1].identity);
    assert_ne!(snapshot.entries[0].location, snapshot.entries[1].location);
}

#[test]
fn distinguishes_cancellation_from_an_os_error() {
    let root = Fixture::new();
    let missing = Location::Local(root.0.join("missing"));
    let cancellation = Cancellation::default();
    cancellation.clone().cancel();
    assert!(matches!(
        LocalProvider.list(&missing, ListOptions::default(), &cancellation),
        Err(ListError::Cancelled)
    ));
    let result = LocalProvider.list(&missing, ListOptions::default(), &Cancellation::default());
    assert!(
        matches!(result, Err(ListError::ReadDirectory { source, .. }) if source.kind() == std::io::ErrorKind::NotFound)
    );
}

#[test]
fn a_large_directory_does_not_silently_truncate_entries() {
    let root = Fixture::new();
    for n in 0..10_000 {
        fs::File::create(root.0.join(format!("entry-{n:05}"))).unwrap();
    }
    let snapshot = LocalProvider
        .list(
            &root.location(),
            ListOptions::default(),
            &Cancellation::default(),
        )
        .unwrap();
    assert_eq!(snapshot.entries.len(), 10_000);
    assert_eq!(snapshot.skipped_entries, 0);
    assert_eq!(snapshot.entries[0].name, "entry-00000");
    assert_eq!(snapshot.entries[9_999].name, "entry-09999");
}

#[cfg(target_os = "linux")]
#[test]
fn indexed_scan_keeps_the_original_route_as_well_as_parent_and_item_identity() {
    use jwm_file_core::{DirectoryHandle, IndexedLocation, ScanWorker};
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    let root = Fixture::new();
    let branch = root.0.join("branch");
    fs::create_dir(&branch).unwrap();
    fs::write(branch.join("match"), b"original").unwrap();
    let listing = LocalProvider
        .list(
            &Location::Local(branch.clone()),
            ListOptions::default(),
            &Cancellation::default(),
        )
        .unwrap();
    let observation = IndexedLocation {
        root: root.0.clone(),
        root_identity: DirectoryHandle::open(&root.0).unwrap().identity(),
        relative: "branch/match".into(),
        parent: listing.local_parent.unwrap().identity(),
        item: listing.entries[0].identity.unwrap(),
    };
    let (notify, ready) = mpsc::channel();
    let worker = ScanWorker::start_notifying(LocalProvider, move || {
        let _ = notify.send(());
    })
    .unwrap();
    let scan = || {
        let id = worker.submit_indexed(observation.clone(), ListOptions::default());
        loop {
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            if let Some(reply) = worker.take_reply() {
                assert_eq!(reply.id, id);
                return reply.result;
            }
        }
    };
    let snapshot = scan().unwrap();
    assert!(observation.matches(snapshot.local_parent.as_deref(), &snapshot.entries[0]));
    // Same objects remain reachable by name, but the original route has changed.
    let relocated = root.0.join("moved");
    fs::rename(&branch, &relocated).unwrap();
    symlink(&relocated, &branch).unwrap();
    assert!(scan().is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn progressive_prefix_matches_full_native_order_and_tail_counts_races() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let root = Fixture::new();
    // Created last, but this native directory and the invalid-UTF8 name both
    // sort in the prefix. A dangling link keeps its own identity.
    for n in (0..1100).rev() {
        fs::File::create(root.0.join(format!("m{n:04}"))).unwrap();
    }
    fs::create_dir(root.0.join("z-dir")).unwrap();
    fs::write(root.0.join(OsStr::from_bytes(b"a\xff")), b"raw").unwrap();
    fs::hard_link(
        root.0.join(OsStr::from_bytes(b"a\xff")),
        root.0.join("alias"),
    )
    .unwrap();
    fs::write(root.0.join(".hidden"), b"hidden").unwrap();
    symlink("missing-target", root.0.join("b-link")).unwrap();
    let reference = LocalProvider
        .list(
            &root.location(),
            ListOptions::default(),
            &Cancellation::default(),
        )
        .unwrap();
    let mut published = None;
    let changed = root.0.join("m1099");
    let absent = root.0.join("m1098");
    let final_snapshot = LocalProvider
        .list_with_preview(
            &root.location(),
            ListOptions::default(),
            &Cancellation::default(),
            &mut |prefix| {
                assert!(published.is_none());
                assert_eq!(prefix.len(), 64);
                assert_eq!(prefix, reference.entries[..64]);
                published = Some(prefix);
                fs::remove_file(&changed).unwrap();
                fs::create_dir(&changed).unwrap();
                fs::remove_file(&absent).unwrap();
            },
        )
        .unwrap();
    assert_eq!(published.unwrap(), final_snapshot.entries[..64]);
    // DT_UNKNOWN filesystems need to observe entries while classifying. Those
    // snapshots already observed these two names; d_type filesystems see the
    // replacement and removal while hydrating the tail.
    assert!(final_snapshot.skipped_entries <= 2);
    let expected: Vec<_> = reference
        .entries
        .into_iter()
        .filter(|entry| {
            final_snapshot
                .entries
                .binary_search_by(|candidate| {
                    (candidate.kind != FileKind::Directory, &candidate.name)
                        .cmp(&(entry.kind != FileKind::Directory, &entry.name))
                })
                .is_ok()
        })
        .collect();
    assert_eq!(final_snapshot.entries, expected);
    assert_eq!(
        final_snapshot.entries.len() + final_snapshot.skipped_entries,
        1104
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cancelling_from_sorted_prefix_stops_tail_publication() {
    let root = Fixture::new();
    for n in 0..600 {
        fs::File::create(root.0.join(n.to_string())).unwrap();
    }
    let cancel = Cancellation::default();
    let mut prefixes = 0;
    let result = LocalProvider.list_with_preview(
        &root.location(),
        ListOptions::default(),
        &cancel,
        &mut |_| {
            prefixes += 1;
            cancel.cancel();
        },
    );
    assert!(matches!(result, Err(ListError::Cancelled)));
    assert_eq!(prefixes, 1);
}

#[cfg(target_os = "linux")]
#[test]
fn replaces_displayed_parent_between_prefix_and_completion() {
    let root = Fixture::new();
    let displayed = root.0.join("displayed");
    fs::create_dir(&displayed).unwrap();
    for n in 0..600 {
        fs::File::create(displayed.join(n.to_string())).unwrap();
    }
    let mut prefixes = 0;
    let result = LocalProvider.list_with_preview(
        &Location::Local(displayed.clone()),
        ListOptions::default(),
        &Cancellation::default(),
        &mut |_| {
            prefixes += 1;
            fs::rename(&displayed, root.0.join("relocated")).unwrap();
            fs::create_dir(&displayed).unwrap();
        },
    );
    assert_eq!(prefixes, 1);
    assert!(matches!(result, Err(ListError::ReadDirectory {path, ..}) if path == displayed));
}
