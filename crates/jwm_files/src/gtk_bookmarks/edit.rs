//! Exact-line edits of GTK's shared bookmark file.
use super::BookmarkTarget;
use gtk4::{gio, glib, prelude::*};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

const LIMIT: usize = 128 * 1024;
const O_NOFOLLOW: i32 = 0x20000;
const O_DIRECTORY: i32 = 0x10000;
const O_NONBLOCK: i32 = 0x800;

fn refused(message: &str) -> io::Error {
    io::Error::other(message)
}

fn pinned_parent(config: &Path, create: bool) -> io::Result<File> {
    if !config.is_absolute()
        || config
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(refused("书签配置路径无效。"));
    }
    let mut held = File::open("/")?;
    for component in config.join("gtk-3.0").components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let child = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd())).join(name);
        if create {
            match fs::DirBuilder::new().mode(0o700).create(&child) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        held = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_DIRECTORY)
            .open(child)?;
    }
    let owner = fs::metadata("/proc/self")?.uid();
    let metadata = held.metadata()?;
    if metadata.uid() != owner || metadata.mode() & 0o022 != 0 {
        return Err(refused(
            "书签目录必须属于当前用户，且不能向其他用户开放写入。",
        ));
    }
    Ok(held)
}

fn leaf(parent: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/bookmarks", parent.as_raw_fd()))
}

fn check_parent(config: &Path, parent: &File) -> io::Result<()> {
    let current = pinned_parent(config, false)?.metadata()?;
    let held = parent.metadata()?;
    if (current.dev(), current.ino()) != (held.dev(), held.ino()) {
        return Err(refused("书签配置目录已变化，请重新操作。"));
    }
    Ok(())
}

type FileVersion = (u64, u64, u64, i64, i64, i64, i64);

#[derive(PartialEq, Eq)]
struct Revision {
    etag: String,
    file: FileVersion,
}

fn version(file: &File) -> io::Result<FileVersion> {
    let m = file.metadata()?;
    if !m.is_file() || m.len() > LIMIT as u64 {
        return Err(refused("书签文件类型或大小不受支持。"));
    }
    Ok((
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ))
}

fn read(parent: &File) -> io::Result<Option<(Vec<u8>, Revision)>> {
    let path = leaf(parent);
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let before = version(&file)?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    let info = gio::File::for_path(&path)
        .query_info(
            "etag::value",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        )
        .map_err(io::Error::other)?;
    let etag = info
        .etag()
        .ok_or_else(|| refused("无法核对书签文件版本。"))?;
    let current = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    if bytes.len() > LIMIT || version(&file)? != before || version(&current)? != before {
        return Err(refused("书签文件已变化，请重新操作。"));
    }
    Ok(Some((
        bytes,
        Revision {
            etag: etag.to_string(),
            file: before,
        },
    )))
}

fn line_target(line: &[u8]) -> Option<BookmarkTarget> {
    let uri = line.split(|byte| *byte == b' ').next()?;
    let uri = uri.strip_suffix(b"\r").unwrap_or(uri);
    BookmarkTarget::parse(std::str::from_utf8(uri).ok()?)
}

pub(super) fn selected(config: &Path, target: &BookmarkTarget) -> io::Result<Vec<u8>> {
    let parent = pinned_parent(config, false)?;
    let (bytes, _) = read(&parent)?.ok_or_else(|| refused("书签已移除，请刷新后重试。"))?;
    let mut matches = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| line_target(line).as_ref() == Some(target));
    let line = matches
        .next()
        .ok_or_else(|| refused("书签已移除，请刷新后重试。"))?;
    if matches.next().is_some() {
        return Err(refused("此位置有重复书签，请先在原应用中整理。"));
    }
    Ok(line.to_vec())
}

pub(super) enum Change<'a> {
    Add,
    Rename { line: &'a [u8], label: &'a str },
    Remove { line: &'a [u8] },
}

pub(super) fn apply(
    config: &Path,
    target: &BookmarkTarget,
    change: Change<'_>,
) -> io::Result<bool> {
    if matches!(target, BookmarkTarget::Native(path) if !path.is_absolute()) {
        return Err(refused("请选择本地文件夹。"));
    }
    if let Change::Rename { label, .. } = &change
        && (label.chars().count() > super::LABEL_LIMIT || label.chars().any(char::is_control))
    {
        return Err(refused("书签名称最多 128 个字符，且不能包含控制字符。"));
    }
    let parent = pinned_parent(config, matches!(change, Change::Add))?;
    let current = read(&parent)?;
    let bytes = current
        .as_ref()
        .map_or(&[][..], |(bytes, _)| bytes.as_slice());
    let desired = transform(bytes, target, change)?;
    let Some(desired) = desired else {
        return Ok(false);
    };
    if desired.len() > LIMIT {
        return Err(refused("书签文件已满。"));
    }
    if let Some((before, revision)) = current {
        replace_existing(config, &parent, &before, &revision, &desired)?;
    } else {
        let filename = leaf(&parent);
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temporary =
            filename.with_file_name(format!(".jwm-bookmarks-{}-{sequence}", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(&temporary)?;
        let result = (|| {
            file.write_all(&desired)?;
            file.sync_all()?;
            check_parent(config, &parent)?;
            fs::hard_link(&temporary, &filename)
        })();
        let cleanup = fs::remove_file(&temporary);
        result?;
        cleanup?;
    }
    parent.sync_all()?;
    Ok(true)
}

// Local GIO etags can repeat when an external writer preserves the mtime.
// Recheck the pinned file version and contents before committing the stream.
fn replace_existing(
    config: &Path,
    parent: &File,
    before: &[u8],
    revision: &Revision,
    desired: &[u8],
) -> io::Result<()> {
    let filename = leaf(parent);
    let destination = gio::File::for_path(&filename);
    let mode = fs::symlink_metadata(&filename)?.mode() & 0o777;
    let output = destination
        .replace(
            Some(&revision.etag),
            false,
            gio::FileCreateFlags::REPLACE_DESTINATION | gio::FileCreateFlags::PRIVATE,
            gio::Cancellable::NONE,
        )
        .map_err(io::Error::other)?;
    let result = (|| {
        let held = output_file(&output)?;
        held.set_permissions(fs::Permissions::from_mode(mode))?;
        let (written, error) = output
            .write_all(desired, gio::Cancellable::NONE)
            .map_err(io::Error::other)?;
        if let Some(error) = error {
            return Err(io::Error::other(error));
        }
        if written != desired.len() {
            return Err(refused("书签保存不完整。"));
        }
        held.sync_all()?;
        let latest = read(parent)?.ok_or_else(|| refused("书签文件已变化，请重新操作。"))?;
        if latest.0 != before || &latest.1 != revision {
            return Err(refused("书签文件已变化，请重新操作。"));
        }
        check_parent(config, parent)?;
        output
            .close(gio::Cancellable::NONE)
            .map_err(io::Error::other)
    })();
    if result.is_err() && !output.is_closed() {
        let cancel = gio::Cancellable::new();
        cancel.cancel();
        let _ = output.close(Some(&cancel));
    }
    result
}

fn output_file(output: &gio::FileOutputStream) -> io::Result<File> {
    use glib::translate::ToGlibPtr;
    #[link(name = "gio-2.0")]
    unsafe extern "C" {
        fn g_file_descriptor_based_get_type() -> glib::ffi::GType;
        fn g_file_descriptor_based_get_fd(object: *mut std::ffi::c_void) -> i32;
    }
    // This interface is implemented by GIO's local staged output stream.
    // Check it before asking for its borrowed fd, then open an independent
    // handle so Rust never assumes ownership of the stream's descriptor.
    let pointer: *mut gio::ffi::GFileOutputStream = output.to_glib_none().0;
    let fd = unsafe {
        if glib::gobject_ffi::g_type_check_instance_is_a(
            pointer.cast(),
            g_file_descriptor_based_get_type(),
        ) == 0
        {
            return Err(refused("无法安全设置书签文件权限。"));
        }
        g_file_descriptor_based_get_fd(pointer.cast())
    };
    OpenOptions::new()
        .write(true)
        .open(format!("/proc/self/fd/{fd}"))
}

fn transform(
    bytes: &[u8],
    target: &BookmarkTarget,
    change: Change<'_>,
) -> io::Result<Option<Vec<u8>>> {
    let matches = bytes
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| {
            line_target(line.strip_suffix(b"\n").unwrap_or(line)).as_ref() == Some(target)
        })
        .collect::<Vec<_>>();
    match change {
        Change::Add if !matches.is_empty() => Ok(None),
        Change::Add => {
            let uri = match target {
                BookmarkTarget::Native(path) => gio::File::for_path(path).uri().to_string(),
                BookmarkTarget::Remote(location) => {
                    let uri = location.uri();
                    if BookmarkTarget::parse(&uri).as_ref() != Some(target) {
                        return Err(refused("此远程地址无效或过长，无法添加到 GTK 书签。"));
                    }
                    uri
                }
            };
            let mut result = bytes.to_vec();
            if !result.is_empty() && !result.ends_with(b"\n") {
                result.push(b'\n');
            }
            result.extend_from_slice(uri.as_bytes());
            result.push(b'\n');
            Ok(Some(result))
        }
        Change::Rename { line, label } => replace_line(bytes, &matches, line, Some(label.trim())),
        Change::Remove { line } => replace_line(bytes, &matches, line, None),
    }
}

fn replace_line(
    bytes: &[u8],
    matches: &[&[u8]],
    expected: &[u8],
    label: Option<&str>,
) -> io::Result<Option<Vec<u8>>> {
    let [current] = matches else {
        return Err(refused("书签已变化，请重新操作。"));
    };
    if current.strip_suffix(b"\n").unwrap_or(current) != expected {
        return Err(refused("书签已变化，请重新操作。"));
    }
    let start = current.as_ptr() as usize - bytes.as_ptr() as usize;
    let mut result = bytes[..start].to_vec();
    if let Some(label) = label {
        let uri = expected.split(|byte| *byte == b' ').next().unwrap();
        result.extend_from_slice(uri.strip_suffix(b"\r").unwrap_or(uri));
        if !label.is_empty() {
            result.push(b' ');
            result.extend_from_slice(label.as_bytes());
        }
        if current.ends_with(b"\r\n") {
            result.extend_from_slice(b"\r\n");
        } else if current.ends_with(b"\n") {
            result.push(b'\n');
        }
    }
    result.extend_from_slice(&bytes[start + current.len()..]);
    Ok((result != bytes).then_some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_location::RemoteLocation;
    use std::os::unix::{
        ffi::OsStringExt,
        fs::{PermissionsExt, symlink},
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "jwm-edit-bookmarks-{}-{serial}",
                std::process::id()
            ));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self(root)
        }
        fn file(&self) -> PathBuf {
            self.0.join("gtk-3.0/bookmarks")
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn native(path: &str) -> BookmarkTarget {
        BookmarkTarget::Native(path.into())
    }

    fn remote(uri: &str) -> BookmarkTarget {
        BookmarkTarget::parse(uri).unwrap()
    }

    #[test]
    fn atomic_add_rename_remove_preserves_remote_and_unrelated_bytes() {
        let fixture = Fixture::new();
        let path = PathBuf::from(std::ffi::OsString::from_vec(b"/folder space%\x80".to_vec()));
        let target = BookmarkTarget::Native(path.clone());
        assert!(apply(&fixture.0, &target, Change::Add).unwrap());
        let file = fixture.file();
        let first = fs::read(&file).unwrap();
        let tail = b"smb://nas/share Remote\r\n\xff original bytes\nfile:///untouched Other";
        fs::write(&file, [first.as_slice(), tail].concat()).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(!apply(&fixture.0, &target, Change::Add).unwrap());
        let line = selected(&fixture.0, &target).unwrap();
        assert!(
            apply(
                &fixture.0,
                &target,
                Change::Rename {
                    line: &line,
                    label: "新书签"
                }
            )
            .unwrap()
        );
        let bytes = fs::read(&file).unwrap();
        assert!(bytes.ends_with(tail));
        assert!(
            bytes.starts_with(format!("{} 新书签\n", gio::File::for_path(&path).uri()).as_bytes())
        );
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o640);
        let line = selected(&fixture.0, &target).unwrap();
        assert!(apply(&fixture.0, &target, Change::Remove { line: &line }).unwrap());
        assert_eq!(fs::read(file).unwrap(), tail);
    }

    #[test]
    fn rename_refuses_changed_selection_but_keeps_unrelated_later_edits() {
        let fixture = Fixture::new();
        let target = native("/chosen");
        apply(&fixture.0, &target, Change::Add).unwrap();
        let line = selected(&fixture.0, &target).unwrap();
        fs::write(
            fixture.file(),
            b"file:///chosen External rename\nfile:///elsewhere Later\n",
        )
        .unwrap();
        assert!(apply(&fixture.0, &target, Change::Remove { line: &line }).is_err());
        let line = selected(&fixture.0, &target).unwrap();
        fs::write(
            fixture.file(),
            b"file:///chosen External rename\nfile:///elsewhere Updated\n",
        )
        .unwrap();
        apply(
            &fixture.0,
            &target,
            Change::Rename {
                line: &line,
                label: "Chosen",
            },
        )
        .unwrap();
        assert_eq!(
            fs::read(fixture.file()).unwrap(),
            b"file:///chosen Chosen\nfile:///elsewhere Updated\n"
        );
    }

    #[test]
    fn edits_refuse_aliases_duplicate_targets_and_control_labels() {
        let fixture = Fixture::new();
        let target = fixture.0.join("foreign");
        fs::write(&target, b"file:///chosen Outside\n").unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(fixture.0.join("gtk-3.0"))
            .unwrap();
        symlink(&target, fixture.file()).unwrap();
        assert!(apply(&fixture.0, &native("/new"), Change::Add).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"file:///chosen Outside\n");
        fs::remove_file(fixture.file()).unwrap();
        fs::write(
            fixture.file(),
            b"file:///chosen First\nfile:///chosen Second\n",
        )
        .unwrap();
        assert!(selected(&fixture.0, &native("/chosen")).is_err());
        assert!(
            apply(
                &fixture.0,
                &native("/chosen"),
                Change::Rename {
                    line: b"file:///chosen First",
                    label: "bad\nlabel"
                }
            )
            .is_err()
        );
        assert_eq!(
            fs::read(fixture.file()).unwrap(),
            b"file:///chosen First\nfile:///chosen Second\n"
        );
        fs::remove_file(fixture.file()).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(fixture.file())
                .status()
                .unwrap()
                .success()
        );
        assert!(apply(&fixture.0, &native("/new"), Change::Add).is_err());
    }

    #[test]
    fn crlf_and_missing_final_newline_survive_exact_line_replacement() {
        let bytes = b"sftp://remote/keep Name\r\nfile:///chosen Old\r\nfile:///last";
        let result = transform(
            bytes,
            &native("/chosen"),
            Change::Rename {
                line: b"file:///chosen Old\r",
                label: "New",
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            result,
            b"sftp://remote/keep Name\r\nfile:///chosen New\r\nfile:///last"
        );
    }

    #[test]
    fn remote_edits_preserve_bytes_and_use_typed_target_aliases() {
        let fixture = Fixture::new();
        let ssh = remote("sftp://alice@host/work%20tree/raw%FF%0A");
        let docker = remote("docker://devbox/path%FF%20name");
        assert!(apply(&fixture.0, &ssh, Change::Add).unwrap());
        assert_eq!(
            fs::read(fixture.file()).unwrap(),
            b"sftp://alice@host/work%20tree/raw%FF%0A\n"
        );

        let head = b"file:///native%80 Keep\r\n\xff external bytes\n";
        let old = b"ssh://alice@host/work%20tree/raw%ff%0A Old\r\n";
        let tail = b"smb://nas/share Untouched";
        fs::write(fixture.file(), [head.as_slice(), old, tail].concat()).unwrap();
        assert!(!apply(&fixture.0, &ssh, Change::Add).unwrap());
        let line = selected(&fixture.0, &ssh).unwrap();
        assert_eq!(line, old.strip_suffix(b"\n").unwrap());
        assert!(
            apply(
                &fixture.0,
                &ssh,
                Change::Rename {
                    line: &line,
                    label: "远程 目录"
                }
            )
            .unwrap()
        );
        let renamed = "ssh://alice@host/work%20tree/raw%ff%0A 远程 目录\r\n";
        assert_eq!(
            fs::read(fixture.file()).unwrap(),
            [head.as_slice(), renamed.as_bytes(), tail].concat()
        );
        let line = selected(&fixture.0, &ssh).unwrap();
        assert!(apply(&fixture.0, &ssh, Change::Remove { line: &line }).unwrap());
        assert_eq!(
            fs::read(fixture.file()).unwrap(),
            [head.as_slice(), tail].concat()
        );
        assert!(apply(&fixture.0, &docker, Change::Add).unwrap());
        assert_eq!(
            fs::read(fixture.file()).unwrap(),
            [head.as_slice(), tail, b"\ndocker://devbox/path%FF%20name\n"].concat()
        );
    }

    #[test]
    fn remote_witness_refuses_external_replacements_and_duplicate_aliases() {
        let fixture = Fixture::new();
        let target = remote("sftp://host/chosen");
        apply(&fixture.0, &target, Change::Add).unwrap();
        let first = selected(&fixture.0, &target).unwrap();
        let alias = b"ssh://host/chosen\n";
        fs::write(fixture.file(), alias).unwrap();
        assert!(apply(&fixture.0, &target, Change::Remove { line: &first }).is_err());
        assert_eq!(fs::read(fixture.file()).unwrap(), alias);
        let witness = selected(&fixture.0, &target).unwrap();
        let ambiguous = b"ssh://host/chosen\nsftp://host/chosen Second\n";
        fs::write(fixture.file(), ambiguous).unwrap();
        assert!(selected(&fixture.0, &target).is_err());
        assert!(apply(&fixture.0, &target, Change::Remove { line: &witness }).is_err());
        assert!(!apply(&fixture.0, &target, Change::Add).unwrap());
        assert_eq!(fs::read(fixture.file()).unwrap(), ambiguous);
    }

    #[test]
    fn invalid_or_oversized_remote_targets_are_never_published() {
        let fixture = Fixture::new();
        let native = native("/unchanged");
        apply(&fixture.0, &native, Change::Add).unwrap();
        for location in [
            RemoteLocation::Sftp {
                server: "alice:password@host".into(),
                path: "/".into(),
            },
            RemoteLocation::parse(&format!(
                "sftp://host/{}",
                "x".repeat(super::super::URI_LIMIT)
            ))
            .unwrap()
            .unwrap(),
        ] {
            assert!(apply(&fixture.0, &BookmarkTarget::Remote(location), Change::Add).is_err());
            assert_eq!(fs::read(fixture.file()).unwrap(), b"file:///unchanged\n");
        }
    }
}

#[cfg(test)]
mod concurrent_tests {
    use super::*;
    use std::{
        sync::{Arc, Barrier},
        thread,
    };

    #[test]
    fn publication_refuses_a_later_external_replacement() {
        let directory =
            std::env::temp_dir().join(format!("jwm-bookmark-etag-{}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let target = BookmarkTarget::Native("/chosen".into());
        apply(&directory, &target, Change::Add).unwrap();
        let parent = pinned_parent(&directory, false).unwrap();
        let file = leaf(&parent);
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        File::open(&file).unwrap().set_modified(modified).unwrap();
        let (before, revision) = read(&parent).unwrap().unwrap();
        let replacement = file.with_file_name("external-temp");
        // First exercise the Files publication path with a different inode
        // carrying identical bytes and the same modification timestamp.
        fs::write(&replacement, &before).unwrap();
        File::open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        fs::rename(&replacement, &file).unwrap();
        let replaced = fs::metadata(&file).unwrap();
        assert_ne!(revision.file.1, replaced.ino());
        assert!(
            replace_existing(&directory, &parent, &before, &revision, b"file:///stale\n").is_err()
        );
        assert_eq!(fs::metadata(&file).unwrap().ino(), replaced.ino());
        assert_eq!(fs::read(&file).unwrap(), before);

        // Also verify GIO's own stale-etag rejection with distinct mtimes.
        fs::write(&replacement, b"file:///chosen External writer\n").unwrap();
        File::open(&replacement)
            .unwrap()
            .set_modified(modified + std::time::Duration::from_secs(10))
            .unwrap();
        fs::rename(&replacement, &file).unwrap();
        let outcome = gio::File::for_path(&file).replace_contents(
            b"file:///chosen Stale writer\n",
            Some(&revision.etag),
            false,
            gio::FileCreateFlags::REPLACE_DESTINATION,
            gio::Cancellable::NONE,
        );
        assert!(outcome.is_err());
        assert_eq!(
            fs::read(&file).unwrap(),
            b"file:///chosen External writer\n"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn concurrent_first_add_never_publishes_a_partial_file() {
        let directory =
            std::env::temp_dir().join(format!("jwm-bookmark-raced-{}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let ready = Arc::new(Barrier::new(3));
        let workers = ["/one", "/two"].map(|path| {
            let (directory, ready) = (directory.clone(), ready.clone());
            thread::spawn(move || {
                ready.wait();
                apply(
                    &directory,
                    &BookmarkTarget::Native(path.into()),
                    Change::Add,
                )
            })
        });
        ready.wait();
        for worker in workers {
            let _ = worker.join().unwrap();
        }
        let bytes = fs::read(directory.join("gtk-3.0/bookmarks")).unwrap();
        assert!(
            bytes == b"file:///one\n"
                || bytes == b"file:///two\n"
                || bytes == b"file:///one\nfile:///two\n"
                || bytes == b"file:///two\nfile:///one\n"
        );
        assert!(
            fs::read_dir(directory.join("gtk-3.0"))
                .unwrap()
                .all(|entry| entry.unwrap().file_name() == "bookmarks")
        );
        fs::remove_dir_all(directory).unwrap();
    }
}
