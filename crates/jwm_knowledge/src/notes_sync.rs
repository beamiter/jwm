//! Transport-independent planning for paired Notes replicas.
//!
//! A plan is advisory, never a permission to overwrite. The transport must
//! verify both observations again under held replica locks before publishing.

#[cfg(all(target_os = "linux", feature = "local"))]
mod manifest;
#[cfg(all(target_os = "linux", feature = "local"))]
mod replica_lock;
#[cfg(all(target_os = "linux", feature = "local"))]
mod root;
#[cfg(all(target_os = "linux", feature = "local"))]
pub use manifest::{ManifestNote, read_manifest};
#[cfg(all(target_os = "linux", feature = "local"))]
pub use replica_lock::{ReplicaLock, ReplicaLockError};
#[cfg(all(target_os = "linux", feature = "local"))]
pub use root::{LocalRootWitness, open_notebook_root};

#[cfg(all(target_os = "linux", feature = "local"))]
mod body;
#[cfg(all(target_os = "linux", feature = "local"))]
pub use body::{OfferedNoteWitness, decode_note_body, read_offered_note};

#[cfg(all(target_os = "linux", feature = "local"))]
mod import;
#[cfg(all(target_os = "linux", feature = "local"))]
pub use import::{NewNoteError, NewNoteOutcome, NewNoteTarget, import_new_note};

mod identity;
#[cfg(all(target_os = "linux", feature = "local"))]
pub use identity::read_replica_identity;
pub use identity::{IdentityError, ReplicaIdentity, verify_identity_pair};

#[cfg(all(target_os = "linux", feature = "local"))]
pub mod pair_config;
#[cfg(all(target_os = "linux", feature = "local"))]
mod pair_transport;
#[cfg(all(target_os = "linux", feature = "local"))]
pub use pair_transport::{
    OwnedFirstSyncEntry, PairPreviewError, SelectableNoteOffer, SelectablePairPreview,
    SelectedNotePull, SelectedPullError, SelectedPullResult, preview_child_pair,
    preview_child_pair_offers, pull_selected_note,
};

#[cfg(all(target_os = "linux", feature = "local"))]
mod desktop_preview;
#[cfg(all(target_os = "linux", feature = "local"))]
mod summary;
#[cfg(all(target_os = "linux", feature = "local"))]
pub use desktop_preview::{
    BoundPreviewOffers, DesktopPreviewError, DesktopPullCompletion, DesktopPullError,
    DesktopPullJob, PairConfigWitness, SelectedDesktopOffer, run_desktop_bound_offers,
    run_desktop_offers, run_desktop_preview, run_desktop_selected_pull,
};
#[cfg(all(target_os = "linux", feature = "local"))]
pub use summary::{
    MAX_OFFERS_JSON_BYTES, MAX_PREVIEW_SUMMARY_BYTES, MAX_SELECTABLE_OFFERS, PreviewCounts,
    PreviewOffers, PreviewSummaryError, decode_preview_offers, decode_preview_summary,
    encode_preview_summary,
};

mod preview;
pub use preview::{FirstSyncEntry, FirstSyncKind, preview_first_sync};

mod wire;
pub use wire::{
    CompleteManifest, MAX_MANIFEST_PAYLOAD, MAX_PATH_BYTES, ManifestDecodeError, ManifestEntry,
    decode_manifest_frame,
};

/// SHA-256 of the exact note bytes (including BOM and line endings).
pub type NoteDigest = [u8; 32];
/// Persistent ID of a notebook replica, independent of host aliases and paths.
pub type ReplicaId = [u8; 16];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Local,
    Peer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotePlan {
    NoChange,
    /// Both sides have these bytes. A durable receipt may record their base.
    Agree(NoteDigest),
    /// Transfer only if both witnesses, including absence, still match.
    Transfer {
        from: Side,
        digest: NoteDigest,
        expected_target: Option<NoteDigest>,
    },
    /// Both sides have different bytes and neither is proven unchanged.
    Diverged,
    /// A previously synchronized path is missing. Preserve any survivor.
    MissingPreviouslySynced,
}

/// The base must be a common confirmed receipt, not a timestamp or a guess.
/// `None` observations mean confirmed absence, never an I/O or listing failure.
pub fn plan_note(
    base: Option<NoteDigest>,
    local: Option<NoteDigest>,
    peer: Option<NoteDigest>,
) -> NotePlan {
    use NotePlan::*;
    let transfer = |from, digest, expected_target| Transfer {
        from,
        digest,
        expected_target,
    };
    match (base, local, peer) {
        (_, Some(a), Some(b)) if a == b => Agree(a),
        (Some(known), Some(a), Some(b)) if known == b => transfer(Side::Local, a, Some(b)),
        (Some(known), Some(a), Some(b)) if known == a => transfer(Side::Peer, b, Some(a)),
        (_, Some(_), Some(_)) => Diverged,
        (Some(_), _, _) => MissingPreviouslySynced,
        (None, Some(a), None) => transfer(Side::Local, a, None),
        (None, None, Some(b)) => transfer(Side::Peer, b, None),
        (None, None, None) => NoChange,
    }
}

/// Acquire the two per-replica guards in the same order from either end.
/// Callers must use exclusive nonblocking acquisition on stable notebook
/// lock identities and keep each guard for the entire transaction.
/// The first guard never survives a failed attempt:
/// the first guard is dropped automatically if the second acquisition fails.
/// On success the result is always (local guard, peer guard).
pub fn try_lock_pair<G, E>(
    local: ReplicaId,
    peer: ReplicaId,
    mut try_lock: impl FnMut(Side) -> Result<G, E>,
) -> Result<(G, G), PairLockError<E>> {
    use std::cmp::Ordering;
    let (first, second) = match local.cmp(&peer) {
        Ordering::Equal => return Err(PairLockError::SameReplica),
        Ordering::Less => (Side::Local, Side::Peer),
        Ordering::Greater => (Side::Peer, Side::Local),
    };
    let a = try_lock(first).map_err(|error| PairLockError::Acquire(first, error))?;
    let b = try_lock(second).map_err(|error| PairLockError::Acquire(second, error))?;
    Ok(match first {
        Side::Local => (a, b),
        Side::Peer => (b, a),
    })
}

#[derive(Debug, Eq, PartialEq)]
pub enum PairLockError<E> {
    SameReplica,
    Acquire(Side, E),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Barrier, Mutex, TryLockError};

    const A: NoteDigest = [1; 32];
    const B: NoteDigest = [2; 32];
    const C: NoteDigest = [3; 32];

    #[test]
    fn first_sync_copies_only_into_verified_absence() {
        assert_eq!(plan_note(None, Some(A), Some(B)), NotePlan::Diverged);
        assert_eq!(
            plan_note(None, None, Some(B)),
            NotePlan::Transfer {
                from: Side::Peer,
                digest: B,
                expected_target: None
            }
        );
        assert_eq!(plan_note(None, None, None), NotePlan::NoChange);
    }

    #[test]
    fn edited_side_requires_exact_unchanged_target() {
        use NotePlan::*;
        assert_eq!(
            plan_note(Some(A), Some(B), Some(A)),
            Transfer {
                from: Side::Local,
                digest: B,
                expected_target: Some(A)
            }
        );
        assert_eq!(
            plan_note(Some(A), Some(A), Some(B)),
            Transfer {
                from: Side::Peer,
                digest: B,
                expected_target: Some(A)
            }
        );
        assert_eq!(plan_note(Some(A), Some(B), Some(C)), Diverged);
        assert_eq!(plan_note(Some(A), Some(B), Some(B)), Agree(B));
        assert_eq!(plan_note(Some(A), Some(A), Some(A)), Agree(A));
    }

    #[test]
    fn previously_synced_missing_neither_deletes_nor_resurrects() {
        for (local, peer) in [(None, Some(A)), (Some(B), None), (None, None)] {
            assert_eq!(
                plan_note(Some(A), local, peer),
                NotePlan::MissingPreviouslySynced
            );
        }
    }

    #[test]
    fn reverse_initiator_reports_busy_without_acquiring_other_replica() {
        let a = Mutex::new(());
        let b = Mutex::new(());
        let first_locked = Barrier::new(2);
        let reverse_finished = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let held = try_lock_pair([1; 16], [2; 16], |side| match side {
                    Side::Local => {
                        let guard = a.try_lock();
                        first_locked.wait();
                        reverse_finished.wait();
                        guard
                    }
                    Side::Peer => b.try_lock(),
                });
                assert!(held.is_ok());
            });
            first_locked.wait();
            let mut attempted = Vec::new();
            let reverse = try_lock_pair([2; 16], [1; 16], |side| {
                attempted.push(side);
                match side {
                    Side::Peer => a.try_lock(),
                    Side::Local => b.try_lock(),
                }
            });
            reverse_finished.wait();
            assert!(matches!(
                reverse,
                Err(PairLockError::Acquire(Side::Peer, TryLockError::WouldBlock))
            ));
            assert_eq!(attempted, [Side::Peer]);
        });
        assert!(a.try_lock().is_ok() && b.try_lock().is_ok());
    }

    #[test]
    fn overlapping_pair_uses_the_same_notebook_lock() {
        let (a, b, c) = (Mutex::new(()), Mutex::new(()), Mutex::new(()));
        let held = try_lock_pair([2; 16], [1; 16], |side| match side {
            Side::Local => a.try_lock().map(|lock| (Side::Local, lock)),
            Side::Peer => b.try_lock().map(|lock| (Side::Peer, lock)),
        })
        .unwrap();
        assert_eq!((held.0.0, held.1.0), (Side::Local, Side::Peer));
        let overlap = try_lock_pair([2; 16], [3; 16], |side| match side {
            Side::Local => a.try_lock(),
            Side::Peer => c.try_lock(),
        });
        assert!(matches!(
            overlap,
            Err(PairLockError::Acquire(
                Side::Local,
                TryLockError::WouldBlock
            ))
        ));
        assert!(c.try_lock().is_ok());
    }

    #[test]
    fn second_lock_failure_releases_first_and_same_replica_never_locks() {
        let a = Mutex::new(());
        let b = Mutex::new(());
        let busy = b.lock().unwrap();
        let failed = try_lock_pair([1; 16], [2; 16], |side| match side {
            Side::Local => a.try_lock(),
            Side::Peer => b.try_lock(),
        });
        assert!(matches!(
            failed,
            Err(PairLockError::Acquire(Side::Peer, TryLockError::WouldBlock))
        ));
        assert!(a.try_lock().is_ok());
        drop(busy);
        assert!(matches!(
            try_lock_pair::<(), ()>([1; 16], [1; 16], |_| panic!("must not lock")),
            Err(PairLockError::SameReplica)
        ));
    }
}
