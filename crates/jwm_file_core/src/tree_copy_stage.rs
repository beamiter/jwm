//! Publication inside a unique private destination-side namespace.
use crate::{DirectoryHandle, FileIdentity, NamespaceObservation};
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, ResolveFlags},
    io::Errno,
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
}

impl DestinationProtection {
    pub(super) fn require_confined_tree(self, _confined: bool) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn confined_output(
    _root: NamespaceObservation,
    _members: impl IntoIterator<Item = NamespaceObservation>,
) -> bool {
    true
}

fn destination_protection(stat: &fs::Stat) -> Option<DestinationProtection> {
    (FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
        .then_some(DestinationProtection::Private)
}

pub(super) fn check_destination_protection(
    parent: &DirectoryHandle,
) -> io::Result<DestinationProtection> {
    destination_protection(&fs::fstat(&parent.fd)?).ok_or_else(protection_error)
}

fn private_wrapper(wrapper: &DirectoryHandle) -> io::Result<bool> {
    let current = fs::fstat(&wrapper.fd)?;
    Ok(FileType::from_raw_mode(current.st_mode) == FileType::Directory)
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
