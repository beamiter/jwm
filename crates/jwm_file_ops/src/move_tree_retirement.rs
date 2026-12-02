//! Immutable private sidecars and small atomic deletion checkpoints.
use crate::{
    EffectState, Error, MutationCheckpoint, OperationId, OperationRecord, OperationService,
    OperationState, Result, TreeRetirementEvidence, decode_identity, encode_identity, read_record,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    sync_namespace,
};
use jwm_file_core::{
    CopyObservation, FileIdentity, NamespaceObservation, TreeRetirementCursor,
    TreeRetirementJournal, TreeRetirementLinkState, TreeRetirementManifest, TreeRetirementParent,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    io::{Read, Write},
    os::unix::ffi::{OsStrExt, OsStringExt},
};
pub(crate) const DIRECTORY: &str = "tree-retirement";
const MAX_BYTES: u64 = 80 * 1024 * 1024;
const MAX_TOTAL: u64 = 1024 * 1024 * 1024;
const MAX_MEMBERS: u32 = 160_000;

pub(crate) struct RetirementSeal {
    pub(crate) name: OsString,
    pub(crate) identity: FileIdentity,
    pub(crate) digest: [u8; 32],
    pub(crate) bytes: u64,
    pub(crate) members: u32,
}

impl From<&TreeRetirementEvidence> for RetirementSeal {
    fn from(proof: &TreeRetirementEvidence) -> Self {
        Self {
            name: proof.name.clone(),
            identity: proof.identity,
            digest: proof.digest,
            bytes: proof.bytes,
            members: proof.members,
        }
    }
}

impl RetirementSeal {
    pub(crate) fn validate_for(&self, id: OperationId) -> Result<()> {
        if !valid_name(&self.name, id)
            || !(1..=MAX_BYTES).contains(&self.bytes)
            || self.members > MAX_MEMBERS
        {
            return Err(Error::InvalidIntent);
        }
        Ok(())
    }
}

fn open<P: rustix::path::Arg>(
    dir: &OwnedFd,
    name: P,
    flags: OFlags,
    mode: Mode,
) -> Result<OwnedFd> {
    Ok(fs::openat2(
        dir,
        name,
        flags,
        mode,
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?)
}
fn identity(fd: &OwnedFd) -> Result<FileIdentity> {
    let s = fs::fstat(fd)?;
    Ok(FileIdentity {
        device: s.st_dev,
        inode: s.st_ino,
    })
}
fn directory(base: &OwnedFd, create: bool) -> Result<OwnedFd> {
    if create {
        match fs::mkdirat(base, DIRECTORY, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let fd = open(
        base,
        DIRECTORY,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let s = fs::fstat(&fd)?;
    if s.st_uid != rustix::process::geteuid().as_raw() || s.st_mode & 0o7777 != 0o700 {
        return Err(Error::UnsafeStorage);
    }
    if create {
        fs::fsync(base)?;
    }
    Ok(fd)
}
pub(crate) fn validate_namespace(base: &OwnedFd) -> Result<()> {
    let _ = directory(base, false)?;
    Ok(())
}
fn file(fd: &OwnedFd) -> Result<u64> {
    let s = fs::fstat(fd)?;
    if FileType::from_raw_mode(s.st_mode) != FileType::RegularFile
        || s.st_uid != rustix::process::geteuid().as_raw()
        || s.st_mode & 0o7777 != 0o600
        || s.st_nlink != 1
        || s.st_size <= 0
        || s.st_size as u64 > MAX_BYTES
    {
        return Err(Error::UnsafeStorage);
    }
    Ok(s.st_size as u64)
}
fn valid_name(name: &std::ffi::OsStr, id: OperationId) -> bool {
    let prefix = format!("{}-", id.0);
    let bytes = name.as_bytes();
    bytes
        .strip_prefix(prefix.as_bytes())
        .and_then(|v| v.strip_suffix(b".manifest"))
        .is_some_and(|v| v.len() == 32 && v.iter().all(u8::is_ascii_hexdigit))
}
fn compact(cursor: &TreeRetirementCursor) -> Result<Vec<u8>> {
    Ok(TreeRetirementCursor {
        completed: cursor.completed,
        pending: cursor.pending,
        parents: vec![],
        links: vec![],
    }
    .encode()?)
}
fn validate_binding(record: &OperationRecord, m: &TreeRetirementManifest) -> Result<()> {
    m.validate()?;
    let source = record.intent.sources.first().ok_or(Error::InvalidIntent)?;
    let target = record
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let tree = record.tree_copy.as_ref().ok_or(Error::InvalidIntent)?;
    let hold = record
        .mutation_progress
        .move_retirement
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let binding = record
        .mutation_progress
        .move_hold_binding
        .ok_or(Error::InvalidIntent)?;
    let mut normalized_root = m.source_root;
    if let Some(original) = record.move_tree {
        normalized_root.metadata.ctime_seconds = original.source.metadata.ctime_seconds;
        normalized_root.metadata.ctime_nanos = original.source.metadata.ctime_nanos;
    }
    if record.intent.sources.len() != 1
        || record
            .move_tree
            .is_none_or(|p| p.source != normalized_root || p.source_retired)
        || !tree.synced
        || m.original != source.path
        || m.original_parent != tree.stage.source_parent
        || binding.original_parent != tree.stage.source_parent
        || hold.identity != source.identity
        || m.source_root.metadata.file != source.identity
        || m.members.len() != tree.stage.entries as usize
        || m.hold != hold.path
        || m.hold_parent != binding.hold_parent
        || m.destination
            != target
                .directory
                .path
                .join(target.name.as_ref().ok_or(Error::InvalidIntent)?)
        || m.destination_parent != target.directory.identity
        || m.target_root.metadata.file != tree.stage.tree_identity
        || m.source_manifest != tree.stage.manifest
        || m.target_prefix != tree.stage.prefix_digest
        || m.hard_links != tree.stage.hard_links
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}
fn active(record: &OperationRecord, revision: u32, generation: Option<u32>) -> Result<()> {
    if record.revision != revision
        || record.effect != EffectState::Uncertain
        || !matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery
        )
        || record.recovery_resolution.is_some()
        || record
            .tree_copy
            .as_ref()
            .is_none_or(|tree| generation.is_some_and(|g| g != tree.generation))
    {
        return Err(Error::StaleRevision);
    }
    Ok(())
}
pub(crate) fn read(
    db: &Connection,
    record: &OperationRecord,
    version: i64,
) -> Result<Option<TreeRetirementEvidence>> {
    let row=db.query_row("SELECT name,identity,digest,bytes,members,cursor,cursor_revision,parent_count FROM move_tree_retirement WHERE operation_id=?1",[record.id.0],|r|Ok((r.get::<_,Vec<u8>>(0)?,r.get::<_,Vec<u8>>(1)?,r.get::<_,Vec<u8>>(2)?,r.get::<_,i64>(3)?,r.get::<_,u32>(4)?,r.get::<_,Vec<u8>>(5)?,r.get::<_,u32>(6)?,r.get::<_,u32>(7)?))).optional()?;
    let Some((name, id, digest, bytes, members, cursor, revision, parent_count)) = row else {
        return Ok(None);
    };
    let bytes = u64::try_from(bytes).map_err(|_| Error::InvalidIntent)?;
    let cursor = TreeRetirementCursor::decode(&cursor)?;
    let name = OsString::from_vec(name);
    let link_count: u32 = if version >= 17 {
        db.query_row(
            "SELECT link_count FROM move_tree_retirement WHERE operation_id=?1",
            [record.id.0],
            |r| r.get(0),
        )?
    } else {
        0
    };
    if !matches!(
        record.state,
        OperationState::Committing | OperationState::NeedsRecovery | OperationState::Completed
    ) || record
        .tree_copy
        .as_ref()
        .is_none_or(|tree| tree.stage.entries != members)
        || ((cursor.completed > 0 || cursor.pending.is_some())
            && !record
                .mutation_progress
                .move_hold_binding
                .is_some_and(|hold| hold.deletion_started))
        || !valid_name(&name, record.id)
        || bytes == 0
        || bytes > MAX_BYTES
        || members > MAX_MEMBERS
        || cursor.completed > members + 1
        || !cursor.parents.is_empty()
        || !cursor.links.is_empty()
        || link_count > members
        || cursor
            .pending
            .is_some_and(|g| g.ordinal != cursor.completed || g.ordinal > members)
        || parent_count == 0
        || parent_count > 8194
        || record.move_tree.is_none()
        || record.move_tree.is_some_and(|m| {
            m.source_retired && (cursor.completed != members + 1 || cursor.pending.is_some())
        })
        || record.tree_copy.as_ref().is_none_or(|t| !t.synced)
    {
        return Err(Error::InvalidIntent);
    }
    Ok(Some(TreeRetirementEvidence {
        name,
        identity: decode_identity(&id)?,
        digest: digest.try_into().map_err(|_| Error::InvalidIntent)?,
        bytes,
        members,
        completed: cursor.completed,
        pending: cursor.pending,
        cursor_revision: revision,
        parent_count,
        link_count,
    }))
}
fn parents(db: &Connection, id: OperationId) -> Result<Vec<TreeRetirementParent>> {
    let mut q=db.prepare("SELECT ordinal,observation FROM move_tree_retirement_parent WHERE operation_id=?1 ORDER BY ordinal LIMIT 8195")?;
    let rows = q
        .query_map([id.0], |r| {
            Ok(TreeRetirementParent {
                index: r.get(0)?,
                observation: decode_namespace_observation(&r.get::<_, Vec<u8>>(1)?)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if rows.len() > 8194 {
        return Err(Error::InvalidIntent);
    }
    Ok(rows)
}
fn links(db: &Connection, id: OperationId) -> Result<Vec<TreeRetirementLinkState>> {
    let mut q=db.prepare("SELECT ordinal,removed,observation FROM move_tree_retirement_link WHERE operation_id=?1 ORDER BY ordinal LIMIT 160001")?;
    let rows = q
        .query_map([id.0], |r| {
            Ok(TreeRetirementLinkState {
                index: r.get(0)?,
                removed: r.get(1)?,
                observation: r
                    .get::<_, Option<Vec<u8>>>(2)?
                    .map(|b| decode_namespace_observation(&b))
                    .transpose()?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if rows.len() > 160000 {
        return Err(Error::InvalidIntent);
    }
    Ok(rows)
}
fn ns(fd: &impl rustix::fd::AsFd) -> Result<NamespaceObservation> {
    observation(fs::fstat(fd)?)
}
fn observation(s: fs::Stat) -> Result<NamespaceObservation> {
    Ok(NamespaceObservation {
        metadata: CopyObservation {
            file: FileIdentity {
                device: s.st_dev,
                inode: s.st_ino,
            },
            size: u64::try_from(s.st_size).map_err(|_| Error::UnsafeStorage)?,
            mtime_seconds: s.st_mtime,
            mtime_nanos: s.st_mtime_nsec as u32,
            ctime_seconds: s.st_ctime,
            ctime_nanos: s.st_ctime_nsec as u32,
        },
        mode: s.st_mode,
        uid: s.st_uid,
        gid: s.st_gid,
        links: s.st_nlink,
    })
}
pub(crate) struct SealGuard {
    base: OwnedFd,
    directory: FileIdentity,
    observed: NamespaceObservation,
}
impl SealGuard {
    pub(crate) fn duplicate(&self) -> Result<Self> {
        Ok(Self {
            base: rustix::io::dup(&self.base)?,
            directory: self.directory,
            observed: self.observed,
        })
    }
    fn verify(&self, name: &OsStr, bytes: u64) -> Result<()> {
        let dir = directory(&self.base, false)?;
        if identity(&dir)? != self.directory {
            return Err(Error::UnsafeStorage);
        }
        let fd = open(
            &dir,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        if file(&fd)? != bytes || ns(&fd)? != self.observed {
            return Err(Error::UnsafeStorage);
        }
        Ok(())
    }
}
fn load(base: &OwnedFd, proof: &RetirementSeal) -> Result<(TreeRetirementManifest, SealGuard)> {
    let dir = directory(base, false)?;
    let fd = open(
        &dir,
        &proof.name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if identity(&fd)? != proof.identity || file(&fd)? != proof.bytes {
        return Err(Error::UnsafeStorage);
    }
    let observed = ns(&fd)?;
    let mut file = std::fs::File::from(fd);
    let mut bytes = Vec::with_capacity(proof.bytes as usize);
    (&mut file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != proof.bytes || ns(&file)? != observed {
        return Err(Error::UnsafeStorage);
    }
    let manifest = TreeRetirementManifest::decode(&bytes)?;
    if TreeRetirementManifest::digest_bytes(&bytes) != proof.digest
        || manifest.members.len() != proof.members as usize
    {
        return Err(Error::UnsafeStorage);
    }
    let guard = SealGuard {
        base: rustix::io::dup(base)?,
        directory: identity(&dir)?,
        observed,
    };
    guard.verify(&proof.name, proof.bytes)?;
    Ok((manifest, guard))
}
impl OperationService {
    pub(crate) fn load_tree_retirement_journal(
        &self,
        record: &OperationRecord,
    ) -> Result<(TreeRetirementJournal, SealGuard)> {
        let proof = record
            .tree_retirement
            .as_ref()
            .ok_or(Error::InvalidIntent)?;
        let (base, parent_rows, link_rows) = {
            let store = self.lock()?;
            if store.get(record.id)?.as_ref() != Some(record) {
                return Err(Error::StaleRevision);
            }
            (
                rustix::io::dup(&store._directory)?,
                parents(&store.connection, record.id)?,
                if proof.link_count > 0 {
                    links(&store.connection, record.id)?
                } else {
                    vec![]
                },
            )
        };
        if parent_rows.len() != proof.parent_count as usize
            || link_rows.len() != proof.link_count as usize
        {
            return Err(Error::InvalidIntent);
        }
        let (manifest, guard) = load(&base, &proof.into())?;
        validate_binding(record, &manifest)?;
        let cursor = TreeRetirementCursor {
            completed: proof.completed,
            pending: proof.pending,
            parents: parent_rows,
            links: link_rows,
        };
        cursor.validate(&manifest)?;
        Ok((TreeRetirementJournal { manifest, cursor }, guard))
    }
}
fn parent_index(manifest: &TreeRetirementManifest, ordinal: u32) -> Result<u32> {
    if ordinal == manifest.root_index() {
        return Ok(manifest.wrapper_index());
    }
    let index = manifest
        .members
        .len()
        .checked_sub(1 + ordinal as usize)
        .ok_or(Error::InvalidTransition)?;
    Ok(manifest.members[index]
        .parent
        .unwrap_or(manifest.root_index()))
}
/// Per-worker state avoids reading an 80 MiB manifest or scanning parent rows at
/// each gate. The operation's original lease surrounds this entire session.
#[derive(Default)]
pub(crate) struct Session {
    pub journal: Option<TreeRetirementJournal>,
    expected: Option<TreeRetirementEvidence>,
    guard: Option<SealGuard>,
}
impl Session {
    pub(crate) fn resumed(
        record: &OperationRecord,
        journal: TreeRetirementJournal,
        guard: SealGuard,
    ) -> Self {
        Self {
            journal: Some(journal),
            expected: record.tree_retirement.clone(),
            guard: Some(guard),
        }
    }
    pub(crate) fn persist(
        &mut self,
        service: &OperationService,
        id: OperationId,
        revision: u32,
        generation: Option<u32>,
        phase: MutationCheckpoint,
    ) -> Result<()> {
        match phase {
            MutationCheckpoint::TreeRetirementPrepared(manifest) => {
                self.prepare(service, id, revision, generation, *manifest)
            }
            event @ (MutationCheckpoint::TreeRetirementGate(_)
            | MutationCheckpoint::TreeRetirementAck(_)) => {
                let expected = self.expected.as_ref().ok_or(Error::InvalidTransition)?;
                self.guard
                    .as_ref()
                    .ok_or(Error::InvalidTransition)?
                    .verify(&expected.name, expected.bytes)?;
                let mut journal = self.journal.take().ok_or(Error::InvalidTransition)?;
                let completed = journal.cursor.completed;
                let pending = journal.cursor.pending;
                let parent_index = if matches!(&event, MutationCheckpoint::TreeRetirementAck(_)) {
                    Some(parent_index(&journal.manifest, completed)?)
                } else {
                    None
                };
                let saved_parent = parent_index
                    .map(|index| {
                        journal
                            .cursor
                            .parents
                            .binary_search_by_key(&index, |p| p.index)
                            .map(|slot| (slot, journal.cursor.parents[slot].observation))
                    })
                    .transpose()
                    .map_err(|_| Error::InvalidIntent)?;
                let link_index = if matches!(&event, MutationCheckpoint::TreeRetirementAck(_)) {
                    journal.manifest.link_index(completed)?
                } else {
                    None
                };
                let saved_link = link_index
                    .map(|index| {
                        journal
                            .cursor
                            .links
                            .binary_search_by_key(&index, |link| link.index)
                            .map(|slot| (slot, journal.cursor.links[slot]))
                    })
                    .transpose()
                    .map_err(|_| Error::InvalidIntent)?;
                let change = match event {
                    MutationCheckpoint::TreeRetirementGate(gate) => {
                        journal.cursor.prepare(&journal.manifest, gate)
                    }
                    MutationCheckpoint::TreeRetirementAck(receipt) => {
                        journal.cursor.ack(&journal.manifest, receipt)
                    }
                    _ => unreachable!(),
                };
                let result = change
                    .map_err(Error::from)
                    .and_then(|_| self.update(service, id, revision, generation, &journal));
                if result.is_err() {
                    journal.cursor.completed = completed;
                    journal.cursor.pending = pending;
                    if let Some((slot, value)) = saved_parent {
                        journal.cursor.parents[slot].observation = value;
                    }
                    if let Some((slot, value)) = saved_link {
                        journal.cursor.links[slot] = value;
                    }
                }
                self.journal = Some(journal);
                result
            }
            other => {
                let mut store = service.lock()?;
                match generation {
                    Some(g) => store.record_resume_checkpoint(id, revision, g, other),
                    None => store.record_checkpoint(id, revision, other),
                }
            }
        }
    }
    fn prepare(
        &mut self,
        service: &OperationService,
        id: OperationId,
        revision: u32,
        generation: Option<u32>,
        manifest: TreeRetirementManifest,
    ) -> Result<()> {
        if let Some(journal) = &self.journal {
            return if journal.manifest == manifest {
                Ok(())
            } else {
                Err(Error::InvalidTransition)
            };
        }
        let (snapshot, base) = {
            let store = service.lock()?;
            let record = store.get(id)?.ok_or(Error::NotFound)?;
            active(&record, revision, generation)?;
            validate_binding(&record, &manifest)?;
            if record.tree_retirement.is_some() {
                return Err(Error::InvalidTransition);
            }
            (record, rustix::io::dup(&store._directory)?)
        };
        let cursor = TreeRetirementCursor::initial(&manifest)?;
        let bytes = manifest.encode()?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Error::Capacity);
        }
        let digest = TreeRetirementManifest::digest_bytes(&bytes);
        let dir = directory(&base, true)?;
        fs::flock(&dir, FlockOperation::LockExclusive)?;
        let mut total = 0u64;
        let mut count = 0usize;
        for entry in fs::Dir::read_from(&dir)? {
            let entry = entry?;
            if matches!(entry.file_name().to_bytes(), b"." | b"..") {
                continue;
            }
            count += 1;
            if count >= crate::MAX_OPERATIONS {
                return Err(Error::Capacity);
            }
            let fd = open(
                &dir,
                entry.file_name(),
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            let stat = fs::fstat(&fd)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
                || stat.st_uid != rustix::process::geteuid().as_raw()
                || stat.st_mode & 0o7777 != 0o600
                || stat.st_nlink != 1
                || stat.st_size < 0
                || stat.st_size as u64 > MAX_BYTES
            {
                return Err(Error::UnsafeStorage);
            }
            total = total
                .checked_add(stat.st_size as u64)
                .ok_or(Error::Capacity)?;
        }
        if total.saturating_add(bytes.len() as u64) > MAX_TOTAL {
            return Err(Error::Capacity);
        }
        let mut random = [0; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let name = OsString::from(format!(
            "{}-{:032x}.manifest",
            id.0,
            u128::from_ne_bytes(random)
        ));
        let fd = open(
            &dir,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        fs::fchmod(&fd, Mode::RUSR | Mode::WUSR)?;
        let fid = identity(&fd)?;
        let mut out = std::fs::File::from(fd);
        out.write_all(&bytes)?;
        out.sync_all()?;
        fs::fsync(&dir)?;
        let proof = TreeRetirementEvidence {
            name,
            identity: fid,
            digest,
            bytes: bytes.len() as u64,
            members: manifest.members.len() as u32,
            completed: 0,
            pending: None,
            cursor_revision: 0,
            parent_count: cursor.parents.len() as u32,
            link_count: cursor.links.len() as u32,
        };
        let expected_directory = identity(&dir)?;
        let reopened = directory(&base, false)?;
        if identity(&reopened)? != expected_directory {
            return Err(Error::UnsafeStorage);
        }
        let pinned = open(
            &reopened,
            &proof.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        if identity(&pinned)? != fid || file(&pinned)? != proof.bytes || ns(&pinned)? != ns(&out)? {
            return Err(Error::UnsafeStorage);
        }
        let guard = SealGuard {
            base: rustix::io::dup(&base)?,
            directory: expected_directory,
            observed: ns(&pinned)?,
        };
        {
            let mut store = service.lock()?;
            let version = store.schema_version;
            let db = store
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current = read_record(&db, id, version)?.ok_or(Error::NotFound)?;
            if current != snapshot {
                return Err(Error::StaleRevision);
            }
            db.execute("INSERT INTO move_tree_retirement(operation_id,name,identity,digest,bytes,members,cursor,parent_count,link_count) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![id.0,proof.name.as_bytes(),encode_identity(proof.identity).as_slice(),proof.digest.as_slice(),proof.bytes as i64,proof.members,compact(&cursor)?,proof.parent_count,proof.link_count])?;
            for parent in &cursor.parents {
                db.execute("INSERT INTO move_tree_retirement_parent(operation_id,ordinal,observation) VALUES(?1,?2,?3)",params![id.0,parent.index,encode_namespace_observation(parent.observation).as_slice()])?;
            }
            for link in &cursor.links {
                db.execute("INSERT INTO move_tree_retirement_link(operation_id,ordinal,removed,observation) VALUES(?1,?2,?3,?4)",params![id.0,link.index,link.removed,link.observation.map(encode_namespace_observation).as_ref().map(|b|b.as_slice())])?;
            }
            db.commit().map_err(Error::CommitUnverified)?;
            sync_namespace(&store._directory)?;
        }
        self.guard = Some(guard);
        self.expected = Some(proof);
        self.journal = Some(TreeRetirementJournal { manifest, cursor });
        Ok(())
    }
    fn update(
        &mut self,
        service: &OperationService,
        id: OperationId,
        revision: u32,
        generation: Option<u32>,
        journal: &TreeRetirementJournal,
    ) -> Result<()> {
        let previous = self.expected.as_ref().ok_or(Error::InvalidTransition)?;
        let next = &journal.cursor;
        let mut store = service.lock()?;
        let version = store.schema_version;
        let db = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = read_record(&db, id, version)?.ok_or(Error::NotFound)?;
        active(&record, revision, generation)?;
        if record.tree_retirement.as_ref() != Some(previous) {
            return Err(Error::StaleRevision);
        }
        if !record
            .mutation_progress
            .move_hold_binding
            .is_some_and(|hold| hold.deletion_started)
        {
            return Err(Error::InvalidTransition);
        }
        if next.completed == previous.completed && next.pending == previous.pending {
            db.commit()?;
            return Ok(());
        }
        if next.completed == previous.completed + 1 {
            let index = parent_index(&journal.manifest, previous.completed)?;
            let slot = next
                .parents
                .binary_search_by_key(&index, |p| p.index)
                .map_err(|_| Error::InvalidIntent)?;
            let changed = &next.parents[slot];
            if db.execute("UPDATE move_tree_retirement_parent SET observation=?3 WHERE operation_id=?1 AND ordinal=?2",params![id.0,changed.index,encode_namespace_observation(changed.observation).as_slice()])?!=1{return Err(Error::InvalidTransition)}
            if let Some(index) = journal.manifest.link_index(previous.completed)? {
                let slot = next
                    .links
                    .binary_search_by_key(&index, |link| link.index)
                    .map_err(|_| Error::InvalidIntent)?;
                let link = next.links[slot];
                if db.execute("UPDATE move_tree_retirement_link SET removed=?3,observation=?4 WHERE operation_id=?1 AND ordinal=?2 AND removed=?5",params![id.0,index,link.removed,link.observation.map(encode_namespace_observation).as_ref().map(|b|b.as_slice()),link.removed.checked_sub(1).ok_or(Error::InvalidTransition)?])?!=1{return Err(Error::StaleRevision)}
            }
        } else if next.completed != previous.completed {
            return Err(Error::InvalidTransition);
        }
        if db.execute("UPDATE move_tree_retirement SET cursor=?2,cursor_revision=cursor_revision+1 WHERE operation_id=?1 AND cursor_revision=?3",params![id.0,compact(next)?,previous.cursor_revision])?!=1{return Err(Error::StaleRevision)}
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&store._directory)?;
        let mut proof = previous.clone();
        proof.completed = next.completed;
        proof.pending = next.pending;
        proof.cursor_revision += 1;
        self.expected = Some(proof);
        Ok(())
    }
}

impl OperationService {
    /// Only terminal journal resolutions permit removing their exact sealed
    /// private metadata. Missing sidecars are already-clean; changed objects stay.
    pub(crate) fn cleanup_tree_retirement(&self, id: OperationId) -> Result<()> {
        let (record, base) = {
            let store = self.lock()?;
            (
                store.get(id)?.ok_or(Error::NotFound)?,
                rustix::io::dup(&store._directory)?,
            )
        };
        if record.state != OperationState::Completed {
            return Err(Error::InvalidTransition);
        }
        let active = record
            .tree_retirement
            .as_ref()
            .map_or(Ok(()), |proof| cleanup_seal(&base, proof));
        let superseded = self.cleanup_superseded_retirements(Some(id));
        active.and(superseded)
    }
}
pub(crate) fn cleanup_seal(base: &OwnedFd, proof: &TreeRetirementEvidence) -> Result<()> {
    cleanup_manifest(base, &proof.into())
}

pub(crate) fn cleanup_manifest(base: &OwnedFd, proof: &RetirementSeal) -> Result<()> {
    let dir = match directory(base, false) {
        Ok(dir) => dir,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::fsync(base)?;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    fs::flock(&dir, FlockOperation::LockExclusive)?;
    match fs::statat(&dir, &proof.name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => {
            fs::fsync(&dir)?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    // Decode and hash before cleanup: a changed sidecar is retained for review.
    let (_, guard) = load(base, proof)?;
    let current = fs::statat(&dir, &proof.name, AtFlags::SYMLINK_NOFOLLOW)?;
    if identity(&dir)? != guard.directory || observation(current)? != guard.observed {
        return Err(Error::UnsafeStorage);
    }
    fs::unlinkat(&dir, &proof.name, AtFlags::empty())?;
    fs::fsync(&dir)?;
    Ok(())
}
