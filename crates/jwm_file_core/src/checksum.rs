//! Cancellable, identity-verified SHA-256 digest for one local regular file.
use crate::{
    Cancellation, FileIdentity,
    copy::{content_observation, fd_path},
};
use rustix::fs::{self, FileType, Mode, OFlags};
use sha2::Digest;
use std::{
    fmt,
    fs::File,
    io::{self, Read},
    path::Path,
};

const CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileDigest {
    pub sha256: [u8; 32],
    pub bytes: u64,
}

impl FileDigest {
    pub fn hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for byte in self.sha256 {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }
}

#[derive(Debug)]
pub enum ChecksumError {
    Cancelled,
    Changed,
    NotRegular,
    Io(io::Error),
}

impl fmt::Display for ChecksumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("checksum calculation was cancelled"),
            Self::Changed => f.write_str("selected file changed during checksum"),
            Self::NotRegular => f.write_str("checksum requires a regular file"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ChecksumError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ChecksumError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Compute SHA-256 for one regular file selected by its observed identity.
/// Never follows a leaf symlink and rejects replacement or mid-read edits.
pub fn file_sha256(
    path: &Path,
    expected: FileIdentity,
    cancel: &Cancellation,
) -> Result<FileDigest, ChecksumError> {
    if cancel.check().is_err() {
        return Err(ChecksumError::Cancelled);
    }
    let pin = fs::open(
        path,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let before_stat = fs::fstat(&pin).map_err(io::Error::from)?;
    if FileType::from_raw_mode(before_stat.st_mode) != FileType::RegularFile {
        return Err(ChecksumError::NotRegular);
    }
    if before_stat.st_dev != expected.device || before_stat.st_ino != expected.inode {
        return Err(ChecksumError::Changed);
    }
    let before = content_observation(&before_stat);
    let mut reader = File::open(fd_path(&pin))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        if cancel.check().is_err() {
            return Err(ChecksumError::Cancelled);
        }
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(read as u64);
    }
    if cancel.check().is_err() {
        return Err(ChecksumError::Cancelled);
    }
    let after_stat = fs::fstat(&pin).map_err(io::Error::from)?;
    if content_observation(&after_stat) != before || u64::try_from(after_stat.st_size) != Ok(total)
    {
        return Err(ChecksumError::Changed);
    }
    let current = fs::open(
        path,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| ChecksumError::Changed)?;
    let current_stat = fs::fstat(&current).map_err(|_| ChecksumError::Changed)?;
    if current_stat.st_dev != expected.device
        || current_stat.st_ino != expected.inode
        || FileType::from_raw_mode(current_stat.st_mode) != FileType::RegularFile
    {
        return Err(ChecksumError::Changed);
    }
    Ok(FileDigest {
        sha256: hasher.finalize(),
        bytes: total,
    })
}

/// Keep the internal streaming call shape and durable 32-byte digest format.
pub(crate) struct Sha256(sha2::Sha256);

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self(sha2::Sha256::new())
    }

    pub(crate) fn update(&mut self, input: &[u8]) {
        self.0.update(input);
    }

    pub(crate) fn finalize(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};

    fn digest_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        FileDigest {
            sha256: hasher.finalize(),
            bytes: bytes.len() as u64,
        }
        .hex()
    }

    #[test]
    fn sha256_matches_nist_vectors_and_chunked_streaming() {
        assert_eq!(
            digest_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            digest_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let repeated = vec![b'a'; 1_000_000];
        let mut streamed = Sha256::new();
        for chunk in repeated.chunks(137) {
            streamed.update(chunk);
        }
        let hex = FileDigest {
            sha256: streamed.finalize(),
            bytes: repeated.len() as u64,
        }
        .hex();
        assert_eq!(
            hex,
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_preserves_exact_digest_bytes_across_padding_and_io_boundaries() {
        // Fixed independent Python hashlib SHA-256 values for byte[i] =
        // (37*i + 11) mod 256. These also seal the persisted digest byte order.
        let vectors = [
            (
                55,
                "2900465fcb533e05a158fd2b3be0e5e3b03740d83060aa3580e0d98a96bf2384",
            ),
            (
                56,
                "31454ff48ef36af2f08fd511bdc37d9d5855ac23e992e5ff5445cb6b7674a674",
            ),
            (
                63,
                "5f6401b96532c36de4e65beec0409b69b1d181864c8009b7a04f43e5d56350d1",
            ),
            (
                64,
                "94eb5de4943613fd048dc93393ab06877405faa39c11f53e9386083339833e7e",
            ),
            (
                65,
                "fc518669b6eb4b4dd91827ecacef86689c725bd5bab888fd3b26dbb196eec954",
            ),
            (
                65535,
                "11cad04d25d7e2ae2bde1131397c1ee623dcf0731e3e123f278fa192a9d72976",
            ),
            (
                65536,
                "6fc179cfd193754e6109ad043f56d146c7e7d7c3623ffceae318266286f58388",
            ),
            (
                65537,
                "3123afca912e156e19bcd2055eb92e944cf6e6fdb0eef16d65464342ad1f5a1a",
            ),
        ];
        for (length, expected) in vectors {
            let data: Vec<u8> = (0..length).map(|i| ((i * 37 + 11) & 255) as u8).collect();
            for chunk_size in [1, 7, 63, 64, 65, 137, CHUNK_BYTES] {
                let mut hasher = Sha256::new();
                hasher.update(&[]);
                for chunk in data.chunks(chunk_size) {
                    hasher.update(chunk);
                }
                let actual = FileDigest {
                    sha256: hasher.finalize(),
                    bytes: length as u64,
                };
                assert_eq!(
                    actual.hex(),
                    expected,
                    "length {length}, chunks {chunk_size}"
                );
            }
        }
    }

    #[test]
    fn file_sha256_verifies_identity_rejects_links_and_honors_cancellation() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jwm-sha256-{}-{nonce}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let file = root.join("sample.bin");
        std::fs::write(&file, b"abc").unwrap();
        let meta = std::fs::symlink_metadata(&file).unwrap();
        let identity = FileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        };
        let digest = file_sha256(&file, identity, &Cancellation::default()).unwrap();
        assert_eq!(digest.bytes, 3);
        assert_eq!(
            digest.hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let wrong = FileIdentity {
            device: identity.device,
            inode: identity.inode.wrapping_add(1),
        };
        assert!(matches!(
            file_sha256(&file, wrong, &Cancellation::default()),
            Err(ChecksumError::Changed)
        ));

        let link = root.join("alias");
        symlink(&file, &link).unwrap();
        let link_meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(matches!(
            file_sha256(
                &link,
                FileIdentity {
                    device: link_meta.dev(),
                    inode: link_meta.ino(),
                },
                &Cancellation::default(),
            ),
            Err(ChecksumError::NotRegular)
        ));

        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(matches!(
            file_sha256(&file, identity, &cancel),
            Err(ChecksumError::Cancelled)
        ));
    }
}
