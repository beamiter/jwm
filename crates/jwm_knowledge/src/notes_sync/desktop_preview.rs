//! Worker-side, cancellable boundary for a scoped desktop preview.
//! Never call on the event loop. No automatic pairing or note mutation.
use super::{
    LocalRootWitness, MAX_OFFERS_JSON_BYTES, MAX_PREVIEW_SUMMARY_BYTES, PreviewCounts,
    PreviewOffers, PreviewSummaryError, SelectableNoteOffer, SelectedNotePull, SelectedPullError,
    SelectedPullResult, decode_preview_offers, decode_preview_summary, open_notebook_root,
    pair_config::{identity, parse_pair_bytes, ssh_command},
    pull_selected_note, read_replica_identity, verify_identity_pair,
};
use jwm_content_core::FileVersion;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopPreviewError {
    InvalidPath,
    PairChanged,
    ScopeChanged,
    Cancelled,
    Deadline,
    Process,
    Output(PreviewSummaryError),
}

const MAX_SESSION: Duration = Duration::from_secs(30);
const IDLE_POLL: Duration = Duration::from_millis(10);
// A concurrent fork can momentarily inherit a CLOEXEC pipe writer before
// exec closes it. Allow natural EOF to settle, within the original deadline;
// never manufacture EOF by killing a writer and then accept its summary.
const EXIT_EOF_GRACE: Duration = Duration::from_millis(100);

fn absolute_member(path: &Path) -> bool {
    path.is_absolute()
        && path != Path::new("/")
        && path
            .components()
            .skip(1)
            .all(|p| matches!(p, Component::Normal(_)))
}

fn check(deadline: Instant, cancelled: &AtomicBool) -> Result<(), DesktopPreviewError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(DesktopPreviewError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(DesktopPreviewError::Deadline);
    }
    Ok(())
}

/// The CLI and its local helper and SSH client inherit this fresh process
/// group. Keep the leader unreaped until the group's cleanup is complete,
/// even on abnormal exit. A reaped PID could otherwise identify a new group.
struct PreviewChild {
    child: Child,
    group: libc::pid_t,
    owned: bool,
}

impl PreviewChild {
    fn spawn(command: &mut Command) -> Result<Self, DesktopPreviewError> {
        let child = command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| DesktopPreviewError::Process)?;
        Ok(Self {
            group: child.id() as libc::pid_t,
            child,
            owned: true,
        })
    }

    fn exited(&mut self) -> Result<bool, DesktopPreviewError> {
        loop {
            // WNOWAIT observes without reaping. This object is the sole
            // waiter for its Child. ECHILD means ownership cannot be proven.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: info is a writable siginfo_t, group is our own child PID.
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.group as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                // SAFETY: waitid wrote siginfo or left it zero for WNOHANG.
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.raw_os_error() == Some(libc::ECHILD) {
                self.owned = false;
            }
            return Err(DesktopPreviewError::Process);
        }
    }

    fn finish(&mut self) -> Result<bool, DesktopPreviewError> {
        // Check the child has not been reaped before signaling the group.
        self.exited()?;
        // SAFETY: group is positive and uniquely bound to our still-unreaped
        // child. It was created by process_group(0), never inherited.
        let result = unsafe { libc::kill(-self.group, libc::SIGKILL) };
        if result != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Err(DesktopPreviewError::Process);
        }
        let status = self
            .child
            .wait()
            .map_err(|_| DesktopPreviewError::Process)?;
        self.owned = false;
        Ok(status.success())
    }
}

impl Drop for PreviewChild {
    fn drop(&mut self) {
        if self.owned {
            let _ = self.finish();
        }
    }
}

fn collect_command(
    command: &mut Command,
    deadline: Instant,
    cancelled: &AtomicBool,
    limit: usize,
) -> Result<Vec<u8>, DesktopPreviewError> {
    check(deadline, cancelled)?;
    let mut process = PreviewChild::spawn(command)?;
    let mut stdout = process
        .child
        .stdout
        .take()
        .ok_or(DesktopPreviewError::Process)?;
    fcntl_setfl(
        &stdout,
        fcntl_getfl(&stdout).map_err(|_| DesktopPreviewError::Process)? | OFlags::NONBLOCK,
    )
    .map_err(|_| DesktopPreviewError::Process)?;
    let mut bytes = Vec::with_capacity(limit.min(4096));
    let mut buffer = [0; 4096];
    let chunk = &mut buffer[..(limit + 1).min(4096)];
    let mut eof = false;
    loop {
        check(deadline, cancelled)?;
        if !eof {
            match stdout.read(chunk) {
                Ok(0) => eof = true,
                Ok(n) => {
                    if bytes.len() + n > limit {
                        return Err(DesktopPreviewError::Output(PreviewSummaryError::TooLarge));
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return Err(DesktopPreviewError::Process),
            }
        }
        if process.exited()? {
            // EOF is independently mandatory. A descendant retaining stdout
            // after the leader exited must not turn partial output into success.
            if !eof {
                // A final write/exit can race a nonblocking read, and a
                // concurrently forked process may temporarily hold a CLOEXEC
                // writer. Require natural EOF within a short bounded grace.
                let eof_deadline = deadline.min(Instant::now() + EXIT_EOF_GRACE);
                loop {
                    check(deadline, cancelled)?;
                    if Instant::now() >= eof_deadline {
                        return Err(DesktopPreviewError::Process);
                    }
                    match stdout.read(chunk) {
                        Ok(0) => break,
                        Ok(n) if bytes.len() + n <= limit => bytes.extend_from_slice(&chunk[..n]),
                        Ok(_) => {
                            return Err(DesktopPreviewError::Output(PreviewSummaryError::TooLarge));
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(
                                IDLE_POLL
                                    .min(eof_deadline.saturating_duration_since(Instant::now())),
                            );
                        }
                        Err(_) => return Err(DesktopPreviewError::Process),
                    }
                    check(deadline, cancelled)?;
                }
            }
            if !process.finish()? {
                return Err(DesktopPreviewError::Process);
            }
            check(deadline, cancelled)?;
            return Ok(bytes);
        }
        thread::sleep(IDLE_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
fn run_command(
    command: &mut Command,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<PreviewCounts, DesktopPreviewError> {
    let bytes = collect_command(command, deadline, cancelled, MAX_PREVIEW_SUMMARY_BYTES)?;
    decode_preview_summary(&bytes).map_err(DesktopPreviewError::Output)
}

/// Run the installed preview helper using a user-selected pair JSON and
/// the exact caller-owned notebook descriptor, held throughout this call.
/// Invoke in a background worker; callers must discard results for old
/// notebook generations and must not infer permission to transfer any file.
/// The deadline bounds the process observation, not uninterruptible kernel
/// filesystem calls or reaping after SIGKILL.
pub fn run_desktop_preview(
    home: &Path,
    config: &Path,
    root: &Path,
    pinned_root: &File,
    cancelled: &AtomicBool,
) -> Result<PreviewCounts, DesktopPreviewError> {
    scoped_preview(
        home,
        config,
        root,
        pinned_root,
        cancelled,
        Instant::now() + MAX_SESSION,
        PreviewOutput {
            argument: "--summary-json",
            limit: MAX_PREVIEW_SUMMARY_BYTES,
            decode: decode_preview_summary,
            expected_pair: None,
        },
    )
}

/// Read only exact selectable offers. The result does not authorize publication.
pub fn run_desktop_offers(
    home: &Path,
    config: &Path,
    root: &Path,
    pinned_root: &File,
    cancelled: &AtomicBool,
) -> Result<PreviewOffers, DesktopPreviewError> {
    scoped_preview(
        home,
        config,
        root,
        pinned_root,
        cancelled,
        Instant::now() + MAX_SESSION,
        PreviewOutput {
            argument: "--offers-json",
            limit: MAX_OFFERS_JSON_BYTES,
            decode: decode_preview_offers,
            expected_pair: None,
        },
    )
}

/// The pair bytes used by the helper are exactly those admitted by this
/// observation. The path/version witness also rejects same-byte replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairConfigWitness {
    path: PathBuf,
    version: FileVersion,
    digest: String,
}

impl PairConfigWitness {
    fn read(path: &Path) -> Result<Self, DesktopPreviewError> {
        Self::read_bytes(path).map(|(witness, _)| witness)
    }

    fn read_bytes(path: &Path) -> Result<(Self, Vec<u8>), DesktopPreviewError> {
        if !absolute_member(path) {
            return Err(DesktopPreviewError::InvalidPath);
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| DesktopPreviewError::PairChanged)?;
        let before = file
            .metadata()
            .map_err(|_| DesktopPreviewError::PairChanged)?;
        if !before.is_file() || before.len() > 16384 {
            return Err(DesktopPreviewError::PairChanged);
        }
        let version = FileVersion::from(&before);
        let mut bytes = Vec::with_capacity(before.len() as usize);
        (&mut file)
            .take(16385)
            .read_to_end(&mut bytes)
            .map_err(|_| DesktopPreviewError::PairChanged)?;
        let after = file
            .metadata()
            .map_err(|_| DesktopPreviewError::PairChanged)?;
        let named =
            std::fs::symlink_metadata(path).map_err(|_| DesktopPreviewError::PairChanged)?;
        if bytes.len() as u64 != before.len()
            || FileVersion::from(&after) != version
            || FileVersion::from(&named) != version
        {
            return Err(DesktopPreviewError::PairChanged);
        }
        Ok((
            Self {
                path: path.to_owned(),
                version,
                digest: Sha256::digest(&bytes)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
            },
            bytes,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn sha256(&self) -> &str {
        &self.digest
    }

    /// Call in the worker again immediately before a separately authorized
    /// operation. Old displayed results never authorize a new pair.
    pub fn verify(&self) -> Result<(), DesktopPreviewError> {
        if Self::read(&self.path)? != *self {
            return Err(DesktopPreviewError::PairChanged);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct BoundPreviewOffers {
    pair: PairConfigWitness,
    preview: PreviewOffers,
    root: PathBuf,
    root_witness: LocalRootWitness,
}

impl BoundPreviewOffers {
    pub fn pair(&self) -> &PairConfigWitness {
        &self.pair
    }

    pub fn preview(&self) -> &PreviewOffers {
        &self.preview
    }

    /// Select only an actual returned offer. The result keeps the exact
    /// path, size, digest, original root and pair; never use a typed or omitted
    /// path as a selection. The caller still must obtain explicit confirmation.
    pub fn select(&self, index: usize) -> Option<SelectedDesktopOffer> {
        Some(SelectedDesktopOffer {
            pair: self.pair.clone(),
            root: self.root.clone(),
            root_witness: self.root_witness,
            offer: self.preview.offers.get(index)?.clone(),
        })
    }
}

/// Immutable selection carried independently of the preview dialog.
#[derive(Debug, PartialEq, Eq)]
pub struct SelectedDesktopOffer {
    pair: PairConfigWitness,
    root: PathBuf,
    root_witness: LocalRootWitness,
    offer: SelectableNoteOffer,
}

impl SelectedDesktopOffer {
    pub fn offer(&self) -> &SelectableNoteOffer {
        &self.offer
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn pair(&self) -> &PairConfigWitness {
        &self.pair
    }
}

#[derive(Debug)]
pub enum DesktopPullError {
    PairChanged,
    ScopeChanged,
    Ineligible(io::Error),
    InvalidPair,
    Process,
    Transfer(SelectedPullError),
}

mod pull_job;
pub use pull_job::{DesktopPullCompletion, DesktopPullJob};

/// Background worker for one explicitly confirmed immutable offer. No
/// process-group cancellation: publication may have happened. The operation
/// owner must keep the returned outcome even if its dialog has been closed.
/// The callback must check original draft eligibility and cancellation at
/// every call; it must not authorize another notebook or another offer.
/// No automatic retries or remote writes.
pub fn run_desktop_selected_pull(
    selected: &SelectedDesktopOffer,
    mut eligible: impl FnMut() -> io::Result<()>,
) -> Result<SelectedPullResult, DesktopPullError> {
    let deadline = Instant::now() + MAX_SESSION;
    eligible().map_err(DesktopPullError::Ineligible)?;
    let (witness, bytes) = PairConfigWitness::read_bytes(selected.pair.path())
        .map_err(|_| DesktopPullError::PairChanged)?;
    if witness != selected.pair {
        return Err(DesktopPullError::PairChanged);
    }
    let pair = parse_pair_bytes(&bytes).map_err(|_| DesktopPullError::InvalidPair)?;
    if pair.local_root != selected.root || !absolute_member(&pair.local_root) {
        return Err(DesktopPullError::ScopeChanged);
    }
    let identities = (
        identity(&pair.local_identity).map_err(|_| DesktopPullError::InvalidPair)?,
        identity(&pair.peer_identity).map_err(|_| DesktopPullError::InvalidPair)?,
    );
    verify_identity_pair(identities, identities).map_err(|_| DesktopPullError::InvalidPair)?;
    let root = open_notebook_root(&selected.root, Some(selected.root_witness))
        .map_err(|_| DesktopPullError::ScopeChanged)?;
    if read_replica_identity(&root).ok() != Some(identities.0) {
        return Err(DesktopPullError::ScopeChanged);
    }
    let mut command = ssh_command(&pair, true).map_err(|_| DesktopPullError::InvalidPair)?;
    // Check the original scope/draft, exact configuration version and
    // deadline before starting SSH. Each in-flight check repeats them.
    let mut check_eligible = || -> io::Result<()> {
        eligible()?;
        selected.pair.verify().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "pair configuration changed")
        })?;
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    };
    check_eligible().map_err(DesktopPullError::Ineligible)?;
    let peer = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| DesktopPullError::Process)?;
    // The coordinator owns the child and both replica locks, rechecks the
    // source and destination, then publishes without replacement. Never
    // override its publication/release observation with a late cancellation
    // or a post-publication config error.
    pull_selected_note(
        peer,
        SelectedNotePull {
            local_root: &selected.root,
            local_witness: selected.root_witness,
            identities,
            name: &selected.offer.path,
            offered: &selected.offer.offered,
        },
        deadline,
        check_eligible,
    )
    .map_err(DesktopPullError::Transfer)
}

/// Bound selectable preview for the desktop. The installed helper must
/// support the exact pair digest, not merely an older path-only contract.
pub fn run_desktop_bound_offers(
    home: &Path,
    config: &Path,
    root: &Path,
    pinned_root: &File,
    cancelled: &AtomicBool,
) -> Result<BoundPreviewOffers, DesktopPreviewError> {
    let deadline = Instant::now() + MAX_SESSION;
    check(deadline, cancelled)?;
    let pair = PairConfigWitness::read(config)?;
    let root_witness =
        LocalRootWitness::from_file(pinned_root).map_err(|_| DesktopPreviewError::ScopeChanged)?;
    let preview = scoped_preview(
        home,
        config,
        root,
        pinned_root,
        cancelled,
        deadline,
        PreviewOutput {
            argument: "--offers-json",
            limit: MAX_OFFERS_JSON_BYTES,
            decode: decode_preview_offers,
            expected_pair: Some(pair.sha256()),
        },
    )?;
    pair.verify()?;
    check(deadline, cancelled)?;
    Ok(BoundPreviewOffers {
        pair,
        preview,
        root: root.to_owned(),
        root_witness,
    })
}

struct PreviewOutput<'a, T> {
    argument: &'static str,
    limit: usize,
    decode: fn(&[u8]) -> Result<T, PreviewSummaryError>,
    expected_pair: Option<&'a str>,
}

fn scoped_preview<T>(
    home: &Path,
    config: &Path,
    root: &Path,
    pinned_root: &File,
    cancelled: &AtomicBool,
    deadline: Instant,
    output: PreviewOutput<'_, T>,
) -> Result<T, DesktopPreviewError> {
    check(deadline, cancelled)?;
    if !absolute_member(home) || !absolute_member(config) || !absolute_member(root) {
        return Err(DesktopPreviewError::InvalidPath);
    }
    let witness =
        LocalRootWitness::from_file(pinned_root).map_err(|_| DesktopPreviewError::ScopeChanged)?;
    open_notebook_root(root, Some(witness)).map_err(|_| DesktopPreviewError::ScopeChanged)?;
    let (device, inode) = witness.parts();
    let helper = home.join(".local/lib/jwm/notes-sync/current/jwm-notes-sync-preview");
    let mut command = Command::new(helper);
    command
        .arg(config)
        .arg("--expect-local-root")
        .arg(root)
        .args([device.to_string(), inode.to_string()])
        .arg(output.argument);
    if let Some(digest) = output.expected_pair {
        command.args(["--expect-pair-sha256", digest]);
    }
    let bytes = collect_command(&mut command, deadline, cancelled, output.limit)?;
    let summary = (output.decode)(&bytes).map_err(DesktopPreviewError::Output)?;
    open_notebook_root(root, Some(witness)).map_err(|_| DesktopPreviewError::ScopeChanged)?;
    check(deadline, cancelled)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, path::PathBuf};
    const VALID: &str = r#"{"schema":1,"preview_only":true,"counts":{"identical":1,"local_only":2,"peer_only":3,"different":4,"path_conflict":0}}"#;
    fn run(
        script: &str,
        duration: Duration,
        cancelled: &AtomicBool,
    ) -> Result<PreviewCounts, DesktopPreviewError> {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(script);
        run_command(&mut c, Instant::now() + duration, cancelled)
    }
    fn seconds() -> Duration {
        Duration::from_secs(3)
    }

    #[test]
    fn requires_complete_success_and_eof() {
        let no = AtomicBool::new(false);
        let print = format!("printf '%s\\n' '{VALID}'");
        assert_eq!(run(&print, seconds(), &no).unwrap().total(), 10);
        assert_eq!(
            run(&format!("{print}; exit 1"), seconds(), &no),
            Err(DesktopPreviewError::Process)
        );
        assert_eq!(
            run("printf '{'", seconds(), &no),
            Err(DesktopPreviewError::Output(PreviewSummaryError::Incomplete))
        );
        assert_eq!(
            run("head -c 513 /dev/zero", seconds(), &no),
            Err(DesktopPreviewError::Output(PreviewSummaryError::TooLarge))
        );
        assert_eq!(
            run(
                &format!("{print}; sleep 5"),
                Duration::from_millis(100),
                &no
            ),
            Err(DesktopPreviewError::Deadline)
        );
        // A background descendant keeps the output fd open after the leader
        // exits, even though its parent printed a valid JSON line.
        assert_eq!(
            run(&format!("sleep 5 & {print}"), seconds(), &no),
            Err(DesktopPreviewError::Process)
        );
    }

    #[test]
    fn cancellation_releases_descendant_lock_and_discards_partial_output() {
        let dir = Fixture::new();
        let lock = dir.0.join("lock");
        let ready = dir.0.join("ready");
        let cancelled = AtomicBool::new(false);
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "flock -x \"$1\" sh -c 'touch \"$1\"; sleep 30' sh \"$2\" & printf '{'; wait",
                "sh",
            ])
            .arg(&lock)
            .arg(&ready);
        thread::scope(|scope| {
            let worker =
                scope.spawn(|| run_command(&mut command, Instant::now() + seconds(), &cancelled));
            let until = Instant::now() + Duration::from_secs(2);
            while !ready.exists() {
                assert!(Instant::now() < until, "lock holder did not start");
                thread::sleep(IDLE_POLL);
            }
            assert!(
                !Command::new("flock")
                    .args(["-n", "-x"])
                    .arg(&lock)
                    .arg("true")
                    .status()
                    .unwrap()
                    .success()
            );
            cancelled.store(true, Ordering::Release);
            assert_eq!(worker.join().unwrap(), Err(DesktopPreviewError::Cancelled));
            // The kill is asynchronous for descendants; the actual kernel
            // lock must become available without waiting for their 30s sleep.
            assert!(
                Command::new("flock")
                    .args(["-w", "2", "-x"])
                    .arg(&lock)
                    .arg("true")
                    .status()
                    .unwrap()
                    .success()
            );
        });
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "desktop-preview-{}",
                crate::markdown::new_id().unwrap()
            ));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn complete_child_result_is_discarded_if_root_changes_while_running() {
        let dir = Fixture::new();
        let home = dir.0.join("home");
        let root = dir.0.join("notes");
        fs::create_dir(&root).unwrap();
        let pinned = open_notebook_root(&root, None).unwrap();
        let config = dir.0.join("pair.json");
        let ready = dir.0.join("ready");
        let release = dir.0.join("release");
        let helper = home.join(".local/lib/jwm/notes-sync/current/jwm-notes-sync-preview");
        fs::create_dir_all(helper.parent().unwrap()).unwrap();
        let script = format!(
            "#!/bin/sh\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\nprintf '%s\\n' '{VALID}'\n",
            ready.display(),
            release.display()
        );
        // Execute the immutable system interpreter and read the synthetic
        // config as a script. Writing a new executable can race other tests'
        // fork/exec and yield ETXTBSY even after the writer closes its fd.
        fs::write(&config, script).unwrap();
        symlink("/bin/sh", &helper).unwrap();
        let no = AtomicBool::new(false);
        thread::scope(|scope| {
            let worker = scope.spawn(|| run_desktop_preview(&home, &config, &root, &pinned, &no));
            let until = Instant::now() + seconds();
            while !ready.exists() {
                assert!(Instant::now() < until);
                thread::sleep(IDLE_POLL);
            }
            fs::rename(&root, dir.0.join("old-root")).unwrap();
            fs::create_dir(&root).unwrap();
            fs::write(&release, b"done").unwrap();
            assert_eq!(
                worker.join().unwrap(),
                Err(DesktopPreviewError::ScopeChanged)
            );
        });
    }

    #[test]
    fn selectable_worker_receives_only_complete_scoped_receipt() {
        let dir = Fixture::new();
        let home = dir.0.join("home");
        let root = dir.0.join("notes");
        fs::create_dir(&root).unwrap();
        let pinned = open_notebook_root(&root, None).unwrap();
        let config = dir.0.join("pair.json");
        let helper = home.join(".local/lib/jwm/notes-sync/current/jwm-notes-sync-preview");
        fs::create_dir_all(helper.parent().unwrap()).unwrap();
        symlink("/bin/sh", &helper).unwrap();
        let (dev, ino) = LocalRootWitness::from_file(&pinned).unwrap().parts();
        let rows: Vec<_> = (0..128).map(|n| serde_json::json!({"path":format!("{n:04} 研究.md"),"bytes":n,"sha256":"ab".repeat(32)})).collect();
        let valid = serde_json::json!({"schema":1,"preview_only":true,"counts":{"identical":0,"local_only":0,"peer_only":129,"different":0,"path_conflict":0},"offers_total":129,"offers_omitted":1,"offers":rows}).to_string();
        assert!(valid.len() > MAX_PREVIEW_SUMMARY_BYTES);
        let guard = format!(
            "[ \"$#\" = 5 ] && [ \"$0\" = '{}' ] && [ \"$1\" = --expect-local-root ] && [ \"$2\" = '{}' ] && [ \"$3\" = '{dev}' ] && [ \"$4\" = '{ino}' ] && [ \"$5\" = --offers-json ] || exit 1\n",
            config.display(),
            root.display()
        );
        let print = format!("printf '%s\\n' '{valid}'");
        let no = AtomicBool::new(false);
        let run = || run_desktop_offers(&home, &config, &root, &pinned, &no);
        fs::write(&config, format!("{guard}{print}")).unwrap();
        let got = run().unwrap();
        assert_eq!(got.offers.len(), 128);
        assert_eq!(got.offers_omitted, 1);
        assert_eq!(got.offers.last().unwrap().path, "0127 研究.md");
        assert_eq!(got.offers.last().unwrap().offered.digest, [0xab; 32]);
        fs::write(&config, format!("{guard}{print}; exit 1")).unwrap();
        assert_eq!(run(), Err(DesktopPreviewError::Process));
        fs::write(&config, format!("{guard}sleep 5 & {print}")).unwrap();
        assert_eq!(run(), Err(DesktopPreviewError::Process));
        fs::write(
            &config,
            format!("{guard}head -c {} /dev/zero", MAX_OFFERS_JSON_BYTES + 1),
        )
        .unwrap();
        assert_eq!(
            run(),
            Err(DesktopPreviewError::Output(PreviewSummaryError::TooLarge))
        );
        fs::write(&config, format!("{guard}{print}")).unwrap();
        fs::rename(&root, dir.0.join("old-root")).unwrap();
        fs::create_dir(&root).unwrap();
        assert_eq!(run(), Err(DesktopPreviewError::ScopeChanged));
    }

    #[test]
    fn bound_offer_witness_refuses_same_byte_replacement_and_changed_config() {
        let dir = Fixture::new();
        let config = dir.0.join("pair.json");
        fs::write(&config, b"original").unwrap();
        let witness = PairConfigWitness::read(&config).unwrap();
        assert_eq!(witness.path(), config);
        assert_eq!(
            witness.sha256(),
            "0682c5f2076f099c34cfdd15a9e063849ed437a49677e6fcc5b4198c76575be5"
        );
        witness.verify().unwrap();
        let replaced = dir.0.join("replaced");
        fs::write(&replaced, b"original").unwrap();
        fs::rename(replaced, &config).unwrap();
        assert_eq!(witness.verify(), Err(DesktopPreviewError::PairChanged));
        let witness = PairConfigWitness::read(&config).unwrap();
        fs::write(&config, b"modified").unwrap();
        assert_eq!(witness.verify(), Err(DesktopPreviewError::PairChanged));
        let link = dir.0.join("link.json");
        symlink(&config, &link).unwrap();
        assert_eq!(
            PairConfigWitness::read(&link),
            Err(DesktopPreviewError::PairChanged)
        );
        fs::write(&config, vec![0; 16385]).unwrap();
        assert_eq!(
            PairConfigWitness::read(&config),
            Err(DesktopPreviewError::PairChanged)
        );
    }

    #[test]
    fn bound_worker_passes_exact_hash_and_rejects_changed_config_during_receipt() {
        let dir = Fixture::new();
        let home = dir.0.join("home");
        let root = dir.0.join("notes");
        fs::create_dir(&root).unwrap();
        let pinned = open_notebook_root(&root, None).unwrap();
        let config = dir.0.join("pair.json");
        let ready = dir.0.join("ready");
        let release = dir.0.join("release");
        let helper = home.join(".local/lib/jwm/notes-sync/current/jwm-notes-sync-preview");
        fs::create_dir_all(helper.parent().unwrap()).unwrap();
        symlink("/bin/sh", &helper).unwrap();
        let valid = r#"{"schema":1,"preview_only":true,"counts":{"identical":0,"local_only":0,"peer_only":1,"different":0,"path_conflict":0},"offers_total":1,"offers_omitted":0,"offers":[{"path":"offer.md","bytes":0,"sha256":"abababababababababababababababababababababababababababababababab"}]}"#;
        let guard = r#"[ "$#" = 7 ] && [ "$5" = --offers-json ] && [ "$6" = --expect-pair-sha256 ] && [ "$7" = "$(sha256sum "$0" | cut -d' ' -f1)" ] || exit 1"#;
        let print = format!("printf '%s\\n' '{valid}'");
        fs::write(&config, format!("{guard}\n{print}")).unwrap();
        let no = AtomicBool::new(false);
        let run = || run_desktop_bound_offers(&home, &config, &root, &pinned, &no);
        let got = run().unwrap();
        got.pair.verify().unwrap();
        assert_eq!(got.preview.offers[0].path, "offer.md");
        fs::write(
            &config,
            format!(
                "{guard}\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\n{print}",
                ready.display(),
                release.display()
            ),
        )
        .unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(run);
            let until = Instant::now() + seconds();
            while !ready.exists() {
                assert!(Instant::now() < until);
                thread::sleep(IDLE_POLL);
            }
            let other = dir.0.join("replacement");
            fs::copy(&config, &other).unwrap();
            fs::rename(&other, &config).unwrap();
            fs::write(&release, b"done").unwrap();
            assert_eq!(
                worker.join().unwrap(),
                Err(DesktopPreviewError::PairChanged)
            );
        });
    }

    #[test]
    fn selected_pull_is_bound_to_exact_pair_root_and_returned_offer_before_ssh() {
        let dir = Fixture::new();
        let root = dir.0.join("notes");
        fs::create_dir(&root).unwrap();
        let config = dir.0.join("pair.json");
        let token = [[1_u8; 16], [2_u8; 16]].concat();
        fs::write(root.join(".jwm-notes-replica"), &token).unwrap();
        let bytes = serde_json::to_vec(&serde_json::json!({
            "local_root": root,
            "local_identity": "01".repeat(16) + &"02".repeat(16),
            "peer_identity": "03".repeat(16) + &"04".repeat(16),
            "peer_host": "-invalid", // Any successful preflight must still reject SSH.
            "peer_user": "fixture", "peer_port": 22,
            "peer_root": "/peer", "peer_helper": "/peer/helper",
            "known_hosts": "/tmp/known", "identity_file": "/tmp/key",
            "peer_body_read": {"device": 1, "inode": 2}
        }))
        .unwrap();
        fs::write(&config, &bytes).unwrap();
        let pinned = open_notebook_root(&root, None).unwrap();
        let make = || BoundPreviewOffers {
            pair: PairConfigWitness::read(&config).unwrap(),
            preview: PreviewOffers {
                counts: PreviewCounts {
                    peer_only: 2,
                    ..Default::default()
                },
                offers_total: 2,
                offers_omitted: 1,
                offers: vec![SelectableNoteOffer {
                    path: "精确 研究.md".into(),
                    offered: super::super::ManifestEntry {
                        bytes: 4,
                        digest: [0xab; 32],
                    },
                }],
            },
            root: root.clone(),
            root_witness: LocalRootWitness::from_file(&pinned).unwrap(),
        };
        let bound = make();
        assert!(bound.select(1).is_none());
        assert!(bound.select(usize::MAX).is_none());
        let chosen = bound.select(0).unwrap();
        assert_eq!(chosen.root(), root);
        assert_eq!(chosen.pair(), bound.pair());
        assert_eq!(chosen.offer(), &bound.preview().offers[0]);
        drop(bound);
        assert!(matches!(
            run_desktop_selected_pull(&chosen, || Err(io::ErrorKind::Interrupted.into())),
            Err(DesktopPullError::Ineligible(error)) if error.kind() == io::ErrorKind::Interrupted
        ));
        assert!(matches!(
            run_desktop_selected_pull(&chosen, || Ok(())),
            Err(DesktopPullError::InvalidPair)
        ));
        // A same-byte replacement must not count as the selected configuration.
        let other = dir.0.join("other.json");
        fs::write(&other, &bytes).unwrap();
        fs::rename(&other, &config).unwrap();
        assert!(matches!(
            run_desktop_selected_pull(&chosen, || Ok(())),
            Err(DesktopPullError::PairChanged)
        ));
        let current = make().select(0).unwrap();
        // Same path and replica ID, but another local directory.
        fs::rename(&root, dir.0.join("old-notes")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join(".jwm-notes-replica"), &token).unwrap();
        assert!(matches!(
            run_desktop_selected_pull(&current, || Ok(())),
            Err(DesktopPullError::ScopeChanged)
        ));
        assert!(!root.join("精确 研究.md").exists());
        assert!(!dir.0.join("old-notes/精确 研究.md").exists());
    }

    #[test]
    fn fixed_invocation_and_directory_replacement_refusal() {
        let dir = Fixture::new();
        let home = dir.0.join("home");
        let root = dir.0.join("notes");
        fs::create_dir(&root).unwrap();
        let pinned = open_notebook_root(&root, None).unwrap();
        let config = dir.0.join("pair.json");
        let helper = home.join(".local/lib/jwm/notes-sync/current/jwm-notes-sync-preview");
        fs::create_dir_all(helper.parent().unwrap()).unwrap();
        let (dev, ino) = LocalRootWitness::from_file(&pinned).unwrap().parts();
        let script = format!(
            "#!/bin/sh\n[ \"$#\" = 5 ] && [ \"$0\" = '{}' ] && [ \"$1\" = --expect-local-root ] && [ \"$2\" = '{}' ] && [ \"$3\" = '{dev}' ] && [ \"$4\" = '{ino}' ] && [ \"$5\" = --summary-json ] || exit 1\nprintf '%s\\n' '{VALID}'\n",
            config.display(),
            root.display()
        );
        // Execute the immutable system interpreter and read the synthetic
        // config as a script. Writing a new executable can race other tests'
        // fork/exec and yield ETXTBSY even after the writer closes its fd.
        fs::write(&config, script).unwrap();
        symlink("/bin/sh", &helper).unwrap();
        let no = AtomicBool::new(false);
        assert_eq!(
            run_desktop_preview(&home, &config, &root, &pinned, &no)
                .unwrap()
                .total(),
            10
        );
        fs::rename(&root, dir.0.join("old-root")).unwrap();
        fs::create_dir(&root).unwrap();
        assert_eq!(
            run_desktop_preview(&home, &config, &root, &pinned, &no),
            Err(DesktopPreviewError::ScopeChanged)
        );
        assert_eq!(
            run_desktop_preview(&home, &config, &root, &pinned, &AtomicBool::new(true)),
            Err(DesktopPreviewError::Cancelled)
        );
    }
}
