#![cfg(target_os = "linux")]

use jwm_file_core::{Cancellation, DirectoryHandle, directory_usage};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[test]
#[ignore = "requires tests/directory-usage-mounts.sh and its private bind/tmpfs mounts"]
fn directory_usage_excludes_nested_bind_and_distinct_device_mounts() {
    let fixture = PathBuf::from(std::env::var_os("JWM_DIRECTORY_USAGE_MOUNT_FIXTURE").unwrap());
    assert_eq!(fixture.parent(), Some(Path::new("/tmp")));
    assert!(
        fixture
            .file_name()
            .unwrap()
            .as_encoded_bytes()
            .starts_with(b"jwm-directory-usage-mounts.")
    );
    let root = fixture.join("selected");
    let outside = fixture.join("outside");
    let bind = root.join("bind");
    let tmpfs = root.join("tmpfs");
    let root_metadata = fs::metadata(&root).unwrap();
    let outside_metadata = fs::metadata(&outside).unwrap();
    let bind_metadata = fs::metadata(&bind).unwrap();
    assert_eq!(
        (bind_metadata.dev(), bind_metadata.ino()),
        (outside_metadata.dev(), outside_metadata.ino())
    );
    assert_eq!(root_metadata.dev(), bind_metadata.dev());
    assert_ne!(root_metadata.dev(), fs::metadata(&tmpfs).unwrap().dev());

    fs::write(root.join("included"), b"own mount").unwrap();
    fs::write(outside.join("bind-witness"), b"outside bind payload").unwrap();
    fs::write(tmpfs.join("tmpfs-witness"), b"different filesystem payload").unwrap();
    let expected = DirectoryHandle::open(&root).unwrap().identity();
    let usage = directory_usage(&root, expected, &Cancellation::default()).unwrap();
    assert_eq!(usage.files, 1);
    assert_eq!(usage.logical_bytes, 9);
    assert_eq!(
        usage.directories, 0,
        "mount roots are excluded from counted descendants"
    );
    assert_eq!(usage.excluded_mounts, 2);
    assert_eq!(usage.skipped, 0);
    assert!(!usage.incomplete);
    assert_eq!(
        fs::read(outside.join("bind-witness")).unwrap(),
        b"outside bind payload"
    );
    assert_eq!(
        fs::read(tmpfs.join("tmpfs-witness")).unwrap(),
        b"different filesystem payload"
    );
    println!(
        "directory usage excluded a same-device bind mount and a distinct-device tmpfs without changing either payload"
    );
}
