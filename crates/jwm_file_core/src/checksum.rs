//! Cancellable, identity-verified SHA-256 digest for one local regular file.
use crate::{
    Cancellation, FileIdentity,
    copy::{content_observation, fd_path},
};
use rustix::fs::{self, FileType, Mode, OFlags};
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

/// Pure-Rust FIPS 180-4 SHA-256 implementation.
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::H0,
            buffer: [0; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&k, &word) in Self::K.iter().zip(&w) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(input.len() as u64);
        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            if input.len() < need {
                self.buffer[self.buffer_len..self.buffer_len + input.len()].copy_from_slice(input);
                self.buffer_len += input.len();
                return;
            }
            self.buffer[self.buffer_len..].copy_from_slice(&input[..need]);
            let block = self.buffer;
            Self::compress(&mut self.state, &block);
            self.buffer_len = 0;
            input = &input[need..];
        }
        let chunks = input.chunks_exact(64);
        let remainder = chunks.remainder();
        for chunk in chunks {
            let block: &[u8; 64] = chunk.try_into().expect("64-byte SHA-256 block");
            Self::compress(&mut self.state, block);
        }
        if !remainder.is_empty() {
            self.buffer[..remainder.len()].copy_from_slice(remainder);
            self.buffer_len = remainder.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = u128::from(self.total_bytes) * 8;
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..].fill(0);
            let block = self.buffer;
            Self::compress(&mut self.state, &block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&(bit_len as u64).to_be_bytes());
        let block = self.buffer;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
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
