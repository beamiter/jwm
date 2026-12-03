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

#[cfg(target_os = "linux")]
#[test]
fn held_transfer_item_cannot_rebind_to_a_recreated_name() {
    use jwm_file_core::{DirectoryHandle, FileIdentity};
    use std::{
        ffi::OsStr,
        os::unix::fs::{MetadataExt, symlink},
    };

    let fixture = Fixture::new();
    let name = OsStr::new("source");
    let shown = fixture.0.join(name);
    let parent = DirectoryHandle::open(&fixture.0).unwrap();
    fs::write(&shown, b"original").unwrap();
    let metadata = fs::metadata(&shown).unwrap();
    let expected = FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let pinned = fs::File::from(
        parent
            .pin_listed_item(&fixture.0, name, expected, FileKind::Regular)
            .unwrap(),
    );
    fs::remove_file(&shown).unwrap();
    fs::write(&shown, b"replacement").unwrap();
    assert_eq!(pinned.metadata().unwrap().ino(), expected.inode);
    assert_ne!(fs::metadata(&shown).unwrap().ino(), expected.inode);
    assert!(
        parent
            .pin_listed_item(&fixture.0, name, expected, FileKind::Regular)
            .is_err()
    );

    let link = fixture.0.join("alias");
    symlink(&shown, &link).unwrap();
    let metadata = fs::symlink_metadata(&link).unwrap();
    let identity = FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let pinned = fs::File::from(
        parent
            .pin_listed_item(&fixture.0, OsStr::new("alias"), identity, FileKind::Symlink)
            .unwrap(),
    );
    assert!(pinned.metadata().unwrap().is_symlink());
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
        kind: FileKind::Regular,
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
fn indexed_directory_scan_selects_the_exact_native_entry_and_checks_its_kind() {
    use jwm_file_core::{DirectoryHandle, IndexedLocation, ScanWorker};
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    use std::{ffi::OsStr, sync::mpsc, time::Duration};

    let root = Fixture::new();
    let branch = root.0.join("branch");
    fs::create_dir(&branch).unwrap();
    let raw = OsStr::from_bytes(b"directory-\x80");
    fs::create_dir(branch.join(raw)).unwrap();
    fs::create_dir(branch.join("directory-�")).unwrap();
    let listing = LocalProvider
        .list(
            &Location::Local(branch.clone()),
            ListOptions::default(),
            &Cancellation::default(),
        )
        .unwrap();
    let item = listing
        .entries
        .iter()
        .find(|entry| entry.name == raw)
        .unwrap()
        .identity
        .unwrap();
    let observation = IndexedLocation {
        root: root.0.clone(),
        root_identity: DirectoryHandle::open(&root.0).unwrap().identity(),
        relative: PathBuf::from("branch").join(raw),
        parent: listing.local_parent.unwrap().identity(),
        item,
        kind: FileKind::Directory,
    };
    let (notify, ready) = mpsc::channel();
    let worker = ScanWorker::start_notifying(LocalProvider, move || {
        let _ = notify.send(());
    })
    .unwrap();
    let scan = |observation: &IndexedLocation| {
        let id = worker.submit_indexed(observation.clone(), ListOptions::default());
        loop {
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            if let Some(reply) = worker.take_reply() {
                assert_eq!(reply.id, id);
                return reply.result;
            }
        }
    };
    let snapshot = scan(&observation).unwrap();
    let selected = snapshot
        .entries
        .iter()
        .filter(|entry| observation.matches(snapshot.local_parent.as_deref(), entry))
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].name, raw);
    assert_eq!(selected[0].kind, FileKind::Directory);
    let mut wrong_kind = observation.clone();
    wrong_kind.kind = FileKind::Regular;
    assert!(!wrong_kind.matches(snapshot.local_parent.as_deref(), selected[0]));
    assert!(scan(&wrong_kind).is_err());
    fs::rename(branch.join(raw), branch.join("retained")).unwrap();
    symlink(branch.join("retained"), branch.join(raw)).unwrap();
    assert!(scan(&observation).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn observed_directory_scan_keeps_native_identity_and_only_accepts_aliases_to_that_directory() {
    use jwm_file_core::{DirectoryHandle, DirectoryOrder, ObservedDirectory, ScanWorker};
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    use std::{ffi::OsStr, sync::mpsc, time::Duration};

    let fixture = Fixture::new();
    let path = fixture.0.join(OsStr::from_bytes(b"directory-%\x80"));
    fs::create_dir(&path).unwrap();
    for item in 0..600 {
        fs::write(path.join(format!("item-{item:03}")), vec![b'd'; item]).unwrap();
    }
    fs::create_dir(path.join("child-directory")).unwrap();
    symlink("missing", path.join("child-link")).unwrap();
    let held = DirectoryHandle::open(&path).unwrap();
    let observed = ObservedDirectory::capture(path.clone(), &held);
    let alias = fixture.0.join(OsStr::from_bytes(b"alias-\x81"));
    symlink(&path, &alias).unwrap();
    let observed_alias = ObservedDirectory::capture(alias.clone(), &held);
    let (notify, ready) = mpsc::channel();
    let worker = ScanWorker::start_progressive_notifying(LocalProvider, move || {
        let _ = notify.send(());
    })
    .unwrap();
    let scan = |observed: &ObservedDirectory, order| {
        let id = worker.submit_observed_ordered(observed.clone(), ListOptions::default(), order);
        loop {
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                worker.take_preview().is_none(),
                "an observed route publishes only its checked final listing"
            );
            if let Some(reply) = worker.take_reply() {
                assert_eq!(reply.id, id);
                return reply.result;
            }
        }
    };
    let snapshot = scan(&observed, DirectoryOrder::NameAscending).unwrap();
    assert_eq!(snapshot.location, Location::Local(path.clone()));
    assert_eq!(snapshot.local_parent.unwrap().identity(), held.identity());
    assert_eq!(snapshot.entries.len(), 602);
    assert!(
        snapshot
            .entries
            .iter()
            .any(|entry| entry.kind == FileKind::Regular)
    );
    assert!(
        snapshot
            .entries
            .iter()
            .any(|entry| entry.kind == FileKind::Directory)
    );
    assert!(
        snapshot
            .entries
            .iter()
            .any(|entry| entry.kind == FileKind::Symlink)
    );
    let alias_snapshot = scan(&observed_alias, DirectoryOrder::SizeDescending).unwrap();
    assert_eq!(
        alias_snapshot.local_parent.unwrap().identity(),
        held.identity()
    );
    assert_eq!(
        alias_snapshot
            .entries
            .iter()
            .find(|entry| entry.kind == FileKind::Regular)
            .unwrap()
            .name,
        OsStr::new("item-599")
    );

    // Retain the actual directory handle while replacing the route, so the
    // old inode cannot be recycled into a false match during this regression.
    let retained = fixture.0.join("retained-directory");
    fs::rename(&path, &retained).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("replacement-only"), b"different directory").unwrap();
    assert_ne!(
        DirectoryHandle::open(&path).unwrap().identity(),
        held.identity()
    );
    assert!(scan(&observed, DirectoryOrder::NameAscending).is_err());
    assert!(scan(&observed_alias, DirectoryOrder::SizeDescending).is_err());
    fs::remove_file(&alias).unwrap();
    symlink(&retained, &alias).unwrap();
    let accepted = scan(&observed_alias, DirectoryOrder::ModifiedDescending).unwrap();
    assert_eq!(accepted.entries.len(), 602);
    assert_eq!(accepted.local_parent.unwrap().identity(), held.identity());
    assert_eq!(
        fs::read(path.join("replacement-only")).unwrap(),
        b"different directory"
    );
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
fn observed_prefix_requires_its_original_regular_file_and_parent() {
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    let root = Fixture::new();
    let directory = root.0.join("directory");
    fs::create_dir(&directory).unwrap();
    let name = OsStr::from_bytes(b"a\xff.txt");
    let file = directory.join(name);
    fs::write(&file, b"file shown in the prefix").unwrap();
    symlink(name, directory.join("link.txt")).unwrap();
    for index in 0..512 {
        fs::File::create(directory.join(format!("m{index:04}"))).unwrap();
    }
    let cancel = Cancellation::default();
    let mut published = None;
    let snapshot = LocalProvider
        .list_with_observed_preview(
            &Location::Local(directory.clone()),
            ListOptions::default(),
            &cancel,
            &mut |mut entries, observed| {
                assert!(published.is_none());
                let observed = observed.unwrap();
                let entry = entries.remove(0);
                assert_eq!(entry.name, name);
                observed.validate_regular_entry(&entry, &cancel).unwrap();
                assert!(
                    observed
                        .validate_regular_entry(&entries[0], &cancel)
                        .is_err()
                );
                published = Some((observed, entry));
            },
        )
        .unwrap();
    let (observed, entry) = published.unwrap();
    assert_eq!(
        observed.identity,
        snapshot.local_parent.as_ref().unwrap().identity()
    );

    let relocated = root.0.join("relocated");
    fs::rename(&directory, &relocated).unwrap();
    fs::create_dir(&directory).unwrap();
    fs::hard_link(relocated.join(name), &file).unwrap();
    assert!(observed.validate_regular_entry(&entry, &cancel).is_err());
    fs::remove_file(&file).unwrap();
    fs::remove_dir(&directory).unwrap();
    fs::rename(&relocated, &directory).unwrap();
    observed.validate_regular_entry(&entry, &cancel).unwrap();

    fs::write(&file, b"edited").unwrap();
    assert!(observed.validate_regular_entry(&entry, &cancel).is_err());

    let replaced = root.0.join("replaced");
    fs::rename(&file, &replaced).unwrap();
    fs::write(&file, b"file shown in the prefix").unwrap();
    fs::File::open(&file)
        .unwrap()
        .set_modified(entry.modified.unwrap())
        .unwrap();
    assert!(observed.validate_regular_entry(&entry, &cancel).is_err());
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
