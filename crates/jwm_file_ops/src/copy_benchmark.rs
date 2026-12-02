//! Opt-in timing of the ordinary durable copy worker; absent from normal builds.
use crate::{
    CancellationOrigin, LocalCopyJournalPaths, LocalCopyOutcome, LocalCopyRequest,
    OperationService, OperationState, OperationStore,
};
use jwm_file_core::{
    Cancellation, CopyDestination, CopyProgress, CopySource, DirectoryHandle, FileIdentity,
};
use std::{cell::RefCell, fs, io, os::unix::fs::MetadataExt, path::Path, time::Instant};

struct Trace {
    start: Instant,
    staging: Option<u64>,
    finalizing: Option<u64>,
    synced: Option<u64>,
    proof: Option<u64>,
}
thread_local! { static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) }; }
fn ns(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).expect("benchmark duration exceeds u64 nanoseconds")
}
pub(crate) fn synced() {
    TRACE.with_borrow_mut(|trace| {
        if let Some(trace) = trace {
            trace.synced = Some(ns(trace.start));
        }
    });
}
pub(crate) fn proof_finished() {
    TRACE.with_borrow_mut(|trace| {
        if let Some(trace) = trace {
            trace.proof = Some(ns(trace.start));
        }
    });
}
fn progress(value: CopyProgress) {
    TRACE.with_borrow_mut(|trace| {
        if let Some(trace) = trace {
            match value {
                CopyProgress::Staging { .. } if trace.staging.is_none() => {
                    trace.staging = Some(ns(trace.start))
                }
                CopyProgress::Finalizing if trace.finalizing.is_none() => {
                    trace.finalizing = Some(ns(trace.start))
                }
                _ => {}
            }
        }
    });
}
struct Reset;
impl Drop for Reset {
    fn drop(&mut self) {
        TRACE.with_borrow_mut(|trace| *trace = None);
    }
}

/// Half-open consecutive intervals. `finalizing` ends after durable synced-receipt
/// persistence; `proof` ends before core empty-wrapper cleanup and terminal state.
#[derive(Debug)]
pub struct Timing {
    pub bytes: u64,
    pub elapsed_ns: u64,
    pub preparing_ns: u64,
    pub staging_ns: u64,
    pub finalizing_ns: u64,
    pub proof_ns: u64,
    pub closing_ns: u64,
    pub operation_id: i64,
    pub proof_available: bool,
}
impl Timing {
    pub fn json(&self) -> String {
        format!(
            "{{\"bytes\":{},\"elapsed_ns\":{},\"preparing_ns\":{},\"staging_ns\":{},\"finalizing_ns\":{},\"proof_ns\":{},\"closing_ns\":{},\"operation_id\":{},\"proof_available\":{}}}",
            self.bytes,
            self.elapsed_ns,
            self.preparing_ns,
            self.staging_ns,
            self.finalizing_ns,
            self.proof_ns,
            self.closing_ns,
            self.operation_id,
            self.proof_available
        )
    }
}
fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}
/// The caller must supply a fresh private state directory and vacant target name.
/// Setup and post-run journal checks are excluded; the issued-key write is timed.
pub fn run(
    reversible: bool,
    source_file: &Path,
    destination: &Path,
    state: &Path,
) -> io::Result<Timing> {
    let metadata = fs::symlink_metadata(source_file)?;
    if !metadata.is_file() {
        return Err(invalid("source must be a regular file"));
    }
    if fs::read_dir(state)?.next().is_some() {
        return Err(invalid("state directory must be fresh and empty"));
    }
    let name = source_file
        .file_name()
        .ok_or_else(|| invalid("source has no basename"))?;
    let parent = source_file
        .parent()
        .ok_or_else(|| invalid("source has no parent"))?;
    let source = DirectoryHandle::open(parent)?;
    let target = DirectoryHandle::open(destination)?;
    let state_handle = DirectoryHandle::open(state)?;
    let service = OperationService::new(
        OperationStore::open(&state_handle).map_err(|e| invalid(e.to_string()))?,
    );
    let journal_paths = LocalCopyJournalPaths::capture(&source, &target)?;
    let start = Instant::now();
    TRACE.with_borrow_mut(|trace| {
        *trace = Some(Trace {
            start,
            staging: None,
            finalizing: None,
            synced: None,
            proof: None,
        })
    });
    let _reset = Reset;
    let key = service
        .issue_request_key()
        .map_err(|e| invalid(e.to_string()))?;
    let request = LocalCopyRequest {
        request_key: key,
        source: CopySource {
            parent: &source,
            displayed_parent: parent,
            name,
            expected_file: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        },
        destination: CopyDestination {
            displayed_parent: destination,
            name,
        },
        target: &target,
        journal_paths: Some(&journal_paths),
        cancellation_origin: CancellationOrigin::User,
    };
    let cancel = Cancellation::default();
    let outcome = if reversible {
        service.execute_resumable_local_copy_reversible_with_origin(
            request,
            &cancel,
            &progress,
            &|| CancellationOrigin::User,
        )
    } else {
        service.execute_resumable_local_copy_with_origin(request, &cancel, &progress, &|| {
            CancellationOrigin::User
        })
    }
    .map_err(|e| invalid(format!("copy failed: {e:?}")))?;
    let elapsed_ns = ns(start);
    let LocalCopyOutcome::Completed { record, receipt } = outcome else {
        return Err(invalid(format!("copy did not complete: {outcome:?}")));
    };
    let published = fs::symlink_metadata(destination.join(name))?;
    let identity = FileIdentity {
        device: published.dev(),
        inode: published.ino(),
    };
    if record.state != OperationState::Completed
        || receipt.bytes != metadata.len()
        || !published.is_file()
        || identity != receipt.identity
        || !matches!(
            receipt.evidence,
            jwm_file_core::DurableCopyEvidence::Synced(_)
        )
        || record
            .copy_sync
            .and_then(|sync| sync.observation)
            .is_none_or(|observation| observation.metadata.size != metadata.len())
    {
        return Err(invalid(
            "output does not match the completed synced copy receipt",
        ));
    }
    let proof_available = service
        .prepare_reversal(record.id)
        .map_err(|e| invalid(e.to_string()))?
        .is_some_and(|plan| plan.is_regular_copy());
    if proof_available != reversible {
        return Err(invalid("copy proof availability differs from arm"));
    }
    TRACE.with_borrow(|trace| {
        let trace = trace.as_ref().expect("active benchmark trace");
        let finalizing = trace
            .finalizing
            .ok_or_else(|| invalid("missing finalizing boundary"))?;
        let staging = trace.staging.unwrap_or(finalizing);
        let synced = trace
            .synced
            .ok_or_else(|| invalid("missing synced boundary"))?;
        let proof = trace.proof.unwrap_or(synced);
        if !(staging <= finalizing
            && finalizing <= synced
            && synced <= proof
            && proof <= elapsed_ns)
        {
            return Err(invalid("nonmonotonic copy phases"));
        }
        Ok(Timing {
            bytes: metadata.len(),
            elapsed_ns,
            preparing_ns: staging,
            staging_ns: finalizing - staging,
            finalizing_ns: synced - finalizing,
            proof_ns: proof - synced,
            closing_ns: elapsed_ns - proof,
            operation_id: record.id.0,
            proof_available,
        })
    })
}
