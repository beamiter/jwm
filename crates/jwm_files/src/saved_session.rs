//! Bounded, lossless snapshot of one Files window's open tabs.
use crate::{native_path::ADDRESS_URI_LIMIT, remote_location::RemoteLocation};
use jwm_file_core::{FILES_TAB_STATE_CAP, FILES_WORKSPACE_STATE_CAP, FILES_WORKSPACE_WINDOW_CAP};
use std::{
    io::{self, ErrorKind},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"JWMFILE1";
const PINNED_MAGIC: &[u8; 8] = b"JWMFILE2";
const REMOTE_MAGIC: &[u8; 8] = b"JWMFILE3";
const WORKSPACE_MAGIC: &[u8; 8] = b"JWMWORK1";
// The version-three length word reserves its high bit for remote URI tokens.
const REMOTE_ENTRY: u16 = 1 << 15;
const MAX_PATH_BYTES: usize = 4096;
pub(super) const MAX_TABS: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SavedTabs {
    // Absolute paths contain native bytes. Other tokens hold canonical remote URIs.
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

pub(super) fn remote_token(token: &Path) -> Option<RemoteLocation> {
    let text = token.to_str()?;
    let location = RemoteLocation::parse(text)?.ok()?;
    (location.uri() == text).then_some(location)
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
        let mixed = self.paths.iter().any(|path| !path.is_absolute());
        let mut output = if mixed {
            REMOTE_MAGIC.to_vec()
        } else if self.pinned == 0 {
            MAGIC.to_vec()
        } else {
            PINNED_MAGIC.to_vec()
        };
        output.push(self.paths.len() as u8);
        output.push(self.active as u8);
        if mixed || self.pinned != 0 {
            output.push(self.pinned as u8);
        }
        for path in &self.paths {
            let (raw, kind) = if path.is_absolute() {
                (validate_path(path)?, 0)
            } else {
                remote_token(path).ok_or_else(invalid)?;
                (path.as_os_str().as_bytes(), REMOTE_ENTRY)
            };
            let len = u16::try_from(raw.len())
                .ok()
                .filter(|length| *length < REMOTE_ENTRY)
                .ok_or_else(invalid)?;
            output.extend_from_slice(&(len | kind).to_le_bytes());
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
        let (after_magic, magic) = if let Some(rest) = bytes.strip_prefix(MAGIC) {
            (rest, MAGIC)
        } else if let Some(rest) = bytes.strip_prefix(PINNED_MAGIC) {
            (rest, PINNED_MAGIC)
        } else {
            (
                bytes.strip_prefix(REMOTE_MAGIC).ok_or_else(invalid)?,
                REMOTE_MAGIC,
            )
        };
        let (&count, after_count) = after_magic.split_first().ok_or_else(invalid)?;
        let (&active, mut rest) = after_count.split_first().ok_or_else(invalid)?;
        let (count, active) = (usize::from(count), usize::from(active));
        let pinned = if magic != MAGIC {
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
        let mut has_remote = false;
        for _ in 0..count {
            let (prefix, tail) = rest.split_at_checked(2).ok_or_else(invalid)?;
            let word = u16::from_le_bytes([prefix[0], prefix[1]]);
            let remote = word & REMOTE_ENTRY != 0;
            let len = usize::from(word & !REMOTE_ENTRY);
            let maximum = if remote {
                if magic != REMOTE_MAGIC {
                    return Err(invalid());
                }
                ADDRESS_URI_LIMIT
            } else {
                MAX_PATH_BYTES
            };
            if len == 0 || len > maximum {
                return Err(invalid());
            }
            let (raw, tail) = tail.split_at_checked(len).ok_or_else(invalid)?;
            let path = PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec()));
            if remote {
                remote_token(&path).ok_or_else(invalid)?;
                has_remote = true;
            } else {
                validate_path(&path)?;
            }
            paths.push(path);
            rest = tail;
        }
        if !rest.is_empty() || (magic == REMOTE_MAGIC && !has_remote) {
            return Err(invalid());
        }
        Ok(Self {
            paths,
            active,
            pinned,
        })
    }
}

pub(super) fn encode_workspace(windows: &[SavedTabs]) -> io::Result<Vec<u8>> {
    if windows.is_empty() || windows.len() > FILES_WORKSPACE_WINDOW_CAP {
        return Err(invalid());
    }
    let mut output = WORKSPACE_MAGIC.to_vec();
    output.push(windows.len() as u8);
    for window in windows {
        let tabs = window.encode()?;
        output.extend_from_slice(&(tabs.len() as u32).to_le_bytes());
        output.extend(tabs);
    }
    Ok(output)
}

pub(super) fn decode_workspace(bytes: &[u8]) -> io::Result<Vec<SavedTabs>> {
    if bytes.len() > FILES_WORKSPACE_STATE_CAP {
        return Err(invalid());
    }
    let (&count, mut rest) = bytes
        .strip_prefix(WORKSPACE_MAGIC)
        .and_then(|bytes| bytes.split_first())
        .ok_or_else(invalid)?;
    let count = usize::from(count);
    if count == 0 || count > FILES_WORKSPACE_WINDOW_CAP {
        return Err(invalid());
    }
    let mut windows = Vec::with_capacity(count);
    for _ in 0..count {
        let (length, tail) = rest.split_at_checked(4).ok_or_else(invalid)?;
        let length = u32::from_le_bytes(length.try_into().map_err(|_| invalid())?) as usize;
        let (tabs, tail) = tail.split_at_checked(length).ok_or_else(invalid)?;
        windows.push(SavedTabs::decode(tabs)?);
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(invalid());
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_preserves_window_order_and_rejects_partial_or_extra_records() {
        let windows = vec![
            SavedTabs {
                paths: vec![PathBuf::from(std::ffi::OsString::from_vec(
                    b"/work/\xff".to_vec(),
                ))],
                active: 0,
                pinned: 0,
            },
            SavedTabs {
                paths: vec![PathBuf::from("/projects"), PathBuf::from("/tmp")],
                active: 1,
                pinned: 1,
            },
        ];
        let mut encoded = encode_workspace(&windows).unwrap();
        assert_eq!(decode_workspace(&encoded).unwrap(), windows);
        assert!(decode_workspace(&encoded[..encoded.len() - 1]).is_err());
        assert!(SavedTabs::decode(&encoded).is_err());
        encoded.push(0);
        assert!(decode_workspace(&encoded).is_err());
    }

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
    fn mixed_version_three_keeps_canonical_uris_native_bytes_and_pinning() {
        let native = PathBuf::from(std::ffi::OsString::from_vec(b"/r/%80-\x80".to_vec()));
        let ssh = PathBuf::from("sftp://alice@[::1]:2222/folder%20name/%80%0A");
        let docker = PathBuf::from("docker://dev/container/%2520");
        let input = SavedTabs {
            paths: vec![ssh.clone(), native.clone(), docker.clone()],
            active: 2,
            pinned: 1,
        };
        let bytes = input.encode().unwrap();
        assert_eq!(&bytes[..11], b"JWMFILE3\x03\x02\x01");
        assert_eq!(
            &bytes[11..13],
            &(REMOTE_ENTRY | ssh.as_os_str().as_bytes().len() as u16).to_le_bytes()
        );
        let actual = SavedTabs::decode(&bytes).unwrap();
        assert_eq!(actual, input);
        assert_eq!(actual.paths[1].as_os_str(), native.as_os_str());
        assert_eq!(remote_token(&ssh).unwrap().uri(), ssh.to_str().unwrap());
        assert_eq!(
            remote_token(&docker).unwrap().uri(),
            docker.to_str().unwrap()
        );
        assert!(remote_token(&native).is_none());
        assert_eq!(actual.encode().unwrap(), bytes);
        for end in 0..bytes.len() {
            assert!(
                SavedTabs::decode(&bytes[..end]).is_err(),
                "truncated at {end}"
            );
        }
        let mut trailing = bytes;
        trailing.push(0);
        assert!(SavedTabs::decode(&trailing).is_err());
    }

    #[test]
    fn version_three_rejects_wrong_tags_noncanonical_uris_and_overflow() {
        fn wire(magic: &[u8], kind: u16, value: &[u8]) -> Vec<u8> {
            let mut bytes = [magic, b"\x01\x00\x00"].concat();
            bytes.extend_from_slice(&(kind | value.len() as u16).to_le_bytes());
            bytes.extend_from_slice(value);
            bytes
        }

        for (magic, kind, value) in [
            (PINNED_MAGIC, REMOTE_ENTRY, b"docker://dev/".as_slice()),
            (REMOTE_MAGIC, 0, b"docker://dev/"),
            (REMOTE_MAGIC, 0, b"/valid-but-no-remote-entry"),
            (REMOTE_MAGIC, REMOTE_ENTRY, b"/absolute/local"),
            (REMOTE_MAGIC, REMOTE_ENTRY, b"docker://dev"),
            (REMOTE_MAGIC, REMOTE_ENTRY, b"docker://dev/%2F"),
            (REMOTE_MAGIC, REMOTE_ENTRY, b"sftp://alice:secret@host/"),
            (REMOTE_MAGIC, REMOTE_ENTRY, b"sftp://host/\x80"),
            (REMOTE_MAGIC, REMOTE_ENTRY, b"file:///tmp"),
            (REMOTE_MAGIC, REMOTE_ENTRY, b""),
        ] {
            assert!(
                SavedTabs::decode(&wire(magic, kind, value)).is_err(),
                "{value:?}"
            );
        }
        for token in [
            "ssh://host/",
            "docker://dev",
            "docker://dev/%2F",
            "file:///tmp",
        ] {
            assert!(
                SavedTabs {
                    paths: vec![token.into()],
                    active: 0,
                    pinned: 0
                }
                .encode()
                .is_err(),
                "{token:?}"
            );
        }

        let prefix = "docker://dev/";
        let maximum = format!("{prefix}{}", "a".repeat(ADDRESS_URI_LIMIT - prefix.len()));
        let saved = SavedTabs {
            paths: vec![maximum.clone().into()],
            active: 0,
            pinned: 0,
        };
        assert_eq!(SavedTabs::decode(&saved.encode().unwrap()).unwrap(), saved);
        assert!(
            SavedTabs::decode(&wire(
                REMOTE_MAGIC,
                REMOTE_ENTRY,
                format!("{maximum}x").as_bytes()
            ))
            .is_err()
        );
        let oversized = SavedTabs {
            paths: vec![maximum.into(); MAX_TABS],
            ..saved
        };
        assert!(oversized.encode().is_err());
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
