//! Publication inside a unique private destination-side namespace.
use crate::{DirectoryHandle, FileIdentity, NamespaceObservation};
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, ResolveFlags},
    io::Errno,
    process::geteuid,
};
use std::{
    ffi::{OsStr, OsString},
    io,
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const STAGED_ROOT: &str = "tree";
static NEXT: AtomicUsize = AtomicUsize::new(0);

pub(super) struct StageCreateError {
    pub(super) error: io::Error,
    pub(super) residue: Option<OsString>,
    pub(super) target_not_private: bool,
}

impl From<io::Error> for StageCreateError {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            residue: None,
            target_not_private: false,
        }
    }
}

pub(super) struct Stage<'a> {
    parent: &'a DirectoryHandle,
    wrapper: DirectoryHandle,
    name: OsString,
}

fn protection_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "folder staging requires a private destination or a sticky directory owned by the current user or root",
    )
}

pub(super) enum DestinationProtection {
    Private,
    Sticky,
}

impl DestinationProtection {
    pub(super) fn require_confined_tree(self, confined: bool) -> io::Result<()> {
        if matches!(self, Self::Sticky) && !confined {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the published folder contains entries writable by other users",
            ));
        }
        Ok(())
    }
}

pub(super) fn confined_output(
    root: NamespaceObservation,
    members: impl IntoIterator<Item = NamespaceObservation>,
) -> bool {
    let user = geteuid().as_raw();
    std::iter::once(root)
        .chain(members)
        .all(|item| match FileType::from_raw_mode(item.mode) {
            FileType::Symlink => true,
            FileType::Directory | FileType::RegularFile => {
                (item.uid == user || item.uid == 0) && item.mode & 0o022 == 0
            }
            _ => false,
        })
}

fn destination_protection(stat: &fs::Stat) -> Option<DestinationProtection> {
    let user = geteuid().as_raw();
    if stat.st_uid == user && stat.st_mode & 0o022 == 0 {
        return Some(DestinationProtection::Private);
    }
    // In a sticky directory the entry owner and directory owner can rename or
    // unlink an entry. Other writers can occupy a free final name, which the
    // no-replace publication handles separately.
    (stat.st_mode & 0o1000 != 0 && (stat.st_uid == user || stat.st_uid == 0))
        .then_some(DestinationProtection::Sticky)
}

pub(super) fn check_destination_protection(
    parent: &DirectoryHandle,
) -> io::Result<DestinationProtection> {
    destination_protection(&fs::fstat(&parent.fd)?).ok_or_else(protection_error)
}

fn private_wrapper(wrapper: &DirectoryHandle) -> io::Result<bool> {
    let current = fs::fstat(&wrapper.fd)?;
    Ok(current.st_uid == geteuid().as_raw() && matches!(current.st_mode & 0o7777, 0o700 | 0o2700))
}

fn open_dir(parent: &DirectoryHandle, name: &OsStr) -> io::Result<DirectoryHandle> {
    let fd = fs::openat2(
        &parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    DirectoryHandle::from_directory_fd(fd)
}

impl<'a> Stage<'a> {
    pub(super) fn create(parent: &'a DirectoryHandle) -> Result<Self, StageCreateError> {
        let stat = fs::fstat(&parent.fd).map_err(io::Error::from)?;
        if destination_protection(&stat).is_none() {
            return Err(StageCreateError {
                error: protection_error(),
                residue: None,
                target_not_private: true,
            });
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..16 {
            let name = OsString::from(format!(
                ".jwm-files-copy-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::mkdirat(&parent.fd, &name, Mode::RWXU) {
                Ok(()) => {}
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(io::Error::from(error).into()),
            }
            // If this cannot be validated, leave the namespace untouched.
            let after_mkdir = |error| StageCreateError {
                error,
                residue: Some(name.clone()),
                target_not_private: false,
            };
            let wrapper = open_dir(parent, &name).map_err(&after_mkdir)?;
            let stage = Self {
                parent,
                wrapper,
                name: name.clone(),
            };
            stage.check_wrapper().map_err(after_mkdir)?;
            return Ok(stage);
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no private copy staging name available",
        )
        .into())
    }

    pub(super) fn wrapper(&self) -> &DirectoryHandle {
        &self.wrapper
    }

    pub(super) fn reopen(
        parent: &'a DirectoryHandle,
        name: &OsStr,
        expected: FileIdentity,
    ) -> io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        if !crate::mkdir::single_name(name) || !name.as_bytes().starts_with(b".jwm-files-copy-") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        check_destination_protection(parent)?;
        let wrapper = open_dir(parent, name)?;
        if wrapper.identity() != expected {
            return Err(io::Error::other("copy wrapper identity changed"));
        }
        let stage = Self {
            parent,
            wrapper,
            name: name.to_owned(),
        };
        stage.check_wrapper()?;
        Ok(stage)
    }
    pub(super) fn name(&self) -> &OsStr {
        &self.name
    }

    pub(super) fn make_tree(&self) -> io::Result<DirectoryHandle> {
        self.check_wrapper()?;
        fs::mkdirat(&self.wrapper.fd, STAGED_ROOT, Mode::RWXU)?;
        open_dir(&self.wrapper, OsStr::new(STAGED_ROOT))
    }

    pub(super) fn check_wrapper(&self) -> io::Result<()> {
        check_destination_protection(self.parent)?;
        let named = open_dir(self.parent, &self.name)?;
        if named.identity() != self.wrapper.identity() || !private_wrapper(&named)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "copy staging folder changed",
            ));
        }
        Ok(())
    }

    pub(super) fn publish(&self, tree: &DirectoryHandle, final_name: &OsStr) -> io::Result<()> {
        self.publish_to(tree, self.parent, final_name)
    }

    pub(super) fn publish_to(
        &self,
        tree: &DirectoryHandle,
        destination: &DirectoryHandle,
        final_name: &OsStr,
    ) -> io::Result<()> {
        if !crate::mkdir::single_name(final_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a single final name",
            ));
        }
        let current = open_dir(&self.wrapper, OsStr::new(STAGED_ROOT))?;
        if current.identity() != tree.identity() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged folder changed",
            ));
        }
        self.check_wrapper()?;
        fs::renameat_with(
            &self.wrapper.fd,
            STAGED_ROOT,
            &destination.fd,
            final_name,
            RenameFlags::NOREPLACE,
        )?;
        Ok(())
    }

    pub(super) fn remove_empty_tree(&self, tree: &DirectoryHandle) -> io::Result<()> {
        self.check_wrapper()?;
        let current = open_dir(&self.wrapper, OsStr::new(STAGED_ROOT))?;
        if current.identity() != tree.identity() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged folder changed",
            ));
        }
        fs::unlinkat(&self.wrapper.fd, STAGED_ROOT, AtFlags::REMOVEDIR)?;
        Ok(())
    }

    pub(super) fn remove_empty_wrapper(&self) -> io::Result<()> {
        self.check_wrapper()?;
        fs::unlinkat(&self.parent.fd, &self.name, AtFlags::REMOVEDIR)?;
        Ok(())
    }
}
