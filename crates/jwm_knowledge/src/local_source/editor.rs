//! Optimistic replacement of a text source through pinned directory handles.

use super::{LocalIdentity, LocalSourceError, LocalText, WITHIN_ROOT, open_root, read_text};
use jwm_content_core::FileVersion;
use jwm_file_core::Cancellation;
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

/// An edit carries the relative path, exact version and original bytes that
/// were displayed together with the proposed replacement.
pub struct TextEdit<'a> {
    pub relative: &'a Path,
    pub expected: FileVersion,
    pub original: &'a str,
    pub edited: &'a str,
}

/// Save exactly the revision displayed by an editor. A changed original is
/// restored after the exchange and reported as a conflict, leaving the draft
/// available for review. All paths are relative to the witnessed root.
pub fn save_text(
    root: &Path,
    expected_root: LocalIdentity,
    edit: TextEdit<'_>,
    max_bytes: usize,
    cancel: &Cancellation,
) -> Result<LocalText, LocalSourceError> {
    save_text_with_publish(root, expected_root, edit, max_bytes, cancel, |_, _| Ok(()))
}

pub fn save_text_with_publish(
    root: &Path,
    expected_root: LocalIdentity,
    edit: TextEdit<'_>,
    max_bytes: usize,
    cancel: &Cancellation,
    publish: impl FnOnce(&LocalText, &LocalText) -> Result<(), LocalSourceError>,
) -> Result<LocalText, LocalSourceError> {
    let TextEdit {
        relative,
        expected,
        original,
        edited,
    } = edit;
    if edited.len() > max_bytes {
        return Err(LocalSourceError::TooLarge { max_bytes });
    }
    let before = read_text(root, expected_root, relative, max_bytes, cancel)?;
    if before.version != expected || before.text != original {
        return Err(LocalSourceError::Changed);
    }
    let (root_fd, identity) = open_root(root)?;
    if identity != expected_root {
        return Err(LocalSourceError::Changed);
    }
    let parent_path = relative.parent().ok_or(LocalSourceError::InvalidPath)?;
    let name = relative.file_name().ok_or(LocalSourceError::InvalidPath)?;
    let token = if parent_path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent_path
    };
    let parent = File::from(fs::openat2(
        &root_fd,
        token,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_ROOT,
    )?);
    let source = File::from(fs::openat2(
        &parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        WITHIN_ROOT,
    )?);
    let metadata = source.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || FileVersion::from(&metadata) != expected {
        return Err(LocalSourceError::Changed);
    }
    let scratch = format!(
        ".jwm-editor-{}",
        crate::markdown::new_id().map_err(|error| std::io::Error::other(error.to_string()))?
    );
    let mut stage = File::from(fs::openat(
        &parent,
        scratch.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::from_raw_mode(0o600),
    )?);
    let result = (|| {
        stage.write_all(edited.as_bytes())?;
        stage.set_permissions(std::fs::Permissions::from_mode(
            metadata.permissions().mode() & 0o7777,
        ))?;
        stage.sync_all()?;
        cancel.check().map_err(|_| LocalSourceError::Cancelled)?;
        let current = read_text(root, expected_root, relative, max_bytes, cancel)?;
        if current.version != expected || current.text != original {
            return Err(LocalSourceError::Changed);
        }
        fs::renameat_with(
            &parent,
            scratch.as_str(),
            &parent,
            name,
            RenameFlags::EXCHANGE,
        )?;
        let commit = (|| {
            let displaced = File::from(fs::openat2(
                &parent,
                scratch.as_str(),
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
                WITHIN_ROOT,
            )?);
            let actual_metadata = displaced.metadata()?;
            if !actual_metadata.is_file() || actual_metadata.nlink() != 1 {
                return Err(LocalSourceError::Changed);
            }
            let mut text = String::new();
            (&displaced)
                .take(max_bytes as u64 + 1)
                .read_to_string(&mut text)?;
            let actual = FileVersion::from(&actual_metadata);
            // Exchange changes ctime, but the original inode, size, mtime and
            // exact bytes must still be the baseline verified by the editor.
            if actual.cache_key_bytes()[..40] != expected.cache_key_bytes()[..40]
                || text != original
            {
                return Err(LocalSourceError::Changed);
            }
            let current_root = super::root_identity(root)?;
            if current_root != expected_root {
                return Err(LocalSourceError::Changed);
            }
            let saved = read_text(
                root,
                expected_root,
                relative,
                max_bytes,
                &Cancellation::default(),
            )?;
            let staged_metadata = stage.metadata()?;
            if saved.version.identity() != (staged_metadata.dev(), staged_metadata.ino())
                || saved.text != edited
            {
                return Err(LocalSourceError::Changed);
            }
            parent.sync_all()?;
            publish(&before, &saved)?;
            Ok(saved)
        })();
        if commit.is_err() {
            // An exchanged symlink/FIFO or a failed read is rolled back through
            // the pinned parent as well. Never open that object for writing.
            if let Ok(target) = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                let staged = stage.metadata()?;
                if (target.st_dev, target.st_ino) == (staged.dev(), staged.ino()) {
                    fs::renameat_with(
                        &parent,
                        scratch.as_str(),
                        &parent,
                        name,
                        RenameFlags::EXCHANGE,
                    )?;
                    parent.sync_all()?;
                }
            }
        }
        commit
    })();
    // On success scratch is the superseded baseline. On an ordinary conflict
    // before/exchange rollback it is our unpublished stage. Unknown foreign
    // entries are retained rather than removed.
    if let Ok(stat) = fs::statat(&parent, scratch.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
        use std::os::unix::fs::MetadataExt;
        let own = stage.metadata()?;
        let baseline = source.metadata()?;
        if (stat.st_dev, stat.st_ino) == (own.dev(), own.ino())
            || result.is_ok() && (stat.st_dev, stat.st_ino) == (baseline.dev(), baseline.ino())
        {
            let _ = fs::unlinkat(&parent, scratch.as_str(), AtFlags::empty());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn save_replaces_only_the_verified_baseline() {
        let root = std::env::temp_dir().join(format!(
            "jwm-editor-save-{}",
            crate::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("report.tsx"), "original").unwrap();
        let identity = super::super::root_identity(&root).unwrap();
        let cancel = Cancellation::default();
        let text = read_text(&root, identity, Path::new("report.tsx"), 4096, &cancel).unwrap();
        let saved = save_text(
            &root,
            identity,
            TextEdit {
                relative: Path::new("report.tsx"),
                expected: text.version,
                original: &text.text,
                edited: "edited",
            },
            4096,
            &cancel,
        )
        .unwrap();
        assert_eq!(saved.text, "edited");
        std::fs::write(root.join("report.tsx"), "external").unwrap();
        assert!(
            save_text(
                &root,
                identity,
                TextEdit {
                    relative: Path::new("report.tsx"),
                    expected: saved.version,
                    original: &saved.text,
                    edited: "lost update",
                },
                4096,
                &cancel
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("report.tsx")).unwrap(),
            "external"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn publication_failure_restores_original_and_preserves_mode() {
        let root = std::env::temp_dir().join(format!(
            "jwm-editor-rollback-{}",
            crate::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("report.tsx");
        std::fs::write(&path, "baseline").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
        let identity = super::super::root_identity(&root).unwrap();
        let cancel = Cancellation::default();
        let baseline = read_text(&root, identity, Path::new("report.tsx"), 4096, &cancel).unwrap();
        assert!(
            save_text_with_publish(
                &root,
                identity,
                TextEdit {
                    relative: Path::new("report.tsx"),
                    expected: baseline.version,
                    original: &baseline.text,
                    edited: "candidate",
                },
                4096,
                &cancel,
                |_, _| Err(LocalSourceError::Changed)
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "baseline");
        let after = read_text(&root, identity, Path::new("report.tsx"), 4096, &cancel).unwrap();
        save_text(
            &root,
            identity,
            TextEdit {
                relative: Path::new("report.tsx"),
                expected: after.version,
                original: &after.text,
                edited: "saved",
            },
            4096,
            &cancel,
        )
        .unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o751);
        std::fs::hard_link(&path, root.join("alias.tsx")).unwrap();
        let current = read_text(&root, identity, Path::new("report.tsx"), 4096, &cancel).unwrap();
        assert!(
            save_text(
                &root,
                identity,
                TextEdit {
                    relative: Path::new("report.tsx"),
                    expected: current.version,
                    original: &current.text,
                    edited: "hardlink change",
                },
                4096,
                &cancel
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("alias.tsx")).unwrap(),
            "saved"
        );
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }
}
