//! First non-overwriting local import building block. Not a transport or a
//! common synchronization receipt. Linux local filesystems only.
use super::{
    LocalRootWitness, ManifestEntry, ReplicaIdentity, ReplicaLock, open_notebook_root,
    read_replica_identity,
    wire::{MAX_NOTE_BYTES, MAX_PATH_BYTES, supported_note},
};
use jwm_content_core::FileVersion;
use rustix::{
    fs::{AtFlags, CWD, Mode, OFlags, linkat, openat},
    io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NewNoteOutcome {
    Published,
    /// Exact bytes already exist and were observed again. This does NOT
    /// prove which operation created them or establish a common base.
    AlreadyMatching,
}

#[derive(Debug)]
pub enum NewNoteError {
    Invalid,
    Changed,
    Conflict,
    BeforePublication(io::Error),
    /// The link succeeded, but durability or the subsequent witness could
    /// not be established. Never unlink or retry destructively.
    PublicationUncertain(io::Error),
}

impl From<io::Error> for NewNoteError {
    fn from(error: io::Error) -> Self {
        Self::BeforePublication(error)
    }
}

fn valid_leaf(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PATH_BYTES
        && !name.starts_with('.')
        && !name.contains(['/', '\0'])
        && supported_note(Path::new(name))
}

fn authorize(
    path: &Path,
    witness: LocalRootWitness,
    identity: ReplicaIdentity,
    lock: &ReplicaLock,
) -> io::Result<File> {
    let root = open_notebook_root(path, Some(witness))?;
    if !lock.matches_root(&root)? || read_replica_identity(&root)? != identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(root)
}

fn pin_note(root: &File, name: &str) -> Result<File, Errno> {
    openat(
        root,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
}

fn proc_path(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn exact_existing(root: &File, name: &str, expected: &ManifestEntry) -> io::Result<bool> {
    let pinned = pin_note(root, name)?;
    let metadata = pinned.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() != expected.bytes {
        return Ok(false);
    }
    let version = FileVersion::from(&metadata);
    let mut readable = File::open(proc_path(&pinned))?;
    if FileVersion::from(&readable.metadata()?) != version {
        return Ok(false);
    }
    if !hash_exact(&mut readable, expected)?
        || FileVersion::from(&readable.metadata()?) != version
        || FileVersion::from(&pin_note(root, name)?.metadata()?) != version
    {
        return Ok(false);
    }
    readable.sync_all()?;
    Ok(FileVersion::from(&pin_note(root, name)?.metadata()?) == version)
}

fn hash_exact(reader: &mut File, expected: &ManifestEntry) -> io::Result<bool> {
    let mut digest = Sha256::new();
    let mut count = 0_u64;
    let mut buffer = [0; 32 * 1024];
    let mut limited = reader.take(expected.bytes + 1);
    loop {
        let n = limited.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        digest.update(&buffer[..n]);
    }
    let actual: super::NoteDigest = digest.finalize().into();
    Ok(count == expected.bytes && actual == expected.digest)
}

/// Local destination binding, established by the caller before transfer.
pub struct NewNoteTarget<'a> {
    pub path: &'a Path,
    pub witness: LocalRootWitness,
    pub identity: ReplicaIdentity,
    pub lock: &'a ReplicaLock,
}

/// Import one explicitly selected top-level note. The caller must retain the
/// authenticated source session and both ordered replica locks; the final
/// callback rechecks source bytes/version and editor draft eligibility (and
/// can cancel). No UI or wire endpoint calls this primitive yet. The root
/// identity is checked against the descriptor at both ends of publication.
/// External programs ignoring the lock can still rename the root or edit
/// later; an ambiguous post-publish observation is not acknowledged.
/// Anonymous staging is required: unsupported filesystems fail closed.
pub fn import_new_note(
    target: NewNoteTarget<'_>,
    name: &str,
    expected: &ManifestEntry,
    bytes: &[u8],
    mut before_publish: impl FnMut() -> io::Result<()>,
) -> Result<NewNoteOutcome, NewNoteError> {
    let NewNoteTarget {
        path,
        witness,
        identity,
        lock,
    } = target;
    if !valid_leaf(name)
        || expected.bytes > MAX_NOTE_BYTES
        || bytes.len() as u64 != expected.bytes
        || <super::NoteDigest>::from(Sha256::digest(bytes)) != expected.digest
    {
        return Err(NewNoteError::Invalid);
    }
    let root = authorize(path, witness, identity, lock)?;
    match pin_note(&root, name) {
        Ok(_) => {
            before_publish()?;
            let root = authorize(path, witness, identity, lock)?;
            if !exact_existing(&root, name, expected)? {
                return Err(NewNoteError::Conflict);
            }
            root.sync_all()?;
            let root = authorize(path, witness, identity, lock)?;
            if !exact_existing(&root, name, expected)? {
                return Err(NewNoteError::Changed);
            }
            return Ok(NewNoteOutcome::AlreadyMatching);
        }
        Err(Errno::NOENT) => {}
        Err(error) => return Err(io::Error::from(error).into()),
    }
    let mut stage = File::from(
        openat(
            &root,
            ".",
            OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?,
    );
    stage.write_all(bytes)?;
    stage.sync_all()?;
    stage.rewind()?;
    let staged = stage.metadata()?;
    if staged.nlink() != 0 || staged.mode() & 0o077 != 0 || !hash_exact(&mut stage, expected)? {
        return Err(NewNoteError::Changed);
    }
    before_publish()?;
    let current = authorize(path, witness, identity, lock)?;
    // Kernel link never replaces an existing name, even if an unrelated
    // editor creates it after the absence observation or during staging.
    match linkat(
        CWD,
        proc_path(&stage),
        &current,
        name,
        AtFlags::SYMLINK_FOLLOW,
    ) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Err(NewNoteError::Conflict),
        Err(error) => return Err(io::Error::from(error).into()),
    }
    let published = || -> io::Result<()> {
        stage.sync_all()?;
        current.sync_all()?;
        let checked = authorize(path, witness, identity, lock)?;
        let named = pin_note(&checked, name)?.metadata()?;
        let staged = stage.metadata()?;
        if (named.dev(), named.ino()) != (staged.dev(), staged.ino())
            || !exact_existing(&checked, name, expected)?
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        authorize(path, witness, identity, lock)?;
        Ok(())
    };
    published().map_err(NewNoteError::PublicationUncertain)?;
    Ok(NewNoteOutcome::Published)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};
    struct Fixture {
        path: PathBuf,
        id: ReplicaIdentity,
        root: File,
        lock: ReplicaLock,
        witness: LocalRootWitness,
    }
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "notes-import-{}",
                crate::markdown::new_id().unwrap()
            ));
            fs::create_dir(&path).unwrap();
            let mut token = [1; 32];
            token[16..].fill(2);
            fs::write(path.join(".jwm-notes-replica"), token).unwrap();
            let id = ReplicaIdentity::decode(&token).unwrap();
            let root = open_notebook_root(&path, None).unwrap();
            let witness = LocalRootWitness::from_file(&root).unwrap();
            let lock = ReplicaLock::try_acquire(&root).unwrap();
            Self {
                path,
                id,
                root,
                lock,
                witness,
            }
        }
        fn import(
            &self,
            name: &str,
            bytes: &[u8],
            callback: impl FnMut() -> io::Result<()>,
        ) -> Result<NewNoteOutcome, NewNoteError> {
            let entry = ManifestEntry {
                bytes: bytes.len() as u64,
                digest: Sha256::digest(bytes).into(),
            };
            import_new_note(
                NewNoteTarget {
                    path: &self.path,
                    witness: self.witness,
                    identity: self.id,
                    lock: &self.lock,
                },
                name,
                &entry,
                bytes,
                callback,
            )
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn publish_exact_bytes_and_reconcile_an_unacknowledged_result_without_duplicate() {
        let f = Fixture::new();
        let body = b"\xef\xbb\xbfnew\r\n";
        assert!(matches!(
            ReplicaLock::try_acquire(&f.root),
            Err(super::super::ReplicaLockError::Busy)
        ));
        assert_eq!(
            f.import("研究.md", body, || Ok(())).unwrap(),
            NewNoteOutcome::Published
        );
        let before = fs::metadata(f.path.join("研究.md")).unwrap();
        assert_eq!(
            f.import("研究.md", body, || Ok(())).unwrap(),
            NewNoteOutcome::AlreadyMatching
        );
        assert_eq!(
            fs::metadata(f.path.join("研究.md")).unwrap().ino(),
            before.ino()
        );
        assert_eq!(fs::read(f.path.join("研究.md")).unwrap(), body);
        assert_eq!(fs::read_dir(&f.path).unwrap().count(), 2);
        assert!(matches!(
            f.import("研究.md", b"different", || Ok(())),
            Err(NewNoteError::Conflict)
        ));
        assert_eq!(fs::read(f.path.join("研究.md")).unwrap(), body);
    }

    #[test]
    fn external_create_at_publication_and_cancel_do_not_overwrite_or_leave_staging() {
        let f = Fixture::new();
        assert!(matches!(
            f.import("late.md", b"remote", || fs::write(
                f.path.join("late.md"),
                b"external"
            )),
            Err(NewNoteError::Conflict)
        ));
        assert_eq!(fs::read(f.path.join("late.md")).unwrap(), b"external");
        assert!(matches!(
            f.import("cancel.md", b"remote", || Err(
                io::ErrorKind::Interrupted.into()
            )),
            Err(NewNoteError::BeforePublication(_))
        ));
        assert!(!f.path.join("cancel.md").exists());
        assert_eq!(fs::read_dir(&f.path).unwrap().count(), 2);
    }

    #[test]
    #[ignore = "child process for deterministic interruption controls"]
    fn interrupted_import_child() {
        let path = PathBuf::from(std::env::var_os("JWM_TEST_IMPORT_ROOT").unwrap());
        let mode = std::env::var("JWM_TEST_IMPORT_EXIT").unwrap();
        let marker = PathBuf::from(std::env::var_os("JWM_TEST_IMPORT_MARKER").unwrap());
        let wait_for_kill = || -> ! {
            fs::write(&marker, &mode).unwrap();
            loop {
                std::thread::park();
            }
        };
        let root = open_notebook_root(&path, None).unwrap();
        let witness = LocalRootWitness::from_file(&root).unwrap();
        let identity = read_replica_identity(&root).unwrap();
        let lock = ReplicaLock::try_acquire(&root).unwrap();
        let body = b"body\r\n";
        let entry = ManifestEntry {
            bytes: body.len() as u64,
            digest: Sha256::digest(body).into(),
        };
        let outcome = import_new_note(
            NewNoteTarget {
                path: &path,
                witness,
                identity,
                lock: &lock,
            },
            "remote.md",
            &entry,
            body,
            || {
                if mode == "before" {
                    wait_for_kill();
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcome, NewNoteOutcome::Published);
        // Terminate without returning an operation acknowledgement or
        // dropping local guards; the OS must release them.
        wait_for_kill();
    }

    #[test]
    fn process_exit_before_link_or_after_durable_link_reconciles_without_duplicates() {
        let f = Fixture::new();
        let path = f.path.join("separate");
        fs::create_dir(&path).unwrap();
        fs::write(path.join(".jwm-notes-replica"), f.id.encode()).unwrap();
        let marker = f.path.join("checkpoint");
        let run = |mode: &str| {
            use std::{
                os::unix::process::ExitStatusExt,
                time::{Duration, Instant},
            };
            let _ = fs::remove_file(&marker);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "notes_sync::import::tests::interrupted_import_child",
                ])
                .env("JWM_TEST_IMPORT_ROOT", &path)
                .env("JWM_TEST_IMPORT_EXIT", mode)
                .env("JWM_TEST_IMPORT_MARKER", &marker)
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut reached = false;
            while Instant::now() < deadline {
                if fs::read_to_string(&marker).is_ok_and(|value| value == mode) {
                    reached = true;
                    break;
                }
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = child.kill();
            let status = child.wait().unwrap();
            assert!(
                reached,
                "child did not reach the requested publication boundary"
            );
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        };
        run("before");
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        run("after");
        let inode = fs::metadata(path.join("remote.md")).unwrap().ino();
        let root = open_notebook_root(&path, None).unwrap();
        let witness = LocalRootWitness::from_file(&root).unwrap();
        let lock = ReplicaLock::try_acquire(&root).unwrap();
        let body = b"body\r\n";
        let entry = ManifestEntry {
            bytes: body.len() as u64,
            digest: Sha256::digest(body).into(),
        };
        assert_eq!(
            import_new_note(
                NewNoteTarget {
                    path: &path,
                    witness,
                    identity: f.id,
                    lock: &lock
                },
                "remote.md",
                &entry,
                body,
                || Ok(())
            )
            .unwrap(),
            NewNoteOutcome::AlreadyMatching
        );
        assert_eq!(fs::metadata(path.join("remote.md")).unwrap().ino(), inode);
        assert_eq!(fs::read(path.join("remote.md")).unwrap(), body);
        assert_eq!(fs::read_dir(&path).unwrap().count(), 2);
    }

    #[test]
    fn matching_identity_in_a_replaced_root_does_not_authorize_publication() {
        let f = Fixture::new();
        let path = f.path.join("root");
        let retired = f.path.join("retired");
        fs::create_dir(&path).unwrap();
        fs::write(path.join(".jwm-notes-replica"), f.id.encode()).unwrap();
        let root = open_notebook_root(&path, None).unwrap();
        let witness = LocalRootWitness::from_file(&root).unwrap();
        let lock = ReplicaLock::try_acquire(&root).unwrap();
        let entry = ManifestEntry {
            bytes: 4,
            digest: Sha256::digest(b"body").into(),
        };
        let call = |data: &[u8]| {
            import_new_note(
                NewNoteTarget {
                    path: &path,
                    witness,
                    identity: f.id,
                    lock: &lock,
                },
                "new.md",
                &entry,
                data,
                || {
                    fs::rename(&path, &retired)?;
                    fs::create_dir(&path)?;
                    fs::write(path.join(".jwm-notes-replica"), f.id.encode())
                },
            )
        };
        assert!(matches!(call(b"oops"), Err(NewNoteError::Invalid)));
        assert!(!retired.exists());
        assert!(matches!(
            call(b"body"),
            Err(NewNoteError::BeforePublication(_))
        ));
        assert!(!path.join("new.md").exists());
        assert!(!retired.join("new.md").exists());
        assert_eq!(fs::read_dir(&retired).unwrap().count(), 1);
    }

    #[test]
    fn scope_identity_and_unlisted_targets_are_not_writable() {
        let f = Fixture::new();
        fs::create_dir(f.path.join("folder.md")).unwrap();
        std::os::unix::fs::symlink("missing", f.path.join("link.md")).unwrap();
        fs::write(f.path.join("first.md"), b"same").unwrap();
        fs::hard_link(f.path.join("first.md"), f.path.join("hard.md")).unwrap();
        for name in ["folder.md", "link.md", "hard.md"] {
            assert!(matches!(
                f.import(name, b"same", || Ok(())),
                Err(NewNoteError::Conflict)
            ));
        }
        for name in [
            "../escape.md",
            ".hidden.md",
            "nested/note.md",
            "binary.png",
            "",
        ] {
            assert!(matches!(
                f.import(name, b"same", || Ok(())),
                Err(NewNoteError::Invalid)
            ));
        }
        let token = f.id.encode();
        assert!(
            f.import("replaced.md", b"body", || fs::write(
                f.path.join(".jwm-notes-replica"),
                [3; 32]
            ))
            .is_err()
        );
        assert!(!f.path.join("replaced.md").exists());
        fs::write(f.path.join(".jwm-notes-replica"), token).unwrap();
        assert!(f.import("digest.md", b"body", || Ok(())).is_ok());
    }
}
