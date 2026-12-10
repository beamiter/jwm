//! Private, bounded atomic storage for Files tabs and presentation preferences.
use crate::{DirectoryHandle, DirectoryOrder};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const DIRECTORY: &str = "jwm-files";
const RECORD: &str = "tabs-v1";
const VIEW_RECORD: &str = "view-preferences-v1";
pub const FILES_TAB_STATE_CAP: usize = 8 + 3 + 16 * (2 + 4096);
static NEXT: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilesViewPreferences {
    pub icons: bool,
    pub details: bool,
    pub order: DirectoryOrder,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilesViewPreferencePatch {
    pub icons: Option<bool>,
    pub details: Option<bool>,
    pub order: Option<DirectoryOrder>,
}

impl FilesViewPreferencePatch {
    pub fn apply(self, base: FilesViewPreferences) -> FilesViewPreferences {
        FilesViewPreferences {
            icons: self.icons.unwrap_or(base.icons),
            details: self.details.unwrap_or(base.details),
            order: self.order.unwrap_or(base.order),
        }
    }

    pub fn merge(self, newer: Self) -> Self {
        Self {
            icons: newer.icons.or(self.icons),
            details: newer.details.or(self.details),
            order: newer.order.or(self.order),
        }
    }
}

fn unsafe_state() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "Files session state is not private",
    )
}

fn owned_state_parent(dir: DirectoryHandle) -> io::Result<DirectoryHandle> {
    owned_state_parent_at(dir, None)
}

fn owned_state_parent_at(dir: DirectoryHandle, path: Option<&Path>) -> io::Result<DirectoryHandle> {
    let stat = fs::fstat(&dir.fd)?;
    let uid = geteuid().as_raw();
    let wrong_owner = stat.st_uid != uid;
    let writable_by_others = stat.st_mode & 0o022 != 0;
    if !wrong_owner && !writable_by_others {
        return Ok(dir);
    }
    let Some(path) = path else {
        return Err(unsafe_state());
    };
    let reason = if wrong_owner {
        format!("owner UID {} does not match Files UID {uid}", stat.st_uid)
    } else {
        format!(
            "group or others can write (mode {:04o})",
            stat.st_mode & 0o7777
        )
    };
    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        format!("Files operation state directory {path:?} is not private: {reason}"),
    ))
}

/// Resolve the app's state parent without following directory symlinks.
/// An explicit XDG root must already exist. Only an explicit save may
/// create the two default components, relative to an owned, pinned home.
pub fn open_files_state_root(
    home: Option<&Path>,
    configured: Option<&Path>,
    for_save: bool,
) -> io::Result<DirectoryHandle> {
    if let Some(root) = configured.filter(|path| path.is_absolute()) {
        return owned_state_parent(DirectoryHandle::open_without_symlinks(root)?);
    }
    let home = home.filter(|path| path.is_absolute()).ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidInput, "no absolute Files state directory")
    })?;
    let mut dir = owned_state_parent(DirectoryHandle::open_without_symlinks(home)?)?;
    for name in [".local", "state"] {
        if for_save {
            match fs::mkdirat(&dir.fd, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let fd = fs::openat(
            &dir.fd,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        dir = owned_state_parent(DirectoryHandle::from_directory_fd(fd)?)?;
    }
    Ok(dir)
}

/// Resolve the existing Files operation-state location. Explicit saves may
/// create missing components below a private owned ancestor, with held-directory
/// relative operations and directory syncs. Reads never create directories.
/// Existing components keep their modes. Symlink traversal is refused.
pub fn open_files_operation_state_root(
    home: Option<&Path>,
    configured: Option<&Path>,
    for_save: bool,
) -> io::Result<DirectoryHandle> {
    let root = match configured.filter(|path| path.is_absolute()) {
        Some(root) => root.to_path_buf(),
        None => {
            let home = home.filter(|path| path.is_absolute()).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidInput, "no absolute Files state directory")
            })?;
            owned_state_parent_at(DirectoryHandle::open_without_symlinks(home)?, Some(home))?;
            home.join(".local/state")
        }
    };
    if root.components().any(|part| part == Component::ParentDir) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root: PathBuf = root.components().collect();
    if !for_save {
        return owned_state_parent_at(DirectoryHandle::open_without_symlinks(&root)?, Some(&root));
    }
    let mut ancestor = root.clone();
    let mut missing = Vec::new();
    let mut dir = loop {
        match DirectoryHandle::open_without_symlinks(&ancestor) {
            Ok(dir) => break owned_state_parent_at(dir, Some(&ancestor))?,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let name = ancestor
                    .file_name()
                    .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
                missing.push(name.to_os_string());
                if !ancestor.pop() {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    };
    // A prior attempt may have created this last existing component and then
    // failed its parent sync. Confirm that boundary again before descending.
    verify_operation_state_parent(&dir, &ancestor)?;
    crate::copy::sync_destination_directory(&dir)?;
    if let Some(parent_path) = ancestor.parent() {
        let parent = DirectoryHandle::open_without_symlinks(parent_path)?;
        crate::copy::sync_destination_directory(&parent)?;
    }
    verify_operation_state_parent(&dir, &ancestor)?;
    for name in missing.into_iter().rev() {
        #[cfg(test)]
        tests::before_operation_component(&ancestor);
        verify_operation_state_parent(&dir, &ancestor)?;
        let created = match fs::mkdirat(&dir.fd, &name, Mode::RWXU) {
            Ok(()) => true,
            Err(Errno::EXIST) => false,
            Err(error) => return Err(error.into()),
        };
        let fd = fs::openat(
            &dir.fd,
            &name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let child_path = ancestor.join(&name);
        let child =
            owned_state_parent_at(DirectoryHandle::from_directory_fd(fd)?, Some(&child_path))?;
        if created {
            // Restore any owner bits removed by a restrictive umask through
            // the verified descriptor, without resolving the original name.
            fs::chmodat(
                fs::CWD,
                crate::copy::fd_path(&child.fd),
                Mode::RWXU,
                AtFlags::empty(),
            )?;
        }
        crate::copy::sync_destination_directory(&child)?;
        crate::copy::sync_destination_directory(&dir)?;
        verify_operation_state_parent(&dir, &ancestor)?;
        ancestor = child_path;
        verify_operation_state_parent(&child, &ancestor)?;
        dir = child;
    }
    verify_operation_state_parent(&dir, &root)?;
    Ok(dir)
}

fn verify_operation_state_parent(held: &DirectoryHandle, path: &Path) -> io::Result<()> {
    let current = owned_state_parent_at(DirectoryHandle::open_without_symlinks(path)?, Some(path))?;
    if current.identity() != held.identity() {
        return Err(io::Error::other("Files operation state directory changed"));
    }
    Ok(())
}

fn open_private(base: &DirectoryHandle, ensure: bool) -> io::Result<OwnedFd> {
    if ensure {
        match fs::mkdirat(&base.fd, DIRECTORY, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let dir = fs::openat(
        &base.fd,
        DIRECTORY,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = fs::fstat(&dir)?;
    if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o777 != 0o700 {
        return Err(unsafe_state());
    }
    Ok(dir)
}

fn validate_record(dir: &OwnedFd) -> io::Result<OwnedFd> {
    validate_named_record(dir, RECORD)
}

fn validate_named_record(dir: &OwnedFd, record: &str) -> io::Result<OwnedFd> {
    // O_PATH establishes type before any data open. It cannot block on a FIFO
    // and doesn't run a device open hook. NOFOLLOW pins, but rejects, a link.
    let pinned = fs::openat(
        dir,
        record,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = fs::fstat(&pinned)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o777 != 0o600
        || stat.st_nlink != 1
    {
        return Err(unsafe_state());
    }
    Ok(pinned)
}

/// Read from the app-owned namespace under an already pinned XDG state root.
/// This never creates state. Call on a worker and decode the framed record.
pub fn read_files_tab_state(base: &DirectoryHandle) -> io::Result<Vec<u8>> {
    let dir = open_private(base, false)?;
    read_record(&dir, RECORD, FILES_TAB_STATE_CAP)
}

fn read_record(dir: &OwnedFd, record: &str, cap: usize) -> io::Result<Vec<u8>> {
    use rustix::fd::AsRawFd;
    let pinned = validate_named_record(dir, record)?;
    let read = fs::open(
        format!("/proc/self/fd/{}", pinned.as_raw_fd()),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut bytes = Vec::new();
    File::from(read)
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Files state record is too large",
        ));
    }
    Ok(bytes)
}

const VIEW_MAGIC: &[u8; 8] = b"JWMVIEW1";
const VIEW_CAP: usize = 11;

fn decode_view(bytes: &[u8]) -> io::Result<FilesViewPreferences> {
    if bytes.len() != VIEW_CAP || &bytes[..8] != VIEW_MAGIC || bytes[8] > 1 || bytes[9] > 1 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Invalid Files view preferences",
        ));
    }
    let order = match bytes[10] {
        0 => DirectoryOrder::NameAscending,
        1 => DirectoryOrder::NameDescending,
        2 => DirectoryOrder::SizeAscending,
        3 => DirectoryOrder::SizeDescending,
        4 => DirectoryOrder::ModifiedAscending,
        5 => DirectoryOrder::ModifiedDescending,
        _ => {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Invalid Files view order",
            ));
        }
    };
    Ok(FilesViewPreferences {
        icons: bytes[8] == 1,
        details: bytes[9] == 1,
        order,
    })
}

fn encode_view(value: FilesViewPreferences) -> [u8; VIEW_CAP] {
    let mut bytes = [0; VIEW_CAP];
    bytes[..8].copy_from_slice(VIEW_MAGIC);
    bytes[8] = u8::from(value.icons);
    bytes[9] = u8::from(value.details);
    bytes[10] = match value.order {
        DirectoryOrder::NameAscending => 0,
        DirectoryOrder::NameDescending => 1,
        DirectoryOrder::SizeAscending => 2,
        DirectoryOrder::SizeDescending => 3,
        DirectoryOrder::ModifiedAscending => 4,
        DirectoryOrder::ModifiedDescending => 5,
    };
    bytes
}

/// Read a private typed view record without creating state. Missing records
/// return NotFound; malformed owned records return InvalidData.
pub fn read_files_view_preferences(base: &DirectoryHandle) -> io::Result<FilesViewPreferences> {
    let dir = open_private(base, false)?;
    decode_view(&read_record(&dir, VIEW_RECORD, VIEW_CAP)?)
}

/// Merge only explicitly changed fields under a cross-process directory lock.
/// A malformed but safely owned record may be replaced by this explicit save.
/// Call on a worker: acquiring the advisory lock can block behind another save.
pub fn update_files_view_preferences(
    base: &DirectoryHandle,
    patch: FilesViewPreferencePatch,
) -> io::Result<FilesViewPreferences> {
    let dir = open_private(base, true)?;
    // Every operation opens a fresh description of the pinned private directory.
    // Locking that directory avoids a replaceable lock-file identity entirely.
    fs::flock(&dir, fs::FlockOperation::LockExclusive)?;
    let existing =
        match read_record(&dir, VIEW_RECORD, VIEW_CAP).and_then(|bytes| decode_view(&bytes)) {
            Ok(value) => value,
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
                FilesViewPreferences::default()
            }
            Err(error) => return Err(error),
        };
    let updated = patch.apply(existing);
    write_record(&dir, VIEW_RECORD, &encode_view(updated))?;
    Ok(updated)
}

const MEDIA_LOOP_RECORD: &str = "media-loop-v1";
const MEDIA_LOOP_MAGIC: &[u8; 8] = b"JWMLOOP1";

/// Read the explicit whole-video loop choice without creating state. The legacy
/// view/session formats remain independent and byte-for-byte unchanged.
pub fn read_files_media_loop(base: &DirectoryHandle) -> io::Result<bool> {
    let dir = open_private(base, false)?;
    let bytes = read_record(&dir, MEDIA_LOOP_RECORD, 9)?;
    if bytes.len() != 9 || &bytes[..8] != MEDIA_LOOP_MAGIC || bytes[8] > 1 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Invalid Files media loop preference",
        ));
    }
    Ok(bytes[8] == 1)
}

/// Persist only an explicit toggle, under the same pinned private-directory
/// lock and atomic record writer as normal Files view preferences.
pub fn write_files_media_loop(base: &DirectoryHandle, enabled: bool) -> io::Result<()> {
    let dir = open_private(base, true)?;
    fs::flock(&dir, fs::FlockOperation::LockExclusive)?;
    match read_record(&dir, MEDIA_LOOP_RECORD, 9) {
        Ok(_) => {}
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {}
        Err(error) => return Err(error),
    }
    let mut bytes = [0; 9];
    bytes[..8].copy_from_slice(MEDIA_LOOP_MAGIC);
    bytes[8] = u8::from(enabled);
    write_record(&dir, MEDIA_LOOP_RECORD, &bytes)
}

struct TempFile<'a> {
    dir: &'a OwnedFd,
    name: String,
    published: bool,
}

impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::unlinkat(self.dir, self.name.as_str(), AtFlags::empty());
        }
    }
}

/// Persist only an explicitly encoded snapshot. On an error after rename,
/// durability is uncertain; callers should not say the former file survived.
pub fn write_files_tab_state(base: &DirectoryHandle, bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() || bytes.len() > FILES_TAB_STATE_CAP {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid Files session state size",
        ));
    }
    let dir = open_private(base, true)?;
    match validate_record(&dir) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    write_record(&dir, RECORD, bytes)
}

fn write_record(dir: &OwnedFd, record: &str, bytes: &[u8]) -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = format!(
        ".tabs-{}-{now}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let fd = fs::openat(
        dir,
        name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let mut guard = TempFile {
        dir,
        name,
        published: false,
    };
    let mut file = File::from(fd);
    fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::renameat(dir, guard.name.as_str(), dir, record)?;
    guard.published = true;
    fs::fsync(dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
        path::PathBuf,
    };

    type OperationComponentProbe = Box<dyn FnOnce(&Path)>;
    thread_local! {
        static OPERATION_COMPONENT_PROBE: std::cell::RefCell<Option<OperationComponentProbe>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn before_operation_component(path: &Path) {
        if let Some(probe) = OPERATION_COMPONENT_PROBE.with(|slot| slot.borrow_mut().take()) {
            probe(path);
        }
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("jwm-file-session-{}-{stamp}", std::process::id()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }

        fn base(&self) -> DirectoryHandle {
            DirectoryHandle::open_without_symlinks(&self.0).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn media_loop_is_explicit_private_and_independent_of_legacy_records() {
        let root = Fixture::new();
        let base = root.base();
        assert_eq!(
            read_files_media_loop(&base).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert!(!root.0.join(DIRECTORY).exists());
        write_files_tab_state(&base, b"exact legacy session").unwrap();
        let view = update_files_view_preferences(
            &base,
            FilesViewPreferencePatch {
                icons: Some(true),
                details: Some(true),
                order: Some(DirectoryOrder::ModifiedDescending),
            },
        )
        .unwrap();
        let view_bytes = std::fs::read(root.0.join(DIRECTORY).join(VIEW_RECORD)).unwrap();
        write_files_media_loop(&base, true).unwrap();
        assert!(read_files_media_loop(&base).unwrap());
        write_files_media_loop(&base, false).unwrap();
        assert!(!read_files_media_loop(&base).unwrap());
        assert_eq!(read_files_view_preferences(&base).unwrap(), view);
        assert_eq!(
            std::fs::read(root.0.join(DIRECTORY).join(VIEW_RECORD)).unwrap(),
            view_bytes
        );
        assert_eq!(
            read_files_tab_state(&base).unwrap(),
            b"exact legacy session"
        );
        let record = root.0.join(DIRECTORY).join(MEDIA_LOOP_RECORD);
        std::fs::write(&record, b"JWMLOOP1x").unwrap();
        assert_eq!(
            read_files_media_loop(&base).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        write_files_media_loop(&base, true).unwrap();
        assert!(read_files_media_loop(&base).unwrap());
        std::fs::remove_file(&record).unwrap();
        let outside = root.0.join("outside");
        std::fs::write(&outside, b"untouched").unwrap();
        std::os::unix::fs::symlink(&outside, &record).unwrap();
        assert_eq!(
            write_files_media_loop(&base, false).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
    }

    #[test]
    fn view_preferences_roundtrip_patch_merge_and_tabs_are_independent() {
        let root = Fixture::new();
        let base = root.base();
        assert_eq!(
            read_files_view_preferences(&base).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert!(!root.0.join(DIRECTORY).exists());
        write_files_tab_state(&base, b"exact tab record").unwrap();
        let first = FilesViewPreferencePatch {
            icons: Some(true),
            order: Some(DirectoryOrder::SizeDescending),
            ..Default::default()
        };
        let newer = FilesViewPreferencePatch {
            icons: Some(false),
            details: Some(true),
            ..Default::default()
        };
        assert_eq!(
            first.merge(newer).apply(FilesViewPreferences::default()),
            FilesViewPreferences {
                icons: false,
                details: true,
                order: DirectoryOrder::SizeDescending
            }
        );
        update_files_view_preferences(&base, first).unwrap();
        let updated = update_files_view_preferences(&base, newer).unwrap();
        assert_eq!(
            updated,
            first.merge(newer).apply(FilesViewPreferences::default())
        );
        assert_eq!(read_files_view_preferences(&base).unwrap(), updated);
        assert_eq!(read_files_tab_state(&base).unwrap(), b"exact tab record");
        for order in [
            DirectoryOrder::NameAscending,
            DirectoryOrder::NameDescending,
            DirectoryOrder::SizeAscending,
            DirectoryOrder::SizeDescending,
            DirectoryOrder::ModifiedAscending,
            DirectoryOrder::ModifiedDescending,
        ] {
            let value = FilesViewPreferences {
                icons: true,
                details: false,
                order,
            };
            assert_eq!(decode_view(&encode_view(value)).unwrap(), value);
        }
    }

    #[test]
    fn view_preferences_only_repair_owned_malformed_records() {
        let root = Fixture::new();
        let base = root.base();
        update_files_view_preferences(&base, FilesViewPreferencePatch::default()).unwrap();
        let record = root.0.join(DIRECTORY).join(VIEW_RECORD);
        for bytes in [
            b"broken".as_slice(),
            &[0; VIEW_CAP + 1],
            b"JWMVIEW1\x02\x00\x00",
            b"JWMVIEW1\x00\x00\xff",
        ] {
            std::fs::write(&record, bytes).unwrap();
            assert_eq!(
                read_files_view_preferences(&base).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
            let updated = update_files_view_preferences(
                &base,
                FilesViewPreferencePatch {
                    details: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                updated,
                FilesViewPreferences {
                    details: true,
                    ..Default::default()
                }
            );
        }
        let before = std::fs::read(&record).unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            update_files_view_preferences(&base, FilesViewPreferencePatch::default())
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(std::fs::read(&record).unwrap(), before);
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        let foreign = root.0.join("foreign");
        std::fs::hard_link(&record, &foreign).unwrap();
        assert_eq!(
            update_files_view_preferences(&base, FilesViewPreferencePatch::default())
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        std::fs::remove_file(&record).unwrap();
        symlink(&foreign, &record).unwrap();
        assert_eq!(
            update_files_view_preferences(&base, FilesViewPreferencePatch::default())
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(std::fs::read(&foreign).unwrap(), before);
    }

    #[test]
    fn concurrent_view_patches_merge_with_separately_opened_descriptors() {
        use std::sync::{Arc, Barrier};
        let root = Fixture::new();
        for _ in 0..12 {
            update_files_view_preferences(
                &root.base(),
                FilesViewPreferencePatch {
                    icons: Some(false),
                    details: Some(false),
                    order: Some(DirectoryOrder::NameAscending),
                },
            )
            .unwrap();
            let barrier = Arc::new(Barrier::new(3));
            let threads: Vec<_> = [
                FilesViewPreferencePatch {
                    icons: Some(true),
                    ..Default::default()
                },
                FilesViewPreferencePatch {
                    order: Some(DirectoryOrder::ModifiedDescending),
                    ..Default::default()
                },
            ]
            .into_iter()
            .map(|patch| {
                let (barrier, path) = (barrier.clone(), root.0.clone());
                std::thread::spawn(move || {
                    let base = DirectoryHandle::open_without_symlinks(&path).unwrap();
                    barrier.wait();
                    update_files_view_preferences(&base, patch).unwrap();
                })
            })
            .collect();
            barrier.wait();
            for thread in threads {
                thread.join().unwrap();
            }
            assert_eq!(
                read_files_view_preferences(&root.base()).unwrap(),
                FilesViewPreferences {
                    icons: true,
                    details: false,
                    order: DirectoryOrder::ModifiedDescending
                }
            );
        }
    }

    #[test]
    fn default_state_components_are_created_only_for_explicit_save() {
        let root = Fixture::new();
        assert!(open_files_state_root(Some(&root.0), None, false).is_err());
        assert!(!root.0.join(".local").exists());
        let pinned = open_files_state_root(Some(&root.0), None, true).unwrap();
        assert_eq!(
            pinned.identity(),
            DirectoryHandle::open(&root.0.join(".local/state"))
                .unwrap()
                .identity()
        );
        let configured = root.0.join("unexpected");
        assert!(open_files_state_root(Some(&root.0), Some(&configured), true).is_err());
        assert!(!configured.exists());
    }

    #[test]
    fn operation_state_root_creates_missing_configured_components_only_for_save() {
        use std::os::unix::ffi::OsStrExt;
        let root = Fixture::new();
        let configured = root
            .0
            .join(std::ffi::OsStr::from_bytes(b"state-\x80"))
            .join("nested/state");
        assert_eq!(
            open_files_operation_state_root(None, Some(&configured), false)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        assert_eq!(std::fs::read_dir(&root.0).unwrap().count(), 0);
        let target = open_files_operation_state_root(None, Some(&configured), true).unwrap();
        assert_eq!(
            target.identity(),
            DirectoryHandle::open(&configured).unwrap().identity()
        );
        for path in [
            configured.parent().unwrap().parent().unwrap(),
            configured.parent().unwrap(),
            configured.as_path(),
        ] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o7777,
                0o700
            );
        }
        assert_eq!(
            open_files_operation_state_root(None, Some(&configured), false)
                .unwrap()
                .identity(),
            target.identity()
        );
        assert_eq!(
            open_files_state_root(None, Some(&configured), false)
                .unwrap()
                .identity(),
            target.identity()
        );
    }

    #[test]
    fn operation_state_root_syncs_default_components_and_preserves_existing_modes() {
        let root = Fixture::new();
        assert!(open_files_operation_state_root(Some(&root.0), None, false).is_err());
        assert!(!root.0.join(".local").exists());
        let target = open_files_operation_state_root(Some(&root.0), None, true).unwrap();
        for path in [root.0.join(".local"), root.0.join(".local/state")] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o7777,
                0o700
            );
        }
        std::fs::set_permissions(
            root.0.join(".local"),
            std::fs::Permissions::from_mode(0o750),
        )
        .unwrap();
        assert_eq!(
            open_files_operation_state_root(Some(&root.0), None, true)
                .unwrap()
                .identity(),
            target.identity()
        );
        assert_eq!(
            std::fs::metadata(root.0.join(".local"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
    }

    #[test]
    fn operation_state_diagnostic_identifies_the_rejected_directory() {
        let fixture = Fixture::new();
        let root = fixture.0.join(".local/state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o770)).unwrap();
        std::fs::set_permissions(&fixture.0, std::fs::Permissions::from_mode(0o775)).unwrap();
        let error = open_files_operation_state_root(Some(&fixture.0), None, true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert!(error.to_string().contains(&format!("{:?}", fixture.0)));
        assert!(error.to_string().contains("mode 0775"));
        let error = open_files_operation_state_root(None, Some(&root), true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert!(error.to_string().contains(&format!("{root:?}")));
        assert!(error.to_string().contains("mode 0770"));
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o7777,
            0o770
        );
    }

    #[test]
    fn operation_state_root_refuses_symlink_and_unsafe_creation_ancestors() {
        let root = Fixture::new();
        let private = root.0.join("private");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&private)
            .unwrap();
        symlink(&private, root.0.join("alias")).unwrap();
        let via_link = root.0.join("alias/missing/state");
        assert!(open_files_operation_state_root(None, Some(&via_link), true).is_err());
        assert!(!private.join("missing").exists());
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(
            open_files_operation_state_root(None, Some(&private.join("missing/state")), true)
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert!(!private.join("missing").exists());
        let traversing = root.0.join("private/../unexpected");
        assert_eq!(
            open_files_operation_state_root(None, Some(&traversing), true)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert!(!root.0.join("unexpected").exists());
    }

    #[test]
    fn operation_state_root_rejects_parent_replacement_before_creating_components() {
        let root = Fixture::new();
        let ancestor = root.0.join("selected");
        let held = root.0.join("held-selected");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&ancestor)
            .unwrap();
        let configured = ancestor.join("new/state");
        let selected = ancestor.clone();
        let held_for_probe = held.clone();
        OPERATION_COMPONENT_PROBE.with(|slot| {
            assert!(
                slot.borrow_mut()
                    .replace(Box::new(move |current| {
                        assert_eq!(current, selected);
                        std::fs::rename(&selected, &held_for_probe).unwrap();
                        std::fs::DirBuilder::new()
                            .mode(0o700)
                            .create(&selected)
                            .unwrap();
                    }))
                    .is_none()
            );
        });
        assert!(open_files_operation_state_root(None, Some(&configured), true).is_err());
        assert_eq!(std::fs::read_dir(&ancestor).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&held).unwrap().count(), 0);
        OPERATION_COMPONENT_PROBE.with(|slot| assert!(slot.borrow().is_none()));
    }

    #[test]
    fn does_not_create_state_on_read_and_replaces_only_a_private_file() {
        let root = Fixture::new();
        let base = root.base();
        assert_eq!(
            read_files_tab_state(&base).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert!(!root.0.join(DIRECTORY).exists());
        write_files_tab_state(&base, b"first contents").unwrap();
        let path = root.0.join(DIRECTORY).join(RECORD);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        write_files_tab_state(&base, b"second").unwrap();
        assert_eq!(read_files_tab_state(&base).unwrap(), b"second");
        assert_eq!(
            std::fs::read_dir(root.0.join(DIRECTORY)).unwrap().count(),
            1
        );
        assert!(write_files_tab_state(&base, &vec![b'x'; FILES_TAB_STATE_CAP + 1]).is_err());
        assert_eq!(read_files_tab_state(&base).unwrap(), b"second");
    }

    #[test]
    fn refuses_symlink_replacement_and_does_not_touch_a_foreign_file() {
        let root = Fixture::new();
        let base = root.base();
        let sentinel = root.0.join("keep");
        std::fs::write(&sentinel, b"foreign").unwrap();
        let dir = root.0.join(DIRECTORY);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let record = dir.join(RECORD);
        symlink(&sentinel, &record).unwrap();
        assert_eq!(
            read_files_tab_state(&base).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            write_files_tab_state(&base, b"not allowed")
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert!(
            std::fs::symlink_metadata(record)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(sentinel).unwrap(), b"foreign");
    }

    #[test]
    fn validates_kind_before_opening_the_record_for_data() {
        let root = Fixture::new();
        let base = root.base();
        let dir = root.0.join(DIRECTORY);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let fd = open_private(&base, false).unwrap();
        fs::mknodat(&fd, RECORD, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
        assert_eq!(
            read_files_tab_state(&base).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            write_files_tab_state(&base, b"not allowed")
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
    }
}
