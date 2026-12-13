//! Bounded SFTP v3 packet values.

use super::{Error, Metadata, Result};
use crate::remote_location::RemoteEntryKind;
use std::time::{Duration, UNIX_EPOCH};

pub(super) const MAX_PACKET: usize = 1024 * 1024;
pub(super) const MAX_STRING: usize = 256 * 1024;
pub(super) const MAX_HANDLE: usize = 64 * 1024;
pub(crate) const MAX_READ: usize = 64 * 1024;

pub(super) struct Packet {
    bytes: Vec<u8>,
}

impl Packet {
    pub(super) fn new(kind: u8) -> Self {
        Self { bytes: vec![kind] }
    }
    pub(super) fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_be_bytes());
    }
    pub(super) fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_be_bytes());
    }
    pub(super) fn string(&mut self, value: &[u8]) -> Result<()> {
        if value.len() > MAX_STRING
            || self
                .bytes
                .len()
                .saturating_add(value.len())
                .saturating_add(4)
                > MAX_PACKET
        {
            return Err(Error::Protocol("SFTP 请求超出数据长度限制。"));
        }
        self.u32(value.len() as u32);
        self.bytes.extend_from_slice(value);
        Ok(())
    }
    pub(super) fn finish(self) -> Vec<u8> {
        let mut packet = Vec::with_capacity(self.bytes.len() + 4);
        packet.extend_from_slice(&(self.bytes.len() as u32).to_be_bytes());
        packet.extend_from_slice(&self.bytes);
        packet
    }
}

pub(super) struct Values<'a> {
    pub(super) bytes: &'a [u8],
}

impl<'a> Values<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }
    pub(super) fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub(super) fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        let value = self
            .bytes
            .get(..length)
            .ok_or(Error::Protocol("SFTP 响应数据不完整。"))?;
        self.bytes = &self.bytes[length..];
        Ok(value)
    }
    pub(super) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().expect("four bytes"),
        ))
    }
    pub(super) fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().expect("eight bytes"),
        ))
    }
    pub(super) fn string(&mut self) -> Result<&'a [u8]> {
        let length = self.u32()? as usize;
        if length > MAX_STRING {
            return Err(Error::Protocol("SFTP 字符串超出长度限制。"));
        }
        self.take(length)
    }
    pub(super) fn metadata(&mut self) -> Result<Metadata> {
        let flags = self.u32()?;
        if flags & !0x8000_000f != 0 {
            return Err(Error::Protocol("SFTP 文件属性标志无效。"));
        }
        let size = if flags & 1 != 0 {
            Some(self.u64()?)
        } else {
            None
        };
        let owner = if flags & 2 != 0 {
            Some((self.u32()?, self.u32()?))
        } else {
            None
        };
        let permissions = if flags & 4 != 0 {
            Some(self.u32()?)
        } else {
            None
        };
        let (accessed, modified) = if flags & 8 != 0 {
            (Some(self.u32()?), Some(self.u32()?))
        } else {
            (None, None)
        };
        if flags & 0x8000_0000 != 0 {
            let count = self.u32()?;
            if count > 128 {
                return Err(Error::Protocol("SFTP 扩展属性过多。"));
            }
            for _ in 0..count {
                self.string()?;
                self.string()?;
            }
        }
        let kind = match permissions.map(|mode| mode & libc::S_IFMT) {
            Some(libc::S_IFREG) => RemoteEntryKind::File,
            Some(libc::S_IFDIR) => RemoteEntryKind::Directory,
            Some(libc::S_IFLNK) => RemoteEntryKind::Symlink,
            _ => RemoteEntryKind::Other,
        };
        Ok(Metadata {
            kind,
            size,
            modified: modified.and_then(|seconds| {
                UNIX_EPOCH.checked_add(Duration::from_secs(u64::from(seconds)))
            }),
            permissions,
            owner,
            accessed,
        })
    }
    pub(super) fn end(&self) -> Result<()> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(Error::Protocol("SFTP 响应包含多余数据。"))
        }
    }
}

pub(super) fn status(values: &mut Values<'_>) -> Result<()> {
    let code = values.u32()?;
    // Server descriptions can contain arbitrary text. Keep the public error
    // bounded and use stable codes rather than logging paths or credentials.
    values.string()?;
    values.string()?;
    values.end()?;
    match code {
        0 => Ok(()),
        1 => Err(Error::Eof),
        2 => Err(Error::NotFound),
        3 => Err(Error::PermissionDenied),
        7 => Err(Error::Disconnected),
        _ => Err(Error::Status(code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packet_values_reject_short_or_oversized_data() {
        let mut packet = Packet::new(5);
        packet.u32(9);
        packet.string(b"handle").unwrap();
        packet.u64(17);
        packet.u32(10);
        let bytes = packet.finish();
        let mut values = Values::new(&bytes[4..]);
        assert_eq!(values.byte().unwrap(), 5);
        assert_eq!(values.u32().unwrap(), 9);
        assert_eq!(values.string().unwrap(), b"handle");
        assert_eq!(values.u64().unwrap(), 17);
        assert_eq!(values.u32().unwrap(), 10);
        values.end().unwrap();
        assert!(Values::new(&[0, 0, 0]).u32().is_err());
        assert!(Values::new(&u32::MAX.to_be_bytes()).string().is_err());
        assert!(Packet::new(1).string(&vec![0; MAX_STRING + 1]).is_err());
    }
}
