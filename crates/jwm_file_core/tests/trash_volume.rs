#![cfg(target_os = "linux")]

use jwm_file_core::{
    Cancellation, CopyError, DirectoryHandle, FileKind, HomeTrashCursor, HomeTrashRestoreOutcome,
    HomeTrashRestorePlan, HomeTrashWriteOutcome, RecoverCopyError, RegularMoveSource,
    TrashLocation, list_trash_at, recover_trash_copy_at, trash_item_at,
};
use std::{
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

struct PrivateDirectory(PathBuf);

impl PrivateDirectory {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("jwm-trash-volume-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn identity(path: &Path) -> jwm_file_core::FileIdentity {
    let stat = fs::symlink_metadata(path).unwrap();
    jwm_file_core::FileIdentity {
        device: stat.dev(),
        inode: stat.ino(),
    }
}

#[test]
fn listed_rows_cannot_be_rebound_to_another_trash_with_the_same_payload_inode() {
    let fixture = PrivateDirectory::new();
    for home in ["first", "second"] {
        fs::create_dir_all(fixture.0.join(home).join("Trash/files")).unwrap();
        fs::create_dir(fixture.0.join(home).join("Trash/info")).unwrap();
    }
    let original = fixture.0.join("destination");
    let info = format!(
        "[Trash Info]\nPath={}\nDeletionDate=2026-11-30T12:00:00\n",
        original.display()
    );
    let first = TrashLocation::home(&fixture.0.join("first")).unwrap();
    let second = TrashLocation::home(&fixture.0.join("second")).unwrap();
    fs::write(first.root().join("files/shared"), b"exact bytes").unwrap();
    fs::hard_link(
        first.root().join("files/shared"),
        second.root().join("files/shared"),
    )
    .unwrap();
    for location in [&first, &second] {
        fs::write(location.root().join("info/shared.trashinfo"), &info).unwrap();
    }
    let cancel = Cancellation::default();
    let row = list_trash_at(&first, &cancel)
        .unwrap()
        .entries
        .pop()
        .unwrap();
    assert!(matches!(
        recover_trash_copy_at(&second, &row, &cancel),
        Err(RecoverCopyError::EntryChanged)
    ));
    assert!(HomeTrashRestorePlan::prepare_at(&second, &row, &cancel).is_err());
    assert!(!original.exists());
    for location in [&first, &second] {
        assert_eq!(
            fs::read(location.root().join("files/shared")).unwrap(),
            b"exact bytes"
        );
    }
}

#[test]
#[ignore = "requires a dedicated empty disposable mounted volume in JWM_FILE_TRASH_VOLUME_ROOT"]
fn volume_trash_roundtrip_listing_copy_restore_and_stale_scope() {
    let mount = PathBuf::from(std::env::var_os("JWM_FILE_TRASH_VOLUME_ROOT").unwrap());
    assert!(mount.is_absolute());
    assert_eq!(
        fs::read_dir(&mount).unwrap().count(),
        0,
        "use a fresh disposable mount"
    );
    let fixture = PrivateDirectory::new();
    let data = fixture.0.join("data");
    fs::create_dir(&data).unwrap();
    let working = mount.join("working");
    fs::DirBuilder::new().mode(0o700).create(&working).unwrap();
    let held = DirectoryHandle::open(&working).unwrap();
    let cancel = Cancellation::default();
    let location = TrashLocation::resolve_for_directory(&data, &working, &held, &cancel).unwrap();
    assert!(!location.is_home());
    assert_eq!(location.volume_root(), Some(mount.as_path()));
    assert!(!location.root().exists());
    assert!(
        list_trash_at(&location, &cancel)
            .unwrap()
            .entries
            .is_empty()
    );
    assert!(
        !location.root().exists(),
        "inspection must not initialize Trash"
    );

    let raw = OsStr::from_bytes(b"raw space%\x80");
    let file = working.join(raw);
    fs::write(&file, b"first revision").unwrap();
    let original_file = identity(&file);
    let outcome = trash_item_at(
        &location,
        RegularMoveSource {
            parent: &held,
            displayed_parent: &working,
            name: raw,
            identity: original_file,
        },
        FileKind::Regular,
        "2026-11-30T12:00:00",
        &cancel,
    )
    .unwrap();
    let key = match outcome {
        HomeTrashWriteOutcome::Moved { storage_key } => storage_key,
        other => panic!("expected verified move, got {other:?}"),
    };
    assert!(!file.exists());
    let mut sidecar = key.clone();
    sidecar.push(".trashinfo");
    let bytes = fs::read(location.root().join("info").join(&sidecar)).unwrap();
    assert!(bytes.starts_with(b"[Trash Info]\nPath=working/raw%20space%25%80\n"));
    let row = list_trash_at(&location, &cancel)
        .unwrap()
        .entries
        .pop()
        .unwrap();
    assert_eq!(row.info.as_ref().unwrap().original, file);
    fs::write(&file, b"occupied").unwrap();
    assert!(matches!(
        recover_trash_copy_at(&location, &row, &cancel),
        Err(RecoverCopyError::Copy(CopyError::DestinationExists))
    ));
    assert!(HomeTrashRestorePlan::prepare_at(&location, &row, &cancel).is_err());
    fs::remove_file(&file).unwrap();
    recover_trash_copy_at(&location, &row, &cancel).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"first revision");
    assert_eq!(
        fs::read(location.root().join("files").join(&key)).unwrap(),
        b"first revision"
    );
    fs::remove_file(&file).unwrap();
    assert_eq!(
        HomeTrashRestorePlan::prepare_at(&location, &row, &cancel)
            .unwrap()
            .restore(&cancel)
            .unwrap(),
        HomeTrashRestoreOutcome::Restored
    );
    assert_eq!(identity(&file), original_file);
    assert!(!location.root().join("info").join(&sidecar).exists());

    for kind in [FileKind::Directory, FileKind::Symlink] {
        let name = if kind == FileKind::Directory {
            "folder"
        } else {
            "link"
        };
        let path = working.join(name);
        if kind == FileKind::Directory {
            fs::create_dir(&path).unwrap();
            fs::write(path.join("payload"), b"nested").unwrap();
        } else {
            symlink(OsStr::from_bytes(b"raw space%\x80"), &path).unwrap();
        }
        let before = identity(&path);
        trash_item_at(
            &location,
            RegularMoveSource {
                parent: &held,
                displayed_parent: &working,
                name: OsStr::new(name),
                identity: before,
            },
            kind,
            "2026-11-30T12:00:01",
            &cancel,
        )
        .unwrap();
        let row = list_trash_at(&location, &cancel)
            .unwrap()
            .entries
            .pop()
            .unwrap();
        assert_eq!(row.kind, kind);
        HomeTrashRestorePlan::prepare_at(&location, &row, &cancel)
            .unwrap()
            .restore(&cancel)
            .unwrap();
        assert_eq!(identity(&path), before);
    }
    // Two supported user Trash roots can contain the same key and payload inode.
    // The row witness still identifies only the root that was listed.
    let shared = mount.join(".Trash");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
    let shared_user = shared.join(rustix::process::geteuid().as_raw().to_string());
    fs::create_dir(&shared_user).unwrap();
    for part in ["files", "info"] {
        fs::create_dir(shared_user.join(part)).unwrap();
    }
    let locations =
        TrashLocation::available_for_directory(&data, &working, &held, &cancel).unwrap();
    let other = locations
        .iter()
        .find(|entry| entry.root() == shared_user)
        .unwrap();
    fs::hard_link(&file, location.root().join("files/reused-key")).unwrap();
    fs::hard_link(&file, other.root().join("files/reused-key")).unwrap();
    let metadata =
        b"[Trash Info]\nPath=working/raw%20space%25%80\nDeletionDate=2026-11-30T12:00:00\n";
    for root in [location.root(), other.root()] {
        fs::write(root.join("info/reused-key.trashinfo"), metadata).unwrap();
    }
    let selected = list_trash_at(&location, &cancel)
        .unwrap()
        .entries
        .pop()
        .unwrap();
    assert!(matches!(
        recover_trash_copy_at(other, &selected, &cancel),
        Err(RecoverCopyError::EntryChanged)
    ));
    assert!(HomeTrashRestorePlan::prepare_at(other, &selected, &cancel).is_err());
    for root in [location.root(), other.root()] {
        fs::remove_file(root.join("files/reused-key")).unwrap();
        fs::remove_file(root.join("info/reused-key.trashinfo")).unwrap();
    }
    fs::remove_dir_all(&shared).unwrap();

    for (name, path) in [("escape", "../outside"), ("foreign", "/tmp/outside")] {
        fs::write(location.root().join("files").join(name), b"retained").unwrap();
        fs::write(
            location
                .root()
                .join("info")
                .join(format!("{name}.trashinfo")),
            format!("[Trash Info]\nPath={path}\nDeletionDate=2026-11-30T12:00:00\n"),
        )
        .unwrap();
    }
    let invalid = list_trash_at(&location, &cancel).unwrap();
    assert_eq!(invalid.entries.len(), 2);
    for row in &invalid.entries {
        assert!(row.info.is_none());
        assert!(HomeTrashRestorePlan::prepare_at(&location, row, &cancel).is_err());
        assert!(matches!(
            recover_trash_copy_at(&location, row, &cancel),
            Err(RecoverCopyError::NoOriginal)
        ));
    }
    let mut cursor = HomeTrashCursor::open_at(&location, &cancel)
        .unwrap()
        .unwrap();
    let saved = mount.join("saved-trash");
    fs::rename(location.root(), &saved).unwrap();
    fs::create_dir(location.root()).unwrap();
    for child in ["files", "info"] {
        fs::create_dir(location.root().join(child)).unwrap();
    }
    assert!(cursor.next_page(&cancel).is_err());
    fs::remove_dir_all(location.root()).unwrap();
    fs::rename(saved, location.root()).unwrap();
    fs::set_permissions(location.root(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(location.root()).unwrap();
    fs::remove_dir_all(&working).unwrap();
}

#[test]
#[ignore = "requires a dedicated disposable FAT volume in JWM_FILE_PORTABLE_DESTINATION"]
fn portable_volume_trash_moves_lists_and_restores_exact_unicode_name() {
    let mount = PathBuf::from(std::env::var_os("JWM_FILE_PORTABLE_DESTINATION").unwrap());
    assert!(mount.is_absolute());
    let fixture = PrivateDirectory::new();
    let data = fixture.0.join("data");
    fs::create_dir(&data).unwrap();
    let working = mount.join("jwm-trash-portable-working");
    fs::create_dir(&working).unwrap();
    let held = DirectoryHandle::open(&working).unwrap();
    let cancel = Cancellation::default();
    let location = TrashLocation::resolve_for_directory(&data, &working, &held, &cancel).unwrap();
    assert!(!location.is_home());
    assert_eq!(location.volume_root(), Some(mount.as_path()));
    assert_eq!(
        location.root(),
        mount.join(format!(".Trash-{}", rustix::process::geteuid().as_raw()))
    );
    assert!(
        !location.root().exists(),
        "use a fresh disposable filesystem image"
    );
    let name = OsStr::new("合同 space % 文件.txt");
    let source = working.join(name);
    fs::write(&source, b"portable Trash payload").unwrap();
    let original = identity(&source);
    let outcome = trash_item_at(
        &location,
        RegularMoveSource {
            parent: &held,
            displayed_parent: &working,
            name,
            identity: original,
        },
        FileKind::Regular,
        "2026-11-30T12:00:00",
        &cancel,
    )
    .unwrap();
    assert!(matches!(outcome, HomeTrashWriteOutcome::Moved { .. }));
    assert!(!source.exists());
    let mut cursor = HomeTrashCursor::open_at(&location, &cancel)
        .unwrap()
        .unwrap();
    let page = cursor.next_page(&cancel).unwrap();
    assert_eq!(page.entries.len(), 1);
    let row = &page.entries[0];
    assert_eq!(row.info.as_ref().unwrap().original, source);
    let mut sidecar = row.name.clone();
    sidecar.push(".trashinfo");
    let metadata = fs::read(location.root().join("info").join(&sidecar)).unwrap();
    assert!(metadata.starts_with(b"[Trash Info]\nPath=jwm-trash-portable-working/"));
    assert!(
        metadata
            .windows(b"%20%25%20".len())
            .any(|bytes| bytes == b"%20%25%20")
    );
    fs::write(&source, b"keep same-name original").unwrap();
    assert!(HomeTrashRestorePlan::prepare_at(&location, row, &cancel).is_err());
    assert_eq!(fs::read(&source).unwrap(), b"keep same-name original");
    fs::remove_file(&source).unwrap();
    assert_eq!(
        HomeTrashRestorePlan::prepare_at(&location, row, &cancel)
            .unwrap()
            .restore(&cancel)
            .unwrap(),
        HomeTrashRestoreOutcome::Restored
    );
    assert_eq!(fs::read(&source).unwrap(), b"portable Trash payload");
    assert!(!location.root().join("files").join(&row.name).exists());
    assert!(!location.root().join("info").join(&sidecar).exists());
    drop(cursor);
    fs::remove_dir_all(location.root()).unwrap();
    fs::remove_dir_all(&working).unwrap();
}
