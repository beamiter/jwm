use super::{NoteDigest, ReplicaLock};
use jwm_content_core::FileVersion;
use rustix::fs::{Mode, OFlags, openat};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Debug, Eq, PartialEq)]
pub struct ManifestNote {
    /// Exact local name relative to the selected notebook. Not a shell string.
    pub relative_path: PathBuf,
    pub bytes: u64,
    pub digest: NoteDigest,
}

const MAX_DIRECTORY_DEPTH: usize = 16;
const MAX_ENTRIES: usize = 16_384;
const MAX_NOTE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_NOTEBOOK_BYTES: u64 = 64 * 1024 * 1024;

fn rejected(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Inventory an authorized, local notebook under its lock. Only visible UTF-8
/// Markdown and text notes are in scope; an incomplete inventory is an error,
/// not a partial list that can be mistaken for deletions. File bodies are not
/// retained. Each entry is a witness for a later read, not authority to write.
pub fn read_manifest(
    root: &File,
    lock: &ReplicaLock,
    mut checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<Vec<ManifestNote>> {
    if !lock.matches_root(root)? {
        return Err(rejected("notebook lock does not match the root"));
    }
    let mut state = Inventory {
        visited: 0,
        bytes: 0,
        notes: Vec::new(),
    };
    state.walk(root, Path::new(""), 0, &mut checkpoint)?;
    state
        .notes
        .sort_unstable_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(state.notes)
}

struct Inventory {
    visited: usize,
    bytes: u64,
    notes: Vec<ManifestNote>,
}

impl Inventory {
    fn walk(
        &mut self,
        directory: &File,
        relative: &Path,
        depth: usize,
        checkpoint: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        if depth > MAX_DIRECTORY_DEPTH {
            return Err(rejected("notebook depth limit exceeded"));
        }
        let before = FileVersion::from(&directory.metadata()?);
        let anchor = format!("/proc/self/fd/{}", directory.as_raw_fd());
        for entry in fs::read_dir(anchor)? {
            checkpoint()?;
            self.visited += 1;
            if self.visited > MAX_ENTRIES {
                return Err(rejected("notebook entry limit exceeded"));
            }
            let entry = entry?;
            let name = entry.file_name();
            let Some(utf8) = name.to_str() else {
                return Err(rejected("notebook contains non-UTF-8 names"));
            };
            if utf8.starts_with('.') {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                return Err(rejected("notebook contains a symbolic link"));
            }
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let path = relative.join(&name);
            if file_type.is_dir() {
                let child = File::from(openat(
                    directory,
                    &name,
                    flags | OFlags::DIRECTORY,
                    Mode::empty(),
                )?);
                self.walk(&child, &path, depth + 1, checkpoint)?;
            } else if path.extension().is_some_and(|ext| {
                ["md", "markdown", "txt"]
                    .iter()
                    .any(|suffix| ext.eq_ignore_ascii_case(suffix))
            }) {
                if !file_type.is_file() {
                    return Err(rejected("notebook member is not a regular file"));
                }
                let pinned = File::from(openat(
                    directory,
                    &name,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?);
                let metadata = pinned.metadata()?;
                if !metadata.is_file() || metadata.nlink() != 1 {
                    return Err(rejected("notebook member changed or is hard-linked"));
                }
                let file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
                if FileVersion::from(&file.metadata()?) != FileVersion::from(&metadata) {
                    return Err(rejected("notebook member changed before reading"));
                }
                self.scan_note(file, path, checkpoint)?;
            }
        }
        if FileVersion::from(&directory.metadata()?) != before {
            return Err(rejected("notebook directory changed while listing"));
        }
        checkpoint()
    }

    fn scan_note(
        &mut self,
        file: File,
        relative_path: PathBuf,
        checkpoint: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        let original = file.metadata()?;
        if !original.is_file() || original.nlink() != 1 {
            return Err(rejected("notebook member changed or is hard-linked"));
        }
        let size = original.len();
        if size > MAX_NOTE_BYTES || size > MAX_NOTEBOOK_BYTES.saturating_sub(self.bytes) {
            return Err(rejected("notebook byte limit exceeded"));
        }
        let mut limited = (&file).take(size + 1);
        let mut buffer = [0_u8; 32 * 1024];
        let mut hash = Sha256::new();
        let mut actual = 0;
        loop {
            checkpoint()?;
            let count = limited.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            actual += count as u64;
            hash.update(&buffer[..count]);
        }
        if actual != size || FileVersion::from(&file.metadata()?) != FileVersion::from(&original) {
            return Err(rejected("notebook member changed while reading"));
        }
        self.bytes += size;
        self.notes.push(ManifestNote {
            relative_path,
            bytes: size,
            digest: hash.finalize().into(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "notes-inventory-{}",
                crate::markdown::new_id().unwrap()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn open(&self) -> File {
            File::open(&self.0).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn hashes_exact_nested_note_bytes_without_index_or_hidden_data() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("研究")).unwrap();
        fs::create_dir(fixture.0.join(".private")).unwrap();
        let expected = b"\xef\xbb\xbfline\r\n";
        fs::write(fixture.0.join("研究/a.MD"), expected).unwrap();
        fs::write(fixture.0.join(".private/token.txt"), b"hidden").unwrap();
        fs::write(fixture.0.join("cache.sqlite"), b"ignored").unwrap();
        fs::write(fixture.0.join("b.txt"), b"").unwrap();
        let fd = fixture.open();
        let guard = ReplicaLock::try_acquire(&fd).unwrap();
        let notes = read_manifest(&fd, &guard, || Ok(())).unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].relative_path, Path::new("b.txt"));
        assert_eq!(
            notes[1],
            ManifestNote {
                relative_path: "研究/a.MD".into(),
                bytes: expected.len() as u64,
                digest: Sha256::digest(expected).into(),
            }
        );
        assert_eq!(fs::read(fixture.0.join("研究/a.MD")).unwrap(), expected);
    }

    #[test]
    fn incomplete_and_untrusted_observations_never_return_a_manifest() {
        let fixture = Fixture::new();
        let other = Fixture::new();
        fs::write(fixture.0.join("valid.md"), b"note").unwrap();
        let fd = fixture.open();
        let guard = ReplicaLock::try_acquire(&fd).unwrap();
        assert!(read_manifest(&other.open(), &guard, || Ok(())).is_err());
        assert_eq!(
            read_manifest(&fd, &guard, || Err(io::ErrorKind::Interrupted.into()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let too_large = fixture.0.join("large.md");
        File::create(&too_large)
            .unwrap()
            .set_len(MAX_NOTE_BYTES + 1)
            .unwrap();
        assert!(read_manifest(&fd, &guard, || Ok(())).is_err());
        fs::remove_file(&too_large).unwrap();
        let alias = fixture.0.join("alias");
        symlink(&other.0, &alias).unwrap();
        assert!(read_manifest(&fd, &guard, || Ok(())).is_err());
        fs::remove_file(&alias).unwrap();
        fs::hard_link(fixture.0.join("valid.md"), other.0.join("copy.md")).unwrap();
        assert!(read_manifest(&fd, &guard, || Ok(())).is_err());
    }

    #[test]
    fn in_place_edit_during_hash_is_not_reported_as_stable() {
        let fixture = Fixture::new();
        let path = fixture.0.join("race.md");
        fs::write(&path, b"before").unwrap();
        let fd = fixture.open();
        let guard = ReplicaLock::try_acquire(&fd).unwrap();
        let mut checkpoints = 0;
        let found = read_manifest(&fd, &guard, || {
            checkpoints += 1;
            if checkpoints == 2 {
                fs::write(&path, b"longer new content")?;
            }
            Ok(())
        });
        assert!(found.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"longer new content");
    }
}
