//! Read one offered note without publishing or acknowledging any write.
use super::{
    LocalRootWitness, ManifestEntry, ReplicaLock,
    wire::{MAX_NOTE_BYTES, valid_leaf},
};
use jwm_content_core::FileVersion;
use rustix::fs::{Mode, OFlags, openat};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, MetadataExt},
    },
};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// A complete response must match the offered size and hash, including BOM
/// and line endings. Partial or trailing data is not a note or an acknowledgement.
pub fn decode_note_body<'a>(frame: &'a [u8], expected: &ManifestEntry) -> io::Result<&'a [u8]> {
    if frame.first() != Some(&b'N') || expected.bytes > MAX_NOTE_BYTES {
        return Err(invalid());
    }
    let length = u32::from_be_bytes(
        frame
            .get(1..5)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?,
    ) as u64;
    let body = frame.get(5..).ok_or_else(invalid)?;
    if length != expected.bytes
        || body.len() as u64 != length
        || <super::NoteDigest>::from(Sha256::digest(body)) != expected.digest
    {
        return Err(invalid());
    }
    Ok(body)
}

fn pin(root: &File, name: &str) -> io::Result<File> {
    Ok(File::from(openat(
        root,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

/// A private, session-bound witness of the exact inode/version that supplied
/// the body. Keep its readable descriptor alive to prevent inode reuse.
/// Never serialize local inode metadata or reopen a different file as success.
pub struct OfferedNoteWitness {
    root: LocalRootWitness,
    name: String,
    expected: ManifestEntry,
    version: FileVersion,
    file: File,
}

impl OfferedNoteWitness {
    fn check_named(&self, root: &File, lock: &ReplicaLock) -> io::Result<()> {
        if LocalRootWitness::from_file(root)? != self.root || !lock.matches_root(root)? {
            return Err(invalid());
        }
        for metadata in [self.file.metadata()?, pin(root, &self.name)?.metadata()?] {
            if !metadata.is_file()
                || metadata.nlink() != 1
                || FileVersion::from(&metadata) != self.version
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    /// Fresh exact read using the *same* descriptor/version. A replacement
    /// with identical content is rejected. A successful observation does
    /// not prevent an external edit after this check.
    pub fn revalidate(
        &self,
        root: &File,
        lock: &ReplicaLock,
        mut checkpoint: impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        checkpoint()?;
        self.check_named(root, lock)?;
        let mut hash = Sha256::new();
        let mut count = 0;
        let mut buffer = [0; 32 * 1024];
        loop {
            checkpoint()?;
            let limit = (self.expected.bytes + 1 - count).min(buffer.len() as u64) as usize;
            if limit == 0 {
                return Err(invalid());
            }
            let n = self.file.read_at(&mut buffer[..limit], count)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
            count += n as u64;
        }
        if count != self.expected.bytes
            || <super::NoteDigest>::from(hash.finalize()) != self.expected.digest
        {
            return Err(invalid());
        }
        checkpoint()?;
        self.check_named(root, lock)
    }
}

/// Read only a top-level offered visible note under the matching root lock.
/// The caller must reauthorize the configured root and replica before and
/// after this read. Exact content agreement is not proof of a common base.
pub fn read_offered_note(
    root: &File,
    lock: &ReplicaLock,
    name: &str,
    expected: &ManifestEntry,
    mut checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<(Vec<u8>, OfferedNoteWitness)> {
    if !valid_leaf(name) || expected.bytes > MAX_NOTE_BYTES || !lock.matches_root(root)? {
        return Err(invalid());
    }
    checkpoint()?;
    let pinned = pin(root, name)?;
    let metadata = pinned.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() != expected.bytes {
        return Err(invalid());
    }
    let version = FileVersion::from(&metadata);
    let file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
    if FileVersion::from(&file.metadata()?) != version {
        return Err(invalid());
    }
    let mut limited = (&file).take(expected.bytes + 1);
    let mut frame = Vec::with_capacity(5 + expected.bytes as usize);
    frame.push(b'N');
    frame.extend_from_slice(&(expected.bytes as u32).to_be_bytes());
    let mut buffer = [0; 32 * 1024];
    loop {
        checkpoint()?;
        let n = limited.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        frame.extend_from_slice(&buffer[..n]);
    }
    checkpoint()?;
    decode_note_body(&frame, expected)?;
    if FileVersion::from(&file.metadata()?) != version
        || FileVersion::from(&pin(root, name)?.metadata()?) != version
        || !lock.matches_root(root)?
    {
        return Err(invalid());
    }
    let witness = OfferedNoteWitness {
        root: LocalRootWitness::from_file(root)?,
        name: name.to_owned(),
        expected: expected.clone(),
        version,
        file,
    };
    Ok((frame, witness))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn changed_named_source_during_read_never_yields_a_body() {
        let fixture = Fixture(
            std::env::temp_dir().join(format!("notes-body-{}", crate::markdown::new_id().unwrap())),
        );
        fs::create_dir(&fixture.0).unwrap();
        let path = fixture.0.join("a.md");
        let bytes = vec![b'a'; 96 * 1024];
        fs::write(&path, &bytes).unwrap();
        let root = File::open(&fixture.0).unwrap();
        let lock = ReplicaLock::try_acquire(&root).unwrap();
        let expected = ManifestEntry {
            bytes: bytes.len() as u64,
            digest: Sha256::digest(&bytes).into(),
        };
        let mut calls = 0;
        let result = read_offered_note(&root, &lock, "a.md", &expected, || {
            calls += 1;
            if calls == 3 {
                fs::rename(&path, fixture.0.join("old.md"))?;
                // Even exact content cannot make a replacement name
                // match the descriptor already being read.
                fs::write(&path, &bytes)?;
            }
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let (frame, witness) =
            read_offered_note(&root, &lock, "a.md", &expected, || Ok(())).unwrap();
        assert_eq!(decode_note_body(&frame, &expected).unwrap(), bytes);
        witness.revalidate(&root, &lock, || Ok(())).unwrap();
        fs::rename(&path, fixture.0.join("after.md")).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(witness.revalidate(&root, &lock, || Ok(())).is_err());
        assert!(
            read_offered_note(&root, &lock, "a.md", &expected, || Err(
                io::ErrorKind::Interrupted.into()
            ))
            .is_err()
        );
    }
}
