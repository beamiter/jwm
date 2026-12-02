//! Durable operation intent and executor state, independent of GTK.
//!
//! This store never mutates source or destination files. Recorded paths and
//! identities are history, not authority to retry, undo, delete or recover.
#![cfg(target_os = "linux")]

mod batch_reversal;
#[cfg(test)]
mod batch_reversal_acceptance;
pub use batch_reversal::{
    BatchReversalApplied, BatchReversalStep, LegacyBatchUndoLease, PreparedBatchReversal,
};
mod checkpoint;
#[cfg(feature = "copy-benchmark")]
pub mod copy_benchmark;
mod copy_staging;
mod copy_sync;
mod copy_undo;
#[cfg(test)]
mod copy_undo_acceptance;
mod held_restage;
mod lease;
mod local_copy;
mod move_regular;
mod move_regular_retirement;
mod move_symlink;
mod move_tree;
mod move_tree_retirement;
mod mutation;
mod recent_reversal;
mod rename_batch_group;
#[cfg(test)]
mod rename_batch_group_acceptance;
mod rename_batch_member;
#[cfg(test)]
mod rename_batch_member_acceptance;
pub use rename_batch_group::{
    PreparedRenameBatchFinish, RenameBatchMember, RenameBatchMemberReview, RenameBatchReview,
    RenameBatchSession,
};
mod recovery;
mod repair;
mod restaging;
mod retention;
mod reversal;
pub use recent_reversal::RecentReversal;
mod service;
mod stage_replace;
#[cfg(test)]
mod sticky_tree_transfer_acceptance;
mod storage;
mod superseded_retirement;
mod tree_copy;
mod tree_copy_member;
mod types;

pub use lease::MutationLease;
pub use local_copy::{
    LocalCopyError, LocalCopyFilesystemOutcome, LocalCopyJournalPaths, LocalCopyOutcome,
    LocalCopyRequest, LocalCopyStateUnavailable, canonical_journal_parent, execute_local_copy,
};
pub use move_regular::record_move_checkpoint;
pub use mutation::{
    JournaledMutation, MutationAdmissionError, MutationEffect, MutationExecution,
    ReversibleMutationResult,
};
pub use recovery::{
    LocalCopyDestinationReview, LocalCopyReview, LocalCopyReviewSnapshot,
    NamespaceDestinationReview, NamespaceReview, NamespaceReviewSnapshot, SourceHoldReview,
    review_local_copy, snapshot_local_copy_review, snapshot_namespace_review,
};
pub use repair::{PreparedRecovery, RecoveryAction, RecoveryApplied};
pub use reversal::{PreparedReversal, ReversalApplied};
pub use service::OperationService;
pub use stage_replace::{RestagingAttempt, RestagingStage};
pub use types::*;

use jwm_file_core::{CopyObservation, DirectoryHandle, FileIdentity};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rustix::fd::OwnedFd;
use std::{
    ffi::OsString,
    fmt, io,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
};

pub const MAX_OPERATIONS: usize = 4096;
pub const MAX_HISTORY: usize = 64;
pub const MAX_SOURCES: usize = 128;
pub const MAX_DETAIL_BYTES: usize = 2048;
pub const MAX_PAGE: usize = 100;
const SCHEMA: &str = include_str!("schema.sql");
const MIGRATION_V2: &str = include_str!("migrate_v2.sql");
const MIGRATION_V3: &str = include_str!("migrate_v3.sql");
const MIGRATION_V4: &str = include_str!("migrate_v4.sql");
const MIGRATION_V5: &str = include_str!("migrate_v5.sql");
const MIGRATION_V6: &str = include_str!("migrate_v6.sql");
const MIGRATION_V7: &str = include_str!("migrate_v7.sql");
const MIGRATION_V8: &str = include_str!("migrate_v8.sql");
const MIGRATION_V9: &str = include_str!("migrate_v9.sql");
const MIGRATION_V10: &str = include_str!("migrate_v10.sql");
const MIGRATION_V11: &str = include_str!("migrate_v11.sql");
const MIGRATION_V12: &str = include_str!("migrate_v12.sql");
const MIGRATION_V13: &str = include_str!("migrate_v13.sql");
const MIGRATION_V14: &str = include_str!("migrate_v14.sql");
const MIGRATION_V15: &str = include_str!("migrate_v15.sql");
const MIGRATION_V16: &str = include_str!("migrate_v16.sql");
const MIGRATION_V17: &str = include_str!("migrate_v17.sql");
const MIGRATION_V18: &str = include_str!("migrate_v18.sql");
const MIGRATION_V19: &str = include_str!("migrate_v19.sql");
const MIGRATION_V20: &str = include_str!("migrate_v20.sql");
const MIGRATION_V21: &str = include_str!("migrate_v21.sql");
const MIGRATION_V22: &str = include_str!("migrate_v22.sql");
const MIGRATION_V23: &str = include_str!("migrate_v23.sql");
const MIGRATION_V24: &str = include_str!("migrate_v24.sql");
const SCHEMA_VERSION: i64 = 24;
const RETAINABLE_TERMINAL: &str = "((state=4 AND effect=2 AND cancellation IS NULL)
    OR (state=5 AND effect=0 AND cancellation IS NULL)
    OR (state=6 AND effect=0 AND cancellation IS NOT NULL))";
const RECORD_COLUMNS: &str = "state,revision,effect,cancellation,detail,
    destination_path,destination_identity,destination_name,created_at,updated_at";

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Sql(rusqlite::Error),
    CommitUnverified(rusqlite::Error),
    NamespaceSyncUnverified(io::Error),
    UnsafeStorage,
    UnsupportedSchema,
    InvalidIntent,
    RequestKeyConflict,
    Capacity,
    HistoryLimit,
    NotFound,
    StaleRevision,
    InvalidTransition,
    InvalidPage,
    InvalidRequestKey,
    ExpiredRequest,
    InvalidRetention,
    ReadOnly,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::Sql(error) | Self::CommitUnverified(error) => error.fmt(formatter),
            Self::NamespaceSyncUnverified(error) => error.fmt(formatter),
            other => write!(formatter, "operation store: {other:?}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sql(error) | Self::CommitUnverified(error) => Some(error),
            Self::NamespaceSyncUnverified(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransitionResult {
    Applied(OperationRecord),
    Known(OperationRecord),
}

#[derive(Default)]
struct TransitionEvidence<'a> {
    staged: Option<FileIdentity>,
    copy_outcome: bool,
    approved: Option<&'a OperationRecord>,
    observation: Option<CopyObservation>,
    output: Option<&'a NamespaceOutput>,
    recovery: Option<RecoveryResolution>,
    reversal: Option<NamespaceReversalEvidence>,
}

pub struct OperationStore {
    // Drop the SQLite connection before releasing the lifetime namespace lock.
    connection: Connection,
    _directory: OwnedFd,
    read_only: bool,
    schema_version: i64,
}

impl OperationStore {
    /// Open a private child below an already verified Files state root.
    /// Independent services coordinate through SQLite, including across displays.
    pub fn open(base: &DirectoryHandle) -> Result<Self> {
        let (mut connection, directory, initialization) =
            storage::open(base, true, false)?.ok_or(Error::NotFound)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        match version {
            0 => transaction.execute_batch(SCHEMA)?,
            1 => transaction.execute_batch(MIGRATION_V2)?,
            2..=SCHEMA_VERSION => {}
            _ => return Err(Error::UnsupportedSchema),
        }
        if version < 3 {
            transaction.execute_batch(MIGRATION_V3)?;
        }
        if version < 4 {
            transaction.execute_batch(MIGRATION_V4)?;
        }
        if version < 5 {
            transaction.execute_batch(MIGRATION_V5)?;
        }
        if version < 6 {
            transaction.execute_batch(MIGRATION_V6)?;
        }
        if version < 7 {
            transaction.execute_batch(MIGRATION_V7)?;
        }
        if version < 8 {
            transaction.execute_batch(MIGRATION_V8)?;
        }
        if version < 9 {
            transaction.execute_batch(MIGRATION_V9)?;
        }
        if version < 10 {
            transaction.execute_batch(MIGRATION_V10)?;
        }
        if version < 11 {
            transaction.execute_batch(MIGRATION_V11)?;
        }
        if version < 12 {
            transaction.execute_batch(MIGRATION_V12)?;
        }
        if version < 13 {
            transaction.execute_batch(MIGRATION_V13)?;
        }
        if version < 14 {
            transaction.execute_batch(MIGRATION_V14)?;
        }
        if version < 15 {
            transaction.execute_batch(MIGRATION_V15)?;
        }
        if version < 16 {
            transaction.execute_batch(MIGRATION_V16)?;
        }
        if version < 17 {
            transaction.execute_batch(MIGRATION_V17)?;
        }
        if version < 18 {
            transaction.execute_batch(MIGRATION_V18)?;
        }
        if version < 19 {
            transaction.execute_batch(MIGRATION_V19)?;
        }
        if version < 20 {
            transaction.execute_batch(MIGRATION_V20)?;
        }
        if version < 21 {
            transaction.execute_batch(MIGRATION_V21)?;
        }
        if version < 22 {
            transaction.execute_batch(MIGRATION_V22)?;
        }
        if version < 23 {
            transaction.execute_batch(MIGRATION_V23)?;
        }
        if version < 24 {
            transaction.execute_batch(MIGRATION_V24)?;
        }
        transaction.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&directory)?;
        drop(initialization);
        let store = Self {
            connection,
            _directory: directory,
            read_only: false,
            schema_version: SCHEMA_VERSION,
        };
        store.validate_capacity()?;
        Ok(store)
    }

    /// Open existing history without namespace/database creation or migration.
    /// SQLite may maintain its own WAL shared-memory sidecars while reading.
    pub fn open_existing(base: &DirectoryHandle) -> Result<Option<Self>> {
        let Some((connection, directory, _initialization)) = storage::open(base, false, true)?
        else {
            return Ok(None);
        };
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if !(1..=SCHEMA_VERSION).contains(&version) {
            return Err(Error::UnsupportedSchema);
        }
        let store = Self {
            connection,
            _directory: directory,
            read_only: true,
            schema_version: version,
        };
        store.validate_capacity()?;
        Ok(Some(store))
    }

    fn validate_capacity(&self) -> Result<()> {
        let count: i64 =
            self.connection
                .query_row("SELECT count(*) FROM operations", [], |row| row.get(0))?;
        if count > MAX_OPERATIONS as i64 {
            return Err(Error::Capacity);
        }
        if self.schema_version >= 2 {
            let legacy: i64 = self.connection.query_row("SELECT (SELECT count(*) FROM archived_legacy)+(SELECT count(*) FROM operations WHERE issued_sequence IS NULL)",[],|row|row.get(0))?;
            if legacy > MAX_OPERATIONS as i64 {
                return Err(Error::Capacity);
            }
        }
        Ok(())
    }

    fn writable(&self) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    /// The caller supplies a stable key for one user intent. Reusing it with
    /// another intent fails. A known key never starts or repeats filesystem work.
    pub fn create(
        &mut self,
        request_key: [u8; 16],
        intent: OperationIntent,
    ) -> Result<CreateResult> {
        self.create_internal(request_key, intent, None, None, None)
    }

    pub(crate) fn begin_issued_operation(
        &mut self,
        key: IssuedRequestKey,
        intent: OperationIntent,
    ) -> Result<(CreateResult, Option<lease::MutationLease>)> {
        self.begin_issued_with_link(key, intent, None)
    }

    pub(crate) fn begin_issued_with_link(
        &mut self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        link: Option<ReversalLink>,
    ) -> Result<(CreateResult, Option<lease::MutationLease>)> {
        self.begin_issued_with_scope(key, intent, link, true, None)
    }

    pub(crate) fn begin_issued_with_scope(
        &mut self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        link: Option<ReversalLink>,
        single_root: bool,
        recent: Option<recent_reversal::RecentSeal>,
    ) -> Result<(CreateResult, Option<lease::MutationLease>)> {
        self.begin_issued_with_batch_scope(key, intent, link, single_root, recent, None)
    }

    pub fn begin_rename_batch_operation(
        &mut self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        members: &[crate::rename_batch_group::RenameBatchMember],
    ) -> Result<(CreateResult, Option<lease::MutationLease>)> {
        self.begin_issued_with_batch_scope(
            key,
            intent,
            None,
            false,
            None,
            Some(crate::rename_batch_group::Admission::Root(members)),
        )
    }

    pub(crate) fn begin_rename_batch_inverse_operation(
        &mut self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        members: &[RenameBatchMember],
        plan: &PreparedBatchReversal,
        origins: &[usize],
    ) -> Result<(CreateResult, Option<lease::MutationLease>)> {
        self.begin_issued_with_batch_scope(
            key,
            intent,
            None,
            false,
            None,
            Some(crate::rename_batch_group::Admission::InverseRoot {
                members,
                plan,
                origins,
            }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_issued_with_batch_scope(
        &mut self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        link: Option<ReversalLink>,
        single_root: bool,
        recent: Option<recent_reversal::RecentSeal>,
        batch: Option<crate::rename_batch_group::Admission<'_>>,
    ) -> Result<(CreateResult, Option<lease::MutationLease>)> {
        let raw = key.to_bytes();
        match self.acquire_mutation_lease(raw, true) {
            Ok(lease) => {
                let result = self.create_batch_scoped(
                    raw,
                    intent,
                    Some(key),
                    Some(lease.identity()),
                    link,
                    single_root,
                    recent,
                    batch,
                )?;
                Ok((result, Some(lease)))
            }
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                // A duplicate submission can view an active operation. It
                // cannot enter the filesystem worker without taking the lease.
                let snapshot = self.connection.unchecked_transaction()?;
                let existing = snapshot
                    .query_row(
                        "SELECT id FROM operations WHERE request_key=?1 AND issued_sequence=?2",
                        params![raw.as_slice(), key.sequence],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?;
                let Some(id) = existing else {
                    return Err(Error::Io(error));
                };
                let record = read_record(&snapshot, OperationId(id), self.schema_version)?
                    .ok_or(Error::NotFound)?;
                if record.intent != intent || record.reversal_link != link {
                    return Err(Error::RequestKeyConflict);
                }
                validate_batch_admission(
                    &snapshot,
                    self.schema_version,
                    &intent,
                    batch.as_ref(),
                    Some(record.id),
                )?;
                snapshot.commit()?;
                Ok((CreateResult::Known(record), None))
            }
            Err(error) => Err(error),
        }
    }

    fn create_internal(
        &mut self,
        request_key: [u8; 16],
        intent: OperationIntent,
        issued: Option<IssuedRequestKey>,
        lease_identity: Option<FileIdentity>,
        link: Option<ReversalLink>,
    ) -> Result<CreateResult> {
        self.writable()?;
        self.create_scoped(
            request_key,
            intent,
            issued,
            lease_identity,
            link,
            true,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_scoped(
        &mut self,
        request_key: [u8; 16],
        intent: OperationIntent,
        issued: Option<IssuedRequestKey>,
        lease_identity: Option<FileIdentity>,
        link: Option<ReversalLink>,
        single_root: bool,
        recent: Option<recent_reversal::RecentSeal>,
    ) -> Result<CreateResult> {
        self.create_batch_scoped(
            request_key,
            intent,
            issued,
            lease_identity,
            link,
            single_root,
            recent,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_batch_scoped(
        &mut self,
        request_key: [u8; 16],
        intent: OperationIntent,
        issued: Option<IssuedRequestKey>,
        lease_identity: Option<FileIdentity>,
        link: Option<ReversalLink>,
        single_root: bool,
        recent: Option<recent_reversal::RecentSeal>,
        batch: Option<crate::rename_batch_group::Admission<'_>>,
    ) -> Result<CreateResult> {
        self.writable()?;
        validate_intent(&intent)?;
        if batch.is_some()
            && (issued.is_none() || lease_identity.is_none() || link.is_some() || recent.is_some())
        {
            return Err(Error::InvalidIntent);
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<i64> = transaction
            .query_row(
                "SELECT id FROM operations WHERE request_key=?1",
                [request_key.as_slice()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            let record = read_record(&transaction, OperationId(id), self.schema_version)?
                .ok_or(Error::NotFound)?;
            let sequence: Option<i64> = transaction.query_row(
                "SELECT issued_sequence FROM operations WHERE id=?1",
                [id],
                |row| row.get(0),
            )?;
            if record.intent != intent
                || sequence != issued.map(|key| key.sequence)
                || record.reversal_link != link
            {
                return Err(Error::RequestKeyConflict);
            }
            validate_batch_admission(
                &transaction,
                self.schema_version,
                &intent,
                batch.as_ref(),
                Some(record.id),
            )?;
            rustix::fs::fsync(&self._directory)
                .map_err(|error| Error::NamespaceSyncUnverified(error.into()))?;
            return Ok(CreateResult::Known(record));
        }
        if let Some(archived) = retention::read_archived(&transaction, request_key)? {
            if issued.is_some() {
                return Err(Error::RequestKeyConflict);
            }
            return Ok(CreateResult::Archived(archived));
        }
        if let Some(key) = issued {
            retention::validate_issued(&transaction, key)?;
        } else {
            retention::reject_issued_as_legacy(&transaction, request_key)?;
            let legacy: i64 = transaction.query_row("SELECT (SELECT count(*) FROM archived_legacy)+(SELECT count(*) FROM operations WHERE issued_sequence IS NULL)",[],|row| row.get(0))?;
            if legacy >= MAX_OPERATIONS as i64 {
                return Err(Error::Capacity);
            }
        }
        let count: i64 =
            transaction.query_row("SELECT count(*) FROM operations", [], |row| row.get(0))?;
        let reserved = if self.schema_version >= 22 {
            transaction.query_row("SELECT coalesce(sum(members-(SELECT count(*) FROM rename_batch_members m WHERE m.root_id=r.root_id AND operation_id IS NOT NULL)),0) FROM rename_batch_roots r JOIN operations o ON o.id=r.root_id WHERE o.state NOT IN(4,5,6)",[],|r|r.get::<_,i64>(0))?
        } else {
            0
        };
        let extra = match &batch {
            Some(crate::rename_batch_group::Admission::Root(members))
            | Some(crate::rename_batch_group::Admission::InverseRoot { members, .. }) => {
                members.len() as i64
            }
            Some(crate::rename_batch_group::Admission::Member { .. }) => -1,
            None => 0,
        };
        if count + reserved + extra >= MAX_OPERATIONS as i64 {
            return Err(Error::Capacity);
        }
        validate_batch_admission(
            &transaction,
            self.schema_version,
            &intent,
            batch.as_ref(),
            None,
        )?;
        if let Some(seal) = &recent {
            recent_reversal::validate_admission(
                &transaction,
                self.schema_version,
                &intent,
                link,
                seal,
            )?;
        }
        if let Some(link) = link {
            if lease_identity.is_none() {
                return Err(Error::InvalidIntent);
            }
            reversal::validate_new_link(&transaction, self.schema_version, &intent, link)?;
        }
        let destination_path = intent
            .destination
            .as_ref()
            .map(|target| target.directory.path.as_os_str().as_bytes());
        let destination_identity = intent
            .destination
            .as_ref()
            .map(|target| encode_identity(target.directory.identity));
        let destination_name = intent
            .destination
            .as_ref()
            .and_then(|target| target.name.as_ref())
            .map(|name| name.as_bytes());
        let (base_kind, kind_variant) = intent.kind.stored();
        let lease_identity = lease_identity.map(encode_identity);
        transaction.execute(
            "INSERT INTO operations(request_key,kind,state,revision,effect,cancellation,detail,
             destination_path,destination_identity,destination_name,created_at,updated_at,issued_sequence,kind_variant,lease_identity)
             VALUES (?1,?2,0,0,0,NULL,'',?3,?4,?5,unixepoch(),unixepoch(),?6,?7,?8)",
            params![
                request_key.as_slice(),
                base_kind,
                destination_path,
                destination_identity
                    .as_ref()
                    .map(|identity| identity.as_slice()),
                destination_name,
                issued.map(|key| key.sequence),
                kind_variant,
                lease_identity.as_ref().map(|identity| identity.as_slice())
            ],
        )?;
        let id = OperationId(transaction.last_insert_rowid());
        if self.schema_version >= 20 {
            transaction.execute("INSERT INTO recent_reversal_admission(operation_id,single_root,forward_sequence,recent_sequence) SELECT ?1,?2,forward_sequence,?3 FROM recent_reversal_control WHERE singleton=1", params![id.0,single_root,recent.as_ref().map(|seal|seal.sequence)])?;
        }
        if let Some(link) = link {
            transaction.execute(
                "INSERT INTO namespace_reversal_link(operation_id,root_id,previous_id,direction,publication_required)
                 VALUES(?1,?2,?3,?4,1)",
                params![id.0, link.root.0, link.previous.0, link.direction as i64],
            )?;
        }
        for (ordinal, source) in intent.sources.iter().enumerate() {
            transaction.execute(
                "INSERT INTO sources(operation_id,ordinal,path,identity) VALUES (?1,?2,?3,?4)",
                params![
                    id.0,
                    ordinal as i64,
                    source.path.as_os_str().as_bytes(),
                    encode_identity(source.identity).as_slice()
                ],
            )?;
        }
        record_batch_admission(&transaction, self.schema_version, id, batch.as_ref())?;
        transaction.execute(
            "INSERT INTO events VALUES (?1,0,0,0,NULL,'',unixepoch())",
            [id.0],
        )?;
        let record = read_record(&transaction, id, self.schema_version)?.ok_or(Error::NotFound)?;
        transaction.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(CreateResult::Created(record))
    }

    /// Read only historical state. This never opens a recorded filesystem path.
    pub fn get(&self, id: OperationId) -> Result<Option<OperationRecord>> {
        let snapshot = self.connection.unchecked_transaction()?;
        let result = read_record(&snapshot, id, self.schema_version)?;
        snapshot.commit()?;
        Ok(result)
    }

    /// Stable ascending IDs, including ambiguous and terminal operations.
    pub fn list(&self, after: OperationId, limit: usize) -> Result<Vec<OperationRecord>> {
        self.list_matching(after, limit, false)
    }

    /// Persisted nonterminal states, without marking them recovered or retryable.
    pub fn recovery_candidates(
        &self,
        after: OperationId,
        limit: usize,
    ) -> Result<Vec<OperationRecord>> {
        self.list_matching(after, limit, true)
    }

    fn list_matching(
        &self,
        after: OperationId,
        limit: usize,
        recoverable: bool,
    ) -> Result<Vec<OperationRecord>> {
        if after.0 < 0 || !(1..=MAX_PAGE).contains(&limit) {
            return Err(Error::InvalidPage);
        }
        let snapshot = self.connection.unchecked_transaction()?;
        let sql = format!(
            "SELECT id FROM operations WHERE id>?1 AND (?2=0 OR NOT {RETAINABLE_TERMINAL}) ORDER BY id LIMIT ?3"
        );
        let mut statement = snapshot.prepare(&sql)?;
        let ids = statement
            .query_map(params![after.0, recoverable, limit as i64], |row| {
                row.get::<_, i64>(0)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let result = ids
            .into_iter()
            .map(|id| {
                read_record(&snapshot, OperationId(id), self.schema_version)?.ok_or(Error::NotFound)
            })
            .collect::<Result<Vec<_>>>()?;
        drop(statement);
        snapshot.commit()?;
        Ok(result)
    }

    /// Commit state before performing the corresponding external filesystem step.
    /// Entering Committing requires Uncertain, and completion requires the
    /// executor's explicit Confirmed claim. A failed SQLite commit is not proof
    /// that either the database change or the filesystem change is absent.
    pub fn transition(
        &mut self,
        id: OperationId,
        expected_revision: u32,
        change: Transition,
    ) -> Result<TransitionResult> {
        self.transition_internal(id, expected_revision, change, TransitionEvidence::default())
    }

    fn transition_internal(
        &mut self,
        id: OperationId,
        expected_revision: u32,
        change: Transition,
        evidence: TransitionEvidence<'_>,
    ) -> Result<TransitionResult> {
        let TransitionEvidence {
            staged,
            copy_outcome,
            approved,
            observation,
            output,
            recovery,
            reversal,
        } = evidence;
        self.writable()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&transaction, id, self.schema_version)?.ok_or(Error::NotFound)?;
        if approved.is_some_and(|expected| expected != &current)
            || (current.restaging.is_some()
                && current.intent.kind == OperationKind::Copy
                && (staged.is_some() || copy_outcome || change.state.is_terminal())
                && approved.is_none())
        {
            return Err(Error::StaleRevision);
        }
        if current.revision != expected_revision {
            if expected_revision.checked_add(1) == Some(current.revision)
                && current.state == change.state
                && current.effect == change.effect
                && current.cancellation == change.cancellation
                && current.detail == change.detail
            {
                rustix::fs::fsync(&self._directory)
                    .map_err(|error| Error::NamespaceSyncUnverified(error.into()))?;
                verify_evidence_retry(&transaction, id, staged, observation)?;
                if output.is_some() && current.namespace_output.as_ref() != output {
                    return Err(Error::InvalidTransition);
                }
                if recovery.is_some() && current.recovery_resolution != recovery {
                    return Err(Error::InvalidTransition);
                }
                if reversal.is_some() && current.reversal_evidence != reversal {
                    return Err(Error::InvalidTransition);
                }
                return Ok(TransitionResult::Known(current));
            }
            return Err(Error::StaleRevision);
        }
        validate_transition(&current, &change)?;
        crate::rename_batch_member::validate_terminal(
            &transaction,
            self.schema_version,
            &current,
            &change,
            output,
            reversal,
        )?;
        if (current.reversal_synced.is_some()
            || current
                .copy_sync
                .is_some_and(|receipt| receipt.observation.is_some())
            || current
                .move_regular
                .is_some_and(|receipt| receipt.destination.is_some())
            || current
                .move_symlink
                .as_ref()
                .is_some_and(|link| link.destination.is_some())
            || current.tree_copy.as_ref().is_some_and(|tree| tree.synced))
            && !matches!(
                (change.state, change.effect),
                (OperationState::Completed, EffectState::Confirmed)
                    | (OperationState::NeedsRecovery, EffectState::Uncertain)
            )
        {
            return Err(Error::InvalidTransition);
        }
        if let Some(receipt) = current.move_regular
            && change.state == OperationState::Completed
            && recovery != Some(RecoveryResolution::SourceRestored)
            && (!receipt.source_retired
                || current.mutation_progress.move_destination_synced.as_ref() != output)
        {
            return Err(Error::InvalidTransition);
        }
        if let Some(link) = &current.move_symlink
            && change.state == OperationState::Completed
            && recovery != Some(RecoveryResolution::SourceRestored)
            && (!link.source_retired
                || current.mutation_progress.move_destination_synced.as_ref() != output)
        {
            return Err(Error::InvalidTransition);
        }
        if let Some(tree) = &current.tree_copy
            && change.state == OperationState::Completed
            && (!tree.synced
                || (recovery != Some(RecoveryResolution::SourceRestored)
                    && (current.mutation_progress.publication_candidate.as_ref() != output
                        || current.move_tree.is_some_and(|proof| !proof.source_retired))))
        {
            return Err(Error::InvalidTransition);
        }
        if let Some(resolution) = recovery {
            let valid = match resolution {
                RecoveryResolution::ClosedUnpublished => {
                    change.state == OperationState::Cancelled
                        && current.copy_staging.is_none()
                        && current.tree_copy.is_none()
                        && current.move_symlink.is_none()
                        && if current.reversal_checkpoint_required
                            && current.reversal_link.is_some()
                        {
                            repair::unpublished_reversal_context(
                                &transaction,
                                self.schema_version,
                                &current,
                            )?
                            .is_some()
                        } else if crate::repair::unpublished_batch_member_context(
                            &transaction,
                            self.schema_version,
                            &current,
                        )?
                        .is_some()
                        {
                            true
                        } else {
                            matches!(
                                current.state,
                                OperationState::Created
                                    | OperationState::Prepared
                                    | OperationState::Running
                            )
                        }
                }
                RecoveryResolution::SourceRestored => {
                    current.intent.kind == OperationKind::Move
                        && current.state == OperationState::NeedsRecovery
                        && current
                            .mutation_progress
                            .move_hold_binding
                            .is_some_and(|hold| !hold.deletion_started)
                        && change.state == OperationState::Completed
                }
            };
            if current.lease_identity.is_none() || current.recovery_resolution.is_some() || !valid {
                return Err(Error::InvalidTransition);
            }
        }
        if current.revision as usize + 1 >= MAX_HISTORY {
            return Err(Error::HistoryLimit);
        }
        let revision = current.revision + 1;
        persist_copy_evidence(
            &transaction,
            &current,
            &change,
            revision,
            staged,
            observation,
        )?;
        if let Some(output) = output {
            if current.intent.kind == OperationKind::Copy
                || change.effect == EffectState::NoChange
                || !matches!(
                    change.state,
                    OperationState::Completed | OperationState::NeedsRecovery
                )
            {
                return Err(Error::InvalidTransition);
            }
            validate_namespace_output(&current.intent, output)?;
            let checkpoint = current
                .mutation_progress
                .move_destination_synced
                .as_ref()
                .or(current.mutation_progress.publication_candidate.as_ref());
            if checkpoint.is_some_and(|checkpoint| checkpoint != output) {
                return Err(Error::InvalidTransition);
            }
            transaction.execute(
                "INSERT INTO namespace_output(operation_id,name,identity) VALUES (?1,?2,?3)",
                params![
                    id.0,
                    output.name.as_bytes(),
                    encode_identity(output.identity).as_slice()
                ],
            )?;
        }
        if let Some(proof) = reversal {
            if change.state != OperationState::Completed
                || change.effect != EffectState::Confirmed
                || (current.reversal_checkpoint_required && current.reversal_synced != Some(proof))
            {
                return Err(Error::InvalidTransition);
            }
            reversal::validate_proof(&current, &proof, output)?;
            if !current.reversal_checkpoint_required {
                transaction.execute(
                    "INSERT INTO namespace_reversal_proof(operation_id,original_parent,observation)
                     VALUES(?1,?2,?3)",
                    params![
                        id.0,
                        encode_identity(proof.original_parent).as_slice(),
                        reversal::encode_namespace_observation(proof.output).as_slice()
                    ],
                )?;
            }
        } else if current.reversal_link.is_some() && change.state == OperationState::Completed {
            return Err(Error::InvalidTransition);
        }
        transaction.execute(
            "UPDATE operations SET state=?2,revision=?3,effect=?4,cancellation=?5,detail=?6,
             recovery_resolution=coalesce(?8,recovery_resolution),
             updated_at=unixepoch() WHERE id=?1 AND revision=?7",
            params![
                id.0,
                change.state as i64,
                revision,
                change.effect as i64,
                change.cancellation.map(|origin| origin as i64),
                change.detail,
                expected_revision,
                recovery.map(|resolution| resolution as i64),
            ],
        )?;
        transaction.execute(
            "INSERT INTO events VALUES (?1,?2,?3,?4,?5,?6,unixepoch())",
            params![
                id.0,
                revision,
                change.state as i64,
                change.effect as i64,
                change.cancellation.map(|origin| origin as i64),
                change.detail
            ],
        )?;
        let record = read_record(&transaction, id, self.schema_version)?.ok_or(Error::NotFound)?;
        transaction.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(TransitionResult::Applied(record))
    }

    pub fn history(&self, id: OperationId) -> Result<Vec<HistoryEntry>> {
        let snapshot = self.connection.unchecked_transaction()?;
        if read_record(&snapshot, id, self.schema_version)?.is_none() {
            return Err(Error::NotFound);
        }
        let result = read_history(&snapshot, id)?;
        snapshot.commit()?;
        Ok(result)
    }

    pub fn enter_copy_publication(
        &mut self,
        id: OperationId,
        revision: u32,
        staged: FileIdentity,
    ) -> Result<TransitionResult> {
        self.transition_internal(
            id,
            revision,
            Transition {
                state: OperationState::Committing,
                effect: EffectState::Uncertain,
                cancellation: None,
                detail: String::new(),
            },
            TransitionEvidence {
                staged: Some(staged),
                ..TransitionEvidence::default()
            },
        )
    }

    pub(crate) fn enter_copy_publication_record(
        &mut self,
        record: &OperationRecord,
        staged: FileIdentity,
    ) -> Result<TransitionResult> {
        if record.restaging.is_none() {
            return self.enter_copy_publication(record.id, record.revision, staged);
        }
        if record.state == OperationState::Running {
            return self.transition_internal(
                record.id,
                record.revision,
                Transition {
                    state: OperationState::Committing,
                    effect: EffectState::Uncertain,
                    cancellation: None,
                    detail: String::new(),
                },
                TransitionEvidence {
                    staged: Some(staged),
                    approved: Some(record),
                    ..Default::default()
                },
            );
        }
        self.enter_restaged_copy_publication(record, staged)?
            .ok_or(Error::InvalidTransition)
    }

    pub(crate) fn transition_record(
        &mut self,
        record: &OperationRecord,
        change: Transition,
    ) -> Result<TransitionResult> {
        if record.restaging.is_none() {
            return self.transition(record.id, record.revision, change);
        }
        self.transition_internal(
            record.id,
            record.revision,
            change,
            TransitionEvidence {
                approved: Some(record),
                ..Default::default()
            },
        )
    }
    pub(crate) fn record_copy_outcome_record(
        &mut self,
        record: &OperationRecord,
        change: Transition,
        observation: Option<CopyObservation>,
    ) -> Result<TransitionResult> {
        if record.restaging.is_none() {
            return self.record_copy_outcome(record.id, record.revision, change, observation);
        }
        self.transition_internal(
            record.id,
            record.revision,
            change,
            TransitionEvidence {
                approved: Some(record),
                copy_outcome: true,
                observation,
                ..Default::default()
            },
        )
    }
    pub fn record_copy_outcome(
        &mut self,
        id: OperationId,
        revision: u32,
        change: Transition,
        observation: Option<CopyObservation>,
    ) -> Result<TransitionResult> {
        self.transition_internal(
            id,
            revision,
            change,
            TransitionEvidence {
                copy_outcome: true,
                observation,
                ..TransitionEvidence::default()
            },
        )
    }

    pub(crate) fn record_namespace_outcome(
        &mut self,
        id: OperationId,
        revision: u32,
        change: Transition,
        output: Option<&NamespaceOutput>,
        reversal: Option<NamespaceReversalEvidence>,
    ) -> Result<TransitionResult> {
        self.transition_internal(
            id,
            revision,
            change,
            TransitionEvidence {
                output,
                reversal,
                ..TransitionEvidence::default()
            },
        )
    }

    pub(crate) fn finish_recovery(
        &mut self,
        id: OperationId,
        revision: u32,
        change: Transition,
        resolution: RecoveryResolution,
    ) -> Result<TransitionResult> {
        self.transition_internal(
            id,
            revision,
            change,
            TransitionEvidence {
                recovery: Some(resolution),
                ..TransitionEvidence::default()
            },
        )
    }

    pub fn read_copy_evidence(&self, id: OperationId) -> Result<Option<CopyPublicationEvidence>> {
        if self.schema_version == 1 {
            return Ok(None);
        }
        read_copy_evidence(&self.connection, id)
    }

    /// One read snapshot across status, history and typed copy evidence.
    pub fn copy_review_state(
        &self,
        id: OperationId,
    ) -> Result<(
        OperationRecord,
        Vec<HistoryEntry>,
        Option<CopyPublicationEvidence>,
    )> {
        let snapshot = self.connection.unchecked_transaction()?;
        let record = read_record(&snapshot, id, self.schema_version)?.ok_or(Error::NotFound)?;
        let history = read_history(&snapshot, id)?;
        let evidence = if self.schema_version == 1 {
            None
        } else {
            read_copy_evidence(&snapshot, id)?
        };
        snapshot.commit()?;
        Ok((record, history, evidence))
    }
}

fn validate_transition(current: &OperationRecord, change: &Transition) -> Result<()> {
    use EffectState::{Confirmed, NoChange, Uncertain};
    use OperationState::{
        Cancelled, Committing, Completed, Failed, NeedsRecovery, Prepared, Running,
    };
    if !current.state.permits(change.state)
        || change.detail.len() > MAX_DETAIL_BYTES
        || (change.state == Committing && change.effect != Uncertain)
        || (change.state == Completed && change.effect != Confirmed)
        || (matches!(change.state, Prepared | Running | Failed | Cancelled)
            && change.effect != NoChange)
        || (change.effect == Confirmed && change.state != Completed)
        || (change.effect == Uncertain && !matches!(change.state, Committing | NeedsRecovery))
        || (change.state == Cancelled && change.cancellation.is_none())
        || (!matches!(change.state, Cancelled | NeedsRecovery) && change.cancellation.is_some())
    {
        return Err(Error::InvalidTransition);
    }
    // Clearing uncertainty requires an explicit recovery or a failed/cancelled
    // commit whose executor independently established that no effect occurred.
    if current.effect == Uncertain
        && change.effect == NoChange
        && current.state != NeedsRecovery
        && !(current.state == Committing && matches!(change.state, Failed | Cancelled))
    {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}

fn validate_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    path.is_absolute()
        && bytes.len() <= 4096
        && !bytes.contains(&0)
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
}

fn validate_intent(intent: &OperationIntent) -> Result<()> {
    use OperationKind::*;
    let creates = matches!(intent.kind, CreateDirectory | CreateFile | CreateSymlink);
    if intent.sources.len() > MAX_SOURCES
        || (intent.sources.is_empty() && !creates)
        || intent
            .sources
            .iter()
            .any(|source| !validate_path(&source.path))
    {
        return Err(Error::InvalidIntent);
    }
    if let Some(target) = &intent.destination {
        if !validate_path(&target.directory.path) {
            return Err(Error::InvalidIntent);
        }
        if target.name.as_ref().is_some_and(|name| !valid_leaf(name)) {
            return Err(Error::InvalidIntent);
        }
    }
    if matches!(
        intent.kind,
        Copy | Move
            | Restore
            | Rename
            | CreateDirectory
            | CreateFile
            | CreateSymlink
            | CompressArchive
            | ExtractArchive
            | CopyTree
            | CopySymlink
            | Duplicate
            | CopyWithRecord
            | BatchRename
    ) && intent.destination.is_none()
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

fn valid_leaf(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 255
        && !bytes.contains(&0)
        && !bytes.contains(&b'/')
        && !matches!(bytes, b"." | b"..")
}

fn validate_namespace_output(intent: &OperationIntent, output: &NamespaceOutput) -> Result<()> {
    let target = intent.destination.as_ref().ok_or(Error::InvalidIntent)?;
    if !valid_leaf(&output.name)
        || output.identity.device != target.directory.identity.device
        || target
            .name
            .as_ref()
            .is_some_and(|name| name != &output.name)
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

fn value<T: Copy>(raw: i64, variants: &[T]) -> rusqlite::Result<T> {
    variants
        .get(raw as usize)
        .copied()
        .ok_or(rusqlite::Error::InvalidQuery)
}

fn state(raw: i64) -> rusqlite::Result<OperationState> {
    use OperationState::*;
    value(
        raw,
        &[
            Created,
            Prepared,
            Running,
            Committing,
            Completed,
            Failed,
            Cancelled,
            NeedsRecovery,
        ],
    )
}

fn effect(raw: i64) -> rusqlite::Result<EffectState> {
    value(
        raw,
        &[
            EffectState::NoChange,
            EffectState::Uncertain,
            EffectState::Confirmed,
        ],
    )
}

fn cancellation(raw: Option<i64>) -> rusqlite::Result<Option<CancellationOrigin>> {
    raw.map(|value_| {
        value(
            value_,
            &[CancellationOrigin::User, CancellationOrigin::System],
        )
    })
    .transpose()
}

fn encode_identity(identity: FileIdentity) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&identity.device.to_le_bytes());
    bytes[8..].copy_from_slice(&identity.inode.to_le_bytes());
    bytes
}

fn decode_identity(bytes: &[u8]) -> rusqlite::Result<FileIdentity> {
    let encoded: &[u8; 16] = bytes
        .try_into()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(FileIdentity {
        device: u64::from_le_bytes(encoded[..8].try_into().unwrap()),
        inode: u64::from_le_bytes(encoded[8..].try_into().unwrap()),
    })
}

fn read_record(
    connection: &Connection,
    id: OperationId,
    version: i64,
) -> Result<Option<OperationRecord>> {
    let (kind, output, join) = if version >= 3 {
        (
            if version >= 22 {
                "CASE WHEN EXISTS(SELECT 1 FROM rename_batch_roots WHERE root_id=operations.id) THEN 16 ELSE coalesce(kind_variant,kind) END"
            } else {
                "coalesce(kind_variant,kind)"
            },
            "namespace_output.name,namespace_output.identity",
            "LEFT JOIN namespace_output ON namespace_output.operation_id=operations.id",
        )
    } else {
        ("kind", "NULL,NULL", "")
    };
    let sql = format!(
        "SELECT id,request_key,{kind},{RECORD_COLUMNS},{output},{recovery}
        FROM operations {join} WHERE operations.id=?1",
        recovery = if version >= 5 {
            "lease_identity,recovery_resolution"
        } else {
            "NULL,NULL"
        }
    );
    let record = connection
        .query_row(&sql, [id.0], |row| {
            let destination_path: Option<Vec<u8>> = row.get(8)?;
            let destination_identity: Option<Vec<u8>> = row.get(9)?;
            let destination = match (destination_path, destination_identity) {
                (Some(path), Some(identity)) => Some(Destination {
                    directory: FileReference {
                        path: PathBuf::from(OsString::from_vec(path)),
                        identity: decode_identity(&identity)?,
                    },
                    name: row.get::<_, Option<Vec<u8>>>(10)?.map(OsString::from_vec),
                }),
                (None, None) => None,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            let output_name = row.get::<_, Option<Vec<u8>>>(13)?;
            let output_identity = row.get::<_, Option<Vec<u8>>>(14)?;
            let namespace_output = match (output_name, output_identity) {
                (Some(name), Some(identity)) => Some(NamespaceOutput {
                    name: OsString::from_vec(name),
                    identity: decode_identity(&identity)?,
                }),
                (None, None) => None,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(OperationRecord {
                id: OperationId(row.get(0)?),
                request_key: row
                    .get::<_, Vec<u8>>(1)?
                    .try_into()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                intent: OperationIntent {
                    kind: value(row.get(2)?, &OperationKind::ALL)?,
                    sources: Vec::new(),
                    destination,
                },
                state: state(row.get(3)?)?,
                revision: row.get(4)?,
                effect: effect(row.get(5)?)?,
                cancellation: cancellation(row.get(6)?)?,
                detail: row.get(7)?,
                namespace_output,
                mutation_progress: MutationProgress::default(),
                copy_staging: None,
                copy_sync: None,
                move_regular: None,
                move_symlink: None,
                regular_retirement: None,
                move_tree: None,
                tree_retirement: None,
                restaging: None,
                held_restaging: None,
                tree_copy: None,
                lease_identity: row
                    .get::<_, Option<Vec<u8>>>(15)?
                    .map(|identity| decode_identity(&identity))
                    .transpose()?,
                recovery_resolution: row
                    .get::<_, Option<i64>>(16)?
                    .map(|value_code| {
                        value(
                            value_code,
                            &[
                                RecoveryResolution::ClosedUnpublished,
                                RecoveryResolution::SourceRestored,
                            ],
                        )
                    })
                    .transpose()?,
                reversal_evidence: None,
                reversal_link: None,
                reversal_checkpoint_required: false,
                reversal_synced: None,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
            })
        })
        .optional()?;
    let Some(mut record) = record else {
        return Ok(None);
    };
    let mut sources = connection.prepare(
        "SELECT path,identity FROM sources WHERE operation_id=?1 ORDER BY ordinal LIMIT 128",
    )?;
    record.intent.sources = sources
        .query_map([id.0], |row| {
            Ok(FileReference {
                path: PathBuf::from(OsString::from_vec(row.get(0)?)),
                identity: decode_identity(&row.get::<_, Vec<u8>>(1)?)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    validate_intent(&record.intent)?;
    if version >= 4 {
        record.mutation_progress = checkpoint::read_progress(connection, &record, version)?;
    }
    if version >= 6 {
        reversal::read_reversal(connection, &mut record, version)?;
    }
    if (version >= 8 && record.intent.kind == OperationKind::Copy)
        || (version >= 10 && record.intent.kind == OperationKind::Move)
    {
        record.copy_staging = copy_staging::read(connection, &record)?;
    }
    if version >= 9 && record.intent.kind == OperationKind::Copy && record.copy_staging.is_some() {
        record.copy_sync = copy_sync::read(connection, &record)?;
    }
    if version >= 10 && record.intent.kind == OperationKind::Move && record.copy_staging.is_some() {
        record.move_regular = Some(move_regular::read(connection, &record)?);
    }
    if version >= 15 && record.move_regular.is_some() {
        record.regular_retirement = move_regular_retirement::read(connection, &record)?;
    }
    if (version >= 11 && record.intent.kind == OperationKind::CopyTree)
        || (version >= 13 && record.intent.kind == OperationKind::Move)
    {
        record.tree_copy = tree_copy::read(connection, &record, version)?;
    }
    if version >= 13 && record.intent.kind == OperationKind::Move && record.tree_copy.is_some() {
        record.move_tree = Some(move_tree::read(connection, &record)?);
    }
    if version >= 14 {
        record.tree_retirement = move_tree_retirement::read(connection, &record, version)?;
    }
    if version >= 16 && record.intent.kind == OperationKind::Move {
        record.move_symlink = move_symlink::read(connection, &record)?;
    }
    if version >= 18 {
        record.restaging = stage_replace::read(connection, &record)?;
    }
    if version >= 19 {
        record.held_restaging = held_restage::read(connection, &record)?;
    }
    if let Some(output) = &record.namespace_output {
        validate_namespace_output(&record.intent, output)?;
    }
    Ok(Some(record))
}

#[cfg(test)]
mod tests;

fn sync_namespace(directory: &OwnedFd) -> Result<()> {
    rustix::fs::fsync(directory).map_err(|error| Error::NamespaceSyncUnverified(error.into()))
}

fn read_history(connection: &Connection, id: OperationId) -> Result<Vec<HistoryEntry>> {
    let mut statement=connection.prepare("SELECT revision,state,effect,cancellation,detail,recorded_at FROM events WHERE operation_id=?1 ORDER BY revision LIMIT 64")?;
    let entries = statement
        .query_map([id.0], |row| {
            Ok(HistoryEntry {
                revision: row.get(0)?,
                state: state(row.get(1)?)?,
                effect: effect(row.get(2)?)?,
                cancellation: cancellation(row.get(3)?)?,
                detail: row.get(4)?,
                recorded_at: row.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(entries)
}

fn read_copy_evidence(
    connection: &Connection,
    id: OperationId,
) -> Result<Option<CopyPublicationEvidence>> {
    Ok(connection.query_row("SELECT staged_identity,observation,gate_revision FROM copy_publication WHERE operation_id=?1",[id.0],|row| {
        let staged=decode_identity(&row.get::<_,Vec<u8>>(0)?)?;
        let observation=row.get::<_,Option<Vec<u8>>>(1)?.map(|bytes|decode_observation(&bytes)).transpose()?;
        Ok(CopyPublicationEvidence {staged_identity:staged,observation,gate_revision:row.get(2)?})
    }).optional()?)
}

fn verify_evidence_retry(
    connection: &Connection,
    id: OperationId,
    staged: Option<FileIdentity>,
    observation: Option<CopyObservation>,
) -> Result<()> {
    if staged.is_none() && observation.is_none() {
        return Ok(());
    }
    let evidence = read_copy_evidence(connection, id)?.ok_or(Error::InvalidTransition)?;
    if staged.is_some_and(|identity| identity != evidence.staged_identity)
        || observation.is_some_and(|value| Some(value) != evidence.observation)
    {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}

fn persist_copy_evidence(
    connection: &Connection,
    current: &OperationRecord,
    change: &Transition,
    revision: u32,
    staged: Option<FileIdentity>,
    observation: Option<CopyObservation>,
) -> Result<()> {
    let evidence = read_copy_evidence(connection, current.id)?;
    if let Some(staged) = staged {
        if current.intent.kind != OperationKind::Copy
            || change.state != OperationState::Committing
            || current.state != OperationState::Running
            || evidence.is_some()
            || observation.is_some()
            || current.copy_staging.as_ref().is_some_and(|progress| {
                progress.stage.payload_identity != staged
                    || progress.stage.synced_bytes != progress.stage.source.metadata.size
            })
        {
            return Err(Error::InvalidTransition);
        }
        connection.execute(
            "INSERT INTO copy_publication VALUES(?1,?2,?3,NULL)",
            params![current.id.0, revision, encode_identity(staged).as_slice()],
        )?;
        if let Some(stage) = &current.copy_staging {
            copy_sync::arm(connection, current.id, revision, stage.generation)?;
        }
    }
    if let Some(observation) = observation {
        let evidence = evidence.ok_or(Error::InvalidTransition)?;
        if current.intent.kind != OperationKind::Copy
            || change.state != OperationState::Completed
            || observation.file != evidence.staged_identity
            || observation.mtime_nanos >= 1_000_000_000
            || observation.ctime_nanos >= 1_000_000_000
            || current.copy_sync.is_some_and(|receipt| {
                receipt.observation.map(|witness| witness.metadata) != Some(observation)
            })
            || evidence
                .observation
                .is_some_and(|existing| existing != observation)
        {
            return Err(Error::InvalidTransition);
        }
        connection.execute(
            "UPDATE copy_publication SET observation=?2 WHERE operation_id=?1",
            params![current.id.0, encode_observation(observation).as_slice()],
        )?;
    } else if evidence.is_some() && change.state == OperationState::Completed {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}

fn encode_observation(observation: CopyObservation) -> [u8; 56] {
    let mut bytes = [0; 56];
    bytes[..16].copy_from_slice(&encode_identity(observation.file));
    for (slot, value) in bytes[16..].as_chunks_mut::<8>().0.iter_mut().zip([
        observation.size,
        observation.mtime_seconds as u64,
        u64::from(observation.mtime_nanos),
        observation.ctime_seconds as u64,
        u64::from(observation.ctime_nanos),
    ]) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn decode_observation(bytes: &[u8]) -> rusqlite::Result<CopyObservation> {
    if bytes.len() != 56 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let values = bytes[16..]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|slot| u64::from_le_bytes(*slot))
        .collect::<Vec<_>>();
    let observation = CopyObservation {
        file: decode_identity(&bytes[..16])?,
        size: values[0],
        mtime_seconds: values[1] as i64,
        mtime_nanos: u32::try_from(values[2]).map_err(|_| rusqlite::Error::InvalidQuery)?,
        ctime_seconds: values[3] as i64,
        ctime_nanos: u32::try_from(values[4]).map_err(|_| rusqlite::Error::InvalidQuery)?,
    };
    if observation.mtime_nanos >= 1_000_000_000 || observation.ctime_nanos >= 1_000_000_000 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(observation)
}

#[cfg(test)]
mod move_tree_retirement_acceptance;

#[cfg(test)]
mod move_regular_unlink_acceptance;

#[cfg(test)]
mod move_symlink_acceptance;

#[cfg(test)]
mod hardlink_transfer_acceptance;

#[cfg(test)]
mod published_stage_loss_acceptance;

#[cfg(test)]
mod restaging_acceptance;

#[cfg(test)]
mod held_republish_acceptance;

fn validate_batch_admission(
    db: &Connection,
    version: i64,
    intent: &OperationIntent,
    admission: Option<&rename_batch_group::Admission<'_>>,
    existing: Option<OperationId>,
) -> Result<()> {
    use rename_batch_group::Admission;
    if version < 22 {
        return if admission.is_none() {
            Ok(())
        } else {
            Err(Error::UnsupportedSchema)
        };
    }
    if matches!(admission, Some(Admission::InverseRoot { .. })) && version < 24 {
        return Err(Error::UnsupportedSchema);
    }
    if let Some(id) = existing {
        if version >= 24 {
            let inverse:Option<(i64,i64,i64)>=db.query_row("SELECT original_root,generation,direction FROM rename_batch_inverse_roots WHERE attempt_id=?1",[id.0],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            match (admission, inverse) {
                (Some(Admission::InverseRoot { plan, origins, .. }), Some(binding))
                    if binding
                        == (
                            plan.root_id().0,
                            i64::from(plan.generation()),
                            plan.direction() as i64,
                        ) =>
                {
                    let saved=db.prepare("SELECT original_ordinal FROM rename_batch_inverse_slots WHERE attempt_id=?1 ORDER BY ordinal")?.query_map([id.0],|r|r.get::<_,i64>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
                    if saved != origins.iter().map(|v| *v as i64).collect::<Vec<_>>() {
                        return Err(Error::RequestKeyConflict);
                    }
                }
                (Some(Admission::InverseRoot { .. }), _) | (_, Some(_)) => {
                    return Err(Error::RequestKeyConflict);
                }
                _ => {}
            }
        }
        let root: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM rename_batch_roots WHERE root_id=?1)",
            [id.0],
            |r| r.get(0),
        )?;
        let member: Option<(i64, i64)> = db
            .query_row(
                "SELECT root_id,ordinal FROM rename_batch_members WHERE operation_id=?1",
                [id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match admission {
            Some(Admission::Root(members) | Admission::InverseRoot { members, .. }) if root => {
                let mut statement=db.prepare("SELECT target,dependency FROM rename_batch_members WHERE root_id=?1 ORDER BY ordinal")?;
                let rows = statement
                    .query_map([id.0], |r| {
                        Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Option<i64>>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if rows.len() != members.len()
                    || members
                        .iter()
                        .zip(&intent.sources)
                        .any(|(m, s)| m.source != *s)
                    || rows.iter().zip(*members).any(|((name, dep), m)| {
                        name != m.target.as_bytes() || *dep != m.dependency.map(|x| x as i64)
                    })
                {
                    return Err(Error::RequestKeyConflict);
                }
            }
            Some(Admission::Member { root, ordinal })
                if member == Some((root.0, *ordinal as i64)) => {}
            None if !root && member.is_none() => {}
            _ => return Err(Error::RequestKeyConflict),
        }
        return Ok(());
    }
    match admission {
        None => {
            if intent.kind == OperationKind::BatchRename {
                Err(Error::InvalidIntent)
            } else {
                Ok(())
            }
        }
        Some(Admission::Root(members) | Admission::InverseRoot { members, .. }) => {
            if let Some(Admission::InverseRoot {
                members,
                plan,
                origins,
            }) = admission
            {
                if origins.len() != members.len() {
                    return Err(Error::InvalidIntent);
                }
                crate::batch_reversal::validate_admission(
                    db, version, intent, members, origins, plan,
                )?;
            }
            let target = intent.destination.as_ref().ok_or(Error::InvalidIntent)?;
            if intent.kind != OperationKind::BatchRename
                || members.is_empty()
                || members.len() != intent.sources.len()
                || target.name.is_some()
            {
                return Err(Error::InvalidIntent);
            }
            let mut sources = std::collections::HashSet::new();
            let mut targets = std::collections::HashSet::new();
            for (ordinal, member) in members.iter().enumerate() {
                if member.source != intent.sources[ordinal]
                    || member.source.path.parent() != Some(target.directory.path.as_path())
                    || !valid_leaf(&member.target)
                    || member.source.path.file_name() == Some(member.target.as_os_str())
                    || !sources.insert(&member.source.path)
                    || !targets.insert(&member.target)
                {
                    return Err(Error::InvalidIntent);
                }
                let dependency = members.iter().position(|other| {
                    other.source.path.file_name() == Some(member.target.as_os_str())
                });
                if dependency != member.dependency || dependency.is_some_and(|dep| dep >= ordinal) {
                    return Err(Error::InvalidIntent);
                }
            }
            Ok(())
        }
        Some(Admission::Member { root, ordinal }) => {
            let parent = read_record(db, *root, version)?.ok_or(Error::NotFound)?;
            if parent.intent.kind != OperationKind::BatchRename
                || parent.state != OperationState::Committing
                || parent.effect != EffectState::Uncertain
                || intent.kind != OperationKind::Rename
                || intent.sources.len() != 1
            {
                return Err(Error::InvalidIntent);
            }
            let (name,dependency,bound):(Vec<u8>,Option<i64>,Option<i64>)=db.query_row("SELECT target,dependency,operation_id FROM rename_batch_members WHERE root_id=?1 AND ordinal=?2",params![root.0,*ordinal as i64],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?.ok_or(Error::InvalidIntent)?;
            let target = intent.destination.as_ref().ok_or(Error::InvalidIntent)?;
            let original = parent
                .intent
                .destination
                .as_ref()
                .ok_or(Error::InvalidIntent)?;
            if bound.is_some()
                || intent.sources.first() != parent.intent.sources.get(*ordinal)
                || target.directory != original.directory
                || target.name.as_ref().map(|x| x.as_bytes()) != Some(name.as_slice())
            {
                return Err(Error::InvalidIntent);
            }
            let invalid:bool=db.query_row(&format!("SELECT EXISTS(SELECT 1 FROM rename_batch_members m JOIN operations o ON o.id=m.operation_id WHERE m.root_id=?1 AND (m.ordinal>=?2 OR NOT {RETAINABLE_TERMINAL}))"),params![root.0,*ordinal as i64],|r|r.get(0))?;
            if invalid {
                return Err(Error::StaleRevision);
            }
            if let Some(dep) = dependency {
                let id: Option<i64> = db.query_row(
                    "SELECT operation_id FROM rename_batch_members WHERE root_id=?1 AND ordinal=?2",
                    params![root.0, dep],
                    |r| r.get(0),
                )?;
                let completed =
                    read_record(db, OperationId(id.ok_or(Error::InvalidIntent)?), version)?
                        .ok_or(Error::NotFound)?;
                if completed.state != OperationState::Completed
                    || completed.effect != EffectState::Confirmed
                    || completed.reversal_evidence.is_none()
                {
                    return Err(Error::InvalidIntent);
                }
            }
            Ok(())
        }
    }
}

fn record_batch_admission(
    db: &Connection,
    version: i64,
    id: OperationId,
    admission: Option<&rename_batch_group::Admission<'_>>,
) -> Result<()> {
    use rename_batch_group::Admission;
    match admission {
        Some(Admission::Root(members) | Admission::InverseRoot { members, .. }) => {
            db.execute(
                "INSERT INTO rename_batch_roots(root_id,members) VALUES(?1,?2)",
                params![id.0, members.len() as i64],
            )?;
            for (ordinal, member) in members.iter().enumerate() {
                db.execute("INSERT INTO rename_batch_members(root_id,ordinal,target,dependency) VALUES(?1,?2,?3,?4)",params![id.0,ordinal as i64,member.target.as_bytes(),member.dependency.map(|x|x as i64)])?;
            }
        }
        Some(Admission::Member { root, ordinal }) => match db.execute(
            "UPDATE rename_batch_members SET operation_id=?1
             WHERE root_id=?2 AND ordinal=?3 AND operation_id IS NULL",
            params![id.0, root.0, *ordinal as i64],
        )? {
            1 => {
                if version >= 23 {
                    db.execute(
                        "INSERT INTO rename_batch_member_protocol(operation_id) VALUES(?1)",
                        [id.0],
                    )?;
                }
            }
            _ => return Err(Error::StaleRevision),
        },
        None => {}
    }
    if let Some(Admission::InverseRoot { plan, origins, .. }) = admission {
        db.execute("INSERT INTO rename_batch_inverse_roots(attempt_id,original_root,generation,direction) VALUES(?1,?2,?3,?4)",params![id.0,plan.root_id().0,i64::from(plan.generation()),plan.direction() as i64])?;
        for (ordinal, original) in origins.iter().enumerate() {
            db.execute("INSERT INTO rename_batch_inverse_slots(attempt_id,ordinal,original_ordinal) VALUES(?1,?2,?3)",params![id.0,ordinal as i64,*original as i64])?;
        }
    }
    Ok(())
}
