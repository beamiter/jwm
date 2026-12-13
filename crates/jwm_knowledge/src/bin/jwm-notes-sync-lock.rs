//! Versioned lock-only SSH subsystem. It is deliberately unable to transfer notes.
#[cfg(target_os = "linux")]
mod linux {
    use jwm_knowledge::notes_sync::{ReplicaLock, ReplicaLockError};
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::{
        fs::File,
        io::{self, Read, Write},
        os::fd::{AsRawFd, RawFd},
        path::{Component, Path},
        time::{Duration, Instant},
    };

    const MAGIC: &[u8] = b"JWMNS\x01";
    const SESSION_LIMIT: Duration = Duration::from_secs(30);
    const ROOT_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    fn open_root(path: &Path) -> io::Result<File> {
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "absolute notebook path required",
            ));
        }
        let mut root = File::from(open("/", ROOT_FLAGS, Mode::empty())?);
        let mut depth = 0;
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid notebook path",
                ));
            };
            root = File::from(openat(&root, name, ROOT_FLAGS, Mode::empty())?);
            depth += 1;
        }
        if depth == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a notebook cannot be the filesystem root",
            ));
        }
        Ok(root)
    }

    fn read_byte(input: &mut (impl Read + AsRawFd), deadline: Instant) -> io::Result<Option<u8>> {
        fn ready(fd: RawFd, deadline: Instant) -> io::Result<()> {
            loop {
                let timeout = deadline.saturating_duration_since(Instant::now());
                if timeout.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let mut descriptor = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // poll borrows one valid descriptor for the call and never touches user data.
                let n =
                    unsafe { libc::poll(&mut descriptor, 1, (timeout.as_millis() as i32).max(1)) };
                match n {
                    n if n > 0 => return Ok(()),
                    0 => continue,
                    _ => {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                }
            }
        }
        let fd = input.as_raw_fd();
        ready(fd, deadline)?;
        let mut value = [0];
        match input.read(&mut value)? {
            0 => Ok(None),
            _ => Ok(Some(value[0])),
        }
    }

    fn respond(output: &mut impl Write, message: &[u8]) -> io::Result<()> {
        output.write_all(message)?;
        output.flush()
    }

    fn serve(
        root: &File,
        mut next_byte: impl FnMut() -> io::Result<Option<u8>>,
        mut output: impl Write,
    ) -> io::Result<()> {
        for expected in MAGIC {
            match next_byte()? {
                None => return Ok(()),
                Some(actual) if actual == *expected => {}
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        respond(&mut output, b"R")?;
        match next_byte()? {
            None | Some(b'Q') => return Ok(()),
            Some(b'L') => {}
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        let lock = match ReplicaLock::try_acquire(root) {
            Ok(lock) => lock,
            Err(ReplicaLockError::Busy) => return respond(&mut output, b"B"),
            Err(ReplicaLockError::Io(error)) => return Err(error),
        };
        respond(&mut output, b"L")?;
        let result = match next_byte() {
            Ok(None | Some(b'Q')) => Ok(()),
            Ok(Some(_)) => Err(io::ErrorKind::InvalidData.into()),
            Err(error) => Err(error),
        };
        drop(lock);
        result
    }

    pub(super) fn run() {
        let result = (|| -> io::Result<()> {
            let mut args = std::env::args_os().skip(1);
            let root = args.next().ok_or(io::ErrorKind::InvalidInput)?;
            if args.next().is_some() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let root = open_root(Path::new(&root))?;
            let deadline = Instant::now() + SESSION_LIMIT;
            // Avoid StdinLock's buffered read, which could make poll miss bytes
            // prefetched into userspace. Read the SSH pipe directly.
            let mut input = File::open("/proc/self/fd/0")?;
            serve(
                &root,
                || read_byte(&mut input, deadline),
                io::stdout().lock(),
            )
        })();
        if result.is_err() {
            // Error messages must not disclose the provisioned directory.
            eprintln!("jwm-notes-sync-lock: session rejected or ended");
            std::process::exit(1);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::net::UnixStream;

        #[test]
        fn partial_frame_cannot_extend_absolute_deadline() {
            let (mut input, mut peer) = UnixStream::pair().unwrap();
            peer.write_all(b"J").unwrap();
            let deadline = Instant::now() + Duration::from_millis(100);
            assert_eq!(read_byte(&mut input, deadline).unwrap(), Some(b'J'));
            let error = read_byte(&mut input, deadline).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux::run();
    #[cfg(not(target_os = "linux"))]
    std::process::exit(1);
}
