//! A local-only launch handoff. The descriptor must be inherited at startup.

use jwm_knowledge::media_anchors::MediaAnchor;
use std::{ffi::OsString, fs::File, io, os::fd::FromRawFd, path::PathBuf};

pub(super) const OPTION: &str = "--knowledge-media";

pub(super) struct Launch {
    pub input: File,
    pub display_path: PathBuf,
    pub expected_version: [u8; 56],
    pub anchor: Option<MediaAnchor>,
}

impl Launch {
    pub(super) fn parse(args: &[OsString]) -> Result<Self, String> {
        let usage = || format!("Usage: jwm-video {OPTION} FD VERSION [ANCHOR_JSON] -- PATH");
        let (fd, version, anchor, path) = match args {
            [fd, version, separator, path] if separator == "--" => (fd, version, None, path),
            [fd, version, anchor, separator, path] if separator == "--" => {
                (fd, version, Some(anchor), path)
            }
            _ => return Err(usage()),
        };
        let fd: i32 = fd
            .to_str()
            .and_then(|fd| fd.parse().ok())
            .filter(|fd| *fd >= 3)
            .ok_or_else(usage)?;
        let expected_version = version
            .to_str()
            .and_then(version_key)
            .ok_or("Invalid media version witness")?;
        let display_path = PathBuf::from(path);
        if !display_path.is_absolute() {
            return Err("The media display path must be absolute".into());
        }
        let anchor = anchor
            .map(|anchor| {
                let anchor = anchor
                    .to_str()
                    .filter(|anchor| anchor.len() <= 2048)
                    .ok_or("Invalid saved media anchor")?;
                let parsed: MediaAnchor =
                    serde_json::from_str(anchor).map_err(|_| "Invalid saved media anchor")?;
                parsed
                    .is_valid()
                    .then_some(parsed)
                    .ok_or("Invalid saved media anchor")
            })
            .transpose()?;
        // This runs before GTK starts, so no other thread can close the
        // inherited descriptor between checking it and assuming ownership.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(format!(
                "The media descriptor is unavailable: {}",
                io::Error::last_os_error()
            ));
        }
        let input = unsafe { File::from_raw_fd(fd) };
        Ok(Self {
            input,
            display_path,
            expected_version,
            anchor,
        })
    }
}

fn version_key(hex: &str) -> Option<[u8; 56]> {
    if hex.len() != 112
        || !hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let mut stamp = [0; 56];
    for (index, byte) in stamp.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(stamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_exact_lowercase_version_witness() {
        assert_eq!(version_key(&"ab".repeat(56)), Some([0xab; 56]));
        assert!(version_key(&"AB".repeat(56)).is_none());
        assert!(version_key(&"é".repeat(56)).is_none());
        assert!(version_key(&"ab".repeat(55)).is_none());
    }
}
