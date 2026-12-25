//! Local path and directory witness used by the preview's caller and lock helper.
use rustix::fs::{Mode, OFlags, open, openat};
use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};

/// A local opened-directory observation, not authorization or a replica ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalRootWitness {
    device: u64,
    inode: u64,
}

impl LocalRootWitness {
    pub fn from_file(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    pub fn parse(device: &OsStr, inode: &OsStr) -> io::Result<Self> {
        fn number(value: &OsStr) -> io::Result<u64> {
            let raw = value.to_str().ok_or(io::ErrorKind::InvalidInput)?;
            if raw.is_empty() || raw.len() > 20 || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            raw.parse().map_err(|_| io::ErrorKind::InvalidInput.into())
        }
        Ok(Self {
            device: number(device)?,
            inode: number(inode)?,
        })
    }

    pub fn parts(self) -> (u64, u64) {
        (self.device, self.inode)
    }
}

/// Open every component without following symlinks. A supplied witness is
/// checked against this very descriptor, which remains the helper's lock
/// and inventory target. Reopen with the same witness when reauthorizing.
pub fn open_notebook_root(path: &Path, expected: Option<LocalRootWitness>) -> io::Result<File> {
    const FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "absolute notebook path required",
        ));
    }
    let mut root = File::from(open("/", FLAGS, Mode::empty())?);
    let mut depth = 0;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid notebook path",
            ));
        };
        root = File::from(openat(&root, name, FLAGS, Mode::empty())?);
        depth += 1;
    }
    if depth == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a notebook cannot be the filesystem root",
        ));
    }
    if let Some(expected) = expected
        && LocalRootWitness::from_file(&root)? != expected
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local notebook directory changed",
        ));
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn witness_wire_is_bounded_unsigned_decimal() {
        let parse = |device: &str, inode: &str| {
            LocalRootWitness::parse(OsStr::new(device), OsStr::new(inode))
        };
        assert_eq!(
            parse("0", "18446744073709551615").unwrap().parts(),
            (0, u64::MAX)
        );
        for invalid in [
            "",
            "-1",
            "+1",
            " 1",
            "1 ",
            "0x1",
            "18446744073709551616",
            "000000000000000000001",
        ] {
            assert!(parse(invalid, "1").is_err());
            assert!(parse("1", invalid).is_err());
        }
    }
}
