//! Shared content primitives independent of windowing, UI and decoder stacks.

mod byte_cache;
pub mod commands;
pub mod text_formats;
pub use byte_cache::ByteCache;

#[cfg(unix)]
use std::{fs::Metadata, os::unix::fs::MetadataExt};

/// Version of a Unix file suitable for comparing a recorded selection with
/// fresh metadata from an open descriptor. This does not authorize a write.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FileVersion {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl FileVersion {
    pub fn identity(self) -> (u64, u64) {
        (self.device, self.inode)
    }

    pub fn byte_len(self) -> u64 {
        self.length
    }

    /// Read the recorded length from a replaceable cache key.
    pub fn cached_byte_len(key: &[u8; 56]) -> u64 {
        u64::from_le_bytes(key.as_chunks::<8>().0[2])
    }

    /// Stable little-endian key material for replaceable cache formats.
    pub fn cache_key_bytes(self) -> [u8; 56] {
        let words = [
            self.device,
            self.inode,
            self.length,
            self.modified.0 as u64,
            self.modified.1 as u64,
            self.changed.0 as u64,
            self.changed.1 as u64,
        ];
        let mut bytes = [0; 56];
        for (slot, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *slot = word.to_le_bytes();
        }
        bytes
    }
}

#[cfg(unix)]
impl From<&Metadata> for FileVersion {
    fn from(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}
