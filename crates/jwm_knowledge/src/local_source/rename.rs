//! A bounded sibling lookup for a known, birth-time-backed source identity.

use super::{
    Binding, FileVersion, LocalIdentity, LocalSourceError, PinnedFile, WITHIN_ROOT, file_identity,
    open_root, pin, valid_relative,
};
use jwm_file_core::Cancellation;
use rustix::{
    fs::{self, Dir, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::OsStr,
    fs::File,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

const MAX_SIBLINGS: usize = 2048;

pub(crate) struct RenamedRoute<'a> {
    root: &'a Path,
    root_identity: LocalIdentity,
    parent_path: &'a Path,
    old_name: &'a OsStr,
    relative: PathBuf,
    parent_version: FileVersion,
    source_key: &'a [u8],
    _root: File,
    _parent: File,
    leaf: File,
}

impl<'a> RenamedRoute<'a> {
    pub(crate) fn discover(
        root: &'a Path,
        root_identity: LocalIdentity,
        old: &'a Path,
        source_key: &'a [u8],
        cancel: &Cancellation,
    ) -> Result<Option<Self>, LocalSourceError> {
        check_active(cancel)?;
        if source_key.len() != LocalIdentity::KEY_BYTES
            || source_key[16] != 1
            || root_identity.birth_time.is_none()
        {
            return Ok(None);
        }
        if !valid_relative(old.as_os_str().as_bytes()) {
            return Err(LocalSourceError::InvalidPath);
        }
        let old_name = old.file_name().ok_or(LocalSourceError::InvalidPath)?;
        let relative_parent = old.parent().ok_or(LocalSourceError::InvalidPath)?;
        let parent_path = if relative_parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative_parent
        };
        let (held_root, current_root) = open_root(root)?;
        if current_root != root_identity {
            return Err(LocalSourceError::Changed);
        }
        let parent = open_parent(&held_root, parent_path)?;
        let parent_version = FileVersion::from(&parent.metadata()?);
        if !absent(&parent, old_name)? {
            return Ok(None);
        }

        let source_inode = u64::from_le_bytes(source_key[8..16].try_into().unwrap());
        let mut count = 0;
        let mut found = None;
        for entry in Dir::read_from(&parent)? {
            check_active(cancel)?;
            let entry = entry?;
            let raw = entry.file_name().to_bytes();
            if matches!(raw, b"." | b"..") {
                continue;
            }
            count += 1;
            if count > MAX_SIBLINGS {
                return Ok(None);
            }
            // Use the entry inode only to reject irrelevant names. Open and
            // check the full birth-time identity before accepting a candidate.
            if entry.ino() != source_inode {
                continue;
            }
            let name = OsStr::from_bytes(raw);
            let leaf = File::from(open_leaf(&parent, name)?);
            let metadata = leaf.metadata()?;
            if !metadata.is_file()
                || file_identity(&leaf, FileVersion::from(&metadata)).key_bytes() != source_key
            {
                continue;
            }
            // A surviving hard link, even outside the scanned parent, is
            // insufficient evidence of a unique new route.
            if found.is_some() || metadata.nlink() != 1 {
                return Ok(None);
            }
            found = Some((relative_parent.join(name), leaf));
        }
        let Some((relative, leaf)) = found else {
            return Ok(None);
        };
        let route = Self {
            root,
            root_identity,
            parent_path,
            old_name,
            relative,
            parent_version,
            source_key,
            _root: held_root,
            _parent: parent,
            leaf,
        };
        route.verify_parent(cancel)?;
        Ok(Some(route))
    }

    pub(crate) fn relative(&self) -> &Path {
        &self.relative
    }

    pub(crate) fn pin(
        &self,
        max_bytes: usize,
        cancel: &Cancellation,
    ) -> Result<PinnedFile<'_>, LocalSourceError> {
        pin(
            self.root,
            self.root_identity,
            &self.relative,
            Some(Binding::Saved {
                identity_key: self.source_key,
                version_key: None,
            }),
            max_bytes,
            cancel,
        )
    }

    pub(crate) fn verify(
        &self,
        pinned: &PinnedFile<'_>,
        cancel: &Cancellation,
    ) -> Result<(), LocalSourceError> {
        pinned.verify(cancel)?;
        self.verify_parent(cancel)?;
        let metadata = self.leaf.metadata()?;
        if pinned.relative != self.relative
            || pinned.root != self.root
            || pinned.identity().key_bytes() != self.source_key
            || metadata.nlink() != 1
            || FileVersion::from(&metadata) != pinned.version()
        {
            return Err(LocalSourceError::Changed);
        }
        check_active(cancel)
    }

    fn verify_parent(&self, cancel: &Cancellation) -> Result<(), LocalSourceError> {
        check_active(cancel)?;
        let (named_root, identity) = open_root(self.root)?;
        if identity != self.root_identity {
            return Err(LocalSourceError::Changed);
        }
        let parent = open_parent(&named_root, self.parent_path)?;
        if FileVersion::from(&parent.metadata()?) != self.parent_version
            || !absent(&parent, self.old_name)?
            || FileVersion::from(&parent.metadata()?) != self.parent_version
        {
            return Err(LocalSourceError::Changed);
        }
        check_active(cancel)
    }
}

fn open_parent(root: &File, relative: &Path) -> Result<File, LocalSourceError> {
    Ok(File::from(fs::openat2(
        root,
        relative,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_ROOT,
    )?))
}

fn open_leaf(parent: &File, name: &OsStr) -> rustix::io::Result<rustix::fd::OwnedFd> {
    fs::openat2(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_ROOT,
    )
}

fn absent(parent: &File, name: &OsStr) -> Result<bool, LocalSourceError> {
    match open_leaf(parent, name) {
        Ok(_) => Ok(false),
        Err(Errno::NOENT) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn check_active(cancel: &Cancellation) -> Result<(), LocalSourceError> {
    cancel.check().map_err(|_| LocalSourceError::Cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn sibling_discovery_rejects_reappearing_old_name_links_and_an_incomplete_scan() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let directory = Fixture(std::env::temp_dir().join(format!(
            "jwm-rename-siblings-{}",
            crate::markdown::new_id().unwrap(),
        )));
        fs::create_dir(&directory.0).unwrap();
        let old = Path::new("old.md");
        let previous = directory.0.join(old);
        let renamed = directory.0.join("renamed.md");
        fs::write(&previous, "original").unwrap();
        let cancel = Cancellation::default();
        let root = super::super::root_identity(&directory.0).unwrap();
        let original = super::super::read_text(&directory.0, root, old, 32, &cancel).unwrap();
        let key = original.identity.key_bytes();
        let discover = || RenamedRoute::discover(&directory.0, root, old, &key, &cancel);
        fs::rename(&previous, &renamed).unwrap();
        if root.birth_time.is_none() || original.identity.birth_time.is_none() {
            assert!(discover().unwrap().is_none());
            return;
        }
        let route = discover().unwrap().unwrap();
        let pinned = route.pin(32, &cancel).unwrap();
        route.verify(&pinned, &cancel).unwrap();
        fs::write(&previous, "same old name replacement").unwrap();
        assert!(matches!(
            route.verify(&pinned, &cancel),
            Err(LocalSourceError::Changed)
        ));
        assert!(discover().unwrap().is_none());
        fs::remove_file(&previous).unwrap();
        fs::hard_link(&renamed, directory.0.join("alias.md")).unwrap();
        assert!(discover().unwrap().is_none());
        fs::remove_file(directory.0.join("alias.md")).unwrap();

        let mut no_birth = key;
        no_birth[16..].fill(0);
        assert!(
            RenamedRoute::discover(&directory.0, root, old, &no_birth, &cancel)
                .unwrap()
                .is_none()
        );
        for i in 0..MAX_SIBLINGS {
            File::create(directory.0.join(format!("neighbor-{i}"))).unwrap();
        }
        assert!(discover().unwrap().is_none());
    }
}
