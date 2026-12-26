//! One confirmed desktop import, owned outside the preview dialog.
//!
//! Each worker-side eligibility checkpoint requires a new reply from the
//! owner. No cached Boolean, detached callback borrowing GUI state, or
//! blocking wait on the event loop.
use super::{
    DesktopPullError, MAX_SESSION, SelectedDesktopOffer, SelectedPullResult,
    run_desktop_selected_pull,
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

const CHECK_WAIT: Duration = Duration::from_secs(1);
const CANCEL_POLL: Duration = Duration::from_millis(25);

/// The outcome belongs to the original selection even if cancellation was
/// requested after its publication gate. Worker loss is deliberately not
/// proof of non-publication, nor permission to retry.
#[derive(Debug)]
pub enum DesktopPullCompletion {
    Finished(Result<SelectedPullResult, DesktopPullError>),
    WorkerLost,
}

struct PermitRequest {
    reply: SyncSender<io::Result<()>>,
    expires: Instant,
}

struct Eligibility {
    requests: SyncSender<PermitRequest>,
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
    wait: Duration,
}

impl Eligibility {
    fn live(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    fn check(&self) -> io::Result<()> {
        self.live()?;
        let expires = self.deadline.min(Instant::now() + self.wait);
        let (reply, permission) = mpsc::sync_channel(1);
        // The worker calls checkpoints serially; more than one queued request
        // means the owner didn't service an earlier (expired) request.
        self.requests
            .try_send(PermitRequest { reply, expires })
            .map_err(|_| io::ErrorKind::Interrupted)?;
        loop {
            self.live()?;
            let remaining = expires.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match permission.recv_timeout(remaining.min(CANCEL_POLL)) {
                Ok(result) => {
                    self.live()?;
                    if Instant::now() >= expires {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    return result;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::ErrorKind::Interrupted.into());
                }
            }
        }
    }
}

/// The application's operation owner, not its modal, must retain this job
/// until a terminal outcome has been observed and reported. Dismissal may
/// request cancellation, but must not discard the owner or trigger another
/// import while it is pending. An unexpected disconnection is indeterminate.
#[must_use = "retain the operation until its terminal outcome has been observed"]
pub struct DesktopPullJob {
    selected: Arc<SelectedDesktopOffer>,
    checks: Receiver<PermitRequest>,
    results: Receiver<Result<SelectedPullResult, DesktopPullError>>,
    cancelled: Arc<AtomicBool>,
    completion: Option<DesktopPullCompletion>,
}

impl DesktopPullJob {
    /// Call only after a separately explicit user confirmation of this exact
    /// immutable selection. This starts no synchronous I/O on the caller.
    pub fn start_confirmed(selected: SelectedDesktopOffer) -> io::Result<Self> {
        Self::spawn(selected, CHECK_WAIT, |selection, check| {
            run_desktop_selected_pull(selection, || check.check())
        })
    }

    fn spawn(
        selected: SelectedDesktopOffer,
        wait: Duration,
        run: impl FnOnce(
            &SelectedDesktopOffer,
            &Eligibility,
        ) -> Result<SelectedPullResult, DesktopPullError>
        + Send
        + 'static,
    ) -> io::Result<Self> {
        let selected = Arc::new(selected);
        let worker_selected = selected.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (requests, checks) = mpsc::sync_channel(1);
        let (send, results) = mpsc::sync_channel(1);
        let permit = Eligibility {
            requests,
            cancelled: cancelled.clone(),
            deadline: Instant::now() + MAX_SESSION,
            wait,
        };
        thread::Builder::new()
            .name("notes-ssh-import".into())
            .spawn(move || {
                let result = run(&worker_selected, &permit);
                let _ = send.send(result);
            })?;
        Ok(Self {
            selected,
            checks,
            results,
            cancelled,
            completion: None,
        })
    }

    pub fn selected(&self) -> &SelectedDesktopOffer {
        &self.selected
    }

    pub fn pending(&self) -> bool {
        self.completion.is_none()
    }

    pub fn cancellation_requested(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// A request, not a successful cancellation receipt. In particular, a
    /// publication may already have occurred behind the last permit.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Serve at most one fresh checkpoint without waiting for the worker.
    /// The owner verifies the original live notebook/draft/operation scope,
    /// not a generic cached permission. Keep mutations blocked (or cancel)
    /// while a permit may be in flight. The worker independently rechecks
    /// the original file and replica witnesses under ordered locks.
    ///
    /// Returns true when a check or completion was processed. Completion is
    /// retained (including failed release or uncertain publication).
    pub fn poll(&mut self, verify: impl FnOnce(&SelectedDesktopOffer) -> io::Result<()>) -> bool {
        if self.observe_completion() {
            return true;
        }
        if !self.pending() {
            return false;
        }
        let checked = if let Ok(request) = self.checks.try_recv() {
            let reply = if self.cancellation_requested() {
                Err(io::ErrorKind::Interrupted.into())
            } else if Instant::now() >= request.expires {
                Err(io::ErrorKind::TimedOut.into())
            } else {
                verify(&self.selected)
            };
            // Old requests cannot authorize a later gate: every check has
            // its own one-use reply channel, checked again after receipt.
            let _ = request.reply.try_send(reply);
            true
        } else {
            false
        };
        self.observe_completion() || checked
    }

    fn observe_completion(&mut self) -> bool {
        if !self.pending() {
            return false;
        }
        self.completion = match self.results.try_recv() {
            Ok(result) => Some(DesktopPullCompletion::Finished(result)),
            Err(TryRecvError::Disconnected) => Some(DesktopPullCompletion::WorkerLost),
            Err(TryRecvError::Empty) => None,
        };
        self.completion.is_some()
    }

    pub fn completion(&self) -> Option<&DesktopPullCompletion> {
        self.completion.as_ref()
    }
}

impl Drop for DesktopPullJob {
    fn drop(&mut self) {
        // Fail closed if the owner unexpectedly disappears. This cannot
        // undo an acknowledged publication or prove its absence.
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notes_sync::desktop_preview::PairConfigWitness;
    use crate::notes_sync::{
        LocalRootWitness, ManifestEntry, NewNoteError, NewNoteOutcome, PairPreviewError,
        SelectableNoteOffer, SelectedPullError, Side, open_notebook_root,
    };
    use std::{fs, path::PathBuf};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-pull-job-{}",
                crate::markdown::new_id().unwrap()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn selection(&self) -> SelectedDesktopOffer {
            let root = self.0.join("notebook");
            fs::create_dir(&root).unwrap();
            let pair = self.0.join("pair.json");
            fs::write(&pair, b"invalid pair fixture").unwrap();
            SelectedDesktopOffer {
                pair: PairConfigWitness::read(&pair).unwrap(),
                root_witness: LocalRootWitness::from_file(
                    &open_notebook_root(&root, None).unwrap(),
                )
                .unwrap(),
                root,
                offer: SelectableNoteOffer {
                    path: "明确 研究.md".into(),
                    offered: ManifestEntry {
                        bytes: 4,
                        digest: [7; 32],
                    },
                },
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn finish(
        job: &mut DesktopPullJob,
        mut verify: impl FnMut(&SelectedDesktopOffer) -> io::Result<()>,
    ) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while job.pending() {
            job.poll(&mut verify);
            assert!(Instant::now() < deadline, "worker did not complete");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn real_worker_checks_original_selection_before_pair_parsing() {
        let fixture = Fixture::new();
        let selected = fixture.selection();
        let original = selected.root().to_owned();
        let mut job = DesktopPullJob::start_confirmed(selected).unwrap();
        let mut checks = 0;
        finish(&mut job, |selection| {
            assert_eq!(selection.root(), original);
            assert_eq!(selection.offer().path, "明确 研究.md");
            assert_eq!(selection.offer().offered.digest, [7; 32]);
            checks += 1;
            Ok(())
        });
        assert_eq!(checks, 1);
        assert!(matches!(
            job.completion(),
            Some(DesktopPullCompletion::Finished(Err(
                DesktopPullError::InvalidPair
            )))
        ));
        assert!(fs::read_dir(original).unwrap().next().is_none());
    }

    #[test]
    fn every_gate_needs_fresh_permission_and_denial_is_terminal() {
        let fixture = Fixture::new();
        let mut job = DesktopPullJob::spawn(fixture.selection(), CHECK_WAIT, |_, permit| {
            for _ in 0..3 {
                permit.check().map_err(DesktopPullError::Ineligible)?;
            }
            panic!("third gate must be denied");
        })
        .unwrap();
        let mut count = 0;
        finish(&mut job, |_| {
            count += 1;
            if count == 3 {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(())
            }
        });
        assert_eq!(count, 3);
        assert!(matches!(job.completion(),
            Some(DesktopPullCompletion::Finished(Err(DesktopPullError::Ineligible(error))))
            if error.kind() == io::ErrorKind::PermissionDenied));
        assert!(!job.poll(|_| panic!("completed job must not authorize again")));
    }

    #[test]
    fn unserviced_gate_expires_and_late_poll_cannot_authorize() {
        let fixture = Fixture::new();
        let (started, waiting) = mpsc::sync_channel(1);
        let mut job = DesktopPullJob::spawn(
            fixture.selection(),
            Duration::from_millis(40),
            move |_, permit| {
                started.send(()).unwrap();
                permit.check().map_err(DesktopPullError::Ineligible)?;
                panic!("unserviced gate must expire");
            },
        )
        .unwrap();
        waiting.recv_timeout(Duration::from_secs(1)).unwrap();
        // Observe actual request queued before waiting for its expiry.
        let request = job.checks.recv_timeout(Duration::from_secs(1)).unwrap();
        thread::sleep(
            request.expires.saturating_duration_since(Instant::now()) + Duration::from_millis(20),
        );
        let _ = request.reply.try_send(Ok(()));
        finish(&mut job, |_| panic!("expired gate must not be authorized"));
        assert!(matches!(job.completion(),
            Some(DesktopPullCompletion::Finished(Err(DesktopPullError::Ineligible(error))))
            if error.kind() == io::ErrorKind::TimedOut));
    }

    #[test]
    fn cancellation_while_waiting_never_uses_cached_permission() {
        let fixture = Fixture::new();
        let mut job = DesktopPullJob::spawn(fixture.selection(), CHECK_WAIT, |_, permit| {
            permit.check().map_err(DesktopPullError::Ineligible)?;
            permit.check().map_err(DesktopPullError::Ineligible)?;
            panic!("second gate must be cancelled");
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !job.poll(|_| Ok(())) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        let waiting = job.checks.recv_timeout(Duration::from_secs(1)).unwrap();
        job.cancel();
        // Keep the second reply channel alive but never permit it. The
        // worker must observe cancellation rather than a dropped channel.
        finish(&mut job, |_| {
            panic!("cancelled job must not ask owner to permit")
        });
        drop(waiting);
        assert!(job.cancellation_requested());
        assert!(matches!(job.completion(),
            Some(DesktopPullCompletion::Finished(Err(DesktopPullError::Ineligible(error))))
            if error.kind() == io::ErrorKind::Interrupted));
    }

    #[test]
    fn late_cancellation_preserves_publication_and_release_observation() {
        let fixture = Fixture::new();
        let (publish, observed) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        let mut job = DesktopPullJob::spawn(fixture.selection(), CHECK_WAIT, move |_, permit| {
            permit.check().map_err(DesktopPullError::Ineligible)?;
            // Model publication already committed behind the final gate.
            publish.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(1)).unwrap();
            Ok(SelectedPullResult {
                outcome: NewNoteOutcome::Published,
                release: Err(PairPreviewError::Io(Side::Peer, io::ErrorKind::BrokenPipe)),
            })
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            job.poll(|_| Ok(()));
            if observed.try_recv().is_ok() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        job.cancel();
        assert!(job.pending());
        release.send(()).unwrap();
        finish(&mut job, |_| {
            panic!("publication release needs no new permit")
        });
        assert!(matches!(
            job.completion(),
            Some(DesktopPullCompletion::Finished(Ok(SelectedPullResult {
                outcome: NewNoteOutcome::Published,
                release: Err(PairPreviewError::Io(Side::Peer, io::ErrorKind::BrokenPipe))
            })))
        ));
        assert_eq!(job.selected().offer().path, "明确 研究.md");
    }

    #[test]
    fn uncertain_and_lost_are_not_cancelled_or_retry_receipts() {
        let fixture = Fixture::new();
        let mut job = DesktopPullJob::spawn(fixture.selection(), CHECK_WAIT, |_, permit| {
            permit.check().map_err(DesktopPullError::Ineligible)?;
            Err(DesktopPullError::Transfer(SelectedPullError::Import(
                NewNoteError::PublicationUncertain(io::ErrorKind::Other.into()),
            )))
        })
        .unwrap();
        finish(&mut job, |_| Ok(()));
        job.cancel();
        assert!(matches!(
            job.completion(),
            Some(DesktopPullCompletion::Finished(Err(
                DesktopPullError::Transfer(SelectedPullError::Import(
                    NewNoteError::PublicationUncertain(_)
                ))
            )))
        ));
        let second = Fixture::new();
        let mut lost =
            DesktopPullJob::spawn(second.selection(), CHECK_WAIT, |_, _| panic!("worker lost"))
                .unwrap();
        finish(&mut lost, |_| panic!("lost worker requested permission"));
        assert!(matches!(
            lost.completion(),
            Some(DesktopPullCompletion::WorkerLost)
        ));
    }
}
