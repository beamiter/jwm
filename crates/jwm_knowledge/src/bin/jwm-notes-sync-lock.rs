//! Versioned lock and read-only SSH subsystem. Body reads require explicit opt-in; no writes.
#[cfg(target_os = "linux")]
mod linux {
    use jwm_knowledge::notes_sync::{
        LocalRootWitness, MAX_MANIFEST_PAYLOAD, MAX_PATH_BYTES, ManifestEntry, ManifestNote,
        ReplicaLock, ReplicaLockError, open_notebook_root, read_manifest, read_offered_note,
        read_replica_identity,
    };
    use std::{
        fs::{File, OpenOptions},
        io::{self, Read, Write},
        os::{
            fd::{AsRawFd, RawFd},
            unix::fs::{FileTypeExt, OpenOptionsExt},
        },
        path::Path,
        time::{Duration, Instant},
    };

    const MAGIC_PREFIX: &[u8] = b"JWMNS";
    const SESSION_LIMIT: Duration = Duration::from_secs(30);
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

    fn encode_manifest(notes: &[ManifestNote]) -> io::Result<Vec<u8>> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let mut payload = Vec::new();
        payload.extend_from_slice(
            &u32::try_from(notes.len())
                .map_err(|_| invalid())?
                .to_be_bytes(),
        );
        for note in notes {
            let path = note.relative_path.to_str().ok_or_else(invalid)?.as_bytes();
            if path.is_empty() || path.len() > MAX_PATH_BYTES {
                return Err(invalid());
            }
            let entry_size = 2 + path.len() + 8 + note.digest.len();
            if entry_size > MAX_MANIFEST_PAYLOAD.saturating_sub(payload.len()) {
                return Err(invalid());
            }
            payload.extend_from_slice(&(path.len() as u16).to_be_bytes());
            payload.extend_from_slice(path);
            payload.extend_from_slice(&note.bytes.to_be_bytes());
            payload.extend_from_slice(&note.digest);
        }
        let mut frame = Vec::with_capacity(5 + payload.len());
        frame.push(b'M');
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    fn session_checkpoint(input: RawFd, deadline: Instant) -> io::Result<()> {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut descriptor = libc::pollfd {
            fd: input,
            events: 0,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut descriptor, 1, 0) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        if descriptor.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }

    /// Nonblocking writes to the new output description let an unreading
    /// peer time out under the same absolute session deadline.
    fn write_manifest(
        output: &mut (impl Write + AsRawFd),
        input: RawFd,
        mut remaining: &[u8],
        deadline: Instant,
    ) -> io::Result<()> {
        while !remaining.is_empty() {
            session_checkpoint(input, deadline)?;
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut descriptors = [
                libc::pollfd {
                    fd: output.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                },
                libc::pollfd {
                    fd: input,
                    events: 0,
                    revents: 0,
                },
            ];
            let result = unsafe {
                libc::poll(
                    descriptors.as_mut_ptr(),
                    2,
                    (timeout.as_millis() as i32).max(1),
                )
            };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            session_checkpoint(input, deadline)?;
            if descriptors[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if descriptors[0].revents & libc::POLLOUT == 0 {
                continue;
            }
            match output.write(&remaining[..remaining.len().min(8192)]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => remaining = &remaining[written..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn serve(
        root: &File,
        allow_body_read: bool,
        mut next_byte: impl FnMut() -> io::Result<Option<u8>>,
        mut output: impl Write,
        mut checkpoint: impl FnMut() -> io::Result<()>,
        reauthorize: impl Fn() -> io::Result<File>,
        mut send_manifest: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        for expected in MAGIC_PREFIX {
            match next_byte()? {
                None => return Ok(()),
                Some(actual) if actual == *expected => {}
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        let version = match next_byte()? {
            None => return Ok(()),
            Some(version @ 1..=3) => version,
            Some(4) if allow_body_read => 4,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let identity = if version >= 3 {
            let current = reauthorize()?;
            let pinned = root.metadata()?;
            let named = current.metadata()?;
            use std::os::unix::fs::MetadataExt;
            if (pinned.dev(), pinned.ino()) != (named.dev(), named.ino()) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Some(read_replica_identity(&current)?)
        } else {
            None
        };
        if let Some(identity) = identity {
            let mut reply = [0; 33];
            reply[0] = b'R';
            reply[1..].copy_from_slice(&identity.encode());
            respond(&mut output, &reply)?;
        } else {
            respond(&mut output, b"R")?;
        }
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
        let verify_binding = || -> io::Result<()> {
            let named = reauthorize()?;
            if !lock.matches_root(&named)?
                || identity
                    .is_some_and(|expected| read_replica_identity(&named).ok() != Some(expected))
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        };
        if version >= 3 {
            verify_binding()?;
        }
        respond(&mut output, b"L")?;
        let mut manifest_sent = false;
        let mut offer = None;
        let mut body_sent = false;
        let mut body_witness: Option<jwm_knowledge::notes_sync::OfferedNoteWitness> = None;
        loop {
            match next_byte()? {
                None | Some(b'Q') => return Ok(()),
                Some(b'M') if version >= 2 && !manifest_sent => {
                    // The named operator-configured route must still name this
                    // locked inode. An old retained descriptor alone is not
                    // authority to expose inventory after route replacement.
                    verify_binding()?;
                    let notes = read_manifest(root, &lock, &mut checkpoint)?;
                    let frame = encode_manifest(&notes)?;
                    checkpoint()?;
                    verify_binding()?;
                    send_manifest(&frame)?;
                    manifest_sent = true;
                    if version == 4 {
                        offer = Some(notes);
                    }
                }
                Some(b'N') if version == 4 && manifest_sent && !body_sent => {
                    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
                    let mut read = |length: usize| -> io::Result<Vec<u8>> {
                        (0..length)
                            .map(|_| next_byte()?.ok_or_else(invalid))
                            .collect()
                    };
                    let length =
                        u16::from_be_bytes(read(2)?.try_into().map_err(|_| invalid())?) as usize;
                    if length == 0 || length > MAX_PATH_BYTES {
                        return Err(invalid());
                    }
                    let name = String::from_utf8(read(length)?).map_err(|_| invalid())?;
                    let bytes = u64::from_be_bytes(read(8)?.try_into().map_err(|_| invalid())?);
                    let digest = read(32)?.try_into().map_err(|_| invalid())?;
                    let expected = ManifestEntry { bytes, digest };
                    if !offer.as_ref().is_some_and(|notes| {
                        notes.iter().any(|note| {
                            note.relative_path.as_os_str() == name.as_str()
                                && note.bytes == bytes
                                && note.digest == digest
                        })
                    }) {
                        return Err(invalid());
                    }
                    verify_binding()?;
                    let (frame, witness) =
                        read_offered_note(root, &lock, &name, &expected, &mut checkpoint)?;
                    checkpoint()?;
                    verify_binding()?;
                    send_manifest(&frame)?;
                    body_sent = true;
                    body_witness = Some(witness);
                }
                Some(b'V') if version == 4 && body_witness.is_some() => {
                    // One fresh verification of the exact source already
                    // transmitted; no path, second body or writable command.
                    let witness = body_witness.take().expect("checked witness");
                    verify_binding()?;
                    witness.revalidate(root, &lock, &mut checkpoint)?;
                    checkpoint()?;
                    verify_binding()?;
                    send_manifest(b"V")?;
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
    }

    pub(super) fn run() {
        let result = (|| -> io::Result<()> {
            let mut args = std::env::args_os().skip(1);
            let root = args.next().ok_or(io::ErrorKind::InvalidInput)?;
            let (expected, allow_body_read) = match args.next() {
                None => (None, false),
                Some(flag) if flag == "--expect-root" => {
                    let device = args.next().ok_or(io::ErrorKind::InvalidInput)?;
                    let inode = args.next().ok_or(io::ErrorKind::InvalidInput)?;
                    let allow_body_read = match args.next() {
                        None => false,
                        Some(flag) if flag == "--allow-body-read" && args.next().is_none() => true,
                        _ => return Err(io::ErrorKind::InvalidInput.into()),
                    };
                    (
                        Some(LocalRootWitness::parse(&device, &inode)?),
                        allow_body_read,
                    )
                }
                Some(_) => return Err(io::ErrorKind::InvalidInput.into()),
            };
            let path = Path::new(&root);
            let root = open_notebook_root(path, expected)?;
            let deadline = Instant::now() + SESSION_LIMIT;
            // Avoid StdinLock's buffered read, which could make poll miss bytes
            // prefetched into userspace. Read the SSH pipe directly.
            let mut input = File::open("/proc/self/fd/0")?;
            let input_fd = input.as_raw_fd();
            serve(
                &root,
                allow_body_read,
                || read_byte(&mut input, deadline),
                io::stdout().lock(),
                || session_checkpoint(input_fd, deadline),
                || open_notebook_root(path, expected),
                |frame| {
                    // R/L have already been flushed. Open a separate
                    // nonblocking pipe description for the larger v2 reply.
                    let mut output = OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                        .open("/proc/self/fd/1")?;
                    if !output.metadata()?.file_type().is_fifo() {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                    write_manifest(&mut output, input_fd, frame, deadline)
                },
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
        fn stalled_manifest_writer_has_an_absolute_deadline() {
            let (mut output, _unreading_peer) = UnixStream::pair().unwrap();
            let (input, _live_peer) = UnixStream::pair().unwrap();
            output.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(100);
            let error = write_manifest(
                &mut output,
                input.as_raw_fd(),
                &vec![0; MAX_MANIFEST_PAYLOAD],
                deadline,
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        }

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
