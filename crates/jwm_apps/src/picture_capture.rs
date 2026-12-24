//! Private single-use, bounded Picture citation response.
use jwm_knowledge::image_anchors::{ImageAnchor, ImageFrame, ImageSelection};
use std::{
    ffi::OsString,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::net::UnixDatagram,
    path::PathBuf,
};

pub(crate) const MAX_REPLY: usize = 2048;

pub(crate) fn version_text(version: [u8; 56]) -> String {
    use std::fmt::Write as _;
    version
        .iter()
        .fold(String::with_capacity(112), |mut output, byte| {
            write!(output, "{byte:02x}").expect("String writes cannot fail");
            output
        })
}

pub(crate) fn parse_reply(
    bytes: &[u8],
    expected: [u8; 56],
) -> Result<(ImageFrame, ImageSelection), String> {
    if bytes.len() > MAX_REPLY {
        return Err("Picture 返回数据过大。".into());
    }
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if !value.as_object().is_some_and(|object| object.len() == 4)
        || value["protocol"].as_u64() != Some(1)
        || value["source_version"].as_str() != Some(&version_text(expected))
    {
        return Err("Picture 返回的图片版本不匹配。".into());
    }
    let frame = serde_json::from_value(value["frame"].clone()).map_err(|e| e.to_string())?;
    let selection =
        serde_json::from_value(value["selection"].clone()).map_err(|e| e.to_string())?;
    if !matches!(selection, ImageSelection::Region(_))
        || ImageAnchor::capture(frame, selection).is_none()
    {
        return Err("请选择原始图片内的有效区域。".into());
    }
    Ok((frame, selection))
}

pub(crate) struct CaptureReply {
    socket: UnixDatagram,
    version: [u8; 56],
    sent: bool,
}

impl CaptureReply {
    pub(crate) fn parse(args: &[OsString]) -> Result<(Self, PathBuf), String> {
        let [flag, fd, version, separator, path] = args else {
            return Err("invalid Picture capture arguments".into());
        };
        if flag != "--knowledge-capture" || separator != "--" || !PathBuf::from(path).is_absolute()
        {
            return Err("invalid Picture capture arguments".into());
        }
        let fd: i32 = fd
            .to_str()
            .and_then(|s| s.parse().ok())
            .filter(|fd| *fd >= 3)
            .ok_or("invalid reply descriptor")?;
        let version = version
            .to_str()
            .filter(|s| {
                s.len() == 112
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or("invalid source version")?;
        let mut witness = [0; 56];
        for (index, byte) in witness.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&version[index * 2..index * 2 + 2], 16)
                .map_err(|e| e.to_string())?;
        }
        // Validate the inherited descriptor before taking ownership. Never
        // interpret a path, standard stream, or network socket as a reply.
        let mut kind: libc::c_int = 0;
        let mut len = std::mem::size_of_val(&kind) as libc::socklen_t;
        let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut address_len = std::mem::size_of_val(&address) as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut kind as *mut libc::c_int).cast(),
                &mut len,
            )
        } != 0
            || kind != libc::SOCK_DGRAM
            || unsafe {
                libc::getsockname(
                    fd,
                    (&mut address as *mut libc::sockaddr_storage).cast(),
                    &mut address_len,
                )
            } != 0
            || address.ss_family != libc::AF_UNIX as libc::sa_family_t
        {
            return Err("invalid Picture reply socket".into());
        }
        let socket = unsafe { UnixDatagram::from_raw_fd(fd) };
        socket.peer_addr().map_err(|e| e.to_string())?;
        if unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        socket.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok((
            Self {
                socket,
                version: witness,
                sent: false,
            },
            PathBuf::from(path),
        ))
    }
    pub(crate) fn version(&self) -> [u8; 56] {
        self.version
    }
    pub(crate) fn send(
        &mut self,
        frame: ImageFrame,
        selection: ImageSelection,
    ) -> Result<(), String> {
        if self.sent
            || !matches!(selection, ImageSelection::Region(_))
            || ImageAnchor::capture(frame, selection).is_none()
        {
            return Err("invalid or already sent Picture region".into());
        }
        let packet = serde_json::to_vec(&serde_json::json!({
            "protocol": 1, "source_version": version_text(self.version), "frame": frame, "selection": selection
        })).map_err(|e| e.to_string())?;
        if packet.len() > MAX_REPLY
            || self.socket.send(&packet).map_err(|e| e.to_string())? != packet.len()
        {
            return Err("Picture reply incomplete".into());
        }
        self.sent = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_knowledge::image_anchors::ImageRegion;
    use std::os::fd::IntoRawFd;

    #[test]
    fn private_reply_is_versioned_bounded_and_single_use() {
        let (receive, reply) = UnixDatagram::pair().unwrap();
        receive
            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        let fd = reply.into_raw_fd();
        let version = [0xab; 56];
        let args = [
            "--knowledge-capture".into(),
            fd.to_string().into(),
            version_text(version).into(),
            "--".into(),
            "/tmp/image.jpg".into(),
        ];
        let (mut reply, path) = CaptureReply::parse(&args).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/image.jpg"));
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        let frame = ImageFrame::new(32, 64).unwrap();
        let region = ImageSelection::Region(ImageRegion::new(4, 8, 12, 16).unwrap());
        assert!(reply.send(frame, ImageSelection::Whole).is_err());
        assert!(
            reply
                .send(
                    frame,
                    ImageSelection::Region(ImageRegion::new(4, 8, 33, 16).unwrap())
                )
                .is_err()
        );
        reply.send(frame, region).unwrap();
        assert!(reply.send(frame, region).is_err());
        let mut bytes = [0; MAX_REPLY + 1];
        let count = receive.recv(&mut bytes).unwrap();
        assert_eq!(
            parse_reply(&bytes[..count], version).unwrap(),
            (frame, region)
        );
        assert!(parse_reply(&bytes[..count], [0; 56]).is_err());
        assert!(parse_reply(&bytes, version).is_err());
    }
}
