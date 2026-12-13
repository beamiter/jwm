//! A local-only launch handoff. The descriptor must be inherited at startup.

use jwm_knowledge::media_anchors::MediaAnchor;
use std::{
    ffi::OsString, fs::File, io, os::fd::FromRawFd, os::unix::net::UnixDatagram, path::PathBuf,
};

pub(super) const OPTION: &str = "--knowledge-media";
pub(super) const CAPTURE_OPTION: &str = "--knowledge-capture";
const MAX_REPLY_BYTES: usize = 2048;

pub(super) struct Launch {
    pub input: File,
    pub display_path: PathBuf,
    pub expected_version: [u8; 56],
    pub anchor: Option<MediaAnchor>,
    pub reply: Option<CaptureReply>,
}

impl Launch {
    pub(super) fn parse_capture(args: &[OsString]) -> Result<Self, String> {
        let [reply_fd, input_fd, version, separator, path] = args else {
            return Err(format!(
                "Usage: jwm-video {CAPTURE_OPTION} REPLY_FD MEDIA_FD VERSION -- PATH"
            ));
        };
        let reply_fd = descriptor(reply_fd).ok_or("Invalid capture reply descriptor")?;
        let input_fd_number = descriptor(input_fd).ok_or("Invalid media descriptor")?;
        if reply_fd == input_fd_number {
            return Err("Capture reply and media must use separate descriptors".into());
        }
        let mut kind = 0_i32;
        let mut size = std::mem::size_of_val(&kind) as libc::socklen_t;
        // Accept only a connected datagram socket; a regular file or stream
        // must never receive capture data. Capture startup is single-threaded.
        if unsafe {
            libc::getsockopt(
                reply_fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&raw mut kind).cast(),
                &raw mut size,
            )
        } != 0
            || kind != libc::SOCK_DGRAM
        {
            return Err("The capture reply must be a datagram socket".into());
        }
        mark_close_on_exec(reply_fd)?;
        let socket = unsafe { UnixDatagram::from_raw_fd(reply_fd) };
        if !socket
            .local_addr()
            .is_ok_and(|address| address.is_unnamed())
            || !socket.peer_addr().is_ok_and(|address| address.is_unnamed())
        {
            return Err("The capture reply requires an anonymous local socket pair".into());
        }
        socket
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let mut launch = Self::parse(&[
            input_fd.clone(),
            version.clone(),
            separator.clone(),
            path.clone(),
        ])?;
        launch.reply = Some(CaptureReply(socket));
        Ok(launch)
    }

    pub(super) fn parse(args: &[OsString]) -> Result<Self, String> {
        let usage = || format!("Usage: jwm-video {OPTION} FD VERSION [ANCHOR_JSON] -- PATH");
        let (fd, version, anchor, path) = match args {
            [fd, version, separator, path] if separator == "--" => (fd, version, None, path),
            [fd, version, anchor, separator, path] if separator == "--" => {
                (fd, version, Some(anchor), path)
            }
            _ => return Err(usage()),
        };
        let fd = descriptor(fd).ok_or_else(usage)?;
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
        mark_close_on_exec(fd)?;
        let input = unsafe { File::from_raw_fd(fd) };
        Ok(Self {
            input,
            display_path,
            expected_version,
            anchor,
            reply: None,
        })
    }
}

pub(super) struct CaptureReply(UnixDatagram);

impl CaptureReply {
    pub(super) fn send(&self, anchor: MediaAnchor, witness: [u8; 56]) -> Result<(), String> {
        if !anchor.is_valid() || !anchor.plays_in_video() || anchor.selection().end_ns().is_none() {
            return Err("The capture must contain a complete A–B range".into());
        }
        let version: String = witness.iter().map(|byte| format!("{byte:02x}")).collect();
        let packet = serde_json::to_vec(&serde_json::json!({
            "protocol": 1,
            "source_version": version,
            "anchor": anchor
        }))
        .map_err(|error| error.to_string())?;
        if packet.len() > MAX_REPLY_BYTES || self.0.send(&packet).ok() != Some(packet.len()) {
            return Err("Could not deliver the range to the requesting Notes draft".into());
        }
        Ok(())
    }
}

fn descriptor(value: &std::ffi::OsStr) -> Option<i32> {
    value.to_str()?.parse().ok().filter(|fd| *fd >= 3)
}

fn mark_close_on_exec(fd: i32) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(format!(
            "The inherited descriptor is unavailable: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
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
    #[test]
    fn scoped_launch_writes_only_one_complete_bounded_range_per_send() {
        use jwm_knowledge::media_anchors::{MediaSelection, MediaTimeline, MediaTracks};
        use std::os::fd::IntoRawFd;
        let (caller, child) = UnixDatagram::pair().unwrap();
        let input = File::open("/dev/null").unwrap();
        let args = [
            child.into_raw_fd().to_string(),
            input.into_raw_fd().to_string(),
            "b6".repeat(56),
            "--".into(),
            "/media/source fixture.mkv".into(),
        ]
        .map(OsString::from);
        let launch = Launch::parse_capture(&args).unwrap();
        assert_eq!(launch.expected_version, [0xb6; 56]);
        let anchor = MediaAnchor::capture(
            MediaTimeline::new(4_000_000_000, 2, 2).unwrap(),
            MediaSelection::Range {
                start_ns: 1_200_000_000,
                end_ns: 2_200_000_000,
            },
            MediaTracks {
                audio: Some(1),
                subtitles: Some(1),
            },
        )
        .unwrap();
        let reply = launch.reply.unwrap();
        assert!(reply.send(anchor, [0xb6; 56]).is_err());
        let anchor = anchor.for_video().unwrap();
        reply.send(anchor, launch.expected_version).unwrap();
        caller.set_nonblocking(true).unwrap();
        let mut buffer = [0; MAX_REPLY_BYTES + 1];
        let count = caller.recv(&mut buffer).unwrap();
        let packet: serde_json::Value = serde_json::from_slice(&buffer[..count]).unwrap();
        assert_eq!(packet["protocol"], 1);
        assert_eq!(packet["source_version"], "b6".repeat(56));
        assert_eq!(
            serde_json::from_value::<MediaAnchor>(packet["anchor"].clone()).unwrap(),
            anchor
        );
        assert_eq!(
            caller.recv(&mut buffer).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn scoped_launch_refuses_reused_and_non_socket_descriptors() {
        use std::os::fd::AsRawFd;
        let input = File::open("/dev/null").unwrap();
        let suffix = ["cd".repeat(56), "--".into(), "/tmp/movie".into()];
        let args = |fd: i32, input_fd: i32| {
            let mut options = vec![
                OsString::from(fd.to_string()),
                OsString::from(input_fd.to_string()),
            ];
            options.extend(suffix.iter().map(OsString::from));
            options
        };
        assert!(Launch::parse_capture(&args(input.as_raw_fd(), input.as_raw_fd())).is_err());
        let second = File::open("/dev/null").unwrap();
        assert!(Launch::parse_capture(&args(input.as_raw_fd(), second.as_raw_fd())).is_err());
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(Launch::parse_capture(&args(stream.as_raw_fd(), second.as_raw_fd())).is_err());
    }
}
