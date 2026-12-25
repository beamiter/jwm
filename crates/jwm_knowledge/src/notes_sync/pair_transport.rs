//! Own two already-spawned v3 helper channels through a read-only preview.
//! The caller is responsible for authenticated, non-PTY SSH setup. This
//! module neither constructs a remote command nor accepts host identities
//! from untrusted transport output.
use super::{
    CompleteManifest, FirstSyncKind, IdentityError, MAX_MANIFEST_PAYLOAD, ManifestDecodeError,
    ReplicaIdentity, Side, decode_manifest_frame, preview_first_sync, verify_identity_pair,
};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{
    io::{self, Read, Write},
    os::fd::{AsFd, AsRawFd},
    process::{Child, ChildStdin, ChildStdout},
    time::{Duration, Instant},
};

const MAX_SESSION: Duration = Duration::from_secs(30);

#[derive(Debug, Eq, PartialEq)]
pub struct OwnedFirstSyncEntry {
    pub path: String,
    pub kind: FirstSyncKind,
}

#[derive(Debug, Eq, PartialEq)]
pub enum PairPreviewError {
    Identity(IdentityError),
    Busy(Side),
    Io(Side, io::ErrorKind),
    Protocol(Side),
    Manifest(Side, ManifestDecodeError),
    Worker,
}

/// Own the process even if one or both pipes were not configured correctly.
struct Channel {
    child: Child,
    input: Option<ChildStdin>,
    output: Option<ChildStdout>,
    side: Side,
}

impl Channel {
    fn new(mut child: Child, side: Side) -> Self {
        let input = child.stdin.take();
        let output = child.stdout.take();
        Self {
            child,
            input,
            output,
            side,
        }
    }

    fn prepare(&self) -> Result<(), PairPreviewError> {
        fn configure(fd: impl AsFd) -> io::Result<()> {
            fcntl_setfl(&fd, fcntl_getfl(&fd)? | OFlags::NONBLOCK)?;
            Ok(())
        }
        let input = self
            .input
            .as_ref()
            .ok_or(PairPreviewError::Protocol(self.side))?;
        let output = self
            .output
            .as_ref()
            .ok_or(PairPreviewError::Protocol(self.side))?;
        configure(input)
            .and_then(|()| configure(output))
            .map_err(|e| self.io(e))
    }

    fn io(&self, error: io::Error) -> PairPreviewError {
        PairPreviewError::Io(self.side, error.kind())
    }

    fn send(&mut self, mut bytes: &[u8], deadline: Instant) -> Result<(), PairPreviewError> {
        let side = self.side;
        let input = self
            .input
            .as_mut()
            .ok_or(PairPreviewError::Protocol(side))?;
        while !bytes.is_empty() {
            ready(input, libc::POLLOUT, deadline)
                .map_err(|e| PairPreviewError::Io(side, e.kind()))?;
            match input.write(bytes) {
                Ok(0) => return Err(PairPreviewError::Io(side, io::ErrorKind::WriteZero)),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if retry(&e) => {}
                Err(e) => return Err(PairPreviewError::Io(side, e.kind())),
            }
        }
        Ok(())
    }

    fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> Result<usize, PairPreviewError> {
        let side = self.side;
        let output = self
            .output
            .as_mut()
            .ok_or(PairPreviewError::Protocol(side))?;
        loop {
            ready(output, libc::POLLIN, deadline)
                .map_err(|e| PairPreviewError::Io(side, e.kind()))?;
            match output.read(bytes) {
                Err(e) if retry(&e) => {}
                result => return result.map_err(|e| PairPreviewError::Io(side, e.kind())),
            }
        }
    }

    fn exact(&mut self, mut bytes: &mut [u8], deadline: Instant) -> Result<(), PairPreviewError> {
        while !bytes.is_empty() {
            let n = self.read(bytes, deadline)?;
            if n == 0 {
                return Err(PairPreviewError::Io(
                    self.side,
                    io::ErrorKind::UnexpectedEof,
                ));
            }
            bytes = &mut bytes[n..];
        }
        Ok(())
    }

    fn identity(&mut self, deadline: Instant) -> Result<ReplicaIdentity, PairPreviewError> {
        let mut hello = [0; 33];
        self.exact(&mut hello, deadline)?;
        if hello[0] != b'R' {
            return Err(PairPreviewError::Protocol(self.side));
        }
        ReplicaIdentity::decode(&hello[1..]).map_err(PairPreviewError::Identity)
    }

    fn lock(&mut self, deadline: Instant) -> Result<(), PairPreviewError> {
        self.send(b"L", deadline)?;
        let mut byte = [0];
        self.exact(&mut byte, deadline)?;
        match byte[0] {
            b'L' => Ok(()),
            b'B' => Err(PairPreviewError::Busy(self.side)),
            _ => Err(PairPreviewError::Protocol(self.side)),
        }
    }

    fn inventory(&mut self, deadline: Instant) -> Result<CompleteManifest, PairPreviewError> {
        let mut header = [0; 5];
        self.exact(&mut header, deadline)?;
        if header[0] != b'M' {
            return Err(PairPreviewError::Protocol(self.side));
        }
        let size = u32::from_be_bytes(header[1..].try_into().expect("four header bytes")) as usize;
        if size > MAX_MANIFEST_PAYLOAD {
            return Err(PairPreviewError::Manifest(
                self.side,
                ManifestDecodeError::TooLarge,
            ));
        }
        let mut frame = vec![0; header.len() + size];
        frame[..header.len()].copy_from_slice(&header);
        self.exact(&mut frame[header.len()..], deadline)?;
        decode_manifest_frame(&frame).map_err(|e| PairPreviewError::Manifest(self.side, e))
    }

    fn finish(&mut self, deadline: Instant) -> Result<(), PairPreviewError> {
        // No arbitrary extra stdout is permitted after the single frame.
        // Keep the Q/EOF and successful process exit as a release witness.
        self.input.take();
        if self.read(&mut [0], deadline)? != 0 {
            return Err(PairPreviewError::Protocol(self.side));
        }
        loop {
            if let Some(status) = self.child.try_wait().map_err(|e| self.io(e))? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(PairPreviewError::Protocol(self.side))
                };
            }
            let remain = remaining(deadline).map_err(|e| self.io(e))?;
            std::thread::sleep(remain.min(Duration::from_millis(2)));
        }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.input.take();
        self.output.take();
        // Kill/reap only the child owned by this transaction. For an SSH
        // process, remote EOF/disconnect or the helper's own deadline
        // releases its lock; local process death alone is not a remote ack.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let value = deadline.saturating_duration_since(Instant::now());
    if value.is_zero() {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(value)
    }
}

fn ready(fd: &impl AsRawFd, event: i16, deadline: Instant) -> io::Result<()> {
    loop {
        let timeout = remaining(deadline)?;
        let mut descriptor = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: event,
            revents: 0,
        };
        // poll only borrows the valid, owned descriptor for this call.
        let n = unsafe {
            libc::poll(
                &mut descriptor,
                1,
                timeout.as_millis().clamp(1, i32::MAX as u128) as i32,
            )
        };
        if n > 0 {
            if descriptor.revents & libc::POLLNVAL != 0 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            // HUP/ERR may accompany readable data; the actual I/O determines EOF.
            return Ok(());
        }
        if n < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

/// Consume two operator-selected, authenticated helper processes with piped
/// stdin/stdout (stderr must be inherited, discarded, or independently
/// drained). The caller supplies a deadline covering spawn and handshake;
/// this function never extends the original 30-second session ceiling.
/// Both identities are checked before either lock. Both M requests are
/// dispatched only after ordered lock acquisition, then drained in parallel.
/// A failed, truncated, timed out or trailing frame never yields a preview.
/// On success both Q/EOF and successful helper exits are observed. The
/// result is advisory and has no authority to publish after release.
pub fn preview_child_pair(
    local: Child,
    peer: Child,
    expected: (ReplicaIdentity, ReplicaIdentity),
    deadline: Instant,
) -> Result<Vec<OwnedFirstSyncEntry>, PairPreviewError> {
    let mut local = Channel::new(local, Side::Local);
    let mut peer = Channel::new(peer, Side::Peer);
    let deadline = deadline.min(Instant::now() + MAX_SESSION);
    local.prepare()?;
    peer.prepare()?;
    verify_identity_pair(expected, expected).map_err(PairPreviewError::Identity)?;
    local.send(b"JWMNS\x03", deadline)?;
    peer.send(b"JWMNS\x03", deadline)?;
    let observed = (local.identity(deadline)?, peer.identity(deadline)?);
    let (a, b) = verify_identity_pair(expected, observed).map_err(PairPreviewError::Identity)?;
    if a < b {
        local.lock(deadline)?;
        peer.lock(deadline)?;
    } else {
        peer.lock(deadline)?;
        local.lock(deadline)?;
    }
    local.send(b"M", deadline)?;
    peer.send(b"M", deadline)?;
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(|| local.inventory(deadline));
        let right = peer.inventory(deadline);
        (
            left.join()
                .map_err(|_| PairPreviewError::Worker)
                .and_then(|r| r),
            right,
        )
    });
    let (left, right) = (left?, right?);
    let result = preview_first_sync(expected, observed, &left, &right)
        .map_err(PairPreviewError::Identity)?
        .into_iter()
        .map(|e| OwnedFirstSyncEntry {
            path: e.path.to_owned(),
            kind: e.kind,
        })
        .collect();
    local.send(b"Q", deadline)?;
    peer.send(b"Q", deadline)?;
    local.finish(deadline)?;
    peer.finish(deadline)?;
    Ok(result)
}
