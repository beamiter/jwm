//! Local handoff from the Files Knowledge workspace to a private decoder.

use std::ffi::OsString;
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

// The wire types themselves require only serde and work on the bridge's MSRV.
// The full Knowledge crate requires a newer compiler and owns workspace I/O.
#[path = "../../../crates/jwm_knowledge/src/media_anchors.rs"]
#[allow(dead_code)]
mod media_anchors;
pub(super) use media_anchors::{MediaAnchor, MediaTimeline};

const PLAY: &str = "--knowledge-media";
const INSPECT: &str = "--inspect-knowledge-media";
const VERSION_BYTES: usize = 56;

pub(crate) struct Invocation {
    pub(super) input: File,
    pub(super) title: String,
    pub(super) anchor: Option<MediaAnchor>,
    pub(super) inspect: bool,
    expected_version: [u8; VERSION_BYTES],
}

/// Called before starting any thread so ownership of an inherited fd is unique.
pub(crate) fn invocation() -> Option<Result<Invocation, String>> {
    let mut args = std::env::args_os().skip(1);
    let inspect = match args.next()?.to_str()? {
        PLAY => false,
        INSPECT => true,
        _ => return None,
    };
    Some(Invocation::parse(inspect, &args.collect::<Vec<_>>()))
}

impl Invocation {
    fn parse(inspect: bool, args: &[OsString]) -> Result<Self, String> {
        let usage = || {
            if inspect {
                format!("Usage: jwm-player {INSPECT} FD VERSION -- PATH")
            } else {
                format!("Usage: jwm-player {PLAY} FD VERSION [ANCHOR_JSON] -- PATH")
            }
        };
        let (fd, version, anchor, path) = match args {
            [fd, version, separator, path] if separator == "--" => (fd, version, None, path),
            [fd, version, anchor, separator, path] if !inspect && separator == "--" => {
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
            .and_then(decode_version)
            .ok_or("Invalid media version witness")?;
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err("The media display path must be absolute".into());
        }
        let title = path
            .file_name()
            .ok_or("The media display path must name a file")?
            .to_string_lossy()
            .chars()
            .filter(|character| !character.is_control())
            .take(240)
            .collect();
        let anchor = anchor
            .map(|anchor| {
                anchor
                    .to_str()
                    .filter(|argument| argument.len() <= 2048)
                    .and_then(|argument| serde_json::from_str::<MediaAnchor>(argument).ok())
                    .filter(|anchor| anchor.is_valid())
                    .ok_or("Invalid saved media anchor")
            })
            .transpose()?;
        // SAFETY: this is the launcher's POSIX descriptor index, checked and
        // taken before the runtime can acquire or close descriptors of its own.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(format!(
                "The media descriptor is unavailable: {}",
                io::Error::last_os_error()
            ));
        }
        let input = unsafe { File::from_raw_fd(fd) };
        let flags = unsafe { libc::fcntl(input.as_raw_fd(), libc::F_GETFL) };
        #[cfg(target_os = "linux")]
        let access_mask = libc::O_ACCMODE | libc::O_PATH;
        #[cfg(not(target_os = "linux"))]
        let access_mask = libc::O_ACCMODE;
        if flags < 0 || flags & access_mask != libc::O_RDONLY {
            return Err("The media descriptor must be read-only and readable".into());
        }
        let invocation = Self {
            input,
            title,
            anchor,
            inspect,
            expected_version,
        };
        invocation.verify()?;
        Ok(invocation)
    }

    pub(super) fn verify(&self) -> Result<(), String> {
        let metadata = self.input.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || version_key(&metadata) != self.expected_version {
            return Err("The verified media file has changed or is not a regular file".into());
        }
        Ok(())
    }

    pub(crate) fn run(self) -> Result<(), String> {
        if let Some(timeline) = super::backend::knowledge_playback(&self)? {
            println!(
                "{}",
                serde_json::to_string(&timeline).map_err(|error| error.to_string())?
            );
        }
        Ok(())
    }
}

// Keep this layout identical to FileVersion::cache_key_bytes in content_core.
fn version_key(metadata: &Metadata) -> [u8; VERSION_BYTES] {
    let words = [
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
        metadata.ctime() as u64,
        metadata.ctime_nsec() as u64,
    ];
    let mut version = [0; VERSION_BYTES];
    for (bytes, word) in version.chunks_exact_mut(8).zip(words) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    version
}

fn decode_version(hex: &str) -> Option<[u8; VERSION_BYTES]> {
    if hex.len() != VERSION_BYTES * 2
        || !hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let mut version = [0; VERSION_BYTES];
    for (index, byte) in version.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(version)
}
