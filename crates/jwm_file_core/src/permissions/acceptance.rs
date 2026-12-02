//! Deterministic, unprivileged checks of the real permission mutation paths.
//! The thread-local probe exists only in unit-test builds and pauses after
//! identity checks, immediately before the permission syscall. A second thread
//! then replaces the selected entry; no timing sleeps or root DAC bypass are used.
use super::*;
use std::{
    cell::RefCell,
    fs as stdfs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
    sync::mpsc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ApplyVia {
    ReadableFd,
    AccessFallback,
}

type Probe = Box<dyn FnOnce(ApplyVia)>;
thread_local! {
    static BEFORE_APPLY: RefCell<Option<Probe>> = const { RefCell::new(None) };
}

pub(super) fn before_apply(via: ApplyVia) {
    if let Some(probe) = BEFORE_APPLY.with(|slot| slot.borrow_mut().take()) {
        probe(via);
    }
}

fn with_probe<T>(probe: impl FnOnce(ApplyVia) + 'static, run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BEFORE_APPLY.with(|slot| slot.borrow_mut().take());
        }
    }
    BEFORE_APPLY.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(Box::new(probe));
    });
    let _reset = Reset;
    let result = run();
    assert!(
        BEFORE_APPLY.with(|slot| slot.borrow().is_none()),
        "the expected permission syscall must actually be reached"
    );
    result
}

fn require_unprivileged() {
    assert_ne!(current_effective_uid(), 0, "run as an ordinary file owner");
    let status = stdfs::read_to_string("/proc/self/status").unwrap();
    let effective = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:\t"))
        .unwrap();
    assert_eq!(u64::from_str_radix(effective, 16).unwrap(), 0);
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(label: &str) -> Self {
        require_unprivileged();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "jwm-permissions-{label}-{}-{nonce}",
            std::process::id()
        ));
        stdfs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        Self(root)
    }

    fn file(&self, name: &str, mode: u32) -> PathBuf {
        let path = self.0.join(name);
        stdfs::write(&path, name.as_bytes()).unwrap();
        set_mode(&path, mode);
        path
    }

    fn directory(&self, name: &str, mode: u32) -> PathBuf {
        let path = self.0.join(name);
        stdfs::create_dir(&path).unwrap();
        set_mode(&path, mode);
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fn unlock_directories(path: &Path) {
            if stdfs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
                let _ = stdfs::set_permissions(path, stdfs::Permissions::from_mode(0o700));
                if let Ok(entries) = stdfs::read_dir(path) {
                    for entry in entries.flatten() {
                        unlock_directories(&entry.path());
                    }
                }
            }
        }
        // Never chmod through a fixture symlink, including when a check fails.
        unlock_directories(&self.0);
        let _ = stdfs::remove_dir_all(&self.0);
    }
}

fn set_mode(path: &Path, mode: u32) {
    stdfs::set_permissions(path, stdfs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    stdfs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn identity(path: &Path) -> FileIdentity {
    let metadata = stdfs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn assert_read_denied(path: &Path) {
    assert_eq!(
        stdfs::File::open(path).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied,
        "the ACCESS path must not be hidden by elevated DAC privileges"
    );
}

fn during_apply<T>(via: ApplyVia, replace: impl FnOnce() + Send, run: impl FnOnce() -> T) -> T {
    std::thread::scope(|scope| {
        let (start_tx, start_rx) = mpsc::sync_channel(0);
        let (done_tx, done_rx) = mpsc::sync_channel(0);
        let mutator = scope.spawn(move || {
            start_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            replace();
            done_tx.send(()).unwrap();
        });
        let result = with_probe(
            move |actual| {
                assert_eq!(actual, via);
                start_tx.send(()).unwrap();
                done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            },
            run,
        );
        mutator.join().unwrap();
        result
    })
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn restores_zero_mode_file_and_directory_through_access_fallback() {
    let fixture = Fixture::new("zero");
    for (path, requested) in [
        (fixture.file("file", 0), 0o600),
        (fixture.directory("directory", 0), 0o700),
    ] {
        assert_read_denied(&path);
        let expected = identity(&path);
        let actual = with_probe(
            |via| assert_eq!(via, ApplyVia::AccessFallback),
            || set_permissions_at(&path, expected, requested),
        )
        .unwrap();
        assert_eq!(actual, requested);
        assert_eq!(mode(&path), actual);
        assert_eq!(identity(&path), expected);
    }
    let execute_only = fixture.file("execute-only", 0o100);
    let expected = identity(&execute_only);
    assert_read_denied(&execute_only);
    let uncertain = PermissionTarget::open(&execute_only, expected)
        .unwrap()
        .apply(0o111)
        .unwrap();
    assert_eq!(uncertain.before_mode, 0o100);
    assert_eq!(uncertain.actual_mode, Some(0o111));
    assert!(matches!(
        uncertain.evidence,
        PermissionEvidence::SyncUnconfirmed(_)
    ));
    assert!(!uncertain.is_synced());
    let restored = PermissionTarget::open(&execute_only, expected)
        .unwrap()
        .apply(0o600)
        .unwrap();
    assert!(restored.is_synced());
    assert_eq!(restored.actual_mode, Some(0o600));
    assert_eq!(restored.identity(), expected);
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn preserves_special_bits_and_reports_the_actual_pinned_mode() {
    let fixture = Fixture::new("special-bits");
    for (path, requested, special) in [
        (fixture.file("file", 0o7000), 0o640, 0o7000),
        (fixture.directory("directory", 0o3000), 0o700, 0o3000),
    ] {
        assert_read_denied(&path);
        assert_eq!(mode(&path) & 0o7000, special);
        let actual = set_permissions_at(&path, identity(&path), requested).unwrap();
        assert_eq!(actual, special | requested);
        assert_eq!(mode(&path), actual);
    }
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn rejects_regular_directory_dangling_and_chained_symlinks() {
    let fixture = Fixture::new("symlinks");
    let file = fixture.file("file", 0o640);
    let directory = fixture.directory("directory", 0o750);
    let missing = fixture.0.join("missing");
    for (index, target) in [&file, &directory, &missing].into_iter().enumerate() {
        let link = fixture.0.join(format!("link-{index}"));
        symlink(target, &link).unwrap();
        assert!(matches!(
            set_permissions_at(&link, identity(&link), 0o777),
            Err(PermissionError::Unsupported)
        ));
    }
    let chained = fixture.0.join("chain");
    symlink(fixture.0.join("link-0"), &chained).unwrap();
    assert!(matches!(
        set_permissions_at(&chained, identity(&chained), 0o777),
        Err(PermissionError::Unsupported)
    ));
    assert_eq!(mode(&file), 0o640);
    assert_eq!(mode(&directory), 0o750);
    assert!(!missing.exists());
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn rejects_replaced_identity_before_open_without_changing_either_file() {
    let fixture = Fixture::new("stale");
    let selected = fixture.file("selected", 0);
    let expected = identity(&selected);
    let original = fixture.0.join("original");
    stdfs::rename(&selected, &original).unwrap();
    let replacement = fixture.file("selected", 0o640);
    assert!(matches!(
        set_permissions_at(&selected, expected, 0o600),
        Err(PermissionError::Changed)
    ));
    assert_eq!(mode(&original), 0);
    assert_eq!(mode(&replacement), 0o640);
    stdfs::remove_file(&replacement).unwrap();
    symlink(&original, &selected).unwrap();
    assert!(matches!(
        set_permissions_at(&selected, expected, 0o600),
        Err(PermissionError::Changed)
    ));
    assert_eq!(mode(&original), 0);
}

fn replaces_leaf(via: ApplyVia, with_symlink: bool, directory: bool) {
    let fixture = Fixture::new("replace-leaf");
    let initial = if via == ApplyVia::AccessFallback {
        0
    } else {
        0o640
    };
    let selected = if directory {
        fixture.directory("selected", initial)
    } else {
        fixture.file("selected", initial)
    };
    if via == ApplyVia::AccessFallback {
        assert_read_denied(&selected);
    }
    let expected = identity(&selected);
    let original = fixture.0.join("original");
    let untouched = if directory {
        fixture.directory("replacement", 0o750)
    } else {
        fixture.file("replacement", 0o644)
    };
    let untouched_id = identity(&untouched);
    let untouched_mode = mode(&untouched);
    let requested = if directory { 0o700 } else { 0o600 };
    let result = during_apply(
        via,
        || {
            stdfs::rename(&selected, &original).unwrap();
            if with_symlink {
                symlink(&untouched, &selected).unwrap();
            } else {
                stdfs::rename(&untouched, &selected).unwrap();
            }
        },
        || set_permissions_at(&selected, expected, requested),
    );
    let replacement = if with_symlink { &untouched } else { &selected };
    eprintln!(
        "replace-leaf via={via:?} symlink={with_symlink} directory={directory}: result={result:?} original={:04o} replacement={:04o}",
        mode(&original),
        mode(replacement)
    );
    assert_eq!(identity(replacement), untouched_id);
    assert_eq!(
        mode(replacement),
        untouched_mode,
        "replacement must not be chmod'ed"
    );
    assert_eq!(identity(&original), expected);
    assert_eq!(
        mode(&original),
        requested,
        "only the verified inode may change"
    );
    assert_eq!(
        result.unwrap(),
        requested,
        "receipt must report the applied mode"
    );
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn access_fallback_survives_concurrent_regular_file_replacement() {
    replaces_leaf(ApplyVia::AccessFallback, false, false);
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn access_fallback_survives_concurrent_symlink_replacement() {
    replaces_leaf(ApplyVia::AccessFallback, true, false);
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn access_fallback_survives_concurrent_directory_replacement() {
    replaces_leaf(ApplyVia::AccessFallback, false, true);
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn readable_fd_survives_concurrent_regular_file_and_symlink_replacement() {
    replaces_leaf(ApplyVia::ReadableFd, false, false);
    replaces_leaf(ApplyVia::ReadableFd, true, false);
}

#[test]
#[ignore = "requires non-root uid and zero effective capabilities; use tests/permissions-unprivileged.sh"]
fn access_fallback_survives_concurrent_parent_replacement() {
    let fixture = Fixture::new("replace-parent");
    let parent = fixture.directory("parent", 0o700);
    let selected = parent.join("selected");
    stdfs::write(&selected, b"original").unwrap();
    set_mode(&selected, 0);
    assert_read_denied(&selected);
    let expected = identity(&selected);
    let moved = fixture.0.join("moved-parent");
    let result = during_apply(
        ApplyVia::AccessFallback,
        || {
            stdfs::rename(&parent, &moved).unwrap();
            stdfs::create_dir(&parent).unwrap();
            stdfs::write(&selected, b"replacement").unwrap();
            set_mode(&selected, 0o640);
        },
        || set_permissions_at(&selected, expected, 0o600),
    );
    assert_eq!(mode(&selected), 0o640);
    assert_eq!(identity(&moved.join("selected")), expected);
    assert_eq!(mode(&moved.join("selected")), 0o600);
    assert_eq!(result.unwrap(), 0o600);
}
