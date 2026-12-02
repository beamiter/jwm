//! Shared journal ownership. Filesystem workers acquire the mutex only for
//! bounded journal operations and never retain it while staging or publishing.
use crate::{
    CancellationOrigin, CopyPublicationEvidence, CreateResult, HistoryEntry, IssuedRequestKey,
    LocalCopyError, LocalCopyOutcome, LocalCopyRequest, OperationId, OperationIntent,
    OperationRecord, OperationStore, RetentionReport, TerminalRetention, Transition,
    TransitionResult,
    local_copy::{LocalCopyJournal, execute_local_copy_with_journal},
};
use jwm_file_core::{
    Cancellation, CopyObservation, CopyProgress, FileIdentity, NamespaceObservation,
    RegularCopyCheckpoint,
};
use std::{
    io,
    sync::{Mutex, MutexGuard},
};

/// Share one instance with `Arc` between workers. The service keeps the store's
/// shared namespace protection alive until every worker has released its `Arc`.
pub struct OperationService {
    store: Mutex<OperationStore>,
}

impl OperationService {
    pub fn new(store: OperationStore) -> Self {
        Self {
            store: Mutex::new(store),
        }
    }

    pub(super) fn lock(&self) -> crate::Result<MutexGuard<'_, OperationStore>> {
        self.store
            .lock()
            .map_err(|_| crate::Error::Io(io::Error::other("operation journal mutex is poisoned")))
    }

    pub fn issue_request_key(&self) -> crate::Result<IssuedRequestKey> {
        self.lock()?.issue_request_key()
    }

    pub fn retain_terminal(&self, policy: TerminalRetention) -> crate::Result<RetentionReport> {
        let (report, sidecars, base) = {
            let mut store = self.lock()?;
            let base = rustix::io::dup(&store._directory)?;
            let (report, sidecars) = store.retain_terminal_with_sidecars(policy)?;
            (report, sidecars, base)
        };
        for proof in sidecars {
            let _ = crate::move_tree_retirement::cleanup_seal(&base, &proof);
        }
        let _ = self.cleanup_superseded_retirements(None);
        Ok(report)
    }

    pub fn restaging_history(
        &self,
        id: OperationId,
    ) -> crate::Result<Vec<crate::RestagingAttempt>> {
        self.lock()?.restaging_history(id)
    }

    pub fn get(&self, id: OperationId) -> crate::Result<Option<OperationRecord>> {
        self.lock()?.get(id)
    }

    pub fn list(&self, after: OperationId, limit: usize) -> crate::Result<Vec<OperationRecord>> {
        self.lock()?.list(after, limit)
    }

    pub fn recovery_candidates(
        &self,
        after: OperationId,
        limit: usize,
    ) -> crate::Result<Vec<OperationRecord>> {
        self.lock()?.recovery_candidates(after, limit)
    }

    pub fn history(&self, id: OperationId) -> crate::Result<Vec<HistoryEntry>> {
        self.lock()?.history(id)
    }

    pub fn read_copy_evidence(
        &self,
        id: OperationId,
    ) -> crate::Result<Option<CopyPublicationEvidence>> {
        self.lock()?.read_copy_evidence(id)
    }

    /// Capture immutable journal facts while locked. Filesystem inspection is
    /// performed later by the returned snapshot, after this guard is dropped.
    pub fn snapshot_copy_review(
        &self,
        id: OperationId,
    ) -> crate::Result<crate::LocalCopyReviewSnapshot> {
        let store = self.lock()?;
        crate::snapshot_local_copy_review(&store, id)
    }

    pub fn snapshot_namespace_review(
        &self,
        id: OperationId,
    ) -> crate::Result<crate::NamespaceReviewSnapshot> {
        let store = self.lock()?;
        crate::snapshot_namespace_review(&store, id)
    }

    pub fn execute_local_copy(
        &self,
        request: LocalCopyRequest<'_, IssuedRequestKey>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        let origin = request.cancellation_origin;
        self.execute_local_copy_with_origin(request, cancel, progress, &|| origin)
    }

    /// Resolve cancellation provenance after the core proves a cancelled copy
    /// had no effect. Successful publication wins over a later cancellation.
    pub fn execute_local_copy_with_origin(
        &self,
        request: LocalCopyRequest<'_, IssuedRequestKey>,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
        cancellation_origin: &dyn Fn() -> CancellationOrigin,
    ) -> Result<LocalCopyOutcome, LocalCopyError> {
        execute_local_copy_with_journal(self, request, cancel, progress, cancellation_origin)
    }
}

impl LocalCopyJournal<IssuedRequestKey> for OperationService {
    fn create(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
    ) -> crate::Result<(CreateResult, Option<crate::lease::MutationLease>)> {
        self.lock()?.begin_issued_operation(key, intent)
    }

    fn transition(
        &self,
        record: &OperationRecord,
        transition: Transition,
    ) -> crate::Result<TransitionResult> {
        self.lock()?.transition_record(record, transition)
    }

    fn enter_copy_publication(
        &self,
        record: &OperationRecord,
        staged_identity: FileIdentity,
    ) -> crate::Result<TransitionResult> {
        self.lock()?
            .enter_copy_publication_record(record, staged_identity)
    }

    fn record_copy_outcome(
        &self,
        record: &OperationRecord,
        transition: Transition,
        observation: Option<CopyObservation>,
    ) -> crate::Result<TransitionResult> {
        self.lock()?
            .record_copy_outcome_record(record, transition, observation)
    }

    fn record_copy_staging(
        &self,
        record: &OperationRecord,
        source_parent: FileIdentity,
        stage: &RegularCopyCheckpoint,
    ) -> crate::Result<OperationRecord> {
        self.lock()?
            .record_copy_staging(record, source_parent, stage)
    }

    fn confirm_copy_publication(
        &self,
        record: &OperationRecord,
        staged: FileIdentity,
    ) -> crate::Result<()> {
        self.lock()?.confirm_copy_publication(record, staged)
    }

    fn record_copy_synced(
        &self,
        record: &OperationRecord,
        output: NamespaceObservation,
    ) -> crate::Result<OperationRecord> {
        self.lock()?.record_copy_synced(record, output)
    }
}
