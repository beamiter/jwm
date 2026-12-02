#![cfg(target_os = "linux")]

use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, archive_output_name, extract_archive,
};
use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    process::Command,
};
use std::{
    fs::{self as disk, DirBuilder},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

struct Case(PathBuf);

impl Case {
    fn new() -> Self {
        // The clock can return the same value to parallel tests in this process.
        static NEXT_CASE: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "jwm-extract-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT_CASE.fetch_add(1, Ordering::Relaxed),
        ));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        Self(root)
    }

    fn identity(&self, name: &str) -> FileIdentity {
        let metadata = disk::symlink_metadata(self.0.join(name)).unwrap();
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    fn extract(&self, name: &str) -> io::Result<OsString> {
        extract_archive(
            &DirectoryHandle::open(&self.0)?,
            &self.0,
            OsStr::new(name),
            self.identity(name),
            &Cancellation::default(),
        )
    }

    fn fixture(&self, script: &str) {
        let status = Command::new("python3")
            .args(["-I", "-c", script])
            .current_dir(&self.0)
            .status()
            .unwrap();
        assert!(status.success());
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        disk::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn detects_supported_suffixes_on_exact_native_names() {
    assert_eq!(
        archive_output_name(OsStr::from_bytes(b"raw-\xff.TAR.GZ"))
            .unwrap()
            .as_bytes(),
        b"raw-\xff"
    );
    assert_eq!(
        archive_output_name(OsStr::new("image.tar.xz")).unwrap(),
        "image"
    );
    assert_eq!(
        archive_output_name(OsStr::new("...zip")).unwrap(),
        "Extracted"
    );
    for name in ["file.gz", "dir/file.zip", "file.zip.txt"] {
        assert_eq!(archive_output_name(OsStr::new(name)), None);
    }
}

#[test]
fn extracts_zip_and_tar_codecs_to_unique_folders() {
    let case = Case::new();
    case.fixture(r#"
import io, tarfile, zipfile
with zipfile.ZipFile("data.ZIP", "w", compression=zipfile.ZIP_DEFLATED) as z:
    z.writestr("empty/", "")
    z.writestr("目录/entry", b"zip contents")
for name, mode in [("data.tar","w:"), ("data.tgz","w:gz"), ("data.tar.bz2","w:bz2"), ("data.txz","w:xz")]:
    with tarfile.open(name, mode) as t:
        entry = tarfile.TarInfo("./native-\udcff\\entry")
        entry.mode, entry.size = 0o755, 7
        t.addfile(entry, io.BytesIO(b"tarfile"))
"#);
    disk::write(case.0.join("data"), "keep").unwrap();
    let zip = case.0.join(case.extract("data.ZIP").unwrap());
    assert_eq!(zip.file_name().unwrap(), "data (2)");
    assert!(zip.join("empty").is_dir());
    assert_eq!(disk::read(zip.join("目录/entry")).unwrap(), b"zip contents");
    for (index, name) in ["data.tar", "data.tgz", "data.tar.bz2", "data.txz"]
        .iter()
        .enumerate()
    {
        let folder = case.extract(name).unwrap();
        assert_eq!(folder, OsString::from(format!("data ({})", index + 3)));
        let file = case
            .0
            .join(folder)
            .join(OsStr::from_bytes(b"native-\xff\\entry"));
        assert_eq!(disk::read(&file).unwrap(), b"tarfile");
        assert_ne!(disk::metadata(file).unwrap().mode() & 0o100, 0);
    }
    assert_eq!(disk::read(case.0.join("data")).unwrap(), b"keep");
}

#[test]
fn refuses_invalid_members_and_damaged_tar_without_partial_results() {
    let case = Case::new();
    case.fixture(
        r#"
import io, pathlib, tarfile, zipfile
with zipfile.ZipFile("names.zip", "w") as z:
    z.writestr("first", b"hello")
    z.writestr("../", b"")
for name, mode in [("link.tar","w:"), ("bad.tgz","w:gz"), ("tail.tar","w:")]:
    with tarfile.open(name, mode) as t:
        m = tarfile.TarInfo("first")
        m.size = 5
        t.addfile(m, io.BytesIO(b"hello"))
        if name == "link.tar":
            link = tarfile.TarInfo("link")
            link.type, link.linkname = tarfile.SYMTYPE, "first"
            t.addfile(link)
p = pathlib.Path("bad.tgz")
p.write_bytes(p.read_bytes()[:-4])
with open("tail.tar", "r+b") as f:
    f.seek(1024)
    f.write(b"invalid tar header")
"#,
    );
    for name in ["names.zip", "link.tar", "bad.tgz", "tail.tar"] {
        case.extract(name).unwrap_err();
        assert_eq!(
            case.0.read_dir().unwrap().count(),
            4,
            "left staging or output for {name}"
        );
    }
}

#[test]
fn revalidates_the_selected_source_and_honours_cancellation() {
    let case = Case::new();
    let path = case.0.join("input.zip");
    disk::write(&path, b"before").unwrap();
    let identity = case.identity("input.zip");
    let directory = DirectoryHandle::open(&case.0).unwrap();
    disk::rename(&path, case.0.join("before")).unwrap();
    disk::write(&path, b"after").unwrap();
    let cancel = Cancellation::default();
    assert!(
        extract_archive(
            &directory,
            &case.0,
            OsStr::new("input.zip"),
            identity,
            &cancel
        )
        .is_err()
    );
    cancel.cancel();
    assert_eq!(
        extract_archive(
            &directory,
            &case.0,
            OsStr::new("input.zip"),
            case.identity("input.zip"),
            &cancel
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(case.0.read_dir().unwrap().count(), 2);
}

#[test]
fn bounds_implicit_directories_and_shares_repeated_parents() {
    let case = Case::new();
    let status = Command::new("python3")
        .current_dir(&case.0)
        .args([
            "-I",
            "-S",
            "-c",
            r#"
import io, os, runpy, sys
worker = runpy.run_path(sys.argv[1])["Extraction"]()
worker.nodes_left = 3
worker.make_directory("one/two")
worker.make_directory("one/two")
worker.write("one/two/file", io.BytesIO(b"x"), 1, 0)
try:
    worker.make_directory("three/four")
except ValueError:
    assert not os.path.exists("three")
else:
    raise AssertionError("created excess nodes")
"#,
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/archive/extract.py"),
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn cancelling_active_extraction_cleans_the_unpublished_tree() {
    let case = Case::new();
    // Many tiny members keep the decoder busy without a large payload.
    case.fixture(
        r#"
import zipfile
with zipfile.ZipFile("many.zip", "w") as z:
    for i in range(16_000):
        z.writestr(str(i), b"")
"#,
    );
    let parent = DirectoryHandle::open(&case.0).unwrap();
    let expected = case.identity("many.zip");
    let cancel = Cancellation::default();
    std::thread::scope(|scope| {
        let worker = scope
            .spawn(|| extract_archive(&parent, &case.0, OsStr::new("many.zip"), expected, &cancel));
        while !worker.is_finished() {
            if case.0.read_dir().unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .as_bytes()
                    .starts_with(b".jwm-files-part-")
            }) {
                cancel.cancel();
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    });
    assert_eq!(case.0.read_dir().unwrap().count(), 1);
}

#[test]
fn archive_preview_lists_zip_and_tar_gz_entries_read_only_with_truncation() {
    use jwm_file_core::{ARCHIVE_PREVIEW_LIMIT, ArchiveEntryKind, read_archive_preview};

    let case = Case::new();
    case.fixture(
        r#"
import io, tarfile, zipfile
with zipfile.ZipFile("sample.zip", "w") as z:
    z.writestr("docs/", b"")
    z.writestr("docs/readme.txt", b"hello world")
with tarfile.open("bundle.tar.gz", "w:gz") as t:
    d = tarfile.TarInfo("src")
    d.type = tarfile.DIRTYPE
    t.addfile(d)
    f = tarfile.TarInfo("src/main.rs")
    payload = b"fn main() {}\n"
    f.size = len(payload)
    t.addfile(f, io.BytesIO(payload))
with zipfile.ZipFile("many.zip", "w") as z:
    for i in range(600):
        z.writestr(f"item-{i:04}.txt", b"ab")
"#,
    );
    let parent = DirectoryHandle::open(&case.0).unwrap();

    let zip_preview = read_archive_preview(
        &parent,
        &case.0,
        OsStr::new("sample.zip"),
        case.identity("sample.zip"),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(zip_preview.format, "ZIP");
    assert_eq!(zip_preview.total_entries, 2);
    assert_eq!(zip_preview.total_bytes, 11);
    assert!(!zip_preview.truncated);
    assert!(!zip_preview.encrypted);
    assert_eq!(zip_preview.entries[0].kind, ArchiveEntryKind::Directory);
    assert_eq!(zip_preview.entries[1].name, "docs/readme.txt");
    assert_eq!(zip_preview.entries[1].bytes, 11);

    let tar_preview = read_archive_preview(
        &parent,
        &case.0,
        OsStr::new("bundle.tar.gz"),
        case.identity("bundle.tar.gz"),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(tar_preview.format, "TAR.GZ");
    assert_eq!(tar_preview.total_entries, 2);
    assert_eq!(tar_preview.total_bytes, 13);
    assert_eq!(tar_preview.entries[1].name, "src/main.rs");

    let many_preview = read_archive_preview(
        &parent,
        &case.0,
        OsStr::new("many.zip"),
        case.identity("many.zip"),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(many_preview.total_entries, 600);
    assert_eq!(many_preview.entries.len(), ARCHIVE_PREVIEW_LIMIT);
    assert!(many_preview.truncated);
    assert_eq!(many_preview.total_bytes, 1200);
    assert_eq!(case.0.read_dir().unwrap().count(), 3);
}
