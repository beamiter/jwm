#![cfg(all(target_os = "linux", feature = "local"))]

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

struct Sandbox(PathBuf);
impl Sandbox {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "notes-sync-helper-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Session(Child);
impl Session {
    fn start(root: &Path) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-lock"))
                .arg(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
    fn write(&mut self, bytes: &[u8]) {
        self.0.stdin.as_mut().unwrap().write_all(bytes).unwrap();
    }
    fn receive(&mut self) -> u8 {
        let mut byte = [0];
        self.0
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut byte)
            .unwrap();
        byte[0]
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn two_sessions_contend_and_eof_releases_without_touching_notes() {
    let notebook = Sandbox::new();
    let note = notebook.0.join("研究.md");
    let bytes = b"note\r\n";
    fs::write(&note, bytes).unwrap();
    let mut first = Session::start(&notebook.0);
    first.write(b"JWMNS\x01");
    assert_eq!(first.receive(), b'R');
    let mut second = Session::start(&notebook.0.join("."));
    second.write(b"JWMNS\x01L");
    assert_eq!(second.receive(), b'R');
    assert_eq!(second.receive(), b'L'); // Hello alone didn't acquire.
    first.write(b"L");
    assert_eq!(first.receive(), b'B');
    assert!(first.0.wait().unwrap().success());
    drop(second.0.stdin.take()); // OpenSSH channel EOF passes through this pipe.
    assert!(second.0.wait().unwrap().success());
    let mut third = Session::start(&notebook.0);
    third.write(b"JWMNS\x01L");
    assert_eq!(third.receive(), b'R');
    assert_eq!(third.receive(), b'L');
    third.write(b"Q");
    assert!(third.0.wait().unwrap().success());
    assert_eq!(fs::read(&note).unwrap(), bytes);
    assert_eq!(fs::read_dir(&notebook.0).unwrap().count(), 1);
}

#[test]
fn wrong_version_and_symlink_are_rejected_without_taking_the_lock() {
    let notebook = Sandbox::new();
    let link = notebook.0.join("alias");
    std::os::unix::fs::symlink(&notebook.0, &link).unwrap();
    let mut symlink = Session::start(&link);
    assert!(!symlink.0.wait().unwrap().success());
    let mut wrong_version = Session::start(&notebook.0);
    wrong_version.write(b"JWMNS\x02L");
    assert!(!wrong_version.0.wait().unwrap().success());
    let mut valid = Session::start(&notebook.0);
    valid.write(b"JWMNS\x01LQ");
    assert_eq!(valid.receive(), b'R');
    assert_eq!(valid.receive(), b'L');
    assert!(valid.0.wait().unwrap().success());
}

fn acquire(root: &Path) -> Result<Session, u8> {
    let mut session = Session::start(root);
    session.write(b"JWMNS\x01L");
    assert_eq!(session.receive(), b'R');
    match session.receive() {
        b'L' => Ok(session),
        b'B' => {
            assert!(session.0.wait().unwrap().success());
            Err(b'B')
        }
        other => panic!("unexpected lock reply: {other}"),
    }
}

#[test]
fn ordered_pairs_exclude_reverse_and_overlap_across_helper_processes() {
    use jwm_knowledge::notes_sync::{PairLockError, Side, try_lock_pair};

    let a = Sandbox::new();
    let b = Sandbox::new();
    let c = Sandbox::new();
    let id_a = [1; 16];
    let id_b = [2; 16];
    let id_c = [3; 16];

    // C→A must take A first, then roll it back when C is already busy.
    let held_c = acquire(&c.0).unwrap();
    let mut order = Vec::new();
    let attempt = try_lock_pair(id_c, id_a, |side| {
        order.push(side);
        match side {
            Side::Local => acquire(&c.0),
            Side::Peer => acquire(&a.0),
        }
    });
    assert!(matches!(
        attempt,
        Err(PairLockError::Acquire(Side::Local, b'B'))
    ));
    assert_eq!(order, [Side::Peer, Side::Local]);
    drop(acquire(&a.0).expect("A must be released after C refused the pair"));
    drop(held_c);

    let pair = try_lock_pair(id_a, id_b, |side| match side {
        Side::Local => acquire(&a.0),
        Side::Peer => acquire(&b.0),
    })
    .unwrap();

    let mut order = Vec::new();
    let reverse = try_lock_pair(id_b, id_a, |side| {
        order.push(side);
        match side {
            Side::Local => acquire(&b.0),
            Side::Peer => acquire(&a.0.join(".")),
        }
    });
    assert!(matches!(
        reverse,
        Err(PairLockError::Acquire(Side::Peer, b'B'))
    ));
    assert_eq!(order, [Side::Peer]);

    let mut order = Vec::new();
    let overlap = try_lock_pair(id_a, id_c, |side| {
        order.push(side);
        match side {
            Side::Local => acquire(&a.0),
            Side::Peer => acquire(&c.0),
        }
    });
    assert!(matches!(
        overlap,
        Err(PairLockError::Acquire(Side::Local, b'B'))
    ));
    assert_eq!(order, [Side::Local]);
    drop(acquire(&c.0).expect("unrelated C remains available"));

    drop(pair);
    let free_a = acquire(&a.0).unwrap();
    let free_b = acquire(&b.0).unwrap();
    let free_c = acquire(&c.0).unwrap();
    for root in [&a.0, &b.0, &c.0] {
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }
    drop((free_a, free_b, free_c));
}
