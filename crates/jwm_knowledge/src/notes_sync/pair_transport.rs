//! Own authenticated helper channels for paired preview and selected pull.
//! The caller is responsible for authenticated, non-PTY SSH setup. This
//! module neither constructs a remote command nor accepts host identities
//! from untrusted transport output.
use super::{
    CompleteManifest, FirstSyncKind, IdentityError, LocalRootWitness, MAX_MANIFEST_PAYLOAD,
    ManifestDecodeError, ManifestEntry, NewNoteError, NewNoteOutcome, NewNoteTarget,
    ReplicaIdentity, ReplicaLock, ReplicaLockError, Side, decode_manifest_frame, decode_note_body,
    import_new_note, open_notebook_root, preview_first_sync, read_replica_identity,
    verify_identity_pair,
    wire::{MAX_NOTE_BYTES, valid_leaf},
};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{
    io::{self, Read, Write},
    os::fd::{AsFd, AsRawFd},
    path::Path,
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
    Ok(preview_pair(local, peer, expected, deadline, false)?.entries)
}

/// A peer-only leaf from the exact complete locked observation. This is a
/// selectable offer, not proof the destination path is vacant or writable.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SelectableNoteOffer {
    pub path: String,
    pub offered: ManifestEntry,
}

#[derive(Debug, Eq, PartialEq)]
pub struct SelectablePairPreview {
    pub entries: Vec<OwnedFirstSyncEntry>,
    pub offers: Vec<SelectableNoteOffer>,
}

/// The peer must be explicitly provisioned for v4 with a fixed root witness.
/// Negotiate v4 to verify that capability without requesting any note body.
/// Legacy inventory-only callers must keep using preview_child_pair.
pub fn preview_child_pair_offers(
    local: Child,
    peer: Child,
    expected: (ReplicaIdentity, ReplicaIdentity),
    deadline: Instant,
) -> Result<SelectablePairPreview, PairPreviewError> {
    preview_pair(local, peer, expected, deadline, true)
}

fn preview_pair(
    local: Child,
    peer: Child,
    expected: (ReplicaIdentity, ReplicaIdentity),
    deadline: Instant,
    offers: bool,
) -> Result<SelectablePairPreview, PairPreviewError> {
    let mut local = Channel::new(local, Side::Local);
    let mut peer = Channel::new(peer, Side::Peer);
    let deadline = deadline.min(Instant::now() + MAX_SESSION);
    local.prepare()?;
    peer.prepare()?;
    verify_identity_pair(expected, expected).map_err(PairPreviewError::Identity)?;
    local.send(b"JWMNS\x03", deadline)?;
    peer.send(if offers { b"JWMNS\x04" } else { b"JWMNS\x03" }, deadline)?;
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
    let entries: Vec<_> = preview_first_sync(expected, observed, &left, &right)
        .map_err(PairPreviewError::Identity)?
        .into_iter()
        .map(|e| OwnedFirstSyncEntry {
            path: e.path.to_owned(),
            kind: e.kind,
        })
        .collect();
    let offers = if offers {
        entries
            .iter()
            .filter(|entry| entry.kind == FirstSyncKind::PeerOnly && valid_leaf(&entry.path))
            .map(|entry| SelectableNoteOffer {
                path: entry.path.clone(),
                offered: right
                    .entries()
                    .get(&entry.path)
                    .expect("peer-only observation")
                    .clone(),
            })
            .collect()
    } else {
        Vec::new()
    };
    local.send(b"Q", deadline)?;
    peer.send(b"Q", deadline)?;
    local.finish(deadline)?;
    peer.finish(deadline)?;
    Ok(SelectablePairPreview { entries, offers })
}

/// Immutable target and offer chosen by the caller. The root witness and both
/// identities must come from the trusted pairing, not the helper response.
pub struct SelectedNotePull<'a> {
    pub local_root: &'a Path,
    pub local_witness: LocalRootWitness,
    pub identities: (ReplicaIdentity, ReplicaIdentity),
    pub name: &'a str,
    pub offered: &'a ManifestEntry,
}

#[derive(Debug)]
pub enum SelectedPullError {
    InvalidSelection,
    OfferChanged,
    Transport(PairPreviewError),
    Import(NewNoteError),
}

impl From<PairPreviewError> for SelectedPullError {
    fn from(error: PairPreviewError) -> Self {
        Self::Transport(error)
    }
}

/// The publication observation is independent of release acknowledgement.
/// Failure after publication must never be reported as a cancelled transfer
/// or used to retry the write. These are not common-base receipts.
#[derive(Debug)]
pub struct SelectedPullResult {
    pub outcome: NewNoteOutcome,
    pub release: Result<(), PairPreviewError>,
}

/// Pull precisely one previously selected top-level note from an explicitly
/// body-enabled v4 helper via an already authenticated channel. The caller
/// owns the operation independently of its modal and must retain the result
/// for the original notebook. No automatic retry, overwrite or common base.
/// The eligibility callback checks the original draft/cancellation state
/// before the read and immediately before the fresh remote witness.
/// This library boundary does not establish SSH authentication or enable v4.
pub fn pull_selected_note(
    peer: Child,
    selection: SelectedNotePull<'_>,
    deadline: Instant,
    mut eligible: impl FnMut() -> io::Result<()>,
) -> Result<SelectedPullResult, SelectedPullError> {
    let mut peer = Channel::new(peer, Side::Peer);
    let deadline = deadline.min(Instant::now() + MAX_SESSION);
    let SelectedNotePull {
        local_root,
        local_witness,
        identities,
        name,
        offered,
    } = selection;
    if !valid_leaf(name) || offered.bytes > MAX_NOTE_BYTES {
        return Err(SelectedPullError::InvalidSelection);
    }
    let local_error = |e: io::Error| PairPreviewError::Io(Side::Local, e.kind());
    remaining(deadline).map_err(local_error)?;
    eligible().map_err(local_error)?;
    let root = open_notebook_root(local_root, Some(local_witness)).map_err(local_error)?;
    let local_id = read_replica_identity(&root).map_err(local_error)?;
    peer.prepare()?;
    peer.send(b"JWMNS\x04", deadline)?;
    let observed = (local_id, peer.identity(deadline)?);
    let (a, b) = verify_identity_pair(identities, observed).map_err(PairPreviewError::Identity)?;
    let acquire_local = || {
        ReplicaLock::try_acquire(&root).map_err(|e| match e {
            ReplicaLockError::Busy => PairPreviewError::Busy(Side::Local),
            ReplicaLockError::Io(error) => local_error(error),
        })
    };
    let local_lock = if a < b {
        let lock = acquire_local()?;
        peer.lock(deadline)?;
        lock
    } else {
        peer.lock(deadline)?;
        acquire_local()?
    };
    // Ensure that the named root and configured token still identify the
    // locked descriptor before requesting any body from the remote notebook.
    let current = open_notebook_root(local_root, Some(local_witness)).map_err(local_error)?;
    if !local_lock.matches_root(&current).map_err(local_error)?
        || read_replica_identity(&current).map_err(local_error)? != local_id
    {
        return Err(PairPreviewError::Identity(IdentityError::Mismatch).into());
    }
    peer.send(b"M", deadline)?;
    let inventory = peer.inventory(deadline)?;
    if inventory.entries().get(name) != Some(offered) {
        return Err(SelectedPullError::OfferChanged);
    }
    eligible().map_err(local_error)?;
    let mut request = vec![b'N'];
    request.extend_from_slice(&(name.len() as u16).to_be_bytes());
    request.extend_from_slice(name.as_bytes());
    request.extend_from_slice(&offered.bytes.to_be_bytes());
    request.extend_from_slice(&offered.digest);
    peer.send(&request, deadline)?;
    let mut header = [0; 5];
    peer.exact(&mut header, deadline)?;
    if header[0] != b'N'
        || u32::from_be_bytes(header[1..].try_into().expect("four header bytes")) as u64
            != offered.bytes
    {
        return Err(PairPreviewError::Protocol(Side::Peer).into());
    }
    let mut frame = vec![0; 5 + offered.bytes as usize];
    frame[..5].copy_from_slice(&header);
    peer.exact(&mut frame[5..], deadline)?;
    let bytes =
        decode_note_body(&frame, offered).map_err(|_| PairPreviewError::Protocol(Side::Peer))?;
    let target = NewNoteTarget {
        path: local_root,
        witness: local_witness,
        identity: local_id,
        lock: &local_lock,
    };
    let outcome = import_new_note(target, name, offered, bytes, || {
        eligible()?;
        remaining(deadline)?;
        // The remote helper verifies the exact inode that supplied the body.
        // Do not release either lock before the local publication observation.
        let mut checked = || -> Result<(), PairPreviewError> {
            peer.send(b"V", deadline)?;
            let mut proof = [0];
            peer.exact(&mut proof, deadline)?;
            if proof != *b"V" {
                return Err(PairPreviewError::Protocol(Side::Peer));
            }
            Ok(())
        };
        checked().map_err(|error| io::Error::other(format!("source revalidation: {error:?}")))?;
        eligible()?;
        remaining(deadline).map(|_| ())
    })
    .map_err(SelectedPullError::Import)?;
    let release = peer
        .send(b"Q", deadline)
        .and_then(|()| peer.finish(deadline));
    Ok(SelectedPullResult { outcome, release })
}
