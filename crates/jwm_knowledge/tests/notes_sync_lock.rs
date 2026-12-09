#![cfg(all(target_os = "linux", feature = "local"))]

use jwm_knowledge::notes_sync::{ReplicaLock, ReplicaLockError};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "jwm-replica-lock-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Reap(Child);
impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "child of cross_process_kill_releases_kernel_lock"]
fn hold_replica_fixture() {
    let Some(root) = std::env::var_os("JWM_REPLICA_LOCK_TEST_ROOT") else {
        return;
    };
    let file = File::open(root).unwrap();
    let guard = ReplicaLock::try_acquire(&file).unwrap();
    let mut out = io::stderr().lock();
    out.write_all(b"L").unwrap();
    out.flush().unwrap();
    drop(out);
    let mut byte = [0];
    let _ = io::stdin().read(&mut byte);
    assert!(guard.matches_root(&file).unwrap());
}

#[test]
fn cross_process_kill_releases_kernel_lock() {
    let fixture = Fixture::new();
    let file = File::open(&fixture.0).unwrap();
    let alias = File::open(fixture.0.join(".")).unwrap();
    let mut child = Reap(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hold_replica_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("JWM_REPLICA_LOCK_TEST_ROOT", &fixture.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (send, receive) = mpsc::channel();
    let mut stderr = child.0.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut byte = [0];
        let _ = send.send(stderr.read_exact(&mut byte).map(|()| byte));
    });
    assert_eq!(
        receive
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap(),
        *b"L"
    );
    reader.join().unwrap();
    assert!(matches!(
        ReplicaLock::try_acquire(&alias),
        Err(ReplicaLockError::Busy)
    ));

    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    let guard = ReplicaLock::try_acquire(&file).unwrap();
    assert!(guard.matches_root(&alias).unwrap());
    assert!(matches!(
        ReplicaLock::try_acquire(&file),
        Err(ReplicaLockError::Busy)
    ));
    assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
    drop(guard);
    assert!(ReplicaLock::try_acquire(&alias).is_ok());
}

#[test]
fn replaced_route_does_not_match_old_guard() {
    let fixture = Fixture::new();
    let original = fixture.0.join("notes");
    fs::create_dir(&original).unwrap();
    let file = File::open(&original).unwrap();
    let guard = ReplicaLock::try_acquire(&file).unwrap();
    fs::rename(&original, fixture.0.join("moved")).unwrap();
    fs::create_dir(&original).unwrap();
    let current = File::open(&original).unwrap();
    assert!(!guard.matches_root(&current).unwrap());
    assert!(ReplicaLock::try_acquire(&current).is_ok());
    assert!(matches!(
        ReplicaLock::try_acquire(&file),
        Err(ReplicaLockError::Busy)
    ));
}
