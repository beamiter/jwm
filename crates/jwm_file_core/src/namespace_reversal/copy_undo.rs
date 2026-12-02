//! Retained regular copy namespace reversal. No payload is deleted.
use super::*;
use crate::Cancellation;
use std::io::Read;

pub const COPY_UNDO_VAULT: &str = ".jwm-files-copy-undo-v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CopyUndoProof {
    pub output: NamespaceObservation,
    pub digest: [u8; 32],
    pub vault: FileIdentity,
}

fn mount(fd: &impl rustix::fd::AsFd) -> io::Result<u64> {
    let stat = fs::statx(fd, "", AtFlags::EMPTY_PATH, fs::StatxFlags::MNT_ID)?;
    if stat.stx_mask & fs::StatxFlags::MNT_ID.bits() == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(stat.stx_mnt_id)
}

fn vault(parent: &DirectoryHandle, create: bool) -> io::Result<DirectoryHandle> {
    crate::tree_copy_stage::check_destination_protection(parent)?;
    if create {
        match fs::mkdirat(&parent.fd, COPY_UNDO_VAULT, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let held = DirectoryHandle::from_directory_fd(fs::openat2(
        &parent.fd,
        COPY_UNDO_VAULT,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?)?;
    let stat = fs::fstat(&held.fd)?;
    if stat.st_mode & 0o7777 != 0o700
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || held.identity().device != parent.identity().device
        || mount(&held.fd)? != mount(&parent.fd)?
    {
        return Err(changed("copy undo vault protection changed"));
    }
    if create {
        held.sync_entries()?;
        parent.sync_entries()?;
    }
    Ok(held)
}

fn hash(
    pin: &OwnedFd,
    expected: NamespaceObservation,
    cancel: &Cancellation,
) -> io::Result<[u8; 32]> {
    if FileType::from_raw_mode(expected.mode) != FileType::RegularFile || expected.links != 1 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    if NamespaceObservation::from_stat(&fs::fstat(pin)?) != Some(expected) {
        return Err(changed("copy undo file changed"));
    }
    let mut file = std::fs::File::from(fs::open(
        crate::copy::fd_path(pin),
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if NamespaceObservation::from_stat(&fs::fstat(&file)?) != Some(expected) {
        return Err(changed("copy undo readable pin changed"));
    }
    let mut sha = crate::checksum::Sha256::new();
    let mut buffer = [0; 128 * 1024];
    let mut remaining = expected.metadata.size;
    while remaining != 0 {
        cancel
            .check()
            .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count])?;
        sha.update(&buffer[..count]);
        remaining -= count as u64;
    }
    if file.read(&mut buffer[..1])? != 0
        || NamespaceObservation::from_stat(&fs::fstat(pin)?) != Some(expected)
        || NamespaceObservation::from_stat(&fs::fstat(&file)?) != Some(expected)
    {
        return Err(changed("copy undo file changed while hashing"));
    }
    Ok(sha.finalize())
}

impl DirectoryHandle {
    pub fn prepare_copy_undo_proof(
        &self,
        displayed_target_parent: &Path,
        published_name: &OsStr,
        expected: NamespaceObservation,
        cancel: &Cancellation,
    ) -> io::Result<CopyUndoProof> {
        cancel
            .check()
            .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
        if !crate::mkdir::single_name(published_name) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let entry = Entry::open(
            &displayed_target_parent.join(published_name),
            self.identity(),
        )?;
        let held = vault(self, true)?;
        let pin = fs::openat(
            &self.fd,
            published_name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        if observe_named_pin(self, published_name, &pin)? != expected {
            return Err(changed("copy output changed"));
        }
        if mount(&pin)? != mount(&self.fd)? || mount(&entry.parent.fd)? != mount(&self.fd)? {
            return Err(Errno::XDEV.into());
        }
        crate::tree_copy_stage::check_destination_protection(self)?
            .require_confined_tree(crate::tree_copy_stage::confined_output(expected, []))?;
        let digest = hash(&pin, expected, cancel)?;
        entry.verify_parent()?;
        if observe_named_pin(self, published_name, &pin)? != expected
            || vault(self, false)?.identity() != held.identity()
        {
            return Err(changed("copy undo binding changed"));
        }
        Ok(CopyUndoProof {
            output: expected,
            digest,
            vault: held.identity(),
        })
    }
}

fn verify_vault(prepared: &Prepared, proof: &CopyUndoProof) -> io::Result<()> {
    let (plain, private) = if prepared.source.parent.identity() == proof.vault {
        (&prepared.destination, &prepared.source)
    } else if prepared.destination.parent.identity() == proof.vault {
        (&prepared.source, &prepared.destination)
    } else {
        return Err(changed("copy undo request has no bound vault"));
    };
    crate::tree_copy_stage::check_destination_protection(&plain.parent)?
        .require_confined_tree(crate::tree_copy_stage::confined_output(proof.output, []))?;
    if mount(&prepared.pin)? != mount(&prepared.source.parent.fd)?
        || mount(&prepared.source.parent.fd)? != mount(&prepared.destination.parent.fd)?
    {
        return Err(Errno::XDEV.into());
    }
    if private.parent_path != plain.parent_path.join(COPY_UNDO_VAULT)
        || vault(&plain.parent, false)?.identity() != proof.vault
    {
        return Err(changed("copy undo vault route changed"));
    }
    Ok(())
}

fn prepare(request: &NamespaceReversalRequest, proof: &CopyUndoProof) -> io::Result<Prepared> {
    let mut original = proof.output;
    original.metadata.ctime_seconds = request.expected.metadata.ctime_seconds;
    original.metadata.ctime_nanos = request.expected.metadata.ctime_nanos;
    if original != request.expected {
        return Err(changed("copy undo output witness changed"));
    }
    let prepared = Prepared::open(request)?;
    verify_vault(&prepared, proof)?;
    Ok(prepared)
}

pub fn reverse_copy_namespace_checkpointed(
    request: &NamespaceReversalRequest,
    proof: &CopyUndoProof,
    checkpoint: &dyn Fn() -> io::Result<()>,
) -> io::Result<NamespaceReversalOutcome> {
    let prepared = prepare(request, proof)?;
    checkpoint()?;
    verify_vault(&prepared, proof)?;
    if hash(&prepared.pin, request.expected, &Cancellation::default())? != proof.digest {
        return Err(changed("copy undo content changed after checkpoint"));
    }
    verify_vault(&prepared, proof)?;
    prepared.verify_before_publish(request.expected)?;
    match rename(&prepared.source, &prepared.destination) {
        Ok(()) => Ok(
            match (|| {
                let observed = prepared.confirm(&DirectoryHandle::sync_entries)?;
                verify_vault(&prepared, proof)?;
                if hash(&prepared.pin, observed, &Cancellation::default())? != proof.digest {
                    return Err(changed("copy undo content changed after rename"));
                }
                verify_vault(&prepared, proof)?;
                if observe_named_pin(
                    &prepared.destination.parent,
                    &prepared.destination.name,
                    &prepared.pin,
                )? != observed
                {
                    return Err(changed("copy undo output changed after digest"));
                }
                Ok(observed)
            })() {
                Ok(observed) => NamespaceReversalOutcome::Confirmed(observed),
                Err(error) => NamespaceReversalOutcome::AppliedUnverified(error),
            },
        ),
        Err(error)
            if definitive_rejection(error)
                && prepared.unchanged_after_rejection(request.expected).is_ok() =>
        {
            Err(error.into())
        }
        Err(error) => Ok(NamespaceReversalOutcome::PublicationUnconfirmed(
            error.into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs as files,
        os::unix::fs::{PermissionsExt, symlink},
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jwm-copy-undo-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::create_dir(&path).unwrap();
            files::set_permissions(&path, files::Permissions::from_mode(0o700)).unwrap();
            files::write(path.join("copy"), b"original copied bytes").unwrap();
            Self(path)
        }
        fn setup(&self) -> (CopyUndoProof, NamespaceReversalRequest) {
            let parent = DirectoryHandle::open(&self.0).unwrap();
            let pin = fs::openat(
                &parent.fd,
                "copy",
                OFlags::PATH | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .unwrap();
            let expected = observe_named_pin(&parent, OsStr::new("copy"), &pin).unwrap();
            let proof = parent
                .prepare_copy_undo_proof(
                    &self.0,
                    OsStr::new("copy"),
                    expected,
                    &Cancellation::default(),
                )
                .unwrap();
            let request = NamespaceReversalRequest {
                source: self.0.join("copy"),
                source_parent: parent.identity(),
                destination: self.0.join(COPY_UNDO_VAULT).join("operation-1"),
                destination_parent: proof.vault,
                expected,
            };
            (proof, request)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn copy_undo_redo_retains_exact_inode_without_original_source() {
        let f = Fixture::new();
        let (proof, request) = f.setup();
        let NamespaceReversalOutcome::Confirmed(observed) =
            reverse_copy_namespace_checkpointed(&request, &proof, &|| Ok(())).unwrap()
        else {
            panic!("unconfirmed undo")
        };
        assert!(!request.source.exists());
        assert_eq!(
            files::read(&request.destination).unwrap(),
            b"original copied bytes"
        );
        let redo = NamespaceReversalRequest {
            source: request.destination.clone(),
            source_parent: proof.vault,
            destination: request.source.clone(),
            destination_parent: request.source_parent,
            expected: observed,
        };
        let NamespaceReversalOutcome::Confirmed(restored) =
            reverse_copy_namespace_checkpointed(&redo, &proof, &|| Ok(())).unwrap()
        else {
            panic!("unconfirmed redo")
        };
        assert_eq!(restored.metadata.file, proof.output.metadata.file);
        assert_eq!(
            files::read(&redo.destination).unwrap(),
            b"original copied bytes"
        );
        assert!(reverse_copy_namespace_checkpointed(&redo, &proof, &|| Ok(())).is_err());
    }
    #[test]
    fn copy_undo_refuses_changed_content_links_and_conflicts_without_removal() {
        for damage in ["content", "link", "conflict", "vault", "digest"] {
            let f = Fixture::new();
            let (mut proof, request) = f.setup();
            match damage {
                "digest" => proof.digest[0] ^= 1,
                "content" => files::write(&request.source, b"modified copied bytes").unwrap(),
                "link" => files::hard_link(&request.source, f.0.join("alias")).unwrap(),
                "conflict" => files::write(&request.destination, b"foreign").unwrap(),
                _ => files::set_permissions(
                    f.0.join(COPY_UNDO_VAULT),
                    files::Permissions::from_mode(0o755),
                )
                .unwrap(),
            }
            assert!(
                reverse_copy_namespace_checkpointed(&request, &proof, &|| Ok(())).is_err(),
                "{damage}"
            );
            assert!(request.source.exists());
            if damage == "conflict" {
                assert_eq!(files::read(&request.destination).unwrap(), b"foreign");
            }
        }
    }
    #[test]
    fn copy_undo_rechecks_checkpoint_mutations_and_never_reuses_replaced_vault() {
        let f = Fixture::new();
        let (proof, request) = f.setup();
        assert!(
            reverse_copy_namespace_checkpointed(&request, &proof, &|| {
                files::rename(f.0.join(COPY_UNDO_VAULT), f.0.join("parked"))?;
                files::create_dir(f.0.join(COPY_UNDO_VAULT))?;
                files::set_permissions(
                    f.0.join(COPY_UNDO_VAULT),
                    files::Permissions::from_mode(0o700),
                )?;
                Ok(())
            })
            .is_err()
        );
        assert!(request.source.exists());
        assert!(!request.destination.exists());
    }
    #[test]
    fn copy_undo_rejects_symlink_vault_and_cancelled_hash() {
        let f = Fixture::new();
        symlink("missing", f.0.join(COPY_UNDO_VAULT)).unwrap();
        let parent = DirectoryHandle::open(&f.0).unwrap();
        let pin = fs::openat(&parent.fd, "copy", OFlags::PATH, Mode::empty()).unwrap();
        let expected = observe_named_pin(&parent, OsStr::new("copy"), &pin).unwrap();
        assert!(
            parent
                .prepare_copy_undo_proof(
                    &f.0,
                    OsStr::new("copy"),
                    expected,
                    &Cancellation::default()
                )
                .is_err()
        );
        files::remove_file(f.0.join(COPY_UNDO_VAULT)).unwrap();
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(
            parent
                .prepare_copy_undo_proof(&f.0, OsStr::new("copy"), expected, &cancel)
                .is_err()
        );
        assert_eq!(
            files::read(f.0.join("copy")).unwrap(),
            b"original copied bytes"
        );
    }
}
