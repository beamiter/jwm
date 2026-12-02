//! Read-only restart observations for one recorded literal regular-file copy.
use crate::{
    CopyPublicationEvidence, EffectState, OperationId, OperationKind, OperationRecord,
    OperationState, OperationStore,
};
use jwm_file_core::{CopyObservation, FileIdentity};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, ResolveFlags, Stat},
    io::Errno,
};
use std::{ffi::OsStr, io, path::Path};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalCopyDestinationReview {
    UnsupportedOperation,
    /// The saved history has no publication gate. No endpoint was accessed.
    BeforePublicationGate,
    /// A gate or uncertain state lacks consistent typed publication evidence.
    AmbiguousPublicationGate,
    ParentUnavailable(io::ErrorKind),
    ParentChanged,
    DestinationAbsent,
    DestinationUnavailable(io::ErrorKind),
    DestinationChanged,
    /// Only current inode/metadata observations are compared. This does not
    /// establish bytes, durability, ownership or permission to mutate an item.
    CurrentOutputObserved {
        observation: CopyObservation,
        recorded_observation_matches: Option<bool>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalCopyReview {
    pub record: OperationRecord,
    pub publication: Option<CopyPublicationEvidence>,
    pub destination: LocalCopyDestinationReview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NamespaceDestinationReview {
    UnsupportedOperation,
    BeforeMutationGate,
    AmbiguousMutationGate,
    ParentUnavailable,
    ParentChanged,
    DestinationAbsent,
    DestinationUnavailable,
    DestinationChangedDuringReview,
    RecordedOutputIdentity {
        matches: bool,
    },
    PublicationCandidateIdentity {
        matches: bool,
    },
    /// A point-in-time identity observation. Cross-volume moves have no
    /// expected output identity in the source record.
    DestinationPresent {
        matches_source: Option<bool>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceHoldReview {
    Unavailable,
    Absent,
    CurrentIdentity { matches: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NamespaceReview {
    pub destination: NamespaceDestinationReview,
    pub source_hold: Option<SourceHoldReview>,
}

pub struct NamespaceReviewSnapshot {
    record: OperationRecord,
    classification: Option<NamespaceDestinationReview>,
}

impl NamespaceReviewSnapshot {
    /// Inspect the saved target without holding the store lock. An identity
    /// observation is neither a publication receipt nor mutation authority.
    pub fn inspect(self) -> NamespaceDestinationReview {
        self.destination()
    }

    pub fn inspect_with_source_hold(self) -> NamespaceReview {
        let destination = self.destination();
        let source_hold = if self.record.state.is_terminal() {
            None
        } else {
            self.record
                .mutation_progress
                .move_retirement
                .as_ref()
                .map(inspect_source_hold)
        };
        NamespaceReview {
            destination,
            source_hold,
        }
    }

    fn destination(&self) -> NamespaceDestinationReview {
        self.classification
            .unwrap_or_else(|| inspect_namespace_destination(&self.record))
    }
}

/// An immutable historical snapshot captured while the journal is available.
/// Filesystem inspection can run after releasing the journal service lock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalCopyReviewSnapshot {
    record: OperationRecord,
    publication: Option<CopyPublicationEvidence>,
    classification: Option<LocalCopyDestinationReview>,
}

impl LocalCopyReviewSnapshot {
    pub fn record(&self) -> &OperationRecord {
        &self.record
    }

    pub fn publication(&self) -> Option<&CopyPublicationEvidence> {
        self.publication.as_ref()
    }

    /// Inspect the saved destination without holding or accessing the store.
    pub fn inspect(self) -> LocalCopyReview {
        let destination = self.classification.unwrap_or_else(|| {
            inspect_destination(&self.record, self.publication.as_ref().unwrap())
        });
        LocalCopyReview {
            record: self.record,
            publication: self.publication,
            destination,
        }
    }
}

fn identity(stat: &Stat) -> FileIdentity {
    FileIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    }
}

fn observation(stat: &Stat) -> Option<CopyObservation> {
    Some(CopyObservation {
        file: identity(stat),
        size: u64::try_from(stat.st_size).ok()?,
        mtime_seconds: i64::try_from(i128::from(stat.st_mtime)).ok()?,
        mtime_nanos: u32::try_from(stat.st_mtime_nsec).ok()?,
        ctime_seconds: i64::try_from(i128::from(stat.st_ctime)).ok()?,
        ctime_nanos: u32::try_from(stat.st_ctime_nsec).ok()?,
    })
    .filter(|value| value.mtime_nanos < 1_000_000_000 && value.ctime_nanos < 1_000_000_000)
}

fn open_parent(path: &Path) -> io::Result<OwnedFd> {
    Ok(fs::openat2(
        fs::CWD,
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?)
}

fn unavailable(error: Errno) -> LocalCopyDestinationReview {
    LocalCopyDestinationReview::DestinationUnavailable(io::Error::from(error).kind())
}

fn inspect_destination(
    record: &OperationRecord,
    evidence: &CopyPublicationEvidence,
) -> LocalCopyDestinationReview {
    let target = record.intent.destination.as_ref().unwrap();
    let name = target.name.as_ref().unwrap();
    let parent = match open_parent(&target.directory.path) {
        Ok(parent) => parent,
        Err(error) => return LocalCopyDestinationReview::ParentUnavailable(error.kind()),
    };
    let parent_stat = match fs::fstat(&parent) {
        Ok(stat) => stat,
        Err(error) => {
            return LocalCopyDestinationReview::ParentUnavailable(io::Error::from(error).kind());
        }
    };
    if identity(&parent_stat) != target.directory.identity {
        return LocalCopyDestinationReview::ParentChanged;
    }
    let result = inspect_leaf(&parent, name, evidence);
    let reopened = match open_parent(&target.directory.path) {
        Ok(parent) => parent,
        Err(error) => return LocalCopyDestinationReview::ParentUnavailable(error.kind()),
    };
    match fs::fstat(&reopened) {
        Ok(stat) if identity(&stat) == target.directory.identity => result,
        Ok(_) => LocalCopyDestinationReview::ParentChanged,
        Err(error) => LocalCopyDestinationReview::ParentUnavailable(io::Error::from(error).kind()),
    }
}

fn inspect_leaf(
    parent: &OwnedFd,
    name: &OsStr,
    evidence: &CopyPublicationEvidence,
) -> LocalCopyDestinationReview {
    // Keep the observed inode alive until the final named/parent checks. The
    // final symlink itself can be inspected but is never followed.
    let item = match fs::openat(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(item) => item,
        Err(Errno::NOENT) => return LocalCopyDestinationReview::DestinationAbsent,
        Err(error) => return unavailable(error),
    };
    let stat = match fs::fstat(&item) {
        Ok(stat) => stat,
        Err(error) => return unavailable(error),
    };
    if identity(&stat) != evidence.staged_identity
        || FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
    {
        return LocalCopyDestinationReview::DestinationChanged;
    }
    let Some(current) = observation(&stat) else {
        return LocalCopyDestinationReview::DestinationUnavailable(io::ErrorKind::InvalidData);
    };
    let named = match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return LocalCopyDestinationReview::DestinationChanged,
        Err(error) => return unavailable(error),
    };
    if FileType::from_raw_mode(named.st_mode) != FileType::RegularFile
        || observation(&named) != Some(current)
    {
        return LocalCopyDestinationReview::DestinationChanged;
    }
    LocalCopyDestinationReview::CurrentOutputObserved {
        observation: current,
        recorded_observation_matches: evidence.observation.map(|saved| saved == current),
    }
}

pub fn snapshot_namespace_review(
    store: &OperationStore,
    id: OperationId,
) -> crate::Result<NamespaceReviewSnapshot> {
    let (record, history, _) = store.copy_review_state(id)?;
    let classification = if record.intent.kind == OperationKind::Copy
        || record.intent.destination.is_none()
        || namespace_target_name(&record).is_none()
    {
        Some(NamespaceDestinationReview::UnsupportedOperation)
    } else if history.iter().any(|entry| {
        entry.state == OperationState::Committing
            && entry.effect == EffectState::Uncertain
            && record
                .mutation_progress
                .gate_revision
                .is_none_or(|gate| gate == entry.revision)
    }) {
        None
    } else if record.effect == EffectState::NoChange {
        Some(NamespaceDestinationReview::BeforeMutationGate)
    } else {
        Some(NamespaceDestinationReview::AmbiguousMutationGate)
    };
    Ok(NamespaceReviewSnapshot {
        record,
        classification,
    })
}

fn namespace_target_name(record: &OperationRecord) -> Option<&OsStr> {
    record
        .namespace_output
        .as_ref()
        .or(record.mutation_progress.move_destination_synced.as_ref())
        .or(record.mutation_progress.publication_candidate.as_ref())
        .map(|output| output.name.as_os_str())
        .or_else(|| record.intent.destination.as_ref()?.name.as_deref())
}

fn inspect_namespace_destination(record: &OperationRecord) -> NamespaceDestinationReview {
    use NamespaceDestinationReview::*;
    let target = record.intent.destination.as_ref().unwrap();
    let name = namespace_target_name(record).unwrap();
    let expected_parent = target.directory.identity;
    let parent = match open_parent(&target.directory.path)
        .and_then(|fd| Ok((identity(&fs::fstat(&fd)?), fd)))
    {
        Ok((observed, fd)) if observed == expected_parent => fd,
        Ok(_) => return ParentChanged,
        Err(_) => return ParentUnavailable,
    };
    let observed = match fs::openat(
        &parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(pinned) => match (
            fs::fstat(&pinned),
            fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW),
        ) {
            (Ok(held), Ok(named)) if identity(&held) == identity(&named) => {
                if let Some(output) = record
                    .namespace_output
                    .as_ref()
                    .or(record.mutation_progress.move_destination_synced.as_ref())
                {
                    return check_review_parent(
                        &target.directory.path,
                        expected_parent,
                        RecordedOutputIdentity {
                            matches: output.identity == identity(&held),
                        },
                    );
                }
                if let Some(candidate) = &record.mutation_progress.publication_candidate {
                    return check_review_parent(
                        &target.directory.path,
                        expected_parent,
                        PublicationCandidateIdentity {
                            matches: candidate.identity == identity(&held),
                        },
                    );
                }
                let matches_source = if matches!(
                    record.intent.kind,
                    OperationKind::Move | OperationKind::Rename | OperationKind::Restore
                ) {
                    match record.intent.sources.as_slice() {
                        [source] if source.identity.device == expected_parent.device => {
                            Some(source.identity == identity(&held))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                DestinationPresent { matches_source }
            }
            (Ok(_), Ok(_) | Err(Errno::NOENT)) => DestinationChangedDuringReview,
            _ => DestinationUnavailable,
        },
        Err(Errno::NOENT) => DestinationAbsent,
        Err(_) => DestinationUnavailable,
    };
    check_review_parent(&target.directory.path, expected_parent, observed)
}

fn inspect_source_hold(source: &crate::FileReference) -> SourceHoldReview {
    use SourceHoldReview::*;
    let (Some(parent_path), Some(name)) = (source.path.parent(), source.path.file_name()) else {
        return Unavailable;
    };
    let Ok(parent) = open_parent(parent_path) else {
        return Unavailable;
    };
    let Ok(parent_stat) = fs::fstat(&parent) else {
        return Unavailable;
    };
    let observed = match fs::openat(
        &parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(held) => match (
            fs::fstat(&held),
            fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW),
        ) {
            (Ok(original), Ok(named)) if identity(&original) == identity(&named) => {
                CurrentIdentity {
                    matches: identity(&original) == source.identity,
                }
            }
            _ => Unavailable,
        },
        Err(Errno::NOENT) => Absent,
        Err(_) => Unavailable,
    };
    match open_parent(parent_path).and_then(|fd| Ok(identity(&fs::fstat(&fd)?))) {
        Ok(now) if now == identity(&parent_stat) => observed,
        _ => Unavailable,
    }
}

fn check_review_parent(
    path: &Path,
    expected_parent: FileIdentity,
    observed: NamespaceDestinationReview,
) -> NamespaceDestinationReview {
    use NamespaceDestinationReview::*;
    match open_parent(path).and_then(|fd| Ok(identity(&fs::fstat(&fd)?))) {
        Ok(current) if current == expected_parent => observed,
        Ok(_) => ParentChanged,
        Err(_) => ParentUnavailable,
    }
}

/// Capture operation/history/evidence without opening any recorded filesystem
/// path. Release a journal service lock before calling the snapshot's inspect.
pub fn snapshot_local_copy_review(
    store: &OperationStore,
    id: OperationId,
) -> crate::Result<LocalCopyReviewSnapshot> {
    let (record, history, publication) = store.copy_review_state(id)?;
    let classification = if record.intent.kind != OperationKind::Copy
        || record.intent.sources.len() != 1
        || record
            .intent
            .destination
            .as_ref()
            .is_none_or(|target| target.name.is_none())
    {
        Some(LocalCopyDestinationReview::UnsupportedOperation)
    } else if let Some(evidence) = &publication {
        let gate_is_recorded = evidence.gate_revision <= record.revision
            && history.iter().any(|entry| {
                entry.revision == evidence.gate_revision
                    && entry.state == OperationState::Committing
                    && entry.effect == EffectState::Uncertain
            });
        let parent_device = record
            .intent
            .destination
            .as_ref()
            .unwrap()
            .directory
            .identity
            .device;
        if !gate_is_recorded
            || evidence.staged_identity.device != parent_device
            || evidence
                .observation
                .is_some_and(|saved| saved.file != evidence.staged_identity)
        {
            Some(LocalCopyDestinationReview::AmbiguousPublicationGate)
        } else {
            None
        }
    } else if !history
        .iter()
        .any(|entry| entry.state == OperationState::Committing)
        && record.effect == EffectState::NoChange
        && matches!(
            record.state,
            OperationState::Created
                | OperationState::Prepared
                | OperationState::Running
                | OperationState::Failed
                | OperationState::Cancelled
        )
    {
        Some(LocalCopyDestinationReview::BeforePublicationGate)
    } else {
        Some(LocalCopyDestinationReview::AmbiguousPublicationGate)
    };
    Ok(LocalCopyReviewSnapshot {
        record,
        publication,
        classification,
    })
}

/// Convenience read-only review for a caller with an exclusively owned store.
/// Shared journal services should snapshot first and release their lock before
/// inspect. Sources are never opened and no record grants mutation authority.
pub fn review_local_copy(
    store: &OperationStore,
    id: OperationId,
) -> crate::Result<LocalCopyReview> {
    Ok(snapshot_local_copy_review(store, id)?.inspect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CreateResult, Destination, FileReference, OperationIntent, Transition, TransitionResult,
    };
    use jwm_file_core::DirectoryHandle;
    use std::{
        ffi::OsString,
        fs as files,
        os::unix::{
            ffi::OsStringExt,
            fs::{DirBuilderExt, symlink},
        },
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture {
        root: PathBuf,
        parent: PathBuf,
        name: OsString,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-copy-review-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let parent = root.join(OsString::from_vec(b"parent-\xff".to_vec()));
            files::DirBuilder::new()
                .mode(0o700)
                .create(&parent)
                .unwrap();
            Self {
                root,
                parent,
                name: OsString::from_vec(b"output-\x80\n".to_vec()),
            }
        }

        fn open(&self) -> OperationStore {
            OperationStore::open(&DirectoryHandle::open(&self.root).unwrap()).unwrap()
        }

        fn output(&self) -> PathBuf {
            self.parent.join(&self.name)
        }

        fn create(&self, store: &mut OperationStore) -> OperationRecord {
            let target = DirectoryHandle::open(&self.parent).unwrap();
            let intent = OperationIntent {
                kind: OperationKind::Copy,
                sources: vec![FileReference {
                    path: self.root.join("offline-source"),
                    identity: FileIdentity {
                        device: 0,
                        inode: 1,
                    },
                }],
                destination: Some(Destination {
                    directory: FileReference {
                        path: self.parent.clone(),
                        identity: target.identity(),
                    },
                    name: Some(self.name.clone()),
                }),
            };
            match store.create([1; 16], intent).unwrap() {
                CreateResult::Created(record) => record,
                other => panic!("unexpected creation {other:?}"),
            }
        }

        fn gate(&self, store: &mut OperationStore) -> OperationRecord {
            let mut record = self.create(store);
            for state in [OperationState::Prepared, OperationState::Running] {
                record = advanced(
                    store
                        .transition(
                            record.id,
                            record.revision,
                            Transition {
                                state,
                                effect: EffectState::NoChange,
                                cancellation: None,
                                detail: String::new(),
                            },
                        )
                        .unwrap(),
                );
            }
            files::write(self.output(), b"observed payload").unwrap();
            let parent = DirectoryHandle::open(&self.parent).unwrap();
            let staged =
                identity(&fs::statat(&parent, &self.name, AtFlags::SYMLINK_NOFOLLOW).unwrap());
            advanced(
                store
                    .enter_copy_publication(record.id, record.revision, staged)
                    .unwrap(),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.root);
        }
    }

    fn advanced(result: TransitionResult) -> OperationRecord {
        match result {
            TransitionResult::Applied(record) | TransitionResult::Known(record) => record,
        }
    }

    #[test]
    fn review_before_gate_never_requires_the_destination_or_source() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let record = fixture.create(&mut store);
        files::remove_dir(&fixture.parent).unwrap();
        let snapshot = snapshot_local_copy_review(&store, record.id).unwrap();
        assert_eq!(snapshot.record(), &record);
        assert!(snapshot.publication().is_none());
        drop(store);
        assert_eq!(
            snapshot.inspect().destination,
            LocalCopyDestinationReview::BeforePublicationGate
        );
        assert!(!fixture.parent.exists());
    }

    #[test]
    fn legacy_gate_without_typed_evidence_is_ambiguous() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let mut record = fixture.create(&mut store);
        for (state, effect) in [
            (OperationState::Prepared, EffectState::NoChange),
            (OperationState::Running, EffectState::NoChange),
            (OperationState::Committing, EffectState::Uncertain),
        ] {
            record = advanced(
                store
                    .transition(
                        record.id,
                        record.revision,
                        Transition {
                            state,
                            effect,
                            cancellation: None,
                            detail: "historical staged inode=1".into(),
                        },
                    )
                    .unwrap(),
            );
        }
        drop(store);
        let reopened = fixture.open();
        let review = review_local_copy(&reopened, record.id).unwrap();
        assert_eq!(
            review.destination,
            LocalCopyDestinationReview::AmbiguousPublicationGate
        );
        assert!(review.publication.is_none());
    }

    #[test]
    fn reopened_gate_observes_current_identity_without_claiming_content_or_completion() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let record = fixture.gate(&mut store);
        let history = store.history(record.id).unwrap();
        drop(store);
        let reopened =
            OperationStore::open_existing(&DirectoryHandle::open(&fixture.root).unwrap())
                .unwrap()
                .unwrap();
        let snapshot = snapshot_local_copy_review(&reopened, record.id).unwrap();
        assert_eq!(
            snapshot.publication().unwrap().gate_revision,
            record.revision
        );
        drop(reopened);
        let review = snapshot.inspect();
        let LocalCopyDestinationReview::CurrentOutputObserved {
            observation,
            recorded_observation_matches,
        } = review.destination
        else {
            panic!("expected a current metadata observation");
        };
        assert_eq!(
            observation.file,
            review.publication.unwrap().staged_identity
        );
        assert_eq!(recorded_observation_matches, None);
        assert_eq!(review.record.state, OperationState::Committing);
        assert_eq!(files::read(fixture.output()).unwrap(), b"observed payload");
        let reopened = fixture.open();
        assert_eq!(reopened.history(record.id).unwrap(), history);
    }

    #[test]
    fn review_distinguishes_absence_replacement_and_final_symlink() {
        for replacement in [None, Some(false), Some(true)] {
            let fixture = Fixture::new();
            let mut store = fixture.open();
            let record = fixture.gate(&mut store);
            files::rename(fixture.output(), fixture.parent.join("held-output")).unwrap();
            match replacement {
                None => {}
                Some(false) => files::write(fixture.output(), b"foreign").unwrap(),
                Some(true) => symlink("held-output", fixture.output()).unwrap(),
            }
            let review = review_local_copy(&store, record.id).unwrap();
            assert_eq!(
                review.destination,
                if replacement.is_none() {
                    LocalCopyDestinationReview::DestinationAbsent
                } else {
                    LocalCopyDestinationReview::DestinationChanged
                }
            );
            assert_eq!(
                files::read(fixture.parent.join("held-output")).unwrap(),
                b"observed payload"
            );
        }
    }

    #[test]
    fn review_rejects_offline_changed_and_symlinked_parent_routes() {
        for replacement in [None, Some(false), Some(true)] {
            let fixture = Fixture::new();
            let mut store = fixture.open();
            let record = fixture.gate(&mut store);
            let held_parent = fixture.root.join("held-parent");
            files::rename(&fixture.parent, &held_parent).unwrap();
            match replacement {
                None => {}
                Some(false) => files::DirBuilder::new()
                    .mode(0o700)
                    .create(&fixture.parent)
                    .unwrap(),
                Some(true) => symlink(&held_parent, &fixture.parent).unwrap(),
            }
            let review = review_local_copy(&store, record.id).unwrap();
            if replacement == Some(false) {
                assert_eq!(
                    review.destination,
                    LocalCopyDestinationReview::ParentChanged
                );
            } else {
                assert!(matches!(
                    review.destination,
                    LocalCopyDestinationReview::ParentUnavailable(_)
                ));
            }
            assert_eq!(
                files::read(held_parent.join(&fixture.name)).unwrap(),
                b"observed payload"
            );
        }
    }

    #[test]
    fn review_refuses_symlink_traversal_in_a_parent_ancestor() {
        let mut fixture = Fixture::new();
        let actual_parent = fixture.parent.clone();
        symlink(&fixture.root, fixture.root.join("alias")).unwrap();
        fixture.parent = fixture
            .root
            .join("alias")
            .join(actual_parent.file_name().unwrap());
        let mut store = fixture.open();
        let record = fixture.gate(&mut store);
        let review = review_local_copy(&store, record.id).unwrap();
        assert!(matches!(
            review.destination,
            LocalCopyDestinationReview::ParentUnavailable(_)
        ));
        assert_eq!(
            files::read(actual_parent.join(&fixture.name)).unwrap(),
            b"observed payload"
        );
    }

    #[test]
    fn review_compares_recorded_metadata_without_promoting_a_changed_file() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let record = fixture.gate(&mut store);
        let parent = DirectoryHandle::open(&fixture.parent).unwrap();
        let observed =
            observation(&fs::statat(&parent, &fixture.name, AtFlags::SYMLINK_NOFOLLOW).unwrap())
                .unwrap();
        let record = advanced(
            store
                .record_copy_outcome(
                    record.id,
                    record.revision,
                    Transition {
                        state: OperationState::Completed,
                        effect: EffectState::Confirmed,
                        cancellation: None,
                        detail: "executor supplied synced observation".into(),
                    },
                    Some(observed),
                )
                .unwrap(),
        );
        assert!(matches!(
            review_local_copy(&store, record.id).unwrap().destination,
            LocalCopyDestinationReview::CurrentOutputObserved {
                recorded_observation_matches: Some(true),
                ..
            }
        ));
        files::write(fixture.output(), b"edited").unwrap();
        let review = review_local_copy(&store, record.id).unwrap();
        assert!(matches!(
            review.destination,
            LocalCopyDestinationReview::CurrentOutputObserved {
                recorded_observation_matches: Some(false),
                ..
            }
        ));
        assert_eq!(review.record, record);
        assert_eq!(files::read(fixture.output()).unwrap(), b"edited");
    }
}
