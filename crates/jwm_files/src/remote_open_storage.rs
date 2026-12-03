//! Private session storage for copies handed to desktop applications.

use crate::remote_download::Target;
use jwm_file_core::FileIdentity;
use std::{
    ffi::{CStr, CString, OsStr},
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

const SLOTS: usize = 128;
const CHANGED: &str = "远程文件的本地副本已变化。";

pub(super) struct Snapshot {
    runtime: File,
    directory: File,
    slot: CString,
    name: CString,
    path: PathBuf,
    identity: FileIdentity,
    remove: bool,
}

impl Snapshot {
    pub(super) fn create(name: &OsStr) -> Result<Self, String> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or("会话运行目录不可用。")?;
        Self::create_in(Path::new(&runtime), name)
    }

    fn create_in(runtime: &Path, name: &OsStr) -> Result<Self, String> {
        let bytes = name.as_bytes();
        if matches!(bytes, b"" | b"." | b"..") || bytes.contains(&b'/') {
            return Err("远程文件名无效。".into());
        }
        let native_name = CString::new(bytes).map_err(|_| "远程文件名无效。")?;
        if !runtime.is_absolute() {
            return Err("会话运行目录不可用。".into());
        }
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(runtime)
            .map_err(storage_error)?;
        if !private_directory(&directory.metadata().map_err(storage_error)?) {
            return Err("会话运行目录必须为当前用户的私有目录。".into());
        }

        for index in 0..SLOTS {
            let slot_name = format!("jwm-files-remote-open-{index:03}");
            let slot = CString::new(slot_name.as_bytes()).expect("slot has no nul");
            // SAFETY: the directory and name remain valid throughout mkdirat.
            if unsafe { libc::mkdirat(directory.as_raw_fd(), slot.as_ptr(), 0o700) } != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(storage_error(error));
            }
            let (pinned, metadata) =
                match open_at(&directory, &slot, libc::O_DIRECTORY).and_then(|pinned| {
                    let metadata = pinned.metadata()?;
                    Ok((pinned, metadata))
                }) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        remove_empty(&directory, &slot);
                        return Err(storage_error(error));
                    }
                };
            let snapshot = Self {
                runtime: directory,
                directory: pinned,
                slot,
                name: native_name,
                path: runtime.join(slot_name).join(name),
                identity: identity(&metadata),
                remove: true,
            };
            if !private_directory(&metadata) || !snapshot.visible_directory() {
                return Err(CHANGED.into());
            }
            return Ok(snapshot);
        }
        Err("此会话的远程打开副本已达上限。请使用下载。".into())
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn target(&self, limit: u64) -> Target {
        Target::observed(self.path.clone(), self.identity).with_limit(limit)
    }

    pub(super) fn seal(&self) -> Result<(), String> {
        let pinned = open_at(&self.directory, &self.name, 0).map_err(storage_error)?;
        let metadata = pinned.metadata().map_err(storage_error)?;
        if !owned_single_file(&metadata) || !self.visible_file(identity(&metadata)) {
            return Err(CHANGED.into());
        }
        // The descriptor already refers to a regular inode. Reopening that
        // descriptor cannot be redirected through a changed directory entry.
        let file =
            File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd())).map_err(storage_error)?;
        let opened = file.metadata().map_err(storage_error)?;
        if !owned_single_file(&opened) || identity(&opened) != identity(&metadata) {
            return Err(CHANGED.into());
        }
        file.set_permissions(Permissions::from_mode(0o400))
            .map_err(storage_error)?;
        if !self.visible_file(identity(&opened)) {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    pub(super) fn keep(mut self) {
        self.remove = false;
    }

    fn visible_directory(&self) -> bool {
        self.path.parent().is_some_and(|parent| {
            fs::symlink_metadata(parent).is_ok_and(|metadata| {
                private_directory(&metadata) && identity(&metadata) == self.identity
            })
        })
    }

    fn visible_file(&self, expected: FileIdentity) -> bool {
        self.visible_directory()
            && fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
                owned_single_file(&metadata) && identity(&metadata) == expected
            })
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if !self.remove {
            return;
        }
        // SAFETY: both arguments refer to objects owned by self. Unlinking
        // the literal leaf cannot follow a symlink or remove a directory.
        unsafe { libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0) };
        let same_slot = open_at(&self.runtime, &self.slot, libc::O_DIRECTORY)
            .and_then(|slot| slot.metadata())
            .is_ok_and(|metadata| identity(&metadata) == self.identity);
        if same_slot {
            remove_empty(&self.runtime, &self.slot);
        }
    }
}

fn remove_empty(parent: &File, name: &CStr) {
    // SAFETY: both arguments remain live. AT_REMOVEDIR only removes an empty
    // directory and cannot follow a symlink.
    unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
}

fn open_at(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: parent and name are live. O_PATH opens no device and doesn't
    // block on a FIFO. O_NOFOLLOW makes the last component itself the pin.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor with exclusive ownership.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn identity(metadata: &Metadata) -> FileIdentity {
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn private_directory(metadata: &Metadata) -> bool {
    // SAFETY: geteuid has no pointer arguments or other preconditions.
    let uid = unsafe { libc::geteuid() };
    metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o7777 == 0o700
}

fn owned_single_file(metadata: &Metadata) -> bool {
    // SAFETY: geteuid has no pointer arguments or other preconditions.
    let uid = unsafe { libc::geteuid() };
    metadata.is_file() && metadata.uid() == uid && metadata.nlink() == 1
}

fn storage_error(error: io::Error) -> String {
    format!("无法准备远程文件的本地副本：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_transfer::Progress;
    use gtk4::{gio, glib, prelude::*};
    use std::{io::Write, os::unix::fs::symlink};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let template = std::env::temp_dir().join("jwm-remote-open-test-XXXXXX");
            Self(glib::mkdtemp(template).unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn keeps_a_read_only_copy_with_the_exact_native_name() {
        let fixture = Fixture::new();
        let name = OsStr::from_bytes(b"-native-\xff\n.pdf");
        let snapshot = Snapshot::create_in(&fixture.0, name).unwrap();
        let path = snapshot.path().to_owned();
        assert_eq!(path.file_name(), Some(name));
        let (stage, mut file) =
            crate::remote_download::staged_file(&snapshot.target(1024)).unwrap();
        file.write_all(b"document").unwrap();
        let progress = crate::remote_transfer::Progress::new(None);
        stage
            .publish(&file, &gio::Cancellable::new(), &progress)
            .unwrap();
        drop(file);
        snapshot.seal().unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o400);
        snapshot.keep();
        assert_eq!(fs::read(path).unwrap(), b"document");
    }

    #[test]
    fn interrupted_and_cancelled_downloads_reclaim_the_entire_open_slot() {
        let fixture = Fixture::new();
        let name = OsStr::new("SFTP 取消 % 文档.txt");
        for publish in [false, true] {
            let snapshot = Snapshot::create_in(&fixture.0, name).unwrap();
            let path = snapshot.path().to_owned();
            let (stage, mut file) =
                crate::remote_download::staged_file(&snapshot.target(1024)).unwrap();
            file.write_all(b"partial remote transfer").unwrap();
            assert!(!path.exists(), "unconfirmed bytes must not be published");
            if publish {
                // Exercise the GIO-to-core cancellation bridge at publication,
                // after bytes have reached the private staging inode.
                let cancel = gio::Cancellable::new();
                cancel.cancel();
                assert!(stage.publish(&file, &cancel, &Progress::new(None)).is_err());
            } else {
                // A read/disconnect failure drops staging before prepare()
                // unwinds and releases the outer runtime slot.
                drop(stage);
            }
            drop(file);
            assert!(!path.exists());
            assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 0);
            drop(snapshot);
            assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
        }
    }

    #[test]
    fn rejected_handoff_removes_a_sealed_copy_but_preserves_an_accepted_copy() {
        let fixture = Fixture::new();
        let accepted = Snapshot::create_in(&fixture.0, OsStr::new("已打开.txt")).unwrap();
        let accepted_path = accepted.path().to_owned();
        let (stage, mut file) =
            crate::remote_download::staged_file(&accepted.target(1024)).unwrap();
        file.write_all(b"accepted document").unwrap();
        stage
            .publish(&file, &gio::Cancellable::new(), &Progress::new(None))
            .unwrap();
        drop(file);
        accepted.seal().unwrap();
        accepted.keep();

        let rejected = Snapshot::create_in(&fixture.0, OsStr::new("未打开.txt")).unwrap();
        let rejected_path = rejected.path().to_owned();
        let (stage, mut file) =
            crate::remote_download::staged_file(&rejected.target(1024)).unwrap();
        file.write_all(b"rejected document").unwrap();
        stage
            .publish(&file, &gio::Cancellable::new(), &Progress::new(None))
            .unwrap();
        drop(file);
        rejected.seal().unwrap();
        assert_eq!(fs::metadata(&rejected_path).unwrap().mode() & 0o7777, 0o400);
        // This is also the stale-result path: no successful default-application
        // acknowledgement means Snapshot::keep() was never called.
        drop(rejected);
        assert!(!rejected_path.parent().unwrap().exists());
        assert_eq!(fs::read(&accepted_path).unwrap(), b"accepted document");
        assert_eq!(fs::metadata(&accepted_path).unwrap().mode() & 0o7777, 0o400);
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[test]
    fn rejects_unsafe_files_and_leaves_external_targets_unchanged() {
        let fixture = Fixture::new();
        let external = fixture.0.join("external");
        fs::write(&external, b"outside").unwrap();
        let before = fs::metadata(&external).unwrap().mode();
        for hard in [false, true] {
            let snapshot = Snapshot::create_in(&fixture.0, OsStr::new("file")).unwrap();
            if hard {
                fs::hard_link(&external, snapshot.path()).unwrap();
            } else {
                symlink(&external, snapshot.path()).unwrap();
            }
            assert!(snapshot.seal().is_err());
            drop(snapshot);
            assert_eq!(fs::read(&external).unwrap(), b"outside");
            assert_eq!(fs::metadata(&external).unwrap().mode(), before);
        }
    }

    #[test]
    fn bounds_live_slots_and_reclaims_unopened_ones() {
        let fixture = Fixture::new();
        let name = OsStr::new("document");
        let mut leases: Vec<_> = (0..SLOTS)
            .map(|_| Snapshot::create_in(&fixture.0, name).unwrap())
            .collect();
        assert!(Snapshot::create_in(&fixture.0, name).is_err());
        let released = leases.pop().unwrap();
        let path = released.path().to_owned();
        drop(released);
        let reused = Snapshot::create_in(&fixture.0, name).unwrap();
        assert_eq!(reused.path(), path);
        assert!(Snapshot::create_in(&fixture.0, name).is_err());
    }

    #[test]
    fn rejects_invalid_names_and_never_removes_a_replaced_slot() {
        let fixture = Fixture::new();
        for bytes in [b"".as_slice(), b"..", b"a/b", b"nul\0"] {
            assert!(Snapshot::create_in(&fixture.0, OsStr::from_bytes(bytes)).is_err());
        }
        let snapshot = Snapshot::create_in(&fixture.0, OsStr::new("document")).unwrap();
        let slot = snapshot.path().parent().unwrap().to_owned();
        let moved = fixture.0.join("moved");
        fs::write(snapshot.path(), b"old").unwrap();
        fs::rename(&slot, &moved).unwrap();
        fs::create_dir(&slot).unwrap();
        let replacement = slot.join("document");
        fs::write(&replacement, b"new").unwrap();
        assert!(crate::remote_download::staged_file(&snapshot.target(1024)).is_err());
        assert!(snapshot.seal().is_err());
        drop(snapshot);
        assert_eq!(fs::read(replacement).unwrap(), b"new");
        assert!(!moved.join("document").exists());
    }

    #[test]
    fn needs_a_private_runtime_and_refuses_a_runtime_symlink() {
        let fixture = Fixture::new();
        let actual = fixture.0.join("runtime");
        fs::create_dir(&actual).unwrap();
        fs::set_permissions(&actual, Permissions::from_mode(0o755)).unwrap();
        let name = OsStr::new("document");
        assert!(Snapshot::create_in(&actual, name).is_err());
        fs::set_permissions(&actual, Permissions::from_mode(0o700)).unwrap();
        let alternate = fixture.0.join("link");
        symlink(&actual, &alternate).unwrap();
        assert!(Snapshot::create_in(&alternate, name).is_err());
        assert!(Snapshot::create_in(&actual, name).is_ok());
    }
}
