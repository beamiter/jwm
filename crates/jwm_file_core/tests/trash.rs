#![cfg(target_os = "linux")]

use jwm_file_core::{Cancellation, FileKind, list_home_trash};
use std::{
    fs::{self, DirBuilder},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, PermissionsExt, symlink},
    },
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self::with_nonce(nonce)
    }

    fn with_nonce(nonce: u128) -> Self {
        // Parallel tests can observe the same clock tick.
        static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);
        let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "jwm-trash-test-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn populate(&self) {
        fs::create_dir(self.0.join("Trash")).unwrap();
        for part in ["files", "info"] {
            fs::create_dir(self.0.join("Trash").join(part)).unwrap();
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn parallel_fixtures_with_the_same_clock_tick_get_distinct_private_roots() {
    const COUNT: usize = 8;
    let ready = std::sync::Barrier::new(COUNT);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..COUNT)
            .map(|_| {
                scope.spawn(|| {
                    ready.wait();
                    Fixture::with_nonce(0)
                })
            })
            .collect();
        // Keep earlier roots alive until every other fixture has created its root.
        let fixtures: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        let roots: std::collections::HashSet<_> = fixtures.iter().map(|root| &root.0).collect();
        assert_eq!(roots.len(), COUNT);
        for root in roots {
            assert_eq!(
                fs::metadata(root).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    });
}

#[test]
fn same_path_and_second_remain_two_exact_trash_entries() {
    let data = Fixture::new();
    data.populate();
    let info = b"[Trash Info]\nPath=relative/test%25-%E6%B5%8B%E8%AF%95-%80.txt\nDeletionDate=2026-11-26T12:26:00\n";
    for (name, payload) in [("slot-A", b"old"), ("slot-B", b"new")] {
        fs::write(data.0.join("Trash/files").join(name), payload).unwrap();
        fs::write(
            data.0.join("Trash/info").join(format!("{name}.trashinfo")),
            info,
        )
        .unwrap();
    }
    let result = list_home_trash(&data.0, &Cancellation::default()).unwrap();
    assert_eq!(result.entries.len(), 2);
    assert_eq!(result.entries[0].name, "slot-A");
    assert_eq!(result.entries[1].name, "slot-B");
    assert_ne!(result.entries[0].file, result.entries[1].file);
    assert_eq!(result.entries[0].info, result.entries[1].info);
    let original = &result.entries[0].info.as_ref().unwrap().original;
    assert!(
        original
            .as_os_str()
            .as_bytes()
            .ends_with(b"relative/test%-\xe6\xb5\x8b\xe8\xaf\x95-\x80.txt")
    );
    assert!(!result.incomplete);
    assert_eq!(fs::read(data.0.join("Trash/files/slot-A")).unwrap(), b"old");
    assert_eq!(fs::read(data.0.join("Trash/files/slot-B")).unwrap(), b"new");
}

#[test]
fn lists_orphans_as_unknown_without_following_info_or_payload_links() {
    let data = Fixture::new();
    data.populate();
    let original = data.0.join("outside");
    fs::write(
        &original,
        b"[Trash Info]\nPath=/would-be-misread\nDeletionDate=2026-11-26T12:26:00",
    )
    .unwrap();
    symlink(&original, data.0.join("Trash/info/link.trashinfo")).unwrap();
    symlink(&original, data.0.join("Trash/files/link")).unwrap();
    fs::write(data.0.join("Trash/files/orphan"), b"retained").unwrap();

    let result = list_home_trash(&data.0, &Cancellation::default()).unwrap();
    assert_eq!(result.entries.len(), 2);
    assert_eq!(result.entries[0].name, "link");
    assert_eq!(result.entries[0].kind, FileKind::Symlink);
    assert!(result.entries[0].info.is_none());
    assert_eq!(result.entries[1].name, "orphan");
    assert!(result.entries[1].info.is_none());
}

#[test]
fn refuses_a_link_or_shared_writable_trash_directory_and_supports_cancellation() {
    let data = Fixture::new();
    let absent = list_home_trash(&data.0, &Cancellation::default()).unwrap();
    assert!(absent.entries.is_empty());
    fs::create_dir(data.0.join("external")).unwrap();
    symlink(data.0.join("external"), data.0.join("Trash")).unwrap();
    assert!(list_home_trash(&data.0, &Cancellation::default()).is_err());
    fs::remove_file(data.0.join("Trash")).unwrap();
    data.populate();
    fs::set_permissions(data.0.join("Trash/info"), fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        list_home_trash(&data.0, &Cancellation::default())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let cancel = Cancellation::default();
    cancel.cancel();
    assert_eq!(
        list_home_trash(&data.0, &cancel).unwrap_err().kind(),
        std::io::ErrorKind::Interrupted
    );
}

#[test]
fn trash_snapshot_bounds_enumeration_and_reports_incomplete_results() {
    let data = Fixture::new();
    data.populate();
    for index in 0..=jwm_file_core::HOME_TRASH_INSPECT_LIMIT {
        fs::File::create_new(data.0.join("Trash/files").join(format!("slot-{index:05}"))).unwrap();
    }
    let snapshot = list_home_trash(&data.0, &Cancellation::default()).unwrap();
    assert_eq!(
        snapshot.entries.len(),
        jwm_file_core::HOME_TRASH_INSPECT_LIMIT
    );
    assert!(snapshot.incomplete);
    assert!(snapshot.entries.iter().all(|row| row.info.is_none()));
}

#[test]
fn recovery_uses_exact_trash_slot_and_keeps_both_revisions_on_conflict_and_success() {
    use jwm_file_core::{CopyError, RecoverCopyError, recover_home_trash_copy};
    use std::ffi::OsStr;
    let data = Fixture::new();
    data.populate();
    fs::create_dir(data.0.join("working")).unwrap();
    let name = OsStr::from_bytes(b"doc-%-\x80");
    let target = data.0.join("working").join(name);
    let info = b"[Trash Info]\nPath=working/doc-%25-%80\nDeletionDate=2026-11-26T12:26:00";
    for (slot, bytes) in [("A", b"older"), ("B", b"newer")] {
        fs::write(data.0.join("Trash/files").join(slot), bytes).unwrap();
        fs::write(
            data.0.join("Trash/info").join(format!("{slot}.trashinfo")),
            info,
        )
        .unwrap();
    }
    let snapshot = list_home_trash(&data.0, &Cancellation::default()).unwrap();
    let selected = snapshot.entries.iter().find(|e| e.name == "B").unwrap();
    fs::write(&target, b"occupied").unwrap();
    assert!(matches!(
        recover_home_trash_copy(&data.0, selected, &Cancellation::default()),
        Err(RecoverCopyError::Copy(CopyError::DestinationExists))
    ));
    assert_eq!(fs::read(&target).unwrap(), b"occupied");
    assert_eq!(fs::read(data.0.join("Trash/files/A")).unwrap(), b"older");
    assert_eq!(fs::read(data.0.join("Trash/files/B")).unwrap(), b"newer");
    fs::remove_file(&target).unwrap();
    let receipt = recover_home_trash_copy(&data.0, selected, &Cancellation::default()).unwrap();
    assert_eq!(receipt.bytes, 5);
    assert_eq!(fs::read(&target).unwrap(), b"newer");
    assert_eq!(fs::read(data.0.join("Trash/files/A")).unwrap(), b"older");
    assert_eq!(fs::read(data.0.join("Trash/files/B")).unwrap(), b"newer");
    assert_eq!(
        fs::read(data.0.join("Trash/info/A.trashinfo")).unwrap(),
        info
    );
    assert_eq!(
        fs::read(data.0.join("Trash/info/B.trashinfo")).unwrap(),
        info
    );
}

#[test]
fn recovery_refuses_changed_slot_or_symlinked_destination_parent() {
    use jwm_file_core::{RecoverCopyError, recover_home_trash_copy};
    let data = Fixture::new();
    data.populate();
    fs::create_dir(data.0.join("outside")).unwrap();
    symlink(data.0.join("outside"), data.0.join("via-link")).unwrap();
    let source = data.0.join("Trash/files/slot");
    fs::write(&source, b"untouched").unwrap();
    fs::write(
        data.0.join("Trash/info/slot.trashinfo"),
        b"[Trash Info]\nPath=via-link/file\nDeletionDate=2026-11-26T12:26:00",
    )
    .unwrap();
    let snapshot = list_home_trash(&data.0, &Cancellation::default()).unwrap();
    let selected = &snapshot.entries[0];
    assert!(matches!(
        recover_home_trash_copy(&data.0, selected, &Cancellation::default()),
        Err(RecoverCopyError::Io(_))
    ));
    assert!(!data.0.join("outside/file").exists());
    fs::write(&source, b"replaced bytes").unwrap();
    assert!(matches!(
        recover_home_trash_copy(&data.0, selected, &Cancellation::default()),
        Err(RecoverCopyError::EntryChanged)
    ));
    assert!(!data.0.join("outside/file").exists());
}

#[test]
fn continuation_reaches_exact_unseen_entry_and_does_not_claim_global_sort() {
    use jwm_file_core::{HOME_TRASH_INSPECT_LIMIT, HomeTrashCursor};
    use std::collections::HashSet;
    fn needs_send<T: Send>() {}
    needs_send::<HomeTrashCursor>();

    let data = Fixture::new();
    data.populate();
    let names: Vec<_> = (0..=HOME_TRASH_INSPECT_LIMIT)
        .map(|n| format!("slot-{n:05}"))
        .collect();
    for name in &names {
        fs::File::create_new(data.0.join("Trash/files").join(name)).unwrap();
    }
    let cancel = Cancellation::default();
    let sample = list_home_trash(&data.0, &cancel).unwrap();
    let seen: HashSet<_> = sample
        .entries
        .iter()
        .map(|item| item.name.to_str().unwrap())
        .collect();
    let omitted = names
        .iter()
        .find(|name| !seen.contains(name.as_str()))
        .unwrap();
    // Pick the omitted record after observing this filesystem's order.
    fs::write(
        data.0
            .join("Trash/info")
            .join(format!("{omitted}.trashinfo")),
        b"[Trash Info]\nPath=/chosen-latest\nDeletionDate=2026-11-26T13:26:36",
    )
    .unwrap();
    let mut cursor = HomeTrashCursor::open(&data.0, &cancel).unwrap().unwrap();
    let page = cursor.next_page(&cancel).unwrap();
    assert!(page.incomplete);
    assert!(page.entries.iter().all(|e| e.name != omitted.as_str()));
    let last = cursor.next_page(&cancel).unwrap();
    assert!(!last.incomplete);
    assert_eq!(last.entries.len(), 1);
    assert_eq!(last.entries[0].name, omitted.as_str());
    assert_eq!(
        last.entries[0].info.as_ref().unwrap().original.to_str(),
        Some("/chosen-latest")
    );
}

#[test]
fn changed_or_cancelled_trash_walk_cannot_be_resumed() {
    use jwm_file_core::HomeTrashCursor;
    let data = Fixture::new();
    data.populate();
    let cancel = Cancellation::default();
    let mut cursor = HomeTrashCursor::open(&data.0, &cancel).unwrap().unwrap();
    fs::write(data.0.join("Trash/files/new"), b"other").unwrap();
    assert!(cursor.next_page(&cancel).is_err());
    assert!(cursor.next_page(&cancel).is_err());
    let mut cursor = HomeTrashCursor::open(&data.0, &cancel).unwrap().unwrap();
    let cancelled = Cancellation::default();
    cancelled.cancel();
    assert!(cursor.next_page(&cancelled).is_err());
    assert!(cursor.next_page(&cancel).is_err());
}

#[test]
fn directory_and_symlink_trash_restore_preserve_exact_items_without_following_links() {
    use jwm_file_core::{
        DirectoryHandle, FileIdentity, HomeTrashRestoreOutcome, HomeTrashRestorePlan,
        HomeTrashWriteOutcome, RegularMoveSource, trash_item_at_home, trash_regular_at_home,
    };
    use std::os::unix::fs::MetadataExt;
    let root = Fixture::new();
    let source = root.0.join("source");
    let data = root.0.join("data");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&data).unwrap();
    let outside = root.0.join("outside");
    fs::write(&outside, b"external target retained").unwrap();
    let directory_name = std::ffi::OsStr::from_bytes(b"directory-%\x80");
    let link_name = std::ffi::OsStr::from_bytes(b"link-%\x80");
    fs::create_dir(source.join(directory_name)).unwrap();
    fs::write(
        source.join(directory_name).join("payload"),
        b"nested payload",
    )
    .unwrap();
    symlink(&outside, source.join(directory_name).join("nested-link")).unwrap();
    symlink(&outside, source.join(link_name)).unwrap();
    let parent = DirectoryHandle::open(&source).unwrap();
    let cancel = Cancellation::default();
    for (name, kind) in [
        (directory_name, FileKind::Directory),
        (link_name, FileKind::Symlink),
    ] {
        let path = source.join(name);
        let original = fs::symlink_metadata(&path).unwrap();
        let selected = || RegularMoveSource {
            parent: &parent,
            displayed_parent: &source,
            name,
            identity: FileIdentity {
                device: original.dev(),
                inode: original.ino(),
            },
        };
        assert!(trash_regular_at_home(selected(), &data, "2026-11-30T16:00:00", &cancel).is_err());
        let HomeTrashWriteOutcome::Moved { storage_key } =
            trash_item_at_home(selected(), kind, &data, "2026-11-30T16:00:00", &cancel).unwrap()
        else {
            panic!("exact item must be verified after trashing")
        };
        assert!(fs::symlink_metadata(&path).is_err());
        let payload = data.join("Trash/files").join(&storage_key);
        let trashed = fs::symlink_metadata(&payload).unwrap();
        assert_eq!(
            (trashed.dev(), trashed.ino()),
            (original.dev(), original.ino())
        );
        let row = list_home_trash(&data, &cancel)
            .unwrap()
            .entries
            .into_iter()
            .find(|row| row.name == storage_key)
            .unwrap();
        assert_eq!(row.kind, kind);
        // A dangling destination is still a conflict for either item kind.
        symlink(root.0.join("absent"), &path).unwrap();
        assert_eq!(
            HomeTrashRestorePlan::prepare(&data, &row, &cancel)
                .err()
                .unwrap()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(
            HomeTrashRestorePlan::prepare(&data, &row, &cancel)
                .unwrap()
                .restore(&cancel)
                .unwrap(),
            HomeTrashRestoreOutcome::Restored
        );
        let restored = fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            (restored.dev(), restored.ino()),
            (original.dev(), original.ino())
        );
        assert!(fs::symlink_metadata(&payload).is_err());
        let mut sidecar = storage_key.clone();
        sidecar.push(".trashinfo");
        assert!(!data.join("Trash/info").join(sidecar).exists());
        assert_eq!(fs::read(&outside).unwrap(), b"external target retained");
        if kind == FileKind::Directory {
            assert_eq!(fs::read(path.join("payload")).unwrap(), b"nested payload");
            assert_eq!(fs::read_link(path.join("nested-link")).unwrap(), outside);
        } else {
            assert_eq!(fs::read_link(&path).unwrap(), outside);
        }
    }
}

#[test]
fn trash_cursor_invalidates_after_fast_payload_and_metadata_changes() {
    use jwm_file_core::HomeTrashCursor;
    let data = Fixture::new();
    data.populate();
    let cancel = Cancellation::default();
    for index in 0..32 {
        let mut cursor = HomeTrashCursor::open(&data.0, &cancel).unwrap().unwrap();
        cursor.next_page(&cancel).unwrap();
        fs::write(
            data.0.join("Trash/files").join(format!("new-{index}")),
            b"new",
        )
        .unwrap();
        assert!(cursor.next_page(&cancel).is_err());
        assert!(cursor.next_page(&cancel).is_err());
        let mut cursor = HomeTrashCursor::open(&data.0, &cancel).unwrap().unwrap();
        fs::write(
            data.0
                .join("Trash/info")
                .join(format!("new-{index}.trashinfo")),
            b"[Trash Info]\nPath=/before\nDeletionDate=2026-11-30T16:00:00\n",
        )
        .unwrap();
        assert!(cursor.next_page(&cancel).is_err());
        assert!(cursor.next_page(&cancel).is_err());
        let mut cursor = HomeTrashCursor::open(&data.0, &cancel).unwrap().unwrap();
        fs::write(
            data.0
                .join("Trash/info")
                .join(format!("new-{index}.trashinfo")),
            b"[Trash Info]\nPath=/edited\nDeletionDate=2026-11-30T16:00:00\n",
        )
        .unwrap();
        assert!(cursor.next_page(&cancel).is_err());
    }
}
