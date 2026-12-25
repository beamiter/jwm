//! Explicitly provisioned replica identities. These are not SSH authentication.
use super::ReplicaId;

/// Two independently provisioned opaque tokens, neither derived from a path
/// nor from the host alias. A cloned notebook must be provisioned anew.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReplicaIdentity {
    replica: ReplicaId,
    root: [u8; 16],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentityError {
    Invalid,
    Mismatch,
    SameReplica,
}

impl ReplicaIdentity {
    pub fn decode(bytes: &[u8]) -> Result<Self, IdentityError> {
        let raw: [u8; 32] = bytes.try_into().map_err(|_| IdentityError::Invalid)?;
        let replica = raw[..16].try_into().expect("fixed identity length");
        let root = raw[16..].try_into().expect("fixed identity length");
        if replica == [0; 16] || root == [0; 16] || replica == root {
            return Err(IdentityError::Invalid);
        }
        Ok(Self { replica, root })
    }

    pub fn encode(self) -> [u8; 32] {
        let mut raw = [0; 32];
        raw[..16].copy_from_slice(&self.replica);
        raw[16..].copy_from_slice(&self.root);
        raw
    }

    pub fn replica(self) -> ReplicaId {
        self.replica
    }
}

/// Match both independently trusted pairing records, not just advertised
/// tokens. Call before acquiring either lock and again before planning. Host
/// authentication and binding observations to the held channels are separate.
pub fn verify_identity_pair(
    expected: (ReplicaIdentity, ReplicaIdentity),
    observed: (ReplicaIdentity, ReplicaIdentity),
) -> Result<(ReplicaId, ReplicaId), IdentityError> {
    if expected != observed {
        return Err(IdentityError::Mismatch);
    }
    if observed.0.replica == observed.1.replica || observed.0.root == observed.1.root {
        return Err(IdentityError::SameReplica);
    }
    Ok((observed.0.replica, observed.1.replica))
}

#[cfg(all(target_os = "linux", feature = "local"))]
pub fn read_replica_identity(root: &std::fs::File) -> std::io::Result<ReplicaIdentity> {
    use jwm_content_core::FileVersion;
    use rustix::fs::{Mode, OFlags, openat};
    use std::{
        fs::File,
        io::{self, Read},
        os::{fd::AsRawFd, unix::fs::MetadataExt},
    };

    fn pin(root: &File) -> io::Result<File> {
        Ok(File::from(openat(
            root,
            ".jwm-notes-replica",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?))
    }

    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let pinned = pin(root)?;
    let metadata = pinned.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() != 32 {
        return Err(invalid());
    }
    let version = FileVersion::from(&metadata);
    let file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
    if FileVersion::from(&file.metadata()?) != version {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(33);
    (&file).take(33).read_to_end(&mut bytes)?;
    if FileVersion::from(&file.metadata()?) != version
        || FileVersion::from(&pin(root)?.metadata()?) != version
    {
        return Err(invalid());
    }
    ReplicaIdentity::decode(&bytes).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(a: u8, b: u8) -> ReplicaIdentity {
        let mut bytes = [a; 32];
        bytes[16..].fill(b);
        ReplicaIdentity::decode(&bytes).unwrap()
    }

    #[test]
    fn pair_rejects_wrong_root_replica_and_clone_in_both_directions() {
        let (a, b, c) = (id(1, 2), id(3, 4), id(5, 6));
        assert_eq!(verify_identity_pair((a, b), (a, b)), Ok(([1; 16], [3; 16])));
        assert_eq!(verify_identity_pair((b, a), (b, a)), Ok(([3; 16], [1; 16])));
        assert_eq!(
            verify_identity_pair((a, b), (a, c)),
            Err(IdentityError::Mismatch)
        );
        assert_eq!(
            verify_identity_pair((a, b), (id(1, 8), b)),
            Err(IdentityError::Mismatch)
        );
        for clone in [a, id(1, 9), id(9, 2)] {
            assert_eq!(
                verify_identity_pair((a, clone), (a, clone)),
                Err(IdentityError::SameReplica)
            );
            assert_eq!(
                verify_identity_pair((clone, a), (clone, a)),
                Err(IdentityError::SameReplica)
            );
        }
    }

    #[test]
    fn malformed_identity_cannot_be_used_for_pairing() {
        assert_eq!(
            ReplicaIdentity::decode(&[0; 32]),
            Err(IdentityError::Invalid)
        );
        assert_eq!(
            ReplicaIdentity::decode(&[1; 32]),
            Err(IdentityError::Invalid)
        );
        assert_eq!(
            ReplicaIdentity::decode(&[1; 31]),
            Err(IdentityError::Invalid)
        );
        assert_eq!(
            ReplicaIdentity::decode(&[1; 33]),
            Err(IdentityError::Invalid)
        );
        assert_eq!(ReplicaIdentity::decode(&id(1, 2).encode()), Ok(id(1, 2)));
    }
}
