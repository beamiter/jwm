//! Owner-only move intent publication, without any source or target mutation.
use super::{MOVE_INTENT_LIMIT, MoveIntent};
use crate::{DirectoryHandle, FileIdentity};
use rustix::{
    fd::OwnedFd,
    fs::{
        self, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags, ResolveFlags, Stat,
    },
    io::Errno,
    process::geteuid,
};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::Path,
};

const ROOT: &str = ".jwm-files-move-v1";
const INTENT: &str = "intent";
const TEMP: &str = ".intent.writing";
pub const MOVE_INTENT_SLOTS: u8 = 32;
fn safe_resolution() -> ResolveFlags {
    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn private() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "move state is not private")
}

fn identity(stat: &Stat) -> FileIdentity {
    FileIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    }
}

fn named_is(parent: &OwnedFd, name: &str, held: &OwnedFd) -> io::Result<()> {
    let named = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if identity(&named) != identity(&fs::fstat(held)?) {
        return Err(invalid("move state directory changed"));
    }
    Ok(())
}

fn private_dir(parent: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    let dir = fs::openat2(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        safe_resolution(),
    )?;
    let stat = fs::fstat(&dir)?;
    if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
        return Err(private());
    }
    Ok(dir)
}

fn parent_at(parent: &DirectoryHandle, shown: &Path) -> io::Result<OwnedFd> {
    if !shown.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute move source path",
        ));
    }
    let named = DirectoryHandle::open_without_symlinks(shown)?;
    let stat = fs::fstat(&parent.fd)?;
    if named.identity() != parent.identity() || identity(&stat) != parent.identity() {
        return Err(invalid("move source directory changed"));
    }
    if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o022 != 0 {
        return Err(private());
    }
    Ok(fs::openat(
        &parent.fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

fn endpoint(parent: &OwnedFd, name: &std::ffi::OsStr, expected: FileIdentity) -> io::Result<()> {
    let stat = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || identity(&stat) != expected
    {
        return Err(invalid("move file selection changed"));
    }
    Ok(())
}

/// Reserve and sync an intent on the source volume. Does not rename either
/// endpoint or attest that their contents match. A failed call can leave
/// an occupied slot for review; retry never overwrites that record.
pub fn prepare_move_intent(
    source: &DirectoryHandle,
    displayed_source: &Path,
    intent: &MoveIntent,
) -> io::Result<u8> {
    prepare_with(source, displayed_source, intent, |fd| Ok(fs::fsync(fd)?))
}

fn prepare_with(
    source: &DirectoryHandle,
    displayed_source: &Path,
    intent: &MoveIntent,
    mut sync: impl FnMut(&OwnedFd) -> io::Result<()>,
) -> io::Result<u8> {
    let bytes = intent
        .encode()
        .ok_or_else(|| invalid("invalid move intent"))?;
    if source.identity() != intent.source_parent {
        return Err(invalid("move source directory changed"));
    }
    let parent = parent_at(source, displayed_source)?;
    endpoint(&parent, &intent.source_name, intent.source_file)?;
    let target = DirectoryHandle::open_without_symlinks(&intent.destination_path)?;
    if target.identity() != intent.destination_parent {
        return Err(invalid("move target directory changed"));
    }
    endpoint(
        &target.fd,
        &intent.destination_name,
        intent.destination_file,
    )?;
    match fs::mkdirat(&parent, ROOT, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let root = private_dir(&parent, ROOT)?;
    // One source may have several historical slots. Coordinate on the root,
    // not a slot number. Readers remain independent and non-mutating.
    let _guard =
        crate::scoped_flock::ScopedFlock::lock(&root, FlockOperation::NonBlockingLockExclusive)?;
    named_is(&parent_at(source, displayed_source)?, ROOT, &root)?;
    endpoint(&parent, &intent.source_name, intent.source_file)?;
    for slot in 0..MOVE_INTENT_SLOTS {
        let name = format!("{slot:02}");
        match fs::mkdirat(&root, name.as_str(), Mode::RWXU) {
            Ok(()) => {}
            Err(Errno::EXIST) => continue,
            Err(error) => return Err(error.into()),
        }
        let dir = private_dir(&root, &name)?;
        let fd = fs::openat(
            &dir,
            TEMP,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        let mut file = File::from(fd);
        fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::renameat_with(&dir, TEMP, &dir, INTENT, RenameFlags::NOREPLACE)?;
        sync(&dir)?;
        sync(&root)?;
        sync(&parent)?;
        let current = parent_at(source, displayed_source)?;
        named_is(&current, ROOT, &root)?;
        named_is(&root, &name, &dir)?;
        endpoint(&current, &intent.source_name, intent.source_file)?;
        let target = DirectoryHandle::open_without_symlinks(&intent.destination_path)?;
        if target.identity() != intent.destination_parent {
            return Err(invalid("move target directory changed"));
        }
        endpoint(
            &target.fd,
            &intent.destination_name,
            intent.destination_file,
        )?;
        return Ok(slot);
    }
    Err(io::Error::new(
        io::ErrorKind::StorageFull,
        "move intent slots are full",
    ))
}

/// Read one source-local recovery record without creating or editing state.
/// Slot metadata is historical; it is not permission to rename or clean up.
pub fn read_move_intent(
    source: &DirectoryHandle,
    displayed_source: &Path,
    slot: u8,
) -> io::Result<MoveIntent> {
    if slot >= MOVE_INTENT_SLOTS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unknown move slot",
        ));
    }
    let parent = parent_at(source, displayed_source)?;
    let root = private_dir(&parent, ROOT)?;
    let name = format!("{slot:02}");
    let dir = private_dir(&root, &name)?;
    let value = decode_record(&dir)?;
    require_source_parent(&value, source.identity())?;
    named_is(&parent_at(source, displayed_source)?, ROOT, &root)?;
    named_is(&root, &name, &dir)?;
    Ok(value)
}

fn private_record(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        && stat.st_uid == geteuid().as_raw()
        && stat.st_mode & 0o7777 == 0o600
        && stat.st_nlink == 1
}

fn decode_record(dir: &OwnedFd) -> io::Result<MoveIntent> {
    let pin = fs::openat2(
        dir,
        INTENT,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        safe_resolution(),
    )?;
    let stat = fs::fstat(&pin)?;
    if !private_record(&stat) {
        return Err(private());
    }
    let mut bytes = Vec::new();
    File::open(format!("/proc/self/fd/{}", pin.as_raw_fd()))?
        .take(MOVE_INTENT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    named_is(dir, INTENT, &pin)?;
    if crate::copy::content_observation(&stat)
        != crate::copy::content_observation(&fs::fstat(&pin)?)
    {
        return Err(invalid("move intent changed during read"));
    }
    MoveIntent::decode(&bytes).ok_or_else(|| invalid("invalid move intent"))
}

fn require_source_parent(value: &MoveIntent, source_parent: FileIdentity) -> io::Result<()> {
    if value.source_parent != source_parent {
        return Err(invalid(
            "move record belongs to a different source directory",
        ));
    }
    Ok(())
}

/// Read-only status for one numbered source-local recovery slot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MoveIntentSlot {
    /// No entry observed for this number. This does not reserve it.
    Free,
    /// A private reservation has no final record. A writer may still be active.
    Unpublished,
    /// Readable historical metadata, with no durability or recovery authority.
    Historical(MoveIntent),
    /// Occupied by a private, parseable record bound to a different parent.
    /// No endpoint information or authority to rebind is returned.
    UnverifiedParent,
    /// Occupied by unknown, malformed, changing, or unreadable state.
    Occupied,
}

/// Observe the 32 numbered names without creating, reserving, or cleaning up
/// anything. Results are observations only, not a lock or atomic snapshot.
pub fn inventory_move_intents(
    source: &DirectoryHandle,
    displayed_source: &Path,
) -> io::Result<[MoveIntentSlot; MOVE_INTENT_SLOTS as usize]> {
    let parent = parent_at(source, displayed_source)?;
    let root = match private_dir(&parent, ROOT) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let current = parent_at(source, displayed_source)?;
            return match fs::statat(&current, ROOT, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => Ok(std::array::from_fn(|_| MoveIntentSlot::Free)),
                Err(error) => Err(error.into()),
                Ok(_) => Err(invalid("move state root appeared during inventory")),
            };
        }
        Err(error) => return Err(error),
    };
    let start = crate::copy::content_observation(&fs::fstat(&root)?);
    let slots = std::array::from_fn(|slot| {
        let name = format!("{slot:02}");
        match fs::statat(&root, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => MoveIntentSlot::Free,
            Ok(stat) => inspect_slot(&root, &name, identity(&stat), source.identity())
                .unwrap_or(MoveIntentSlot::Occupied),
            Err(_) => MoveIntentSlot::Occupied,
        }
    });
    named_is(&parent_at(source, displayed_source)?, ROOT, &root)?;
    if start != crate::copy::content_observation(&fs::fstat(&root)?) {
        return Err(invalid("move state root changed during inventory"));
    }
    Ok(slots)
}

fn inspect_slot(
    root: &OwnedFd,
    name: &str,
    expected: FileIdentity,
    source_parent: FileIdentity,
) -> io::Result<MoveIntentSlot> {
    let dir = private_dir(root, name)?;
    let stat = fs::fstat(&dir)?;
    if identity(&stat) != expected {
        return Err(invalid("move slot replaced during inventory"));
    }
    let start = crate::copy::content_observation(&stat);
    let mut entry = None;
    for item in Dir::read_from(&dir)? {
        let item = item?;
        let kind = match item.file_name().to_bytes() {
            b"." | b".." => continue,
            b"intent" => true,
            b".intent.writing" => false,
            _ => return Ok(MoveIntentSlot::Occupied),
        };
        if entry.replace(kind).is_some() {
            return Ok(MoveIntentSlot::Occupied);
        }
    }
    let status = match entry {
        Some(true) => {
            let value = decode_record(&dir)?;
            if value.source_parent == source_parent {
                MoveIntentSlot::Historical(value)
            } else {
                MoveIntentSlot::UnverifiedParent
            }
        }
        Some(false) => {
            let stat = fs::statat(&dir, TEMP, AtFlags::SYMLINK_NOFOLLOW)?;
            if !private_record(&stat) {
                return Ok(MoveIntentSlot::Occupied);
            }
            MoveIntentSlot::Unpublished
        }
        None => MoveIntentSlot::Unpublished,
    };
    named_is(root, name, &dir)?;
    if start != crate::copy::content_observation(&fs::fstat(&dir)?) {
        return Err(invalid("move slot changed during inventory"));
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs as files;
    use std::os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    };
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture {
        root: PathBuf,
        from: PathBuf,
        to: PathBuf,
        held: DirectoryHandle,
        intent: MoveIntent,
    }

    impl Fixture {
        fn new() -> Self {
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("jwm-move-intent-{}-{time}", std::process::id()));
            files::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let from = root.join("from");
            let to = root.join("to");
            files::create_dir(&from).unwrap();
            files::create_dir(&to).unwrap();
            let held = DirectoryHandle::open(&from).unwrap();
            let source_name = OsString::from_vec(b"chosen-\xff".to_vec());
            let destination_name = OsString::from_vec(b"copy-\x80".to_vec());
            files::write(from.join(&source_name), b"source").unwrap();
            files::write(to.join(&destination_name), b"target").unwrap();
            let file_id = |path: &Path| {
                let stat = files::symlink_metadata(path).unwrap();
                FileIdentity {
                    device: stat.dev(),
                    inode: stat.ino(),
                }
            };
            let intent = MoveIntent {
                source_parent: held.identity(),
                source_file: file_id(&from.join(&source_name)),
                source_name,
                destination_parent: file_id(&to),
                destination_file: file_id(&to.join(&destination_name)),
                destination_path: to.clone(),
                destination_name,
            };
            Self {
                root,
                from,
                to,
                held,
                intent,
            }
        }

        fn unchanged(&self) {
            assert_eq!(
                files::read(self.from.join(&self.intent.source_name)).unwrap(),
                b"source"
            );
            assert_eq!(
                files::read(self.to.join(&self.intent.destination_name)).unwrap(),
                b"target"
            );
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.root);
        }
    }

    const CHILD_FIXTURE: &str = "JWM_FILE_CORE_MOVE_INTENT_CHILD_FIXTURE";
    const KILLED_CHILD: &str = "move_intent::storage::tests::move_intent_killed_writer_child";

    struct WriterProcess(std::process::Child);

    impl Drop for WriterProcess {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    #[test]
    #[ignore = "spawned only by the private interrupted-writer fixture"]
    fn move_intent_killed_writer_child() {
        let Some(root) = std::env::var_os(CHILD_FIXTURE).map(PathBuf::from) else {
            return;
        };
        let temp = std::env::temp_dir().canonicalize().unwrap();
        assert_eq!(root.parent(), Some(temp.as_path()));
        assert!(
            root.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("jwm-move-intent-"))
        );
        let source = root.join("from");
        let held = DirectoryHandle::open(&source).unwrap();
        let intent = MoveIntent::decode(&files::read(root.join("seed")).unwrap()).unwrap();
        assert_eq!(intent.destination_path, root.join("to"));
        // The file has been synced and renamed, but the first directory
        // sync has not happened. Keep the real root flock held until death.
        let _ = prepare_with(&held, &source, &intent, |_| {
            files::File::create_new(root.join("published")).unwrap();
            loop {
                std::thread::park();
            }
        });
        panic!("setup did not reach the post-publication sync boundary");
    }

    #[test]
    fn move_intent_survives_writer_exit_and_releases_guard_without_reusing_slot() {
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::{Command, Stdio};
        use std::thread;
        use std::time::{Duration, Instant};

        let fixture = Fixture::new();
        let bytes = fixture.intent.encode().unwrap();
        files::write(fixture.root.join("seed"), &bytes).unwrap();
        let mut writer = WriterProcess(
            Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", KILLED_CHILD])
                .env(CHILD_FIXTURE, &fixture.root)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let published = fixture.root.join("published");
        let deadline = Instant::now() + Duration::from_secs(12);
        while !published.exists() {
            assert!(
                writer.0.try_wait().unwrap().is_none(),
                "writer exited before the post-publication barrier"
            );
            assert!(
                Instant::now() < deadline,
                "writer never reached the barrier"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let slot = fixture.from.join(ROOT).join("00").join(INTENT);
        assert_eq!(files::read(&slot).unwrap(), bytes);
        let held = DirectoryHandle::open(&fixture.from).unwrap();
        let error = prepare_move_intent(&held, &fixture.from, &fixture.intent).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        drop(held);
        assert!(!fixture.from.join(ROOT).join("01").exists());

        writer.0.kill().unwrap();
        let status = writer.0.wait().unwrap();
        assert_eq!(status.signal(), Some(9), "writer did not end by SIGKILL");
        let reopened = DirectoryHandle::open(&fixture.from).unwrap();
        assert_eq!(
            read_move_intent(&reopened, &fixture.from, 0).unwrap(),
            fixture.intent
        );
        assert_eq!(
            prepare_move_intent(&reopened, &fixture.from, &fixture.intent).unwrap(),
            1
        );
        assert_eq!(
            read_move_intent(&reopened, &fixture.from, 1).unwrap(),
            fixture.intent
        );
        assert_eq!(files::read(slot).unwrap(), bytes);
        fixture.unchanged();
    }

    #[test]
    fn move_intent_preserves_native_names_in_an_exact_bounded_frame() {
        let f = Fixture::new();
        let bytes = f.intent.encode().unwrap();
        assert_eq!(MoveIntent::decode(&bytes), Some(f.intent.clone()));
        for len in 0..bytes.len() {
            assert!(MoveIntent::decode(&bytes[..len]).is_none());
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(MoveIntent::decode(&trailing).is_none());
        let mut old_magic = bytes;
        old_magic[0] ^= 0xff;
        assert!(MoveIntent::decode(&old_magic).is_none());
        let mut invalid = f.intent.clone();
        invalid.source_name = "nested/name".into();
        assert!(invalid.encode().is_none());
        invalid.source_name = "a\0b".into();
        assert!(invalid.encode().is_none());
        invalid.source_name = f.intent.source_name.clone();
        invalid.destination_path = "relative".into();
        assert!(invalid.encode().is_none());
        assert!(!f.from.join(ROOT).exists());
    }

    #[test]
    fn move_review_reports_equal_or_different_without_editing_either_file() {
        use crate::{Cancellation, ContentMatch, review_move_intent_contents};

        let f = Fixture::new();
        let slot = prepare_move_intent(&f.held, &f.from, &f.intent).unwrap();
        let cancel = Cancellation::default();
        assert_eq!(
            review_move_intent_contents(&f.held, &f.from, slot, &f.intent, &cancel).unwrap(),
            ContentMatch::Different
        );
        f.unchanged();

        let destination = f.to.join(&f.intent.destination_name);
        files::write(&destination, b"source").unwrap();
        assert_eq!(
            review_move_intent_contents(&f.held, &f.from, slot, &f.intent, &cancel).unwrap(),
            ContentMatch::Equal
        );
        assert_eq!(files::read(&destination).unwrap(), b"source");
        assert_eq!(
            files::read(f.from.join(&f.intent.source_name)).unwrap(),
            b"source"
        );
        assert_eq!(read_move_intent(&f.held, &f.from, slot).unwrap(), f.intent);
    }

    #[test]
    fn move_review_rejects_stale_record_replaced_endpoint_and_cancelled_work() {
        use crate::{Cancellation, ContentVerifyError, review_move_intent_contents};

        let f = Fixture::new();
        let slot = prepare_move_intent(&f.held, &f.from, &f.intent).unwrap();
        let cancel = Cancellation::default();
        let mut stale = f.intent.clone();
        stale.destination_name = "another-name".into();
        assert!(matches!(
            review_move_intent_contents(&f.held, &f.from, slot, &stale, &cancel),
            Err(ContentVerifyError::SelectionChanged)
        ));

        let target = f.to.join(&f.intent.destination_name);
        let old = f.to.join("old-target");
        files::rename(&target, &old).unwrap();
        files::write(&target, b"source").unwrap();
        assert!(matches!(
            review_move_intent_contents(&f.held, &f.from, slot, &f.intent, &cancel),
            Err(ContentVerifyError::SelectionChanged)
        ));
        cancel.cancel();
        assert!(matches!(
            review_move_intent_contents(&f.held, &f.from, slot, &f.intent, &cancel),
            Err(ContentVerifyError::Cancelled)
        ));
        assert_eq!(files::read(&old).unwrap(), b"target");
        assert_eq!(files::read(&target).unwrap(), b"source");
        assert_eq!(
            files::read(f.from.join(&f.intent.source_name)).unwrap(),
            b"source"
        );
    }

    #[test]
    fn move_intent_explicit_create_syncs_then_reopens_without_editing_endpoints() {
        let f = Fixture::new();
        assert_eq!(
            read_move_intent(&f.held, &f.from, 0).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!f.from.join(ROOT).exists());
        let slot = prepare_move_intent(&f.held, &f.from, &f.intent).unwrap();
        assert_eq!(slot, 0);
        let reopened = DirectoryHandle::open(&f.from).unwrap();
        assert_eq!(
            read_move_intent(&reopened, &f.from, slot).unwrap(),
            f.intent
        );
        assert_eq!(files::read_dir(f.from.join(ROOT)).unwrap().count(), 1);
        f.unchanged();
    }

    #[test]
    fn move_intent_writers_contend_at_the_same_source_root_and_release_on_error() {
        let f = Fixture::new();
        let other = DirectoryHandle::open(&f.from).unwrap();
        let mut contender_checked = false;
        let error = prepare_with(&f.held, &f.from, &f.intent, |_| {
            let contender = prepare_move_intent(&other, &f.from, &f.intent).unwrap_err();
            assert_eq!(contender.kind(), io::ErrorKind::WouldBlock);
            contender_checked = true;
            Err(io::Error::other("injected sync failure"))
        })
        .unwrap_err();
        assert!(contender_checked);
        assert_eq!(error.to_string(), "injected sync failure");
        let root = f.from.join(ROOT);
        assert_eq!(files::read_dir(&root).unwrap().count(), 1);
        assert_eq!(read_move_intent(&other, &f.from, 0).unwrap(), f.intent);

        assert_eq!(prepare_move_intent(&other, &f.from, &f.intent).unwrap(), 1);
        assert_eq!(read_move_intent(&f.held, &f.from, 0).unwrap(), f.intent);
        f.unchanged();
    }

    #[test]
    fn move_intent_sync_failure_keeps_record_and_retry_never_replaces_it() {
        let f = Fixture::new();
        let mut synced = Vec::new();
        let failure = prepare_with(&f.held, &f.from, &f.intent, |fd| {
            let observed = fs::fstat(fd)?;
            synced.push(identity(&observed));
            if synced.len() == 3 {
                return Err(io::Error::other("injected source parent sync failure"));
            }
            Ok(fs::fsync(fd)?)
        });
        assert_eq!(
            failure.unwrap_err().to_string(),
            "injected source parent sync failure"
        );
        assert_eq!(synced.len(), 3);
        assert_ne!(synced[0], synced[1]);
        assert_eq!(synced[2], f.held.identity());
        assert_eq!(read_move_intent(&f.held, &f.from, 0).unwrap(), f.intent);
        let original = files::read(f.from.join(ROOT).join("00").join(INTENT)).unwrap();
        assert_eq!(prepare_move_intent(&f.held, &f.from, &f.intent).unwrap(), 1);
        assert_eq!(
            files::read(f.from.join(ROOT).join("00").join(INTENT)).unwrap(),
            original
        );
        f.unchanged();
    }

    #[test]
    fn move_intent_rejects_aliased_state_and_stale_destination() {
        let f = Fixture::new();
        let path = f.from.join(ROOT);
        symlink(&f.to, &path).unwrap();
        assert!(prepare_move_intent(&f.held, &f.from, &f.intent).is_err());
        assert!(read_move_intent(&f.held, &f.from, 0).is_err());
        assert_eq!(files::read_dir(&f.to).unwrap().count(), 1);
        files::remove_file(&path).unwrap();
        let leaf = f.to.join(&f.intent.destination_name);
        files::rename(&leaf, f.to.join("retired")).unwrap();
        files::write(&leaf, b"target").unwrap();
        assert!(prepare_move_intent(&f.held, &f.from, &f.intent).is_err());
        assert!(!path.exists());
        f.unchanged();
    }

    #[test]
    fn move_inventory_does_not_create_state_and_rejects_untrusted_root() {
        let f = Fixture::new();
        let root = f.from.join(ROOT);
        let slots = inventory_move_intents(&f.held, &f.from).unwrap();
        assert!(slots.iter().all(|slot| *slot == MoveIntentSlot::Free));
        assert!(!root.exists());

        symlink(&f.to, &root).unwrap();
        assert!(inventory_move_intents(&f.held, &f.from).is_err());
        files::remove_file(&root).unwrap();
        files::create_dir(&root).unwrap();
        files::set_permissions(&root, files::Permissions::from_mode(0o755)).unwrap();
        assert!(inventory_move_intents(&f.held, &f.from).is_err());
        assert_eq!(files::read_dir(&root).unwrap().count(), 0);
        f.unchanged();
    }

    #[test]
    fn move_inventory_marks_parent_mismatch_without_rebinding_or_freeing_slot() {
        use crate::{Cancellation, review_move_intent_contents};

        let f = Fixture::new();
        let slot = prepare_move_intent(&f.held, &f.from, &f.intent).unwrap();
        let record = f.from.join(ROOT).join("00").join(INTENT);
        let mut detached = f.intent.clone();
        detached.source_parent.device ^= 1;
        detached.source_file.device ^= 1;
        let bytes = detached.encode().unwrap();
        files::write(&record, &bytes).unwrap();

        let slots = inventory_move_intents(&f.held, &f.from).unwrap();
        assert_eq!(slots[usize::from(slot)], MoveIntentSlot::UnverifiedParent);
        assert_eq!(
            read_move_intent(&f.held, &f.from, slot).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let cancel = Cancellation::default();
        let result = review_move_intent_contents(&f.held, &f.from, slot, &detached, &cancel);
        assert!(result.is_err());
        assert_eq!(prepare_move_intent(&f.held, &f.from, &f.intent).unwrap(), 1);
        assert_eq!(files::read(record).unwrap(), bytes);
        f.unchanged();
    }

    #[test]
    fn move_inventory_lists_a_source_record_when_the_destination_is_gone() {
        use crate::{Cancellation, ContentVerifyError, review_move_intent_contents};

        let f = Fixture::new();
        let slot = prepare_move_intent(&f.held, &f.from, &f.intent).unwrap();
        let saved = f.root.join("destination-offline");
        files::rename(&f.to, &saved).unwrap();

        let slots = inventory_move_intents(&f.held, &f.from).unwrap();
        assert_eq!(
            slots[usize::from(slot)],
            MoveIntentSlot::Historical(f.intent.clone())
        );
        let cancel = Cancellation::default();
        let result = review_move_intent_contents(&f.held, &f.from, slot, &f.intent, &cancel);
        assert!(matches!(result, Err(ContentVerifyError::SelectionChanged)));
        assert!(!f.to.exists());
        assert_eq!(
            files::read(saved.join(&f.intent.destination_name)).unwrap(),
            b"target"
        );
        assert_eq!(
            files::read(f.from.join(&f.intent.source_name)).unwrap(),
            b"source"
        );
    }

    #[test]
    fn move_inventory_distinguishes_free_unpublished_historical_and_foreign_slots() {
        let f = Fixture::new();
        let root = f.from.join(ROOT);
        let failure = prepare_with(&f.held, &f.from, &f.intent, |_| {
            Err(io::Error::other("intent dir sync failed"))
        });
        assert!(failure.is_err());

        for name in ["01", "02", "04", "05", "06"] {
            files::DirBuilder::new()
                .mode(0o700)
                .create(root.join(name))
                .unwrap();
        }
        let write = |path: &Path, data: &[u8]| {
            files::write(path, data).unwrap();
            files::set_permissions(path, files::Permissions::from_mode(0o600)).unwrap();
        };
        write(&root.join("02").join(TEMP), b"partial");
        files::write(root.join("03"), b"foreign").unwrap();
        write(&root.join("04").join(INTENT), b"malformed");
        files::write(root.join("05").join("unknown"), b"unknown").unwrap();
        symlink(
            f.from.join(&f.intent.source_name),
            root.join("06").join(TEMP),
        )
        .unwrap();

        let slots = inventory_move_intents(&f.held, &f.from).unwrap();
        assert_eq!(slots[0], MoveIntentSlot::Historical(f.intent.clone()));
        assert!(
            slots[1..3]
                .iter()
                .all(|slot| *slot == MoveIntentSlot::Unpublished)
        );
        assert!(
            slots[3..7]
                .iter()
                .all(|slot| *slot == MoveIntentSlot::Occupied)
        );
        assert!(slots[7..].iter().all(|slot| *slot == MoveIntentSlot::Free));
        assert_eq!(files::read_dir(&root).unwrap().count(), 7);
        assert_eq!(files::read(root.join("02").join(TEMP)).unwrap(), b"partial");
        assert_eq!(files::read(root.join("03")).unwrap(), b"foreign");
        assert_eq!(prepare_move_intent(&f.held, &f.from, &f.intent).unwrap(), 7);
        f.unchanged();
    }

    #[test]
    fn move_intent_refuses_full_slots_without_reusing_foreign_names() {
        let f = Fixture::new();
        let root = f.from.join(ROOT);
        files::DirBuilder::new().mode(0o700).create(&root).unwrap();
        for i in 0..MOVE_INTENT_SLOTS {
            files::write(root.join(format!("{i:02}")), b"foreign").unwrap();
        }
        assert_eq!(
            prepare_move_intent(&f.held, &f.from, &f.intent)
                .unwrap_err()
                .kind(),
            io::ErrorKind::StorageFull
        );
        assert_eq!(files::read(root.join("00")).unwrap(), b"foreign");
        assert_eq!(
            files::read_dir(root).unwrap().count(),
            usize::from(MOVE_INTENT_SLOTS)
        );
        f.unchanged();
    }
}
