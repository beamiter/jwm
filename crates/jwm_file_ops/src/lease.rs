//! Stable, bounded request-key lock stripes for cooperating operation workers.
use crate::{Error, OperationStore, Result};
use rustix::{
    fd::{AsRawFd, OwnedFd},
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, ResolveFlags, Stat},
    io::Errno,
    process::geteuid,
};

pub(crate) const DIRECTORY: &str = "leases-v1";
const STRIPES: usize = 4096;

/// An exclusive verified request-key stripe inode. Colliding keys share a
/// stripe. Compare its identity with the recorded lease before inferring that
/// the recorded executor is absent. The guard grants no mutation authority.
#[derive(Debug)]
pub struct MutationLease {
    file: OwnedFd,
    key: [u8; 16],
    identity: jwm_file_core::FileIdentity,
    _directory: OwnedFd,
    _root: OwnedFd,
}

impl MutationLease {
    pub fn key(&self) -> [u8; 16] {
        self.key
    }

    pub fn identity(&self) -> jwm_file_core::FileIdentity {
        self.identity
    }
}

impl Drop for MutationLease {
    fn drop(&mut self) {
        // Explicitly unlock before close. A concurrent fork may have inherited
        // a CLOEXEC descriptor until exec, which must not extend this lease.
        let _ = fs::flock(&self.file, FlockOperation::Unlock);
    }
}

fn stripe(key: [u8; 16]) -> usize {
    // Issued keys store their little-endian sequence in the last eight bytes.
    // Consecutive admissions therefore occupy consecutive stripes, while keys
    // separated by 4096 conservatively contend for the same permanent file.
    usize::from(u16::from_le_bytes([key[8], key[9]])) % STRIPES
}

pub(crate) fn same_stripe(left: [u8; 16], right: [u8; 16]) -> bool {
    stripe(left) == stripe(right)
}

fn slot_name(key: [u8; 16]) -> String {
    format!("{:04x}.lock", stripe(key))
}

fn valid_name(name: &[u8]) -> bool {
    name.len() == 9
        && name[0] == b'0'
        && name[1..4]
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && &name[4..] == b".lock"
}

fn private_directory(metadata: &Stat) -> bool {
    FileType::from_raw_mode(metadata.st_mode) == FileType::Directory
        && metadata.st_uid == geteuid().as_raw()
        && metadata.st_mode & 0o7777 == 0o700
}

fn private_slot(metadata: &Stat, directory: &Stat) -> bool {
    FileType::from_raw_mode(metadata.st_mode) == FileType::RegularFile
        && metadata.st_uid == geteuid().as_raw()
        && metadata.st_mode & 0o7777 == 0o600
        && metadata.st_nlink == 1
        && metadata.st_size == 0
        && metadata.st_dev == directory.st_dev
}

fn same_identity(left: &Stat, right: &Stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

fn lease_directory(root: &OwnedFd, create: bool) -> Result<OwnedFd> {
    if !private_directory(&fs::fstat(root)?) {
        return Err(Error::UnsafeStorage);
    }
    if create {
        match fs::mkdirat(root, DIRECTORY, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let directory = fs::openat2(
        root,
        DIRECTORY,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map_err(|error| match error {
        Errno::LOOP | Errno::NOTDIR | Errno::XDEV => Error::UnsafeStorage,
        error => error.into(),
    })?;
    verify_directory(root, &directory)?;
    if create {
        // Repeat these barriers when a previous attempt may have stopped
        // after mkdir but before its directory-entry sync was confirmed.
        fs::fsync(&directory)?;
        fs::fsync(root)?;
        verify_directory(root, &directory)?;
    }
    Ok(directory)
}

fn verify_directory(root: &OwnedFd, directory: &OwnedFd) -> Result<()> {
    let held = fs::fstat(directory)?;
    let named = fs::statat(root, DIRECTORY, AtFlags::SYMLINK_NOFOLLOW)?;
    if !private_directory(&fs::fstat(root)?)
        || !private_directory(&held)
        || !private_directory(&named)
        || !same_identity(&held, &named)
    {
        return Err(Error::UnsafeStorage);
    }
    Ok(())
}

fn open_slot(directory: &OwnedFd, name: &str, create: bool) -> Result<OwnedFd> {
    if create {
        match fs::openat(
            directory,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(file) => {
                fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
                return Ok(file);
            }
            Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    // O_PATH establishes the entry type without opening FIFOs or device hooks.
    // Reopen only our verified regular inode through its held procfs link.
    let pin = fs::openat(
        directory,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let metadata = fs::fstat(&pin)?;
    if !private_slot(&metadata, &fs::fstat(directory)?) {
        return Err(Error::UnsafeStorage);
    }
    let file = fs::open(
        format!("/proc/self/fd/{}", pin.as_raw_fd()),
        (if create { OFlags::RDWR } else { OFlags::RDONLY }) | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if !same_identity(&metadata, &fs::fstat(&file)?) {
        return Err(Error::UnsafeStorage);
    }
    Ok(file)
}

fn verify_slot(directory: &OwnedFd, name: &str, file: &OwnedFd) -> Result<()> {
    let directory_metadata = fs::fstat(directory)?;
    let held = fs::fstat(file)?;
    let named = fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if !private_slot(&held, &directory_metadata)
        || !private_slot(&named, &directory_metadata)
        || !same_identity(&held, &named)
    {
        return Err(Error::UnsafeStorage);
    }
    Ok(())
}

/// Validate the optional lease namespace while opening an operation store.
/// This never creates, repairs, replaces or deletes a lease artifact.
pub(crate) fn validate_existing_directory(root: &OwnedFd) -> Result<()> {
    let directory = lease_directory(root, false)?;
    let parent = fs::fstat(&directory)?;
    let mut count = 0;
    for entry in fs::Dir::read_from(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        count += 1;
        if count > STRIPES || !valid_name(name.to_bytes()) {
            return Err(Error::UnsafeStorage);
        }
        if !private_slot(
            &fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)?,
            &parent,
        ) {
            return Err(Error::UnsafeStorage);
        }
    }
    verify_directory(root, &directory)
}

impl OperationStore {
    /// Lock one stable stripe before admission or a recovery apply. A read-only
    /// store can probe an existing slot with create=false. Missing slots and
    /// unsafe namespaces are errors, and a live/colliding holder is WouldBlock.
    /// No lease slot is ever unlinked or replaced by this protocol.
    pub fn acquire_mutation_lease(&self, key: [u8; 16], create: bool) -> Result<MutationLease> {
        if create {
            self.writable()?;
        }
        let directory = lease_directory(&self._directory, create)?;
        let root = self._directory.try_clone()?;
        let name = slot_name(key);
        let file = open_slot(&directory, &name, create)?;
        verify_slot(&directory, &name, &file)?;
        let metadata = fs::fstat(&file)?;
        let identity = jwm_file_core::FileIdentity {
            device: metadata.st_dev,
            inode: metadata.st_ino,
        };
        fs::flock(&file, FlockOperation::NonBlockingLockExclusive)?;
        let verify = (|| {
            verify_slot(&directory, &name, &file)?;
            if create {
                fs::fsync(&file)?;
                fs::fsync(&directory)?;
            }
            verify_directory(&self._directory, &directory)?;
            verify_slot(&directory, &name, &file)
        })();
        if let Err(error) = verify {
            let _ = fs::flock(&file, FlockOperation::Unlock);
            return Err(error);
        }
        Ok(MutationLease {
            file,
            key,
            identity,
            _directory: directory,
            _root: root,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::DirectoryHandle;
    use std::{
        fs as files,
        io::{self, Read, Write},
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
        process::{Child, Command, Stdio},
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "jwm-operation-lease-{}-{now}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
        fn open(&self) -> OperationStore {
            OperationStore::open(&DirectoryHandle::open(&self.0).unwrap()).unwrap()
        }
        fn reader(&self) -> OperationStore {
            OperationStore::open_existing(&DirectoryHandle::open(&self.0).unwrap())
                .unwrap()
                .unwrap()
        }
        fn directory(&self) -> PathBuf {
            self.0.join("jwm-files-operations-v1").join(DIRECTORY)
        }
        fn slot(&self, key: [u8; 16]) -> PathBuf {
            self.directory().join(slot_name(key))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.0);
        }
    }

    fn key(sequence: u64) -> [u8; 16] {
        let mut key = [7; 16];
        key[8..].copy_from_slice(&sequence.to_le_bytes());
        key
    }
    fn busy(result: Result<MutationLease>) -> bool {
        matches!(result,Err(Error::Io(error)) if error.kind()==io::ErrorKind::WouldBlock)
    }

    #[test]
    fn mutation_leases_exclude_same_scope_and_keep_the_stable_inode_after_release() {
        let fixture = Fixture::new();
        let store = fixture.open();
        let first = store.acquire_mutation_lease(key(1), true).unwrap();
        assert_eq!(first.key(), key(1));
        let identity = first.identity();
        let metadata = files::metadata(fixture.slot(key(1))).unwrap();
        assert_eq!(
            (metadata.dev(), metadata.ino()),
            (identity.device, identity.inode)
        );
        assert_eq!(metadata.mode() & 0o7777, 0o600);
        assert_eq!(
            files::metadata(fixture.directory()).unwrap().mode() & 0o7777,
            0o700
        );
        assert!(busy(store.acquire_mutation_lease(key(1), false)));
        let other = fixture.open();
        assert!(busy(other.acquire_mutation_lease(key(1), true)));
        drop(store);
        assert!(busy(other.acquire_mutation_lease(key(1), false)));
        drop(first);
        let reader = fixture.reader();
        let released = reader.acquire_mutation_lease(key(1), false).unwrap();
        assert_eq!(released.identity(), identity);
        assert_eq!(files::read_dir(fixture.directory()).unwrap().count(), 1);
    }

    #[test]
    fn readonly_lease_probes_never_create_missing_directories_or_slots() {
        let fixture = Fixture::new();
        let store = fixture.open();
        let reader = fixture.reader();
        assert!(
            matches!(reader.acquire_mutation_lease(key(1),false),Err(Error::Io(error)) if error.kind()==io::ErrorKind::NotFound)
        );
        assert!(!fixture.directory().exists());
        assert!(matches!(
            reader.acquire_mutation_lease(key(1), true),
            Err(Error::ReadOnly)
        ));
        assert!(!fixture.directory().exists());
        drop(store.acquire_mutation_lease(key(1), true).unwrap());
        assert!(
            matches!(reader.acquire_mutation_lease(key(2),false),Err(Error::Io(error)) if error.kind()==io::ErrorKind::NotFound)
        );
        assert_eq!(files::read_dir(fixture.directory()).unwrap().count(), 1);
        drop(reader.acquire_mutation_lease(key(1), false).unwrap());
    }

    #[test]
    fn lease_stripes_are_bounded_and_consecutive_sequences_do_not_collide() {
        assert_eq!(slot_name(key(0)), "0000.lock");
        assert_eq!(slot_name(key(1)), "0001.lock");
        assert_eq!(slot_name(key(4095)), "0fff.lock");
        assert_eq!(slot_name(key(4096)), "0000.lock");
        let names = (0..8192)
            .map(|sequence| slot_name(key(sequence)))
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names.len(), STRIPES);
        assert!(names.iter().all(|name| valid_name(name.as_bytes())));
        let fixture = Fixture::new();
        let store = fixture.open();
        let first = store.acquire_mutation_lease(key(1), true).unwrap();
        let adjacent = store.acquire_mutation_lease(key(2), true).unwrap();
        assert_ne!(first.identity(), adjacent.identity());
        assert!(busy(store.acquire_mutation_lease(key(4097), true)));
        drop(first);
        drop(store.acquire_mutation_lease(key(4097), true).unwrap());
        assert_eq!(files::read_dir(fixture.directory()).unwrap().count(), 2);
    }

    #[test]
    fn unsafe_lease_slots_refuse_links_special_files_modes_and_contents() {
        for variant in 0..6 {
            let fixture = Fixture::new();
            let store = fixture.open();
            drop(store.acquire_mutation_lease(key(1), true).unwrap());
            let slot = fixture.slot(key(1));
            let sentinel = fixture.0.join("sentinel");
            let contents = if variant < 2 {
                b"".as_slice()
            } else {
                b"unchanged sentinel".as_slice()
            };
            files::write(&sentinel, contents).unwrap();
            files::set_permissions(&sentinel, files::Permissions::from_mode(0o600)).unwrap();
            files::remove_file(&slot).unwrap();
            match variant {
                0 => symlink(&sentinel, &slot).unwrap(),
                1 => files::hard_link(&sentinel, &slot).unwrap(),
                2 => {
                    fs::mknodat(fs::CWD, &slot, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap()
                }
                3 => {
                    files::write(&slot, b"").unwrap();
                    files::set_permissions(&slot, files::Permissions::from_mode(0o644)).unwrap();
                }
                4 => {
                    files::write(&slot, b"foreign contents").unwrap();
                    files::set_permissions(&slot, files::Permissions::from_mode(0o600)).unwrap();
                }
                _ => files::DirBuilder::new().mode(0o700).create(&slot).unwrap(),
            }
            assert!(matches!(
                store.acquire_mutation_lease(key(1), false),
                Err(Error::UnsafeStorage)
            ));
            assert!(matches!(
                OperationStore::open_existing(&DirectoryHandle::open(&fixture.0).unwrap()),
                Err(Error::UnsafeStorage)
            ));
            assert_eq!(files::read(&sentinel).unwrap(), contents);
        }
    }

    #[test]
    fn optional_lease_namespace_refuses_unsafe_directory_and_unrecognized_names() {
        let fixture = Fixture::new();
        let store = fixture.open();
        drop(store.acquire_mutation_lease(key(1), true).unwrap());
        files::set_permissions(fixture.directory(), files::Permissions::from_mode(0o770)).unwrap();
        assert!(matches!(
            store.acquire_mutation_lease(key(1), false),
            Err(Error::UnsafeStorage)
        ));
        assert!(matches!(
            OperationStore::open_existing(&DirectoryHandle::open(&fixture.0).unwrap()),
            Err(Error::UnsafeStorage)
        ));
        files::set_permissions(fixture.directory(), files::Permissions::from_mode(0o700)).unwrap();
        files::write(fixture.directory().join("unrecognized"), b"leave in place").unwrap();
        assert!(matches!(
            OperationStore::open_existing(&DirectoryHandle::open(&fixture.0).unwrap()),
            Err(Error::UnsafeStorage)
        ));
        assert_eq!(
            files::read(fixture.directory().join("unrecognized")).unwrap(),
            b"leave in place"
        );
        files::set_permissions(
            fixture.directory().parent().unwrap(),
            files::Permissions::from_mode(0o770),
        )
        .unwrap();
        assert!(matches!(
            store.acquire_mutation_lease(key(1), false),
            Err(Error::UnsafeStorage)
        ));

        let aliased = Fixture::new();
        let store = aliased.open();
        drop(store.acquire_mutation_lease(key(1), true).unwrap());
        let held = aliased.0.join("held-lease-directory");
        files::rename(aliased.directory(), &held).unwrap();
        symlink(&held, aliased.directory()).unwrap();
        assert!(matches!(
            store.acquire_mutation_lease(key(1), false),
            Err(Error::UnsafeStorage)
        ));
        assert!(matches!(
            OperationStore::open_existing(&DirectoryHandle::open(&aliased.0).unwrap()),
            Err(Error::UnsafeStorage)
        ));
        assert_eq!(files::read(held.join(slot_name(key(1)))).unwrap(), b"");
    }

    #[test]
    fn replaced_slot_has_distinct_provenance_while_the_original_lease_is_held() {
        let fixture = Fixture::new();
        let store = fixture.open();
        let original = store.acquire_mutation_lease(key(1), true).unwrap();
        let saved = original.identity();
        files::rename(fixture.slot(key(1)), fixture.0.join("held-original-slot")).unwrap();
        let replacement = files::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(fixture.slot(key(1)))
            .unwrap();
        replacement
            .set_permissions(files::Permissions::from_mode(0o600))
            .unwrap();
        let current = store.acquire_mutation_lease(key(1), false).unwrap();
        assert_ne!(current.identity(), saved);
        assert_eq!(original.identity(), saved);
    }

    struct Writer(Child);
    impl Drop for Writer {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    const CHILD_DIRECTORY: &str = "JWM_OPS_LEASE_CHILD_DIRECTORY";
    const CHILD_TEST: &str = "lease::tests::lease_writer_child";

    #[test]
    #[ignore = "spawned only by the isolated operation-lease fixture"]
    fn lease_writer_child() {
        let directory =
            PathBuf::from(std::env::var_os(CHILD_DIRECTORY).expect("private lease fixture"));
        let store = OperationStore::open_existing(&DirectoryHandle::open(&directory).unwrap())
            .unwrap()
            .unwrap();
        let _lease = store.acquire_mutation_lease(key(5), false).unwrap();
        files::write(directory.join("writer-ready"), b"lease held").unwrap();
        let mut finish = [0];
        let _ = io::stdin().read_exact(&mut finish);
    }

    #[test]
    fn another_process_holds_the_lease_until_its_guard_is_released() {
        let fixture = Fixture::new();
        let store = fixture.open();
        let saved = store
            .acquire_mutation_lease(key(5), true)
            .unwrap()
            .identity();
        let mut writer = Writer(
            Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", CHILD_TEST])
                .env(CHILD_DIRECTORY, &fixture.0)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fixture.0.join("writer-ready").exists() {
            assert!(
                writer.0.try_wait().unwrap().is_none(),
                "lease writer exited before readiness"
            );
            assert!(
                Instant::now() < deadline,
                "lease writer did not become ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let reader = fixture.reader();
        assert!(busy(reader.acquire_mutation_lease(key(5), false)));
        writer.0.stdin.take().unwrap().write_all(b"x").unwrap();
        assert!(writer.0.wait().unwrap().success());
        let released = reader.acquire_mutation_lease(key(5), false).unwrap();
        assert_eq!(released.identity(), saved);
    }
}
