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
