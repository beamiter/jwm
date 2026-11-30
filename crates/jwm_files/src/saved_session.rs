//! Bounded, lossless snapshot of one Files window's open tabs.
use jwm_file_core::FILES_TAB_STATE_CAP;
use std::{
    io::{self, ErrorKind},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"JWMFILE1";
const PINNED_MAGIC: &[u8; 8] = b"JWMFILE2";
const MAX_PATH_BYTES: usize = 4096;
pub(super) const MAX_TABS: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SavedTabs {
    pub(super) paths: Vec<PathBuf>,
    pub(super) active: usize,
    pub(super) pinned: usize,
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid JWM Files session")
}

fn validate_path(path: &Path) -> io::Result<&[u8]> {
    let raw = path.as_os_str().as_bytes();
    if !path.is_absolute()
        || raw.len() > MAX_PATH_BYTES
        || raw.contains(&0)
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(invalid());
    }
    Ok(raw)
}

impl SavedTabs {
    pub(super) fn encode(&self) -> io::Result<Vec<u8>> {
        if self.paths.is_empty()
            || self.paths.len() > MAX_TABS
            || self.active >= self.paths.len()
            || self.pinned > self.paths.len()
        {
            return Err(invalid());
        }
        let mut output = if self.pinned == 0 {
            MAGIC.to_vec()
        } else {
            PINNED_MAGIC.to_vec()
        };
        output.push(self.paths.len() as u8);
        output.push(self.active as u8);
        if self.pinned != 0 {
            output.push(self.pinned as u8);
        }
        for path in &self.paths {
            let raw = validate_path(path)?;
            output.extend_from_slice(&(raw.len() as u16).to_le_bytes());
            output.extend_from_slice(raw);
        }
        if output.len() > FILES_TAB_STATE_CAP {
            return Err(invalid());
        }
        Ok(output)
    }

    pub(super) fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > FILES_TAB_STATE_CAP {
            return Err(invalid());
        }
        let (after_magic, version_two) = if let Some(rest) = bytes.strip_prefix(MAGIC) {
            (rest, false)
        } else {
            (bytes.strip_prefix(PINNED_MAGIC).ok_or_else(invalid)?, true)
        };
        let (&count, after_count) = after_magic.split_first().ok_or_else(invalid)?;
        let (&active, mut rest) = after_count.split_first().ok_or_else(invalid)?;
        let (count, active) = (usize::from(count), usize::from(active));
        let pinned = if version_two {
            let (&pinned, tail) = rest.split_first().ok_or_else(invalid)?;
            rest = tail;
            usize::from(pinned)
        } else {
            0
        };
        if count == 0 || count > MAX_TABS || active >= count || pinned > count {
            return Err(invalid());
        }
        let mut paths = Vec::with_capacity(count);
        for _ in 0..count {
            let (prefix, tail) = rest.split_at_checked(2).ok_or_else(invalid)?;
            let len = usize::from(u16::from_le_bytes([prefix[0], prefix[1]]));
            if len == 0 || len > MAX_PATH_BYTES {
                return Err(invalid());
            }
            let (raw, tail) = tail.split_at_checked(len).ok_or_else(invalid)?;
            let path = PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec()));
            validate_path(&path)?;
            paths.push(path);
            rest = tail;
        }
        if !rest.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            paths,
            active,
            pinned,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpinned_sessions_preserve_exact_version_one_bytes() {
        let bytes = b"JWMFILE1\x02\x01\x02\x00/a\x01\x00/";
        let saved = SavedTabs::decode(bytes).unwrap();
        assert_eq!(
            saved,
            SavedTabs {
                paths: vec!["/a".into(), "/".into()],
                active: 1,
                pinned: 0
            }
        );
        assert_eq!(saved.encode().unwrap(), bytes);
        let explicit_zero = b"JWMFILE2\x02\x01\x00\x02\x00/a\x01\x00/";
        assert_eq!(
            SavedTabs::decode(explicit_zero).unwrap().encode().unwrap(),
            bytes
        );
    }

    #[test]
    fn pinned_version_two_keeps_native_paths_active_and_leading_count() {
        let saved = SavedTabs {
            paths: vec![
                PathBuf::from(std::ffi::OsString::from_vec(b"/raw-%\x80".to_vec())),
                "/raw-%�".into(),
                "/".into(),
            ],
            active: 2,
            pinned: 2,
        };
        let bytes = saved.encode().unwrap();
        assert!(bytes.starts_with(b"JWMFILE2\x03\x02\x02"));
        assert_eq!(SavedTabs::decode(&bytes).unwrap(), saved);
        for end in 0..bytes.len() {
            assert!(
                SavedTabs::decode(&bytes[..end]).is_err(),
                "v2 truncation at {end}"
            );
        }
        let mut trailing = bytes;
        trailing.push(0);
        assert!(SavedTabs::decode(&trailing).is_err());
    }

    #[test]
    fn pinned_sessions_reject_invalid_headers_paths_and_storage_overflow() {
        for bytes in [
            b"JWMFILE2".as_slice(),
            b"JWMFILE2\x01\x00",
            b"JWMFILE2\x00\x00\x00",
            b"JWMFILE2\x11\x00\x00",
            b"JWMFILE2\x01\x01\x01",
            b"JWMFILE2\x01\x00\x02",
            b"JWMFILE2\x01\x00\xff",
            b"JWMFILE2\x01\x00\x01\x00\x00",
            b"JWMFILE2\x01\x00\x01\x01\x00x",
            b"JWMFILE2\x01\x00\x01\x01\x00\0",
            b"JWMFILE2\x01\x00\x01\x05\x00/a/../b",
            b"JWMFILE2\x01\x00\x01\xff\xff",
            b"JWMFILE3\x01\x00\x01\x01\x00/",
        ] {
            assert!(SavedTabs::decode(bytes).is_err(), "{bytes:?}");
        }
        assert!(
            SavedTabs {
                paths: vec!["/a".into()],
                active: 0,
                pinned: 2
            }
            .encode()
            .is_err()
        );
        assert!(
            SavedTabs {
                paths: vec![],
                active: 0,
                pinned: 0
            }
            .encode()
            .is_err()
        );
        assert!(
            SavedTabs {
                paths: vec!["/a".into(); MAX_TABS + 1],
                active: 0,
                pinned: 1
            }
            .encode()
            .is_err()
        );
        assert!(
            SavedTabs {
                paths: vec![PathBuf::from(format!("/{}", "a".repeat(MAX_PATH_BYTES)))],
                active: 0,
                pinned: 1
            }
            .encode()
            .is_err()
        );
        assert!(SavedTabs::decode(&vec![0; FILES_TAB_STATE_CAP + 1]).is_err());
        let full = SavedTabs {
            paths: vec![PathBuf::from(format!("/{}", "a".repeat(MAX_PATH_BYTES - 1))); MAX_TABS],
            active: MAX_TABS - 1,
            pinned: MAX_TABS,
        };
        let bytes = full.encode().unwrap();
        assert_eq!(bytes.len(), 8 + 3 + MAX_TABS * (2 + MAX_PATH_BYTES));
        assert_eq!(bytes.len(), FILES_TAB_STATE_CAP);
        assert_eq!(SavedTabs::decode(&bytes).unwrap(), full);
        let legacy = SavedTabs { pinned: 0, ..full };
        let legacy_bytes = legacy.encode().unwrap();
        assert!(legacy_bytes.starts_with(MAGIC));
        assert_eq!(legacy_bytes.len(), 8 + 2 + MAX_TABS * (2 + MAX_PATH_BYTES));
        assert_eq!(legacy_bytes.len(), FILES_TAB_STATE_CAP - 1);
        assert_eq!(SavedTabs::decode(&legacy_bytes).unwrap(), legacy);
    }

    #[test]
    fn exact_unix_bytes_and_tab_order_round_trip() {
        let raw = PathBuf::from(std::ffi::OsString::from_vec(b"/r/raw-%20-\x80".to_vec()));
        let regular = PathBuf::from("/r/raw-%20-\u{fffd}");
        let input = SavedTabs {
            paths: vec![raw, regular, PathBuf::from("/")],
            active: 1,
            pinned: 0,
        };
        let bytes = input.encode().unwrap();
        assert_eq!(SavedTabs::decode(&bytes).unwrap(), input);
        for i in 0..bytes.len() {
            assert!(SavedTabs::decode(&bytes[..i]).is_err(), "truncated at {i}");
        }
        let mut trailing = bytes;
        trailing.push(0);
        assert!(SavedTabs::decode(&trailing).is_err());
    }

    #[test]
    fn refuses_out_of_range_counts_and_unusable_paths() {
        for path in ["relative", "/parent/../folder", "/nul\0", ""] {
            let input = SavedTabs {
                paths: vec![PathBuf::from(path)],
                active: 0,
                pinned: 0,
            };
            assert!(input.encode().is_err(), "{path:?}");
        }
        assert!(SavedTabs::decode(b"JWMFILE1\x01\x01\x01\x00/").is_err());
        assert!(SavedTabs::decode(b"JWMFILE1\x11\x00").is_err());
        assert!(SavedTabs::decode(b"JWMFILE1\x01\x00\x01\x00x").is_err());
        assert!(SavedTabs::decode(b"JWMFILE1\x01\x00\x01\x00\0").is_err());
        assert!(SavedTabs::decode(b"JWMFILE1\x01\x00\x01\x00/").is_ok());
    }
}
