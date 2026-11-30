//! Descriptor-checked locations for home and per-volume Trash.
use crate::{Cancellation, DirectoryHandle, FileIdentity};
use rustix::{
    fs::{self, Access, AtFlags, FileType, Mode, OFlags, StatxFlags},
    io::Errno,
    process::geteuid,
};
use std::{
    io,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug)]
enum Scope {
    Home,
    Volume {
        root: PathBuf,
        identity: FileIdentity,
        mount: u64,
        shared: Option<FileIdentity>,
    },
}

/// A read-only location proposal. Opening a panel never creates its folders.
#[derive(Clone, Debug)]
pub struct TrashLocation {
    root: PathBuf,
    base: PathBuf,
    scope: Scope,
}

fn absolute(path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

pub(crate) fn mount_id(handle: &DirectoryHandle) -> io::Result<u64> {
    let info = fs::statx(&handle.fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if info.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(info.stx_mnt_id)
}

pub(crate) fn same_mount(a: &DirectoryHandle, b: &DirectoryHandle) -> io::Result<()> {
    if a.identity().device != b.identity().device || mount_id(a)? != mount_id(b)? {
        return Err(Errno::XDEV.into());
    }
    Ok(())
}

fn check(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|_| io::ErrorKind::Interrupted.into())
}

pub(crate) fn controlled(handle: &DirectoryHandle) -> io::Result<()> {
    let stat = fs::fstat(&handle.fd)?;
    if stat.st_uid != geteuid().as_raw()
        || Mode::from_raw_mode(stat.st_mode).intersects(Mode::WGRP | Mode::WOTH)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(crate) fn open_child(parent: &DirectoryHandle, name: &str) -> io::Result<DirectoryHandle> {
    DirectoryHandle::from_directory_fd(fs::openat(
        &parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?)
}

fn writable(handle: &DirectoryHandle) -> io::Result<()> {
    fs::accessat(
        &handle.fd,
        ".",
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )?;
    Ok(())
}

fn home_mount(data_home: &Path) -> io::Result<DirectoryHandle> {
    absolute(data_home)?;
    let mut path = data_home;
    loop {
        match DirectoryHandle::open_without_symlinks(path) {
            Ok(handle) => return Ok(handle),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                path = path.parent().ok_or(io::ErrorKind::NotFound)?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn volume_root(
    path: &Path,
    held: &DirectoryHandle,
    cancel: &Cancellation,
) -> io::Result<(PathBuf, DirectoryHandle)> {
    absolute(path)?;
    let mut current = DirectoryHandle::open_without_symlinks(path)?;
    if current.identity() != held.identity() {
        return Err(io::Error::other("the selected directory changed"));
    }
    same_mount(&current, held)?;
    let source_mount = mount_id(&current)?;
    let mut shown = path.to_owned();
    while let Some(parent_path) = shown.parent() {
        check(cancel)?;
        let parent = open_child(&current, "..")?;
        if parent.identity() == current.identity() || mount_id(&parent)? != source_mount {
            break;
        }
        let displayed = DirectoryHandle::open_without_symlinks(parent_path)?;
        if displayed.identity() != parent.identity() {
            return Err(io::Error::other("the selected directory ancestors changed"));
        }
        shown = parent_path.to_owned();
        current = parent;
    }
    Ok((shown, current))
}

fn shared_root(root: &DirectoryHandle) -> io::Result<DirectoryHandle> {
    let shared = open_child(root, ".Trash")?;
    same_mount(root, &shared)?;
    let stat = fs::fstat(&shared.fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || !Mode::from_raw_mode(stat.st_mode).contains(Mode::SVTX)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(shared)
}

impl TrashLocation {
    pub fn home(data_home: &Path) -> io::Result<Self> {
        absolute(data_home)?;
        Ok(Self {
            root: data_home.join("Trash"),
            base: data_home.to_owned(),
            scope: Scope::Home,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn path_base(&self) -> &Path {
        &self.base
    }
    pub fn is_home(&self) -> bool {
        matches!(self.scope, Scope::Home)
    }
    pub fn volume_root(&self) -> Option<&Path> {
        match &self.scope {
            Scope::Home => None,
            Scope::Volume { root, .. } => Some(root),
        }
    }

    pub(crate) fn is_trash_path(&self, path: &Path) -> bool {
        if self.is_home() {
            path.starts_with(&self.root)
        } else {
            let uid = geteuid().as_raw();
            path.starts_with(self.base.join(".Trash"))
                || path.starts_with(self.base.join(format!(".Trash-{uid}")))
        }
    }

    fn volume(
        root: PathBuf,
        held: &DirectoryHandle,
        shared: Option<&DirectoryHandle>,
    ) -> io::Result<Self> {
        let uid = geteuid().as_raw().to_string();
        let trash = if shared.is_some() {
            root.join(".Trash").join(uid)
        } else {
            root.join(format!(".Trash-{uid}"))
        };
        Ok(Self {
            root: trash,
            base: root.clone(),
            scope: Scope::Volume {
                root,
                identity: held.identity(),
                mount: mount_id(held)?,
                shared: shared.map(DirectoryHandle::identity),
            },
        })
    }

    /// Select Home Trash on its mount, otherwise the volume's usable shared
    /// user Trash or private `.Trash-uid`. Resolution performs no writes.
    pub fn resolve_for_directory(
        data_home: &Path,
        displayed_parent: &Path,
        held_parent: &DirectoryHandle,
        cancel: &Cancellation,
    ) -> io::Result<Self> {
        check(cancel)?;
        let current = DirectoryHandle::open_without_symlinks(displayed_parent)?;
        if current.identity() != held_parent.identity() {
            return Err(io::Error::other("the selected directory changed"));
        }
        same_mount(&current, held_parent)?;
        if let Ok(home) = home_mount(data_home)
            && same_mount(&home, held_parent).is_ok()
        {
            return Self::home(data_home);
        }
        let (path, root) = volume_root(displayed_parent, held_parent, cancel)?;
        if let Ok(shared) = shared_root(&root) {
            let candidate = Self::volume(path.clone(), &root, Some(&shared))?;
            if candidate.parent_for_write(cancel).is_ok() {
                return Ok(candidate);
            }
        }
        let candidate = Self::volume(path, &root, None)?;
        candidate.parent_for_write(cancel)?;
        Ok(candidate)
    }

    /// Existing valid locations for the directory's mount, including both
    /// supported per-volume schemes when both contain a user's Trash.
    pub fn available_for_directory(
        data_home: &Path,
        displayed_parent: &Path,
        held_parent: &DirectoryHandle,
        cancel: &Cancellation,
    ) -> io::Result<Vec<Self>> {
        check(cancel)?;
        let (path, root) = volume_root(displayed_parent, held_parent, cancel)?;
        let mut locations = Vec::new();
        if let Ok(home) = home_mount(data_home)
            && same_mount(&home, held_parent).is_ok()
        {
            locations.push(Self::home(data_home)?);
        }
        if let Ok(shared) = shared_root(&root) {
            let location = Self::volume(path.clone(), &root, Some(&shared))?;
            if location.open_existing_root(cancel).is_ok() {
                locations.push(location);
            }
        }
        let location = Self::volume(path, &root, None)?;
        if location.open_existing_root(cancel).is_ok() {
            locations.push(location);
        }
        Ok(locations)
    }

    pub fn revalidate(&self, cancel: &Cancellation) -> io::Result<()> {
        check(cancel)?;
        if let Scope::Volume {
            root,
            identity,
            mount,
            shared,
        } = &self.scope
        {
            let current = DirectoryHandle::open_without_symlinks(root)?;
            if current.identity() != *identity || mount_id(&current)? != *mount {
                return Err(io::Error::other(
                    "the Trash volume changed or was unmounted",
                ));
            }
            if let Some(identity) = shared
                && shared_root(&current)?.identity() != *identity
            {
                return Err(io::Error::other("the shared Trash directory changed"));
            }
        }
        Ok(())
    }

    pub(crate) fn parent_for_write(&self, cancel: &Cancellation) -> io::Result<DirectoryHandle> {
        self.revalidate(cancel)?;
        let parent_path = self.root.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = DirectoryHandle::open_without_symlinks(parent_path)?;
        if self.is_home() {
            controlled(&parent)?;
        } else if let Scope::Volume {
            identity,
            mount,
            shared,
            ..
        } = &self.scope
            && (parent.identity() != shared.unwrap_or(*identity) || mount_id(&parent)? != *mount)
        {
            return Err(io::Error::other("the selected Trash parent changed"));
        }
        if let Ok(existing) = self.open_existing_root(cancel) {
            writable(&existing)?;
            for name in ["files", "info"] {
                match open_child(&existing, name) {
                    Ok(child) => {
                        controlled(&child)?;
                        same_mount(&existing, &child)?;
                        writable(&child)?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        } else {
            match fs::statat(
                &parent.fd,
                self.root.file_name().unwrap(),
                AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Err(Errno::NOENT) => writable(&parent)?,
                Err(error) => return Err(error.into()),
                Ok(_) => return Err(io::Error::other("the user's Trash is not a safe directory")),
            }
        }
        Ok(parent)
    }

    pub(crate) fn open_existing_root(&self, cancel: &Cancellation) -> io::Result<DirectoryHandle> {
        self.revalidate(cancel)?;
        let root = DirectoryHandle::open_without_symlinks(&self.root)?;
        controlled(&root)?;
        if let Scope::Volume { mount, .. } = self.scope
            && mount_id(&root)? != mount
        {
            return Err(Errno::XDEV.into());
        }
        Ok(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FileKind, HomeTrashWriteOutcome, RegularMoveSource, parse_trash_info, trash_item_at,
    };
    use std::{
        fs as files,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn home_resolution_is_read_only_and_uses_the_existing_ancestor_mount() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("jwm-trash-location-{}-{nonce}", std::process::id()));
        files::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let parent = DirectoryHandle::open(&root).unwrap();
        let data = root.join("absent/data");
        let location =
            TrashLocation::resolve_for_directory(&data, &root, &parent, &Cancellation::default())
                .unwrap();
        assert!(location.is_home());
        assert_eq!(location.root(), data.join("Trash"));
        assert!(!data.exists());
        files::remove_dir(root).unwrap();
    }

    #[test]
    #[ignore = "requires a disposable mounted volume in JWM_FILE_TRASH_VOLUME"]
    fn volume_writer_selects_both_schemes_preserves_raw_paths_and_refuses_aliases() {
        let volume = PathBuf::from(std::env::var_os("JWM_FILE_TRASH_VOLUME").unwrap());
        let marker = volume.join("jwm-trash-test-only");
        files::create_dir(&marker).unwrap();
        files::set_permissions(&marker, files::Permissions::from_mode(0o700)).unwrap();
        let data =
            std::env::temp_dir().join(format!("jwm-trash-volume-home-{}", std::process::id()));
        files::DirBuilder::new().mode(0o700).create(&data).unwrap();
        let held = DirectoryHandle::open(&marker).unwrap();
        let uid = geteuid().as_raw().to_string();
        let private = volume.join(format!(".Trash-{uid}"));
        let shared = volume.join(".Trash");
        assert!(
            !private.exists() && !shared.exists(),
            "fixture must start with no Trash"
        );
        let cancel = Cancellation::default();
        let location =
            TrashLocation::resolve_for_directory(&data, &marker, &held, &cancel).unwrap();
        assert!(!location.is_home());
        assert_eq!(location.root(), private);
        assert!(!private.exists(), "resolution writes nothing");
        let raw = std::ffi::OsStr::from_bytes(b"exact %\x80");
        let original = marker.join(raw);
        files::write(&original, b"private payload").unwrap();
        let stat = files::symlink_metadata(&original).unwrap();
        let outcome = trash_item_at(
            &location,
            RegularMoveSource {
                parent: &held,
                displayed_parent: &marker,
                name: raw,
                identity: FileIdentity {
                    device: stat.dev(),
                    inode: stat.ino(),
                },
            },
            FileKind::Regular,
            "2026-11-30T13:00:00",
            &cancel,
        )
        .unwrap();
        let HomeTrashWriteOutcome::Moved { storage_key } = outcome else {
            panic!("unverified writer");
        };
        let mut sidecar = storage_key.clone();
        sidecar.push(".trashinfo");
        let metadata = files::read(private.join("info").join(sidecar)).unwrap();
        assert!(metadata.starts_with(b"[Trash Info]\nPath=jwm-trash-test-only/exact%20%25%80\n"));
        assert_eq!(
            parse_trash_info(&metadata, &location).unwrap().original,
            original
        );
        assert!(!original.exists());
        files::create_dir(&shared).unwrap();
        files::set_permissions(&shared, files::Permissions::from_mode(0o1777)).unwrap();
        let preferred =
            TrashLocation::resolve_for_directory(&data, &marker, &held, &cancel).unwrap();
        assert_eq!(preferred.root(), shared.join(&uid));
        assert!(!preferred.root().exists());
        let directory = marker.join("folder");
        files::create_dir(&directory).unwrap();
        files::write(directory.join("payload"), b"directory contents").unwrap();
        let stat = files::symlink_metadata(&directory).unwrap();
        let result = trash_item_at(
            &preferred,
            RegularMoveSource {
                parent: &held,
                displayed_parent: &marker,
                name: std::ffi::OsStr::new("folder"),
                identity: FileIdentity {
                    device: stat.dev(),
                    inode: stat.ino(),
                },
            },
            FileKind::Directory,
            "2026-11-30T13:01:00",
            &cancel,
        )
        .unwrap();
        let HomeTrashWriteOutcome::Moved { storage_key } = result else {
            panic!("unverified shared writer")
        };
        assert_eq!(
            files::read(
                preferred
                    .root()
                    .join("files")
                    .join(storage_key)
                    .join("payload")
            )
            .unwrap(),
            b"directory contents"
        );
        let available =
            TrashLocation::available_for_directory(&data, &marker, &held, &cancel).unwrap();
        assert_eq!(available.len(), 2);
        assert_eq!(available[0].root(), preferred.root());
        assert_eq!(available[1].root(), location.root());
        let own_payload = format!(".Trash-{uid}/files/item");
        for bad in [
            "../outside",
            "/outside-this-mount/item",
            own_payload.as_str(),
        ] {
            let record = format!("[Trash Info]\nPath={bad}\nDeletionDate=2026-11-30T13:00:00\n");
            assert!(parse_trash_info(record.as_bytes(), &location).is_none());
        }
        files::set_permissions(&shared, files::Permissions::from_mode(0o0777)).unwrap();
        assert!(preferred.revalidate(&cancel).is_err());
        assert_eq!(
            TrashLocation::resolve_for_directory(&data, &marker, &held, &cancel)
                .unwrap()
                .root(),
            private
        );
        files::remove_dir_all(shared).unwrap();
        files::remove_dir_all(&private).unwrap();
        std::os::unix::fs::symlink(&data, &private).unwrap();
        assert!(TrashLocation::resolve_for_directory(&data, &marker, &held, &cancel).is_err());
        files::remove_file(private).unwrap();
        files::remove_dir(marker).unwrap();
        files::remove_dir(data).unwrap();
    }
}
