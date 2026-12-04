use crate::{markdown, store::export_notebook};
use jwm_file_core::Cancellation;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions},
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const DOCUMENT: &str = "dddddddddddddddddddddddddddddddd";
const BLOCK: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!(
            "jwm-notebook-export-test-{}",
            markdown::new_id().unwrap()
        ));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, relative: &Path, bytes: &[u8]) {
    let path = root.join(relative);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap())
        .unwrap();
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, directory: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let directory_meta = fs::symlink_metadata(directory).unwrap();
        assert!(directory_meta.is_dir());
        assert_eq!(directory_meta.mode() & 0o077, 0);
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                visit(root, &path, files);
            } else {
                assert!(kind.is_file(), "unexpected file type at {path:?}");
                assert_eq!(entry.metadata().unwrap().mode() & 0o077, 0);
                files.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, root, &mut result);
    result
}

fn entries(directory: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    entries
}

fn backup(relative: &Path) -> PathBuf {
    let mut name = relative.as_os_str().to_os_string();
    name.push("~");
    PathBuf::from(name)
}

fn digest(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn version(timestamp: u64, reason: &str, body: &[u8]) -> String {
    format!("{timestamp:020}-{reason}-{}.v", digest(body))
}

fn history_writer(root: &Path) -> File {
    let relative = Path::new(".jwm-history/.lock");
    write(root, relative, b"");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(relative))
        .unwrap();
    file.lock().unwrap();
    file
}

fn wait_for_staging(parent: &Path) {
    let end = Instant::now() + Duration::from_secs(2);
    while entries(parent).is_empty() {
        assert!(
            Instant::now() < end,
            "export did not create its staging directory"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn notebook_export_preserves_original_files_relative_links_and_history_groups() {
    let scratch = Scratch::new();
    let source = scratch.0.join(OsStr::from_bytes(b"notebook-\x80"));
    let destination = scratch.0.join(OsStr::from_bytes(b"export-\x81"));
    let note = Path::new(OsStr::from_bytes(b"lab-\x82/Field Notes/day-\x83.md"));
    let plain = Path::new(OsStr::from_bytes(b"session-\x84.txt"));
    let attachment = b"\x00\xff\x12Notebook attachment\r\n";
    let archived_attachment =
        "unreferenced object still in the notebook's attachment store".as_bytes();
    let attachment_digest = digest(attachment);
    let archived_digest = digest(archived_attachment);
    let relative_link = format!("../../.jwm-attachments/{attachment_digest}");
    let document_group = format!("d-{}", digest(DOCUMENT));
    let path_group = format!("p-{}", digest(note.as_os_str().as_bytes()));
    let history = Path::new(".jwm-history");
    let note_body = format!(
        "---\r\ntitle: Lab log\r\n---\r\n\r\n<!-- jwm-document-id: {DOCUMENT} -->\r\n<!-- jwm-tags: Lab, 中文 -->\r\n\r\n<!-- jwm-block-id: {BLOCK} -->\r\n现场记录\r\n\r\n[图表\\.bin](<{relative_link}>)\r\n{}\r\n",
        markdown::link(DOCUMENT, Some(BLOCK), "Observation")
    );
    let plain_body = "Supplemental notes\r\n测量感想\r\n";
    let old_note = "# Earlier record\r\nBefore a saved edit.\r\n".as_bytes();
    let old_plain = b"Old TXT backup\r\n";
    let path_snapshot = b"Before the portable document ID\n";
    let id_snapshot = b"Before the current revision\r\n";
    let restore_snapshot = "恢复前的版本\r\n".as_bytes();

    let expected = BTreeMap::from([
        (note.to_path_buf(), note_body.as_bytes().to_vec()),
        (plain.to_path_buf(), plain_body.as_bytes().to_vec()),
        (backup(note), old_note.to_vec()),
        (backup(plain), old_plain.to_vec()),
        (
            Path::new(".jwm-attachments").join(&attachment_digest),
            attachment.to_vec(),
        ),
        (
            Path::new(".jwm-attachments").join(&archived_digest),
            archived_attachment.to_vec(),
        ),
        (
            history
                .join(&path_group)
                .join(version(10, "legacy", path_snapshot)),
            path_snapshot.to_vec(),
        ),
        (
            history
                .join(&document_group)
                .join(version(20, "save", id_snapshot)),
            id_snapshot.to_vec(),
        ),
        (
            history
                .join(&document_group)
                .join(version(30, "restore", restore_snapshot)),
            restore_snapshot.to_vec(),
        ),
        (
            history
                .join(&document_group)
                .join(format!(".alias-{path_group}")),
            Vec::new(),
        ),
    ]);
    for (path, body) in &expected {
        write(&source, path, body);
    }
    for path in [".jwm-attachments/.lock", ".jwm-history/.lock"] {
        write(&source, Path::new(path), b"");
    }
    for path in ["unused.bin", "missing.md~"] {
        write(&source, Path::new(path), b"Not managed notebook data");
    }
    let original = files(&source);

    let exported = export_notebook(&source, &destination, &Cancellation::default()).unwrap();
    assert_eq!(
        (
            exported.notes,
            exported.attachments,
            exported.history_versions
        ),
        (2, 2, 3)
    );
    assert_eq!(
        exported.bytes_copied,
        expected
            .values()
            .map(|bytes| bytes.len() as u64)
            .sum::<u64>()
    );
    assert_eq!(files(&destination), expected);
    let copied = destination.join(note);
    let retained_note = fs::read_to_string(&copied).unwrap();
    assert!(retained_note.contains(&format!("](<{relative_link}>)")));
    assert_eq!(
        fs::read(copied.parent().unwrap().join(relative_link)).unwrap(),
        attachment
    );
    assert_eq!(files(&source), original);
    assert_eq!(entries(&scratch.0), [destination, source]);
}

#[test]
fn notebook_export_keeps_an_existing_destination_and_cleans_up_on_cancel() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    let destination = scratch.0.join("already-exists");
    let cancelled_path = scratch.0.join("cancelled");
    write(&source, Path::new("a.md"), b"# Original note\n");
    write(
        &destination,
        Path::new("keep.txt"),
        b"existing personal data",
    );
    let original = files(&source);
    let existing = files(&destination);
    let inode = fs::metadata(&destination).unwrap().ino();

    assert!(export_notebook(&source, &destination, &Cancellation::default()).is_err());
    assert_eq!(fs::metadata(&destination).unwrap().ino(), inode);
    assert_eq!(files(&destination), existing);

    let cancel = Cancellation::default();
    cancel.cancel();
    assert!(export_notebook(&source, &cancelled_path, &cancel).is_err());
    assert!(!cancelled_path.exists());
    assert_eq!(files(&source), original);
    assert_eq!(entries(&scratch.0), [destination, source]);
}

#[test]
fn notebook_export_does_not_follow_source_or_destination_routes_through_symlinks() {
    let scratch = Scratch::new();
    let real_parent = scratch.0.join("actual");
    let source = real_parent.join("source");
    let link = scratch.0.join("alias-parent");
    let root_link = scratch.0.join("alias-source");
    let destination = scratch.0.join("destination");
    let present_link = scratch.0.join("existing");
    write(&source, Path::new("private.md"), b"original bytes");
    symlink(&real_parent, &link).unwrap();
    symlink(&source, &root_link).unwrap();
    symlink(&source, &present_link).unwrap();
    let original = files(&source);
    let cancel = Cancellation::default();

    assert!(export_notebook(&root_link, &destination, &cancel).is_err());
    assert!(export_notebook(&link.join("source"), &destination, &cancel).is_err());
    assert!(export_notebook(&source, &link.join("copied"), &cancel).is_err());
    assert!(export_notebook(&source, &present_link, &cancel).is_err());
    assert!(!destination.exists());
    assert_eq!(fs::read_link(&present_link).unwrap(), source);
    assert_eq!(files(&source), original);
    assert_eq!(entries(&real_parent), [source]);
    assert_eq!(
        entries(&scratch.0),
        [real_parent, link, root_link, present_link]
    );
}

#[test]
fn notebook_export_refuses_an_attachment_symlink_and_leaves_no_partial_copy() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    let destination = scratch.0.join("destination");
    let outside = scratch.0.join("elsewhere");
    let private = b"valid digest but outside the notebook";
    write(&outside, Path::new("secret.bin"), private);
    write(&source, Path::new("record.md"), b"ordinary note");
    write(&source, Path::new(".jwm-attachments/.lock"), b"");
    let digest = digest(private);
    symlink(
        outside.join("secret.bin"),
        source.join(".jwm-attachments").join(digest),
    )
    .unwrap();

    assert!(export_notebook(&source, &destination, &Cancellation::default()).is_err());
    assert!(!destination.exists());
    assert_eq!(fs::read(outside.join("secret.bin")).unwrap(), private);
    assert_eq!(entries(&scratch.0), [outside, source]);
}

#[test]
fn notebook_export_detects_root_replaced_during_a_managed_write() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    let moved = scratch.0.join("original");
    let output_parent = scratch.0.join("exports");
    let destination = output_parent.join("portable");
    fs::create_dir(&output_parent).unwrap();
    write(&source, Path::new("record.md"), b"the selected notebook");
    let writer = history_writer(&source);
    let cancel = Cancellation::default();

    let result = thread::scope(|scope| {
        let worker = scope.spawn(|| export_notebook(&source, &destination, &cancel));
        // The exporter pins the selected root and stages its destination before
        // waiting for this same history lock. The old inode survives the rename.
        wait_for_staging(&output_parent);
        fs::rename(&source, &moved).unwrap();
        write(&source, Path::new("record.md"), b"a different notebook");
        drop(writer);
        worker.join().unwrap()
    });
    assert!(result.is_err(), "the replacement must prevent publication");
    assert_eq!(
        fs::read(moved.join("record.md")).unwrap(),
        b"the selected notebook"
    );
    assert_eq!(
        fs::read(source.join("record.md")).unwrap(),
        b"a different notebook"
    );
    assert!(entries(&output_parent).is_empty());
}

#[test]
fn notebook_export_refuses_an_output_parent_replaced_during_staging() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    let output_parent = scratch.0.join("exports");
    let moved_parent = scratch.0.join("original-exports");
    let destination = output_parent.join("portable");
    fs::create_dir(&output_parent).unwrap();
    write(&source, Path::new("record.md"), b"the selected notebook");
    let writer = history_writer(&source);
    let cancel = Cancellation::default();

    let result = thread::scope(|scope| {
        let worker = scope.spawn(|| export_notebook(&source, &destination, &cancel));
        wait_for_staging(&output_parent);
        fs::rename(&output_parent, &moved_parent).unwrap();
        write(
            &output_parent,
            Path::new("owner.txt"),
            b"new destination contents",
        );
        drop(writer);
        worker.join().unwrap()
    });
    assert!(
        result.is_err(),
        "a replaced destination route must prevent publication"
    );
    assert!(entries(&moved_parent).is_empty());
    assert_eq!(
        files(&output_parent),
        BTreeMap::from([(
            PathBuf::from("owner.txt"),
            b"new destination contents".to_vec()
        ),])
    );
}

#[test]
fn notebook_export_keeps_a_destination_created_while_staging() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    let output_parent = scratch.0.join("exports");
    let destination = output_parent.join("portable");
    fs::create_dir(&output_parent).unwrap();
    write(&source, Path::new("record.md"), b"the selected notebook");
    let writer = history_writer(&source);
    let cancel = Cancellation::default();

    let result = thread::scope(|scope| {
        let worker = scope.spawn(|| export_notebook(&source, &destination, &cancel));
        wait_for_staging(&output_parent);
        write(
            &destination,
            Path::new("owner.txt"),
            b"created by another writer",
        );
        drop(writer);
        worker.join().unwrap()
    });
    assert!(
        matches!(result, Err(crate::store::StoreError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists)
    );
    assert_eq!(
        files(&destination),
        BTreeMap::from([(
            PathBuf::from("owner.txt"),
            b"created by another writer".to_vec()
        ),])
    );
    assert_eq!(entries(&output_parent), [destination]);
}

#[test]
fn notebook_export_cancellation_removes_staging_while_a_managed_write_is_active() {
    let scratch = Scratch::new();
    let source = scratch.0.join("source");
    let output_parent = scratch.0.join("exports");
    let destination = output_parent.join("portable");
    fs::create_dir(&output_parent).unwrap();
    write(&source, Path::new("record.md"), b"the selected notebook");
    let _writer = history_writer(&source);
    let cancel = Cancellation::default();

    let result = thread::scope(|scope| {
        let worker = scope.spawn(|| export_notebook(&source, &destination, &cancel));
        wait_for_staging(&output_parent);
        cancel.cancel();
        worker.join().unwrap()
    });
    assert!(
        matches!(result, Err(crate::store::StoreError::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted)
    );
    assert_eq!(
        fs::read(source.join("record.md")).unwrap(),
        b"the selected notebook"
    );
    assert!(entries(&output_parent).is_empty());
}
