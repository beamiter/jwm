//! One synchronous local copy, with durable intent before publication.
use crate::{
    ArchivedOperation, CancellationOrigin, CreateResult, Destination, EffectState, FileReference,
    IssuedRequestKey, OperationIntent, OperationKind, OperationRecord, OperationService,
    OperationState, OperationStore, Transition, TransitionResult,
};
use jwm_file_core::{
    Cancellation, CopyDestination, CopyError, CopyObservation, CopyProgress, CopySource,
    DirectoryHandle, DurableCopyEvidence, DurableCopyReceipt, FileIdentity, NamespaceObservation,
    RegularCopyCallbacks, RegularCopyCheckpoint,
};
use rustix::{
    fd::{AsFd, AsRawFd},
    fs::{self, Mode, OFlags, ResolveFlags},
};
use std::{
    cell::{Cell, RefCell},
    fmt, io,
    path::{Component, Path, PathBuf},
};

pub struct LocalCopyRequest<'a, K = [u8; 16]> {
    /// Stable for this user intent, including retries after reopening the store.
    pub request_key: K,
    pub source: CopySource<'a>,
    pub destination: CopyDestination<'a>,
    pub target: &'a DirectoryHandle,
    /// Captured once with the request key. Only immutable journal paths use
    /// these observations; the core still validates the original displayed paths.
    pub journal_paths: Option<&'a LocalCopyJournalPaths>,
    pub cancellation_origin: CancellationOrigin,
}

/// Canonical native directory paths captured from the held parent descriptors.
/// These are historical observations, with no authority to mutate by path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalCopyJournalPaths {
    source: FileReference,
    destination: FileReference,
}

impl LocalCopyJournalPaths {
    /// Capture off the UI thread, before binding a new or reusable request key.
    /// A procfs native path is accepted only after a no-symlink reopen names the
    /// exact held directory. No lexical rewriting of displayed `..` is used.
    pub fn capture(source: &DirectoryHandle, destination: &DirectoryHandle) -> io::Result<Self> {
        Ok(Self {
            source: canonical_parent(source)?,
            destination: canonical_parent(destination)?,
        })
    }

    pub fn source_parent(&self) -> &Path {
        &self.source.path
    }

    pub fn destination_parent(&self) -> &Path {
        &self.destination.path
    }
}

/// Capture the native pathname of a held directory for an operation record.
/// Continue to use the held directory and the original route to execute.
pub fn canonical_journal_parent(parent: &DirectoryHandle) -> io::Result<PathBuf> {
    let path = std::fs::read_link(format!("/proc/self/fd/{}", parent.as_fd().as_raw_fd()))?;
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "held directory has no absolute canonical native path",
        ));
    }
    let reopened = fs::openat2(
        fs::CWD,
        &path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    let metadata = fs::fstat(&reopened)?;
    let identity = FileIdentity {
        device: metadata.st_dev,
        inode: metadata.st_ino,
    };
    if identity != parent.identity() {
        return Err(io::Error::other("held directory canonical path changed"));
    }
    Ok(path)
}

fn canonical_parent(parent: &DirectoryHandle) -> io::Result<FileReference> {
    Ok(FileReference {
        path: canonical_journal_parent(parent)?,
        identity: parent.identity(),
    })
}

#[derive(Debug)]
pub enum LocalCopyOutcome {
    /// Historical state only. No source or destination access was attempted.
    Known(OperationRecord),
    Archived(ArchivedOperation),
    Completed {
        record: OperationRecord,
        receipt: DurableCopyReceipt,
    },
    /// The core proved no destination publication occurred in this attempt.
    Stopped {
        record: OperationRecord,
        error: CopyError,
    },
    /// Publication or its durability remains uncertain. Never retry this key.
    NeedsRecovery {
        record: OperationRecord,
        receipt: DurableCopyReceipt,
    },
}

#[derive(Debug)]
pub enum LocalCopyFilesystemOutcome {
    NotStarted,
    NoChange(CopyError),
    /// Consult the receipt's evidence. The publication syscall may be uncertain.
    Publication(DurableCopyReceipt),
}

#[derive(Debug)]
pub struct LocalCopyStateUnavailable {
    /// Last confirmed row. A failed database commit may have advanced it.
    pub last_record: OperationRecord,
    pub filesystem: LocalCopyFilesystemOutcome,
    pub error: crate::Error,
}

#[derive(Debug)]
pub enum LocalCopyError {
    /// Intent creation failed before source or destination work was attempted.
    Store(crate::Error),
    StateUnavailable(Box<LocalCopyStateUnavailable>),
}

impl fmt::Display for LocalCopyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::StateUnavailable(failure) => write!(
                formatter,
                "operation {} state persistence is uncertain: {}",
                failure.last_record.id.0, failure.error
            ),
        }
    }
}

impl std::error::Error for LocalCopyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::StateUnavailable(failure) => Some(&failure.error),
        }
    }
}

fn intent<K>(request: &LocalCopyRequest<'_, K>) -> crate::Result<OperationIntent> {
    let (source_parent, destination_parent) = match request.journal_paths {
        Some(paths) => {
            if paths.source.identity != request.source.parent.identity()
                || paths.destination.identity != request.target.identity()
            {
                return Err(crate::Error::InvalidIntent);
            }
            (paths.source_parent(), paths.destination_parent())
        }
        None => (
            request.source.displayed_parent,
            request.destination.displayed_parent,
        ),
    };
    Ok(OperationIntent {
        kind: OperationKind::Copy,
        sources: vec![FileReference {
            path: source_parent.join(request.source.name),
            identity: request.source.expected_file,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: destination_parent.into(),
                identity: request.target.identity(),
            },
            name: Some(request.destination.name.into()),
        }),
    })
}

pub(crate) trait LocalCopyJournal<K> {
    fn create(
        &self,
        key: K,
        intent: OperationIntent,
    ) -> crate::Result<(CreateResult, Option<crate::lease::MutationLease>)>;
    fn transition(
        &self,
        record: &OperationRecord,
        transition: Transition,
    ) -> crate::Result<TransitionResult>;
    fn enter_copy_publication(
        &self,
        record: &OperationRecord,
        staged_identity: FileIdentity,
    ) -> crate::Result<TransitionResult>;
    fn record_copy_outcome(
        &self,
        record: &OperationRecord,
        transition: Transition,
        observation: Option<CopyObservation>,
    ) -> crate::Result<TransitionResult>;

    fn record_copy_staging(
        &self,
        _record: &OperationRecord,
        _source_parent: FileIdentity,
        _stage: &RegularCopyCheckpoint,
    ) -> crate::Result<OperationRecord> {
        Err(crate::Error::InvalidTransition)
    }

    fn confirm_copy_publication(
        &self,
        _record: &OperationRecord,
        _staged: FileIdentity,
    ) -> crate::Result<()> {
        Err(crate::Error::InvalidTransition)
    }

    fn record_copy_synced(
        &self,
        _record: &OperationRecord,
        _output: NamespaceObservation,
    ) -> crate::Result<OperationRecord> {
        Err(crate::Error::InvalidTransition)
    }
}

struct DirectJournal<'a>(RefCell<&'a mut OperationStore>);

impl LocalCopyJournal<[u8; 16]> for DirectJournal<'_> {
    fn create(
        &self,
        key: [u8; 16],
        intent: OperationIntent,
    ) -> crate::Result<(CreateResult, Option<crate::lease::MutationLease>)> {
        self.0
            .borrow_mut()
            .create(key, intent)
            .map(|result| (result, None))
    }

    fn transition(
        &self,
        record: &OperationRecord,
        transition: Transition,
    ) -> crate::Result<TransitionResult> {
        self.0.borrow_mut().transition_record(record, transition)
    }

    fn enter_copy_publication(
        &self,
        record: &OperationRecord,
        staged_identity: FileIdentity,
    ) -> crate::Result<TransitionResult> {
        self.0
            .borrow_mut()
            .enter_copy_publication_record(record, staged_identity)
    }

    fn record_copy_outcome(
        &self,
        record: &OperationRecord,
        transition: Transition,
        observation: Option<CopyObservation>,
    ) -> crate::Result<TransitionResult> {
        self.0
            .borrow_mut()
            .record_copy_outcome_record(record, transition, observation)
    }
}

fn apply(record: &mut OperationRecord, result: TransitionResult) {
    *record = match result {
        TransitionResult::Applied(record) | TransitionResult::Known(record) => record,
    };
}

fn advance<K>(
    journal: &impl LocalCopyJournal<K>,
    record: &mut OperationRecord,
    transition: Transition,
) -> crate::Result<()> {
    apply(record, journal.transition(record, transition)?);
    Ok(())
}

fn unavailable(
    record: OperationRecord,
    filesystem: LocalCopyFilesystemOutcome,
    error: crate::Error,
) -> LocalCopyError {
    LocalCopyError::StateUnavailable(Box::new(LocalCopyStateUnavailable {
        last_record: record,
        filesystem,
        error,
    }))
}

fn detail(error: &impl fmt::Display) -> String {
    // Four bytes per Unicode scalar keeps the persisted detail within its limit.
    error
        .to_string()
        .chars()
        .take(crate::MAX_DETAIL_BYTES / 4)
        .collect()
}

/// Execute off the UI thread. Only a newly persisted key can initiate a copy.
/// All errors retain whether filesystem work started or publication was attempted.
/// Historical records and output identities grant no authority to undo or delete.
pub fn execute_local_copy(
    store: &mut OperationStore,
    request: LocalCopyRequest<'_>,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<LocalCopyOutcome, LocalCopyError> {
    let origin = request.cancellation_origin;
    execute_local_copy_with_journal(
        &DirectJournal(RefCell::new(store)),
        request,
        cancel,
        progress,
        &|| origin,
    )
}

pub(crate) fn execute_local_copy_with_journal<K>(
    journal: &impl LocalCopyJournal<K>,
    request: LocalCopyRequest<'_, K>,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    cancellation_origin: &dyn Fn() -> CancellationOrigin,
) -> Result<LocalCopyOutcome, LocalCopyError> {
    start_copy_with_journal(
        journal,
        request,
        cancel,
        progress,
        cancellation_origin,
        CopyStageMode::Ephemeral,
        None,
    )
}

#[derive(Clone, Copy)]
enum CopyStageMode<'a> {
    Ephemeral,
    Resumable,
    Restage,
    Resume(&'a RegularCopyCheckpoint),
    ContinuePublication(&'a RegularCopyCheckpoint),
}

type CopyProofCapture<'a> = &'a dyn Fn(&OperationRecord, NamespaceObservation);

struct CopyRun<'a> {
    source: CopySource<'a>,
    destination: CopyDestination<'a>,
    target: &'a DirectoryHandle,
    stage: CopyStageMode<'a>,
    capture_proof: Option<CopyProofCapture<'a>>,
}

fn start_copy_with_journal<K>(
    journal: &impl LocalCopyJournal<K>,
    request: LocalCopyRequest<'_, K>,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    cancellation_origin: &dyn Fn() -> CancellationOrigin,
    stage: CopyStageMode<'_>,
    capture_proof: Option<CopyProofCapture<'_>>,
) -> Result<LocalCopyOutcome, LocalCopyError> {
    let intent = intent(&request).map_err(LocalCopyError::Store)?;
    let (admitted, _lease) = journal
        .create(request.request_key, intent)
        .map_err(LocalCopyError::Store)?;
    let mut record = match admitted {
        CreateResult::Known(record) => return Ok(LocalCopyOutcome::Known(record)),
        CreateResult::Archived(record) => return Ok(LocalCopyOutcome::Archived(record)),
        CreateResult::Created(record) => record,
    };
    for state in [OperationState::Prepared, OperationState::Running] {
        if let Err(error) = advance(
            journal,
            &mut record,
            Transition {
                state,
                effect: EffectState::NoChange,
                cancellation: None,
                detail: String::new(),
            },
        ) {
            return Err(unavailable(
                record,
                LocalCopyFilesystemOutcome::NotStarted,
                error,
            ));
        }
    }

    run_copy_with_journal(
        journal,
        CopyRun {
            source: request.source,
            destination: request.destination,
            target: request.target,
            stage,
            capture_proof,
        },
        record,
        cancel,
        progress,
        cancellation_origin,
    )
}

fn run_copy_with_journal<K>(
    journal: &impl LocalCopyJournal<K>,
    run: CopyRun<'_>,
    record: OperationRecord,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    cancellation_origin: &dyn Fn() -> CancellationOrigin,
) -> Result<LocalCopyOutcome, LocalCopyError> {
    let record = RefCell::new(record);
    let gate_error = RefCell::new(None);
    let stage_attempted = Cell::new(false);
    let continuing = matches!(run.stage, CopyStageMode::ContinuePublication(_));
    let retain_resumed = record.borrow().restaging.is_some();
    let before_publish = |identity| {
        let result = if continuing {
            journal.confirm_copy_publication(&record.borrow(), identity)
        } else {
            let result = journal.enter_copy_publication(&record.borrow(), identity);
            result.map(|result| apply(&mut record.borrow_mut(), result))
        };
        if let Err(error) = result {
            *gate_error.borrow_mut() = Some(error);
            return Err(io::Error::other(
                "operation publication intent was not confirmed durable",
            ));
        }
        Ok(())
    };
    let after_sync = |output| {
        let result = journal.record_copy_synced(&record.borrow(), output);
        match result {
            Ok(next) => {
                *record.borrow_mut() = next;
                #[cfg(feature = "copy-benchmark")]
                crate::copy_benchmark::synced();
                if let Some(capture) = run.capture_proof {
                    capture(&record.borrow(), output);
                    #[cfg(feature = "copy-benchmark")]
                    crate::copy_benchmark::proof_finished();
                }
                Ok(())
            }
            Err(error) => {
                *gate_error.borrow_mut() = Some(error);
                Err(io::Error::other(
                    "synced copy receipt was not confirmed durable",
                ))
            }
        }
    };
    let checkpoint = |stage: &RegularCopyCheckpoint| {
        stage_attempted.set(true);
        let result =
            journal.record_copy_staging(&record.borrow(), run.source.parent.identity(), stage);
        match result {
            Ok(next) => {
                *record.borrow_mut() = next;
                Ok(())
            }
            Err(error) => {
                *gate_error.borrow_mut() = Some(error);
                Err(io::Error::other(
                    "copy staging checkpoint was not confirmed durable",
                ))
            }
        }
    };
    let ephemeral = || {
        run.target.copy_regular_durable_with_progress(
            run.source,
            run.destination,
            cancel,
            progress,
            &before_publish,
        )
    };
    let callbacks = RegularCopyCallbacks {
        progress,
        checkpoint: &checkpoint,
        before_publish: &before_publish,
        after_sync: Some(&after_sync),
    };
    let result = match run.stage {
        CopyStageMode::Ephemeral => ephemeral(),
        CopyStageMode::Restage => {
            run.target
                .restage_regular_copy(run.source, run.destination, cancel, callbacks)
        }
        CopyStageMode::Resumable => {
            match run
                .target
                .copy_regular_resumable(run.source, run.destination, cancel, callbacks)
            {
                Err(CopyError::StagingUnavailable(_)) if !stage_attempted.get() => ephemeral(),
                result => result,
            }
        }
        CopyStageMode::Resume(saved) => {
            if retain_resumed {
                run.target.resume_restaged_regular_copy(
                    run.source,
                    run.destination,
                    saved,
                    cancel,
                    callbacks,
                )
            } else {
                run.target.resume_regular_copy(
                    run.source,
                    run.destination,
                    saved,
                    cancel,
                    callbacks,
                )
            }
        }
        CopyStageMode::ContinuePublication(saved) => run.target.continue_regular_copy_publication(
            run.source,
            run.destination,
            saved,
            cancel,
            callbacks,
        ),
    };
    let mut record = record.into_inner();
    let gate_error = gate_error.into_inner();
    match result {
        Err(error) => {
            if let Some(store_error) = gate_error {
                return Err(unavailable(
                    record,
                    LocalCopyFilesystemOutcome::NoChange(error),
                    store_error,
                ));
            }
            // A refusal on a new attempt cannot settle an earlier publication.
            if continuing
                || matches!(run.stage, CopyStageMode::Restage)
                || (record.restaging.is_some() && matches!(run.stage, CopyStageMode::Resume(_)))
                || (record.state == OperationState::Running
                    && (matches!(run.stage, CopyStageMode::Resume(_))
                        || (record.copy_staging.is_some() && matches!(&error, CopyError::Io(_)))))
            {
                return Ok(LocalCopyOutcome::Stopped { record, error });
            }
            let cancelled = matches!(error, CopyError::Cancelled);
            let transition = Transition {
                state: if cancelled {
                    OperationState::Cancelled
                } else {
                    OperationState::Failed
                },
                effect: EffectState::NoChange,
                cancellation: cancelled.then(cancellation_origin),
                detail: detail(&error),
            };
            let next = if record.state == OperationState::Committing {
                journal.record_copy_outcome(&record, transition, None)
            } else {
                journal.transition(&record, transition)
            };
            if let Err(store_error) = next.map(|next| apply(&mut record, next)) {
                return Err(unavailable(
                    record,
                    LocalCopyFilesystemOutcome::NoChange(error),
                    store_error,
                ));
            }
            Ok(LocalCopyOutcome::Stopped { record, error })
        }
        Ok(receipt) => {
            if let Some(error) = gate_error {
                return Err(unavailable(
                    record,
                    LocalCopyFilesystemOutcome::Publication(receipt),
                    error,
                ));
            }
            let (transition, observation) = match &receipt.evidence {
                DurableCopyEvidence::Synced(observation) => (
                    Transition {
                        state: OperationState::Completed,
                        effect: EffectState::Confirmed,
                        cancellation: None,
                        detail: "exact output and destination directory sync confirmed".into(),
                    },
                    Some(*observation),
                ),
                DurableCopyEvidence::PublishedUnconfirmed(error)
                | DurableCopyEvidence::PublicationUnconfirmed(error) => (
                    Transition {
                        state: OperationState::NeedsRecovery,
                        effect: EffectState::Uncertain,
                        cancellation: None,
                        detail: detail(error),
                    },
                    None,
                ),
            };
            if continuing && observation.is_none() && record.state == OperationState::NeedsRecovery
            {
                return Ok(LocalCopyOutcome::NeedsRecovery { record, receipt });
            }
            let next = journal.record_copy_outcome(&record, transition, observation);
            if let Err(error) = next.map(|next| apply(&mut record, next)) {
                return Err(unavailable(
                    record,
                    LocalCopyFilesystemOutcome::Publication(receipt),
                    error,
                ));
            }
            if record.state == OperationState::Completed {
                Ok(LocalCopyOutcome::Completed { record, receipt })
            } else {
                Ok(LocalCopyOutcome::NeedsRecovery { record, receipt })
            }
        }
    }
}

impl OperationService {
    pub fn execute_resumable_local_copy(
        &self,
        request: LocalCopyRequest<'_, IssuedRequestKey>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        let origin = request.cancellation_origin;
        self.execute_resumable_local_copy_with_origin(request, cancel, progress, &|| origin)
    }

    pub fn execute_resumable_local_copy_with_origin(
        &self,
        request: LocalCopyRequest<'_, IssuedRequestKey>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        cancellation_origin: &dyn Fn() -> CancellationOrigin,
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        start_copy_with_journal(
            self,
            request,
            cancel,
            progress,
            cancellation_origin,
            CopyStageMode::Resumable,
            None,
        )
    }

    /// Opt in only for one ordinary user Copy action. Proof failure never
    /// changes the successful copy receipt or its completion classification.
    pub fn execute_resumable_local_copy_reversible_with_origin(
        &self,
        request: LocalCopyRequest<'_, IssuedRequestKey>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        cancellation_origin: &dyn Fn() -> CancellationOrigin,
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        let target = request.target;
        let parent = request.destination.displayed_parent;
        let name = request.destination.name;
        let capture = |record: &OperationRecord, output| {
            if let Ok(proof) = target.prepare_copy_undo_proof(parent, name, output, cancel) {
                // The filesystem scan runs without the journal mutex. The
                // exact synced record fences persistence after that scan.
                if let Ok(mut store) = self.lock() {
                    let _ = store.record_copy_undo_proof(record, &proof);
                }
            }
        };
        start_copy_with_journal(
            self,
            request,
            cancel,
            progress,
            cancellation_origin,
            CopyStageMode::Resumable,
            Some(&capture),
        )
    }

    /// Run under the original request lease held by the confirmed recovery.
    pub(crate) fn resume_local_copy(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        let record = self
            .lock()
            .and_then(|mut store| store.claim_copy_resume(approved))
            .map_err(LocalCopyError::Store)?;
        self.run_claimed_copy(record, cancel, progress)
    }

    pub(crate) fn continue_copy_publication(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        let record = self
            .lock()
            .and_then(|mut store| store.claim_copy_publication(approved))
            .map_err(LocalCopyError::Store)?;
        self.run_claimed_copy(record, cancel, progress)
    }

    pub(crate) fn finish_synced_copy(&self, approved: &OperationRecord) -> crate::Result<()> {
        let mut store = self.lock()?;
        if store.get(approved.id)?.as_ref() != Some(approved) {
            return Err(crate::Error::StaleRevision);
        }
        let observation = approved
            .copy_sync
            .and_then(|receipt| receipt.observation)
            .ok_or(crate::Error::InvalidTransition)?;
        store.record_copy_outcome_record(
            approved,
            Transition {
                state: OperationState::Completed,
                effect: EffectState::Confirmed,
                cancellation: None,
                detail: "用户确认补记已验证并同步的复制操作。".into(),
            },
            Some(observation.metadata),
        )?;
        Ok(())
    }

    fn run_claimed_copy(
        &self,
        record: OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        let stage = record
            .copy_staging
            .clone()
            .ok_or(LocalCopyError::Store(crate::Error::InvalidIntent))?;
        let open = || -> io::Result<_> {
            let [source] = record.intent.sources.as_slice() else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let target = record
                .intent
                .destination
                .as_ref()
                .ok_or(io::ErrorKind::InvalidInput)?;
            let source_path = source.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let source_name = source.path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            let target_name = target.name.as_deref().ok_or(io::ErrorKind::InvalidInput)?;
            let from = open_bound_parent(source_path, stage.source_parent)?;
            let to = open_bound_parent(&target.directory.path, target.directory.identity)?;
            Ok((
                from,
                to,
                source_path.to_owned(),
                source_name.to_owned(),
                target.directory.path.clone(),
                target_name.to_owned(),
                source.identity,
            ))
        };
        let (from, to, source_path, source_name, target_path, target_name, expected_file) =
            match open() {
                Ok(paths) => paths,
                Err(error) => {
                    return Ok(LocalCopyOutcome::Stopped {
                        record,
                        error: CopyError::Io(error),
                    });
                }
            };
        run_copy_with_journal::<IssuedRequestKey>(
            self,
            CopyRun {
                source: CopySource {
                    parent: &from,
                    displayed_parent: &source_path,
                    name: &source_name,
                    expected_file,
                },
                destination: CopyDestination {
                    displayed_parent: &target_path,
                    name: &target_name,
                },
                target: &to,
                capture_proof: None,
                stage: if record.state == OperationState::Running
                    || (record.restaging.is_some() && record.copy_sync.is_none())
                {
                    CopyStageMode::Resume(&stage.stage)
                } else {
                    CopyStageMode::ContinuePublication(&stage.stage)
                },
            },
            record,
            cancel,
            progress,
            &|| CancellationOrigin::User,
        )
    }
}

pub(super) fn open_bound_parent(
    path: &Path,
    expected: FileIdentity,
) -> io::Result<DirectoryHandle> {
    let handle = DirectoryHandle::open(path)?;
    if handle.identity() != expected || canonical_journal_parent(&handle)? != path {
        return Err(io::Error::other("recorded copy parent changed"));
    }
    Ok(handle)
}

/// A fresh attempt cannot use any publication capability until its first synced
/// stage checkpoint has atomically replaced the old journal provenance.
struct RestagingCopyJournal<'a, 'b> {
    service: &'a OperationService,
    approved: &'a OperationRecord,
    paths: &'a crate::restaging::RestagingPaths<'b>,
    installed: Cell<bool>,
    progress: &'a dyn Fn(CopyProgress),
}
impl LocalCopyJournal<IssuedRequestKey> for RestagingCopyJournal<'_, '_> {
    fn create(
        &self,
        _: IssuedRequestKey,
        _: OperationIntent,
    ) -> crate::Result<(CreateResult, Option<crate::lease::MutationLease>)> {
        Err(crate::Error::InvalidTransition)
    }
    fn transition(
        &self,
        record: &OperationRecord,
        transition: Transition,
    ) -> crate::Result<TransitionResult> {
        if !self.installed.get() {
            return Err(crate::Error::InvalidTransition);
        }
        <OperationService as LocalCopyJournal<IssuedRequestKey>>::transition(
            self.service,
            record,
            transition,
        )
    }
    fn enter_copy_publication(
        &self,
        record: &OperationRecord,
        identity: FileIdentity,
    ) -> crate::Result<TransitionResult> {
        if !self.installed.get() {
            return Err(crate::Error::InvalidTransition);
        }
        <OperationService as LocalCopyJournal<IssuedRequestKey>>::enter_copy_publication(
            self.service,
            record,
            identity,
        )
    }
    fn record_copy_outcome(
        &self,
        record: &OperationRecord,
        transition: Transition,
        observation: Option<CopyObservation>,
    ) -> crate::Result<TransitionResult> {
        if !self.installed.get() {
            return Err(crate::Error::InvalidTransition);
        }
        <OperationService as LocalCopyJournal<IssuedRequestKey>>::record_copy_outcome(
            self.service,
            record,
            transition,
            observation,
        )
    }
    fn record_copy_staging(
        &self,
        record: &OperationRecord,
        source_parent: FileIdentity,
        stage: &RegularCopyCheckpoint,
    ) -> crate::Result<OperationRecord> {
        if self.installed.get() {
            return <OperationService as LocalCopyJournal<IssuedRequestKey>>::record_copy_staging(
                self.service,
                record,
                source_parent,
                stage,
            );
        }
        jwm_file_core::check_fresh_stage_route(
            &self.paths.routes(),
            &stage.staging_name,
            stage.staging_identity,
        )?;
        let next = {
            let mut store = self.service.lock()?;
            store.replace_missing_stage(
                self.approved,
                crate::RestagingStage::Regular {
                    source_parent,
                    stage: stage.clone(),
                },
            )?
        };
        self.installed.set(true);
        (self.progress)(CopyProgress::Staging {
            completed: 0,
            total: 0,
        });
        Ok(next)
    }
    fn confirm_copy_publication(
        &self,
        record: &OperationRecord,
        identity: FileIdentity,
    ) -> crate::Result<()> {
        if !self.installed.get() {
            return Err(crate::Error::InvalidTransition);
        }
        <OperationService as LocalCopyJournal<IssuedRequestKey>>::confirm_copy_publication(
            self.service,
            record,
            identity,
        )
    }
    fn record_copy_synced(
        &self,
        record: &OperationRecord,
        output: NamespaceObservation,
    ) -> crate::Result<OperationRecord> {
        if !self.installed.get() {
            return Err(crate::Error::InvalidTransition);
        }
        <OperationService as LocalCopyJournal<IssuedRequestKey>>::record_copy_synced(
            self.service,
            record,
            output,
        )
    }
}
impl OperationService {
    pub(crate) fn restart_missing_regular_copy(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        let stage = approved
            .copy_staging
            .as_ref()
            .ok_or(LocalCopyError::Store(crate::Error::InvalidIntent))?;
        let paths =
            crate::restaging::RestagingPaths::open(approved).map_err(LocalCopyError::Store)?;
        if let Err(error) = jwm_file_core::preflight_regular_restaging(
            &paths.routes(),
            paths.source(),
            &stage.stage,
            cancel,
        ) {
            return Ok(LocalCopyOutcome::Stopped {
                record: approved.clone(),
                error: CopyError::Io(error),
            });
        }
        let journal = RestagingCopyJournal {
            service: self,
            approved,
            paths: &paths,
            installed: Cell::new(false),
            progress,
        };
        run_copy_with_journal::<IssuedRequestKey>(
            &journal,
            CopyRun {
                source: paths.source(),
                destination: paths.destination(),
                target: &paths.target,
                stage: CopyStageMode::Restage,
                capture_proof: None,
            },
            approved.clone(),
            cancel,
            progress,
            &|| CancellationOrigin::User,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::FileIdentity;
    use std::{
        ffi::OsStr,
        fs,
        os::unix::fs::{DirBuilderExt, MetadataExt},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture {
        root: PathBuf,
        source_path: PathBuf,
        target_path: PathBuf,
        source: DirectoryHandle,
        target: DirectoryHandle,
        selected: FileIdentity,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-local-copy-{}-{nonce}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let source_path = root.join("source");
            let target_path = root.join("target");
            for path in [&source_path, &target_path, &root.join("state")] {
                fs::DirBuilder::new().mode(0o700).create(path).unwrap();
            }
            fs::write(source_path.join("input"), b"durable copy payload").unwrap();
            let metadata = fs::metadata(source_path.join("input")).unwrap();
            Self {
                source: DirectoryHandle::open(&source_path).unwrap(),
                target: DirectoryHandle::open(&target_path).unwrap(),
                selected: FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                },
                root,
                source_path,
                target_path,
            }
        }

        fn store(&self) -> OperationStore {
            OperationStore::open(&DirectoryHandle::open(&self.root.join("state")).unwrap()).unwrap()
        }

        fn request(&self) -> LocalCopyRequest<'_> {
            self.request_with_key([41; 16])
        }

        fn request_with_key<K>(&self, key: K) -> LocalCopyRequest<'_, K> {
            LocalCopyRequest {
                request_key: key,
                source: CopySource {
                    parent: &self.source,
                    displayed_parent: &self.source_path,
                    name: OsStr::new("input"),
                    expected_file: self.selected,
                },
                destination: CopyDestination {
                    displayed_parent: &self.target_path,
                    name: OsStr::new("output"),
                },
                target: &self.target,
                journal_paths: None,
                cancellation_origin: CancellationOrigin::User,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn writable_copy_endpoints_do_not_mask_blocked_operation_state() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        let state = fixture.root.join("state");
        let store = fixture.store();
        drop(store);
        fs::set_permissions(&state, fs::Permissions::from_mode(0o770)).unwrap();
        let error =
            jwm_file_core::open_files_operation_state_root(None, Some(&state), true).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains(&format!("{state:?}")));
        assert!(error.to_string().contains("mode 0770"));
        assert!(!fixture.target_path.join("output").exists());

        // Only the journal parent changes. The same copy then succeeds.
        fs::set_permissions(&state, fs::Permissions::from_mode(0o750)).unwrap();
        let base =
            jwm_file_core::open_files_operation_state_root(None, Some(&state), true).unwrap();
        let service = OperationService::new(OperationStore::open(&base).unwrap());
        let key = service.issue_request_key().unwrap();
        let result = service
            .execute_resumable_local_copy_reversible_with_origin(
                fixture.request_with_key(key),
                &Cancellation::default(),
                &|_| {},
                &|| CancellationOrigin::User,
            )
            .unwrap();
        assert!(matches!(result, LocalCopyOutcome::Completed { .. }));
        assert_eq!(
            fs::read(fixture.source_path.join("input")).unwrap(),
            b"durable copy payload"
        );
        assert_eq!(
            fs::read(fixture.target_path.join("output")).unwrap(),
            b"durable copy payload"
        );
    }

    #[test]
    fn first_reversible_copy_works_below_setgid_state_root() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        let state = fixture.root.join("state");
        fs::set_permissions(&state, fs::Permissions::from_mode(0o2750)).unwrap();
        let base =
            jwm_file_core::open_files_operation_state_root(None, Some(&state), true).unwrap();
        let store = OperationStore::open(&base).unwrap();
        let service = OperationService::new(store);
        let key = service.issue_request_key().unwrap();
        let result = service
            .execute_resumable_local_copy_reversible_with_origin(
                fixture.request_with_key(key),
                &Cancellation::default(),
                &|_| {},
                &|| CancellationOrigin::User,
            )
            .unwrap();
        let LocalCopyOutcome::Completed { record, .. } = result else {
            panic!("copy did not complete: {result:?}");
        };
        drop(service);
        let reopened = OperationStore::open(&base).unwrap();
        assert!(reopened.get(record.id).unwrap().is_some());
        assert_eq!(
            fs::read(fixture.source_path.join("input")).unwrap(),
            b"durable copy payload"
        );
        assert_eq!(
            fs::read(fixture.target_path.join("output")).unwrap(),
            b"durable copy payload"
        );
        assert_eq!(fs::metadata(&state).unwrap().mode() & 0o7777, 0o2750);
        assert_eq!(
            fs::metadata(state.join("jwm-files-operations-v1"))
                .unwrap()
                .mode()
                & 0o7777,
            0o700
        );
    }

    #[test]
    fn single_copy_undo_proof_survives_reopen_and_matches_synced_output() {
        let fixture = Fixture::new();
        let service = OperationService::new(fixture.store());
        let key = service.issue_request_key().unwrap();
        let result = service
            .execute_resumable_local_copy_reversible_with_origin(
                fixture.request_with_key(key),
                &Cancellation::default(),
                &|_| {},
                &|| CancellationOrigin::User,
            )
            .unwrap();
        let LocalCopyOutcome::Completed { record, receipt } = result else {
            panic!("copy did not complete: {result:?}");
        };
        assert_eq!(
            receipt.identity,
            record.copy_sync.unwrap().observation.unwrap().metadata.file
        );
        drop(service);
        let store = fixture.store();
        let record = store.get(record.id).unwrap().unwrap();
        let proof = crate::copy_undo::read(&store.connection, store.schema_version, &record)
            .unwrap()
            .expect("durable forward proof");
        assert_eq!(Some(proof.output), record.copy_sync.unwrap().observation);
        assert_eq!(
            fs::read(fixture.target_path.join("output")).unwrap(),
            b"durable copy payload"
        );
        assert_eq!(
            fs::read(fixture.source_path.join("input")).unwrap(),
            b"durable copy payload"
        );
    }

    #[test]
    fn ordinary_service_api_does_not_opt_grouped_callers_into_copy_undo() {
        let fixture = Fixture::new();
        let service = OperationService::new(fixture.store());
        let key = service.issue_request_key().unwrap();
        let result = service
            .execute_resumable_local_copy(
                fixture.request_with_key(key),
                &Cancellation::default(),
                &|_| {},
            )
            .unwrap();
        let LocalCopyOutcome::Completed { record, .. } = result else {
            panic!("copy did not complete: {result:?}");
        };
        let store = service.lock().unwrap();
        assert!(
            crate::copy_undo::read(&store.connection, store.schema_version, &record)
                .unwrap()
                .is_none()
        );
        assert!(
            !fixture
                .target_path
                .join(jwm_file_core::COPY_UNDO_VAULT)
                .exists()
        );
    }

    #[test]
    fn copy_undo_capture_or_storage_failure_preserves_successful_copy() {
        for storage_failure in [false, true] {
            let fixture = Fixture::new();
            let service = OperationService::new(fixture.store());
            if storage_failure {
                service
                    .lock()
                    .unwrap()
                    .connection
                    .execute_batch(
                        "CREATE TRIGGER reject_copy_undo BEFORE INSERT ON copy_undo_proof
                     BEGIN SELECT RAISE(ABORT, 'test proof storage refusal'); END;",
                    )
                    .unwrap();
            } else {
                fs::write(
                    fixture.target_path.join(jwm_file_core::COPY_UNDO_VAULT),
                    b"foreign occupant",
                )
                .unwrap();
            }
            let key = service.issue_request_key().unwrap();
            let result = service
                .execute_resumable_local_copy_reversible_with_origin(
                    fixture.request_with_key(key),
                    &Cancellation::default(),
                    &|_| {},
                    &|| CancellationOrigin::User,
                )
                .unwrap();
            let LocalCopyOutcome::Completed { record, .. } = result else {
                panic!("proof failure changed copy outcome: {result:?}");
            };
            let store = service.lock().unwrap();
            assert!(
                crate::copy_undo::read(&store.connection, store.schema_version, &record)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                fs::read(fixture.target_path.join("output")).unwrap(),
                b"durable copy payload"
            );
            if !storage_failure {
                assert_eq!(
                    fs::read(fixture.target_path.join(jwm_file_core::COPY_UNDO_VAULT)).unwrap(),
                    b"foreign occupant"
                );
            }
        }
    }

    #[test]
    fn cancelling_a_fresh_resumable_copy_retires_its_private_stage() {
        let fixture = Fixture::new();
        let service = OperationService::new(fixture.store());
        let key = service.issue_request_key().unwrap();
        let cancel = Cancellation::default();
        let outcome = service
            .execute_resumable_local_copy(fixture.request_with_key(key), &cancel, &|phase| {
                if matches!(phase, CopyProgress::Staging { .. }) {
                    cancel.cancel();
                }
            })
            .unwrap();
        let LocalCopyOutcome::Stopped {
            record,
            error: CopyError::Cancelled,
        } = outcome
        else {
            panic!("expected a definite cancellation, got {outcome:?}");
        };
        assert_eq!(record.state, OperationState::Cancelled);
        assert_eq!(record.cancellation, Some(CancellationOrigin::User));
        assert!(record.copy_staging.is_some());
        assert!(service.prepare_recovery(record.id).unwrap().is_none());
        assert!(fs::read_dir(&fixture.target_path).unwrap().next().is_none());
        assert_eq!(
            fs::read(fixture.source_path.join("input")).unwrap(),
            b"durable copy payload"
        );
    }

    #[test]
    fn confirmed_copy_reopens_and_duplicate_key_never_replays_deleted_output() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        let result = execute_local_copy(
            &mut store,
            fixture.request(),
            &Cancellation::default(),
            &|_| {},
        )
        .unwrap();
        let LocalCopyOutcome::Completed { record, receipt } = result else {
            panic!("copy was not confirmed complete");
        };
        assert!(matches!(receipt.evidence, DurableCopyEvidence::Synced(_)));
        assert_eq!(record.effect, EffectState::Confirmed);
        let publication = store.read_copy_evidence(record.id).unwrap().unwrap();
        assert_eq!(publication.staged_identity, receipt.identity);
        assert_eq!(
            publication.observation.map(|observed| observed.file),
            Some(receipt.identity)
        );
        assert_eq!(
            fs::read(fixture.target_path.join("output")).unwrap(),
            b"durable copy payload"
        );
        assert_eq!(
            store
                .history(record.id)
                .unwrap()
                .iter()
                .map(|entry| entry.state)
                .collect::<Vec<_>>(),
            vec![
                OperationState::Created,
                OperationState::Prepared,
                OperationState::Running,
                OperationState::Committing,
                OperationState::Completed,
            ]
        );
        drop(store);
        fs::remove_file(fixture.target_path.join("output")).unwrap();
        fs::remove_file(fixture.source_path.join("input")).unwrap();
        let mut store = fixture.store();
        let repeated = execute_local_copy(
            &mut store,
            fixture.request(),
            &Cancellation::default(),
            &|_| panic!("known intent must not start filesystem work"),
        )
        .unwrap();
        assert!(matches!(repeated, LocalCopyOutcome::Known(known) if known == record));
        assert!(!fixture.target_path.join("output").exists());
    }

    #[test]
    fn existing_destination_is_failed_without_overwrite() {
        let fixture = Fixture::new();
        fs::write(fixture.target_path.join("output"), b"other bytes").unwrap();
        let result = execute_local_copy(
            &mut fixture.store(),
            fixture.request(),
            &Cancellation::default(),
            &|_| {},
        )
        .unwrap();
        assert!(matches!(
            result,
            LocalCopyOutcome::Stopped {
                record: OperationRecord {
                    state: OperationState::Failed,
                    effect: EffectState::NoChange,
                    ..
                },
                error: CopyError::DestinationExists,
            }
        ));
        assert_eq!(
            fs::read(fixture.target_path.join("output")).unwrap(),
            b"other bytes"
        );
    }

    #[test]
    fn cancellation_before_publication_preserves_source_and_records_origin() {
        let fixture = Fixture::new();
        let cancel = Cancellation::default();
        let result = execute_local_copy(
            &mut fixture.store(),
            fixture.request(),
            &cancel,
            &|progress| {
                if progress == CopyProgress::Finalizing {
                    cancel.cancel();
                }
            },
        )
        .unwrap();
        assert!(matches!(
            result,
            LocalCopyOutcome::Stopped {
                record: OperationRecord {
                    state: OperationState::Cancelled,
                    effect: EffectState::NoChange,
                    cancellation: Some(CancellationOrigin::User),
                    ..
                },
                error: CopyError::Cancelled,
            }
        ));
        assert!(!fixture.target_path.join("output").exists());
        assert_eq!(
            fs::read(fixture.source_path.join("input")).unwrap(),
            b"durable copy payload"
        );
    }

    #[test]
    fn reopened_running_intent_is_reviewed_without_executing_it() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        let CreateResult::Created(mut record) = store
            .create(
                fixture.request().request_key,
                intent(&fixture.request()).unwrap(),
            )
            .unwrap()
        else {
            panic!("new fixture must create its intent");
        };
        for state in [OperationState::Prepared, OperationState::Running] {
            advance(
                &DirectJournal(RefCell::new(&mut store)),
                &mut record,
                Transition {
                    state,
                    effect: EffectState::NoChange,
                    cancellation: None,
                    detail: String::new(),
                },
            )
            .unwrap();
        }
        drop(store);
        let mut store = fixture.store();
        let result = execute_local_copy(
            &mut store,
            fixture.request(),
            &Cancellation::default(),
            &|_| panic!("reopened intent must not execute"),
        )
        .unwrap();
        assert!(matches!(result, LocalCopyOutcome::Known(known) if known == record));
        assert_eq!(
            store
                .recovery_candidates(crate::OperationId(0), 10)
                .unwrap(),
            vec![record]
        );
        assert!(!fixture.target_path.join("output").exists());
    }

    #[test]
    fn failed_completion_commit_retains_publication_receipt_and_blocks_replay() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER fail_completed BEFORE UPDATE ON operations
                 WHEN NEW.state=4 BEGIN SELECT RAISE(ABORT,'completion fault'); END;",
            )
            .unwrap();
        let error = execute_local_copy(
            &mut store,
            fixture.request(),
            &Cancellation::default(),
            &|_| {},
        )
        .unwrap_err();
        let LocalCopyError::StateUnavailable(failure) = error else {
            panic!("publication must remain typed after a database error");
        };
        assert_eq!(failure.last_record.state, OperationState::Committing);
        assert!(matches!(
            failure.filesystem,
            LocalCopyFilesystemOutcome::Publication(DurableCopyReceipt {
                evidence: DurableCopyEvidence::Synced(_),
                ..
            })
        ));
        assert_eq!(
            fs::read(fixture.target_path.join("output")).unwrap(),
            b"durable copy payload"
        );
        let repeated = execute_local_copy(
            &mut store,
            fixture.request(),
            &Cancellation::default(),
            &|_| panic!("uncertain persisted completion must never replay"),
        )
        .unwrap();
        assert!(
            matches!(repeated, LocalCopyOutcome::Known(record) if record.state == OperationState::Committing)
        );
    }

    #[test]
    fn failed_publication_gate_never_links_a_destination() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER fail_committing BEFORE UPDATE ON operations
                 WHEN NEW.state=3 BEGIN SELECT RAISE(ABORT,'publication gate fault'); END;",
            )
            .unwrap();
        let error = execute_local_copy(
            &mut store,
            fixture.request(),
            &Cancellation::default(),
            &|_| {},
        )
        .unwrap_err();
        let LocalCopyError::StateUnavailable(failure) = error else {
            panic!("publication gate error must preserve the no-effect result");
        };
        assert_eq!(failure.last_record.state, OperationState::Running);
        assert!(matches!(
            failure.filesystem,
            LocalCopyFilesystemOutcome::NoChange(CopyError::Io(_))
        ));
        assert!(!fixture.target_path.join("output").exists());
        assert_eq!(
            fs::read(fixture.source_path.join("input")).unwrap(),
            b"durable copy payload"
        );
    }

    #[test]
    fn shared_service_releases_journal_during_staging_and_duplicate_never_replays() {
        use crate::service::OperationService;
        use std::{sync::mpsc, thread, time::Duration};

        let fixture = Fixture::new();
        let service = OperationService::new(fixture.store());
        let long_key = service.issue_request_key().unwrap();
        let quick_key = service.issue_request_key().unwrap();
        let (staging_tx, staging_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        thread::scope(|scope| {
            let fixture = &fixture;
            let service = &service;
            let long = scope.spawn(move || {
                let paused = std::cell::Cell::new(false);
                service.execute_local_copy(
                    fixture.request_with_key(long_key),
                    &Cancellation::default(),
                    &|progress| {
                        if matches!(progress, CopyProgress::Staging { completed, .. } if completed > 0)
                            && !paused.replace(true)
                        {
                            staging_tx.send(()).unwrap();
                            resume_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                        }
                    },
                )
            });
            staging_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let quick = scope.spawn(move || {
                let duplicate = service.execute_local_copy(
                    fixture.request_with_key(long_key),
                    &Cancellation::default(),
                    &|_| panic!("duplicate request cannot stage another copy"),
                );
                let mut request = fixture.request_with_key(quick_key);
                request.destination.name = OsStr::new("quick-output");
                let copied = service.execute_local_copy_with_origin(
                    request,
                    &Cancellation::default(),
                    &|_| {},
                    &|| panic!("successful copy must not resolve cancellation origin"),
                );
                service
                    .retain_terminal(crate::TerminalRetention { keep_recent: 0 })
                    .unwrap();
                let retained_active = service.execute_local_copy(
                    fixture.request_with_key(long_key),
                    &Cancellation::default(),
                    &|_| panic!("retention cannot replay an active request"),
                );
                finished_tx
                    .send((duplicate, copied, retained_active))
                    .unwrap();
            });
            let finished_before_resume = finished_rx.recv_timeout(Duration::from_secs(5));
            // Always unblock and join before asserting, including a lock regression.
            resume_tx.send(()).unwrap();
            let long = long.join().unwrap().unwrap();
            quick.join().unwrap();
            let (duplicate, copied, retained_active) = finished_before_resume
                .expect("independent copy must finish while the first worker remains staged");
            assert!(
                matches!(duplicate.unwrap(), LocalCopyOutcome::Known(record) if record.state == OperationState::Running)
            );
            assert!(
                matches!(retained_active.unwrap(), LocalCopyOutcome::Known(record) if record.state == OperationState::Running)
            );
            assert!(matches!(
                copied.unwrap(),
                LocalCopyOutcome::Completed { .. }
            ));
            assert!(matches!(long, LocalCopyOutcome::Completed { .. }));
        });
        assert_eq!(
            fs::read(fixture.target_path.join("output")).unwrap(),
            b"durable copy payload"
        );
        assert_eq!(
            fs::read(fixture.target_path.join("quick-output")).unwrap(),
            b"durable copy payload"
        );
    }

    #[test]
    fn shared_service_resolves_system_cancellation_after_the_cancelled_result() {
        use crate::service::OperationService;
        use std::cell::Cell;

        let fixture = Fixture::new();
        let service = OperationService::new(fixture.store());
        let request = fixture.request_with_key(service.issue_request_key().unwrap());
        let origin = Cell::new(CancellationOrigin::User);
        let origin_reads = Cell::new(0);
        let cancel = Cancellation::default();
        let result = service
            .execute_local_copy_with_origin(
                request,
                &cancel,
                &|progress| {
                    if progress == CopyProgress::Finalizing {
                        origin.set(CancellationOrigin::System);
                        cancel.cancel();
                    }
                },
                &|| {
                    origin_reads.set(origin_reads.get() + 1);
                    origin.get()
                },
            )
            .unwrap();
        assert!(matches!(
            result,
            LocalCopyOutcome::Stopped {
                record: OperationRecord {
                    state: OperationState::Cancelled,
                    cancellation: Some(CancellationOrigin::System),
                    ..
                },
                error: CopyError::Cancelled,
            }
        ));
        assert_eq!(origin_reads.get(), 1);
        assert!(!fixture.target_path.join("output").exists());
    }

    #[test]
    fn shared_service_expired_issued_key_never_recreates_a_removed_output() {
        use crate::{TerminalRetention, service::OperationService};

        let fixture = Fixture::new();
        let service = OperationService::new(fixture.store());
        let key = service.issue_request_key().unwrap();
        let result = service
            .execute_local_copy(
                fixture.request_with_key(key),
                &Cancellation::default(),
                &|_| {},
            )
            .unwrap();
        assert!(matches!(result, LocalCopyOutcome::Completed { .. }));
        service
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .unwrap();
        fs::remove_file(fixture.target_path.join("output")).unwrap();
        fs::remove_file(fixture.source_path.join("input")).unwrap();
        let result = service.execute_local_copy(
            fixture.request_with_key(key),
            &Cancellation::default(),
            &|_| panic!("expired issued key cannot stage a new copy"),
        );
        assert!(matches!(
            result,
            Err(LocalCopyError::Store(crate::Error::ExpiredRequest))
        ));
        assert!(!fixture.target_path.join("output").exists());
    }

    #[test]
    fn captured_journal_paths_preserve_alias_dotdot_semantics_and_restart_review() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};

        let fixture = Fixture::new();
        let real_parent = fixture.root.join("real-parent");
        let actual_source = real_parent.join("source");
        let actual_target = real_parent.join(OsStr::from_bytes(b"native-target-%\x80"));
        let child = real_parent.join("child");
        for path in [&real_parent, &actual_source, &actual_target, &child] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        fs::write(actual_source.join("input"), b"actual alias route bytes").unwrap();
        let source_alias = fixture.root.join("jump");
        let target_alias = fixture.root.join("target-alias");
        symlink(&child, &source_alias).unwrap();
        symlink(&actual_target, &target_alias).unwrap();
        // `jump/..` resolves through the symlink to real-parent, whereas a
        // lexical collapse would select fixture.root/source's other bytes.
        let displayed_source = source_alias.join("../source");
        let source = DirectoryHandle::open(&displayed_source).unwrap();
        let target = DirectoryHandle::open(&target_alias).unwrap();
        let metadata = fs::metadata(actual_source.join("input")).unwrap();
        let selected = FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let journal_paths = LocalCopyJournalPaths::capture(&source, &target).unwrap();
        assert_eq!(journal_paths.source_parent(), actual_source);
        assert_eq!(journal_paths.destination_parent(), actual_target);
        let request = || LocalCopyRequest {
            request_key: [71; 16],
            source: CopySource {
                parent: &source,
                displayed_parent: &displayed_source,
                name: OsStr::new("input"),
                expected_file: selected,
            },
            destination: CopyDestination {
                displayed_parent: &target_alias,
                name: OsStr::new("output"),
            },
            target: &target,
            journal_paths: Some(&journal_paths),
            cancellation_origin: CancellationOrigin::User,
        };
        let mut store = fixture.store();
        let mut invalid = request();
        invalid.journal_paths = None;
        assert!(matches!(
            execute_local_copy(&mut store, invalid, &Cancellation::default(), &|_| {}),
            Err(LocalCopyError::Store(crate::Error::InvalidIntent))
        ));
        let copied =
            execute_local_copy(&mut store, request(), &Cancellation::default(), &|_| {}).unwrap();
        let LocalCopyOutcome::Completed { record, .. } = copied else {
            panic!("valid displayed aliases must copy through their held parents");
        };
        assert_eq!(record.intent.sources[0].path, actual_source.join("input"));
        assert_eq!(
            record.intent.destination.as_ref().unwrap().directory.path,
            actual_target
        );
        assert_eq!(
            fs::read(actual_target.join("output")).unwrap(),
            b"actual alias route bytes"
        );
        assert_eq!(
            fs::read(fixture.source_path.join("input")).unwrap(),
            b"durable copy payload"
        );
        fs::remove_file(&source_alias).unwrap();
        fs::remove_file(&target_alias).unwrap();
        let known = execute_local_copy(&mut store, request(), &Cancellation::default(), &|_| {
            panic!("a known captured intent must not reopen removed display aliases")
        })
        .unwrap();
        assert!(matches!(known, LocalCopyOutcome::Known(known) if known == record));
        drop(store);
        let store = fixture.store();
        let review = crate::review_local_copy(&store, record.id).unwrap();
        assert!(matches!(
            review.destination,
            crate::LocalCopyDestinationReview::CurrentOutputObserved {
                recorded_observation_matches: Some(true),
                ..
            }
        ));
    }

    #[test]
    fn captured_journal_paths_refuse_another_held_parent_without_filesystem_work() {
        let fixture = Fixture::new();
        let paths = LocalCopyJournalPaths::capture(&fixture.source, &fixture.target).unwrap();
        let mut request = fixture.request();
        request.journal_paths = Some(&paths);
        request.target = &fixture.source;
        let result = execute_local_copy(
            &mut fixture.store(),
            request,
            &Cancellation::default(),
            &|_| panic!("mismatched captured parent must fail before filesystem work"),
        );
        assert!(matches!(
            result,
            Err(LocalCopyError::Store(crate::Error::InvalidIntent))
        ));
        assert!(!fixture.source_path.join("output").exists());
        assert!(!fixture.target_path.join("output").exists());
    }
}
