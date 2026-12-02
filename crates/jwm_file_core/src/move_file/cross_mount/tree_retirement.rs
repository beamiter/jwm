//! Sealed, bounded provenance and one-at-a-time directory source retirement.
use super::*;
use crate::{
    checksum::Sha256,
    tree_copy_resume_manifest::{
        empty_prefix, extend_prefix, observe_member, relocated_source_manifest,
    },
};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    os::unix::ffi::{OsStrExt, OsStringExt},
};

pub const TREE_RETIREMENT_MAX_BYTES: usize = 80 * 1024 * 1024;
pub const TREE_RETIREMENT_MAX_MEMBERS: usize = 160_000;
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeRetirementMember {
    pub parent: Option<u32>,
    pub link: Option<u32>,
    pub name: OsString,
    pub source: NamespaceObservation,
    pub target: NamespaceObservation,
    pub content: Option<[u8; 32]>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeRetirementManifest {
    pub hard_links: bool,
    pub original: PathBuf,
    pub original_parent: FileIdentity,
    pub hold: PathBuf,
    pub hold_parent: FileIdentity,
    pub destination: PathBuf,
    pub destination_parent: FileIdentity,
    pub source_root: NamespaceObservation,
    pub target_root: NamespaceObservation,
    pub hold_directory: NamespaceObservation,
    pub source_manifest: [u8; 32],
    pub target_prefix: [u8; 32],
    pub members: Vec<TreeRetirementMember>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeRetirementParent {
    pub index: u32,
    pub observation: NamespaceObservation,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TreeRetirementGate {
    pub ordinal: u32,
    pub source_parent: FileIdentity,
    pub source: NamespaceObservation,
    pub target_parent: FileIdentity,
    pub target: NamespaceObservation,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TreeRetirementLinkState {
    pub index: u32,
    pub removed: u32,
    pub observation: Option<NamespaceObservation>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TreeRetirementReceipt {
    pub link: Option<TreeRetirementLinkState>,
    pub ordinal: u32,
    pub source_parent: NamespaceObservation,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeRetirementCursor {
    pub links: Vec<TreeRetirementLinkState>,
    pub completed: u32,
    pub pending: Option<TreeRetirementGate>,
    pub parents: Vec<TreeRetirementParent>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeRetirementJournal {
    pub manifest: TreeRetirementManifest,
    pub cursor: TreeRetirementCursor,
}
fn bad() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "directory retirement provenance changed",
    )
}
fn obs(meta: &Stat) -> io::Result<NamespaceObservation> {
    NamespaceObservation::from_stat(meta).ok_or_else(bad)
}
fn directory(value: NamespaceObservation) -> bool {
    FileType::from_raw_mode(value.mode) == FileType::Directory
}
fn stable_directory(actual: NamespaceObservation, expected: NamespaceObservation) -> bool {
    actual.metadata.file == expected.metadata.file
        && actual.mode == expected.mode
        && actual.uid == expected.uid
        && actual.gid == expected.gid
}
fn put_u32(out: &mut Vec<u8>, n: u32) {
    out.extend(n.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, n: u64) {
    out.extend(n.to_le_bytes());
}
fn put_id(out: &mut Vec<u8>, id: FileIdentity) {
    put_u64(out, id.device);
    put_u64(out, id.inode);
}
fn put_obs(out: &mut Vec<u8>, value: NamespaceObservation) {
    put_id(out, value.metadata.file);
    put_u64(out, value.metadata.size);
    put_u64(out, value.metadata.mtime_seconds as u64);
    put_u32(out, value.metadata.mtime_nanos);
    put_u64(out, value.metadata.ctime_seconds as u64);
    put_u32(out, value.metadata.ctime_nanos);
    put_u32(out, value.mode);
    put_u32(out, value.uid);
    put_u32(out, value.gid);
    put_u64(out, value.links);
}
fn put_bytes(out: &mut Vec<u8>, value: &[u8]) -> io::Result<()> {
    put_u32(out, u32::try_from(value.len()).map_err(|_| bad())?);
    out.extend(value);
    Ok(())
}
struct Decoder<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl<'a> Decoder<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.offset.checked_add(n).ok_or_else(bad)?;
        let bytes = self.bytes.get(self.offset..end).ok_or_else(bad)?;
        self.offset = end;
        Ok(bytes)
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn id(&mut self) -> io::Result<FileIdentity> {
        Ok(FileIdentity {
            device: self.u64()?,
            inode: self.u64()?,
        })
    }
    fn observation(&mut self) -> io::Result<NamespaceObservation> {
        let file = self.id()?;
        let size = self.u64()?;
        let mtime_seconds = self.u64()? as i64;
        let mtime_nanos = self.u32()?;
        let ctime_seconds = self.u64()? as i64;
        let ctime_nanos = self.u32()?;
        if mtime_nanos >= 1_000_000_000 || ctime_nanos >= 1_000_000_000 {
            return Err(bad());
        }
        Ok(NamespaceObservation {
            metadata: crate::CopyObservation {
                file,
                size,
                mtime_seconds,
                mtime_nanos,
                ctime_seconds,
                ctime_nanos,
            },
            mode: self.u32()?,
            uid: self.u32()?,
            gid: self.u32()?,
            links: self.u64()?,
        })
    }
    fn bytes(&mut self, max: usize) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(bad());
        }
        self.take(n)
    }
    fn end(&self) -> io::Result<()> {
        if self.offset == self.bytes.len() {
            Ok(())
        } else {
            Err(bad())
        }
    }
}
impl TreeRetirementManifest {
    pub fn total(&self) -> u32 {
        self.members.len() as u32 + 1
    }
    pub fn root_index(&self) -> u32 {
        self.members.len() as u32
    }
    pub fn wrapper_index(&self) -> u32 {
        self.root_index() + 1
    }
    pub fn validate(&self) -> io::Result<()> {
        if self.members.len() > TREE_RETIREMENT_MAX_MEMBERS
            || !directory(self.source_root)
            || !directory(self.target_root)
            || !directory(self.hold_directory)
            || self.target_root.mode & 0o7777 != self.source_root.mode & 0o777
            || self.target_root.uid != rustix::process::geteuid().as_raw()
            || self.hold_directory.metadata.file != self.hold_parent
            || !matches!(self.hold_directory.mode & 0o7777, 0o700 | 0o2700)
            || self.hold_directory.uid != rustix::process::geteuid().as_raw()
        {
            return Err(bad());
        }
        for path in [&self.original, &self.hold, &self.destination] {
            if !path.is_absolute()
                || path
                    .components()
                    .any(|p| p == std::path::Component::ParentDir)
                || path.as_os_str().len() > 4095
            {
                return Err(bad());
            }
        }
        if self.hold.file_name() != Some(OsStr::new("item"))
            || self.hold.parent().and_then(Path::parent) != self.original.parent()
        {
            return Err(bad());
        }
        let mut source_groups: HashMap<FileIdentity, (u32, u64)> = HashMap::new();
        let mut target_groups: HashMap<FileIdentity, FileIdentity> = HashMap::new();
        let mut names = HashSet::new();
        let mut dirs = 1usize;
        let mut previous_path: Option<PathBuf> = None;
        let mut wire = 16384usize;
        let mut lengths = Vec::with_capacity(self.members.len());
        let mut depths = Vec::with_capacity(self.members.len());
        let mut path_bytes = 0usize;
        for (index, entry) in self.members.iter().enumerate() {
            if !crate::mkdir::single_name(&entry.name)
                || entry.name.len() > 255
                || !names.insert((entry.parent, entry.name.clone()))
            {
                return Err(bad());
            }
            if let Some(parent) = entry.parent
                && (parent as usize >= index || !directory(self.members[parent as usize].source))
            {
                return Err(bad());
            }
            let path = self.relative(index)?;
            if previous_path
                .as_ref()
                .is_some_and(|previous| previous.as_os_str() >= path.as_os_str())
            {
                return Err(bad());
            }
            previous_path = Some(path);
            let length =
                entry.name.len() + entry.parent.map_or(0, |index| lengths[index as usize] + 1);
            let depth = 1 + entry.parent.map_or(0, |index| depths[index as usize]);
            path_bytes = path_bytes.checked_add(length).ok_or_else(bad)?;
            if depth > 48 || path_bytes > 64 * 1024 * 1024 {
                return Err(bad());
            }
            lengths.push(length);
            depths.push(depth);
            let kind = FileType::from_raw_mode(entry.source.mode);
            if kind != FileType::from_raw_mode(entry.target.mode)
                || !matches!(
                    kind,
                    FileType::RegularFile | FileType::Symlink | FileType::Directory
                )
                || (kind == FileType::Directory) != entry.content.is_none()
                || entry.target.uid != rustix::process::geteuid().as_raw()
                || entry.target.mode & 0o7777 != entry.source.mode & 0o777
                || (kind != FileType::Directory
                    && (entry.source.links == 0 || entry.target.links == 0))
            {
                return Err(bad());
            }
            if kind == FileType::Directory {
                if entry.link.is_some() {
                    return Err(bad());
                }
                dirs += 1;
            } else {
                let group = source_groups
                    .entry(entry.source.metadata.file)
                    .or_insert((index as u32, 0));
                group.1 += 1;
                if entry.link
                    != if entry.source.links > 1 {
                        Some(group.0)
                    } else {
                        None
                    }
                {
                    return Err(bad());
                }
                let leader = &self.members[group.0 as usize];
                if leader.source != entry.source
                    || leader.target != entry.target
                    || leader.content != entry.content
                {
                    return Err(bad());
                }
                if target_groups
                    .insert(entry.target.metadata.file, entry.source.metadata.file)
                    .is_some_and(|source| source != entry.source.metadata.file)
                {
                    return Err(bad());
                }
            }
            wire = wire.checked_add(200 + entry.name.len()).ok_or_else(bad)?;
            if wire > TREE_RETIREMENT_MAX_BYTES || dirs > 8192 {
                return Err(bad());
            }
        }
        if self.hard_links != source_groups.values().any(|(_, count)| *count > 1) {
            return Err(bad());
        }
        for (first, count) in source_groups.values() {
            let member = &self.members[*first as usize];
            if member.source.links < *count || member.target.links != *count {
                return Err(bad());
            }
        }
        Ok(())
    }
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let version2 = self.hard_links || self.members.iter().any(|m| m.link.is_some());
        let mut out = if version2 {
            b"JWMTRET2".to_vec()
        } else {
            b"JWMTRET1".to_vec()
        };
        for (path, parent) in [
            (&self.original, self.original_parent),
            (&self.hold, self.hold_parent),
            (&self.destination, self.destination_parent),
        ] {
            put_bytes(&mut out, path.as_os_str().as_bytes())?;
            put_id(&mut out, parent);
        }
        for value in [self.source_root, self.target_root, self.hold_directory] {
            put_obs(&mut out, value);
        }
        out.extend(self.source_manifest);
        out.extend(self.target_prefix);
        if version2 {
            out.push(u8::from(self.hard_links));
        }
        put_u32(&mut out, self.members.len() as u32);
        for entry in &self.members {
            put_u32(&mut out, entry.parent.unwrap_or(u32::MAX));
            if version2 {
                put_u32(&mut out, entry.link.unwrap_or(u32::MAX));
            }
            put_bytes(&mut out, entry.name.as_bytes())?;
            put_obs(&mut out, entry.source);
            put_obs(&mut out, entry.target);
            out.push(u8::from(entry.content.is_some()));
            if let Some(hash) = entry.content {
                out.extend(hash);
            }
        }
        if out.len() > TREE_RETIREMENT_MAX_BYTES {
            return Err(bad());
        }
        Ok(out)
    }
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > TREE_RETIREMENT_MAX_BYTES {
            return Err(bad());
        }
        let mut d = Decoder { bytes, offset: 0 };
        let version2 = match d.take(8)? {
            b"JWMTRET1" => false,
            b"JWMTRET2" => true,
            _ => return Err(bad()),
        };
        let original = PathBuf::from(OsString::from_vec(d.bytes(4095)?.to_vec()));
        let original_parent = d.id()?;
        let hold = PathBuf::from(OsString::from_vec(d.bytes(4095)?.to_vec()));
        let hold_parent = d.id()?;
        let destination = PathBuf::from(OsString::from_vec(d.bytes(4095)?.to_vec()));
        let destination_parent = d.id()?;
        let source_root = d.observation()?;
        let target_root = d.observation()?;
        let hold_directory = d.observation()?;
        let source_manifest = d.take(32)?.try_into().unwrap();
        let target_prefix = d.take(32)?.try_into().unwrap();
        let hard_links = if version2 {
            match d.take(1)?[0] {
                0 => false,
                1 => true,
                _ => return Err(bad()),
            }
        } else {
            false
        };
        let count = d.u32()? as usize;
        if count > TREE_RETIREMENT_MAX_MEMBERS {
            return Err(bad());
        }
        if d.bytes.len().saturating_sub(d.offset) < count.checked_mul(145).ok_or_else(bad)? {
            return Err(bad());
        }
        let mut members = Vec::with_capacity(count);
        for _ in 0..count {
            let parent = match d.u32()? {
                u32::MAX => None,
                index => Some(index),
            };
            let link = if version2 {
                match d.u32()? {
                    u32::MAX => None,
                    index => Some(index),
                }
            } else {
                None
            };
            let name = OsString::from_vec(d.bytes(255)?.to_vec());
            let source = d.observation()?;
            let target = d.observation()?;
            let content = match d.take(1)?[0] {
                0 => None,
                1 => Some(d.take(32)?.try_into().unwrap()),
                _ => return Err(bad()),
            };
            members.push(TreeRetirementMember {
                link,
                parent,
                name,
                source,
                target,
                content,
            });
        }
        d.end()?;
        let value = Self {
            hard_links,
            original,
            original_parent,
            hold,
            hold_parent,
            destination,
            destination_parent,
            source_root,
            target_root,
            hold_directory,
            source_manifest,
            target_prefix,
            members,
        };
        value.validate()?;
        if version2
            != (value.hard_links || value.members.iter().any(|member| member.link.is_some()))
        {
            return Err(bad());
        }
        Ok(value)
    }
    pub fn digest(&self) -> io::Result<[u8; 32]> {
        Ok(Self::digest_bytes(&self.encode()?))
    }
    pub fn digest_bytes(bytes: &[u8]) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(bytes);
        hash.finalize()
    }
    pub fn link_index(&self, ordinal: u32) -> io::Result<Option<u32>> {
        Ok(self.member_at(ordinal)?.and_then(|member| member.link))
    }
    pub fn link_count(&self, index: u32) -> io::Result<u32> {
        let leader = self.members.get(index as usize).ok_or_else(bad)?;
        if leader.link != Some(index) {
            return Err(bad());
        }
        Ok(self
            .members
            .iter()
            .filter(|member| member.link == Some(index))
            .count() as u32)
    }
    fn member_at(&self, ordinal: u32) -> io::Result<Option<&TreeRetirementMember>> {
        if ordinal > self.root_index() {
            return Err(bad());
        }
        Ok(if ordinal == self.root_index() {
            None
        } else {
            Some(&self.members[self.members.len() - 1 - ordinal as usize])
        })
    }
    fn parent_index(&self, ordinal: u32) -> io::Result<u32> {
        Ok(self
            .member_at(ordinal)?
            .map_or(self.wrapper_index(), |member| {
                member.parent.unwrap_or(self.root_index())
            }))
    }
    fn relative(&self, index: usize) -> io::Result<PathBuf> {
        let mut chain = Vec::new();
        let mut next = Some(index);
        while let Some(i) = next {
            let entry = self.members.get(i).ok_or_else(bad)?;
            chain.push(entry.name.as_os_str());
            next = entry.parent.map(|i| i as usize);
            if chain.len() > 48 {
                return Err(bad());
            }
        }
        let mut path = PathBuf::new();
        for name in chain.into_iter().rev() {
            path.push(name);
        }
        Ok(path)
    }
}
impl TreeRetirementCursor {
    pub fn initial(manifest: &TreeRetirementManifest) -> io::Result<Self> {
        manifest.validate()?;
        let mut parents = Vec::new();
        for (index, member) in manifest.members.iter().enumerate() {
            if directory(member.source) {
                parents.push(TreeRetirementParent {
                    index: index as u32,
                    observation: member.source,
                });
            }
        }
        parents.push(TreeRetirementParent {
            index: manifest.root_index(),
            observation: manifest.source_root,
        });
        parents.push(TreeRetirementParent {
            index: manifest.wrapper_index(),
            observation: manifest.hold_directory,
        });
        Ok(Self {
            links: manifest
                .members
                .iter()
                .enumerate()
                .filter(|(index, member)| member.link == Some(*index as u32))
                .map(|(index, member)| TreeRetirementLinkState {
                    index: index as u32,
                    removed: 0,
                    observation: Some(member.source),
                })
                .collect(),
            completed: 0,
            pending: None,
            parents,
        })
    }
    pub fn validate(&self, manifest: &TreeRetirementManifest) -> io::Result<()> {
        if self.completed > manifest.total() || self.parents.len() > 8194 {
            return Err(bad());
        }
        let initial = Self::initial(manifest)?;
        if self.parents.len() != initial.parents.len()
            || self
                .parents
                .iter()
                .zip(&initial.parents)
                .any(|(a, b)| a.index != b.index || !stable_directory(a.observation, b.observation))
        {
            return Err(bad());
        }
        let mut changed = HashSet::new();
        for ordinal in 0..self.completed {
            changed.insert(manifest.parent_index(ordinal)?);
        }
        if self
            .parents
            .iter()
            .zip(&initial.parents)
            .any(|(a, b)| !changed.contains(&a.index) && a.observation != b.observation)
        {
            return Err(bad());
        }
        let mut groups: HashMap<u32, (u32, u32)> = HashMap::new();
        let remaining = manifest
            .members
            .len()
            .saturating_sub(self.completed.min(manifest.root_index()) as usize);
        for (index, member) in manifest.members.iter().enumerate() {
            if let Some(group) = member.link {
                let counts = groups.entry(group).or_insert((0, 0));
                counts.0 += 1;
                if index >= remaining {
                    counts.1 += 1;
                }
            }
        }
        let mut expected: Vec<_> = groups.into_iter().collect();
        expected.sort_by_key(|(index, _)| *index);
        if self.links.len() != expected.len() {
            return Err(bad());
        }
        for (state, (index, (total, removed))) in self.links.iter().zip(expected) {
            let original = manifest.members[index as usize].source;
            if state.index != index || state.removed != removed || state.removed > total {
                return Err(bad());
            }
            match state.observation {
                Some(observed) if removed < total => {
                    if removed == 0 {
                        if observed != original {
                            return Err(bad());
                        }
                    } else if !link_transition(observed, original, removed) {
                        return Err(bad());
                    }
                }
                None if removed == total => {}
                _ => return Err(bad()),
            }
        }
        if let Some(gate) = self.pending {
            let mut copy = self.clone();
            copy.prepare(manifest, gate)?;
        }
        Ok(())
    }
    pub fn prepare(
        &mut self,
        manifest: &TreeRetirementManifest,
        gate: TreeRetirementGate,
    ) -> io::Result<()> {
        if self.completed >= manifest.total() || gate.ordinal != self.completed {
            return Err(bad());
        }
        let (source, target, parent, target_parent) = gate_binding(manifest, gate.ordinal)?;
        let expected = if let Some(group) = manifest.link_index(gate.ordinal)? {
            link_state(self, group)?.observation.ok_or_else(bad)?
        } else if directory(source) {
            expected_parent(
                self,
                if gate.ordinal == manifest.root_index() {
                    manifest.root_index()
                } else {
                    manifest.root_index() - 1 - gate.ordinal
                },
            )?
            .observation
        } else {
            source
        };
        if gate.source != expected
            || gate.target != target
            || gate.source_parent != parent
            || gate.target_parent != target_parent
        {
            return Err(bad());
        }
        if self.pending.is_some_and(|previous| previous != gate) {
            return Err(bad());
        }
        self.pending = Some(gate);
        Ok(())
    }
    pub fn ack(
        &mut self,
        manifest: &TreeRetirementManifest,
        receipt: TreeRetirementReceipt,
    ) -> io::Result<()> {
        if self.completed >= manifest.total() {
            return Err(bad());
        }
        let gate = self.pending.ok_or_else(bad)?;
        if receipt.ordinal != self.completed
            || receipt.ordinal != gate.ordinal
            || receipt.source_parent.metadata.file != gate.source_parent
        {
            return Err(bad());
        }
        let index = manifest.parent_index(receipt.ordinal)?;
        let slot = self
            .parents
            .binary_search_by_key(&index, |entry| entry.index)
            .map_err(|_| bad())?;
        let link_slot = match manifest.link_index(receipt.ordinal)? {
            Some(index) => {
                let slot = self
                    .links
                    .binary_search_by_key(&index, |state| state.index)
                    .map_err(|_| bad())?;
                let previous = self.links[slot];
                let next = receipt.link.ok_or_else(bad)?;
                if next.index != index || next.removed != previous.removed + 1 {
                    return Err(bad());
                }
                let last = manifest.root_index() - 1 - receipt.ordinal == index;
                if last {
                    if next.observation.is_some() {
                        return Err(bad());
                    }
                } else if !link_transition(
                    next.observation.ok_or_else(bad)?,
                    previous.observation.ok_or_else(bad)?,
                    1,
                ) {
                    return Err(bad());
                }
                Some((slot, next))
            }
            None => {
                if receipt.link.is_some() {
                    return Err(bad());
                }
                None
            }
        };
        let parent = &mut self.parents[slot];
        if !stable_directory(receipt.source_parent, parent.observation) {
            return Err(bad());
        }
        parent.observation = receipt.source_parent;
        if let Some((slot, next)) = link_slot {
            self.links[slot] = next;
        }
        self.completed += 1;
        self.pending = None;
        Ok(())
    }
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        if self.parents.len() > 8194 || self.links.len() > TREE_RETIREMENT_MAX_MEMBERS {
            return Err(bad());
        }
        let version2 = !self.links.is_empty();
        let mut out = if version2 {
            b"JWMTCRS2".to_vec()
        } else {
            b"JWMTCRS1".to_vec()
        };
        put_u32(&mut out, self.completed);
        out.push(u8::from(self.pending.is_some()));
        if let Some(gate) = self.pending {
            put_gate(&mut out, gate);
        }
        put_u32(&mut out, self.parents.len() as u32);
        for parent in &self.parents {
            put_u32(&mut out, parent.index);
            put_obs(&mut out, parent.observation);
        }
        if version2 {
            put_u32(&mut out, self.links.len() as u32);
            for state in &self.links {
                put_u32(&mut out, state.index);
                put_u32(&mut out, state.removed);
                out.push(u8::from(state.observation.is_some()));
                if let Some(value) = state.observation {
                    put_obs(&mut out, value);
                }
            }
        }
        Ok(out)
    }
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > 16 * 1024 * 1024 {
            return Err(bad());
        }
        let mut d = Decoder { bytes, offset: 0 };
        let version2 = match d.take(8)? {
            b"JWMTCRS1" => false,
            b"JWMTCRS2" => true,
            _ => return Err(bad()),
        };
        let completed = d.u32()?;
        let pending = match d.take(1)?[0] {
            0 => None,
            1 => Some(read_gate(&mut d)?),
            _ => return Err(bad()),
        };
        let count = d.u32()? as usize;
        if count > 8194 {
            return Err(bad());
        }
        if d.bytes.len().saturating_sub(d.offset) < count.checked_mul(72).ok_or_else(bad)? {
            return Err(bad());
        }
        let mut parents = Vec::with_capacity(count);
        for _ in 0..count {
            parents.push(TreeRetirementParent {
                index: d.u32()?,
                observation: d.observation()?,
            });
        }
        let mut links = Vec::new();
        if version2 {
            let count = d.u32()? as usize;
            if count > TREE_RETIREMENT_MAX_MEMBERS
                || d.bytes.len().saturating_sub(d.offset) < count.checked_mul(9).ok_or_else(bad)?
            {
                return Err(bad());
            }
            links.reserve(count);
            for _ in 0..count {
                let index = d.u32()?;
                let removed = d.u32()?;
                let observation = match d.take(1)?[0] {
                    0 => None,
                    1 => Some(d.observation()?),
                    _ => return Err(bad()),
                };
                links.push(TreeRetirementLinkState {
                    index,
                    removed,
                    observation,
                });
            }
        }
        d.end()?;
        Ok(Self {
            links,
            completed,
            pending,
            parents,
        })
    }
}
fn put_gate(out: &mut Vec<u8>, gate: TreeRetirementGate) {
    put_u32(out, gate.ordinal);
    put_id(out, gate.source_parent);
    put_obs(out, gate.source);
    put_id(out, gate.target_parent);
    put_obs(out, gate.target);
}
fn read_gate(d: &mut Decoder<'_>) -> io::Result<TreeRetirementGate> {
    Ok(TreeRetirementGate {
        ordinal: d.u32()?,
        source_parent: d.id()?,
        source: d.observation()?,
        target_parent: d.id()?,
        target: d.observation()?,
    })
}
fn compatible(now: NamespaceObservation, original: NamespaceObservation) -> bool {
    if directory(original) {
        stable_directory(now, original)
    } else {
        now == original
    }
}
fn gate_binding(
    manifest: &TreeRetirementManifest,
    ordinal: u32,
) -> io::Result<(
    NamespaceObservation,
    NamespaceObservation,
    FileIdentity,
    FileIdentity,
)> {
    Ok(match manifest.member_at(ordinal)? {
        None => (
            manifest.source_root,
            manifest.target_root,
            manifest.hold_parent,
            manifest.destination_parent,
        ),
        Some(member) => (
            member.source,
            member.target,
            member
                .parent
                .map_or(manifest.source_root.metadata.file, |i| {
                    manifest.members[i as usize].source.metadata.file
                }),
            member
                .parent
                .map_or(manifest.target_root.metadata.file, |i| {
                    manifest.members[i as usize].target.metadata.file
                }),
        ),
    })
}

pub(super) struct TreeRetirementContext<'a, 'b> {
    pub retired: &'a mut Retirement<'b>,
    pub destination: &'a DirectoryHandle,
    pub displayed_destination: &'a Path,
    pub name: &'a OsStr,
    pub cancel: &'a Cancellation,
    pub verify_routes: &'a dyn Fn() -> io::Result<()>,
    pub checkpoint: &'a dyn Fn(MoveCheckpoint) -> io::Result<()>,
}
fn metadata(file: &impl rustix::fd::AsFd) -> io::Result<NamespaceObservation> {
    obs(&fs::fstat(file)?)
}
fn hash_member(
    root: &DirectoryHandle,
    path: &Path,
    expected: NamespaceObservation,
    cancel: &Cancellation,
) -> io::Result<[u8; 32]> {
    cancelled(cancel)?;
    let pin = fs::openat2(
        &root.fd,
        path,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?;
    if metadata(&pin)? != expected {
        return Err(bad());
    }
    let mut hash = Sha256::new();
    match FileType::from_raw_mode(expected.mode) {
        FileType::RegularFile => {
            let mut file = File::from(fs::open(
                crate::copy::fd_path(&pin),
                OFlags::RDONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            if metadata(&file)? != expected {
                return Err(bad());
            }
            let mut bytes = [0; 128 * 1024];
            loop {
                cancelled(cancel)?;
                let count = file.read(&mut bytes)?;
                if count == 0 {
                    break;
                }
                hash.update(&bytes[..count]);
            }
            if metadata(&file)? != expected {
                return Err(bad());
            }
        }
        FileType::Symlink => hash.update(fs::readlinkat(&pin, "", Vec::new())?.to_bytes()),
        _ => return Err(bad()),
    }
    if metadata(&pin)? != expected || observe_member(root, path)? != expected {
        return Err(bad());
    }
    Ok(hash.finalize())
}
fn root_handle(parent: &DirectoryHandle, name: &OsStr) -> io::Result<Option<DirectoryHandle>> {
    match fs::openat2(
        &parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    ) {
        Ok(fd) => DirectoryHandle::from_directory_fd(fd).map(Some),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
pub(super) fn capture(
    context: &TreeRetirementContext<'_, '_>,
    original: &TreeCopyPlan,
    original_root: NamespaceObservation,
    stage: &crate::TreeCopyStageCheckpoint,
) -> io::Result<TreeRetirementManifest> {
    let c = context;
    (c.verify_routes)()?;
    cancelled(c.cancel)?;
    let source = root_handle(&c.retired.wrapper, OsStr::new("item"))?.ok_or_else(bad)?;
    let target = root_handle(c.destination, c.name)?.ok_or_else(bad)?;
    if source.identity() != original_root.metadata.file
        || target.identity() != stage.tree_identity
        || stage.completed != stage.entries
        || stage.candidate.is_some()
        || stage.member_regular.is_some()
    {
        return Err(bad());
    }
    let plan = plan_tree_copy(&c.retired.path, source.identity(), c.cancel).map_err(|_| bad())?;
    if plan.entries != original.entries
        || relocated_source_manifest(
            &plan,
            &original.root,
            c.retired.parent.identity(),
            original_root,
            c.cancel,
        )? != stage.manifest
    {
        return Err(bad());
    }
    let groups = crate::tree_copy_links::TreeLinkGroups::new(&plan.entries);
    let mut captured_prefix = empty_prefix(stage.hard_links);
    let mut members = Vec::with_capacity(plan.entries.len());
    let mut directories = HashMap::new();
    let mut source_groups = HashMap::new();
    for entry in &plan.entries {
        cancelled(c.cancel)?;
        let parent = entry.relative.parent().ok_or_else(bad)?;
        let parent = if parent.as_os_str().is_empty() {
            None
        } else {
            Some(*directories.get(parent).ok_or_else(bad)?)
        };
        let from = observe_member(&source, &entry.relative)?;
        let to = observe_member(&target, &entry.relative)?;
        if from.metadata.file != entry.identity {
            return Err(bad());
        }
        captured_prefix = extend_prefix(
            captured_prefix,
            members.len(),
            entry,
            &to,
            stage.hard_links && groups.get(members.len()).is_some(),
        );
        let representative = source_groups.get(&from.metadata.file).copied();
        let content = if entry.kind == FileKind::Directory {
            None
        } else if let Some(index) = representative {
            let leader: &TreeRetirementMember = &members[index as usize];
            if leader.source != from || leader.target != to {
                return Err(bad());
            }
            leader.content
        } else {
            let hash = hash_member(&source, &entry.relative, from, c.cancel)?;
            if hash_member(&target, &entry.relative, to, c.cancel)? != hash {
                return Err(bad());
            }
            Some(hash)
        };
        if entry.kind == FileKind::Directory {
            directories.insert(entry.relative.clone(), members.len() as u32);
        }
        members.push(TreeRetirementMember {
            link: if entry.kind != FileKind::Directory && from.links > 1 {
                Some(
                    *source_groups
                        .entry(from.metadata.file)
                        .or_insert(members.len() as u32),
                )
            } else {
                None
            },
            parent,
            name: entry.relative.file_name().ok_or_else(bad)?.to_owned(),
            source: from,
            target: to,
            content,
        });
    }
    let target_plan = plan_tree_copy(
        &c.displayed_destination.join(c.name),
        target.identity(),
        c.cancel,
    )
    .map_err(|_| bad())?;
    if target_plan.entries.len() != plan.entries.len()
        || target_plan
            .entries
            .iter()
            .zip(&plan.entries)
            .any(|(a, b)| a.relative != b.relative || a.kind != b.kind)
        || captured_prefix != stage.prefix_digest
        || relocated_source_manifest(
            &plan,
            &original.root,
            c.retired.parent.identity(),
            original_root,
            c.cancel,
        )? != stage.manifest
    {
        return Err(bad());
    }
    let manifest = TreeRetirementManifest {
        hard_links: stage.hard_links,
        original: original.root.clone(),
        original_parent: c.retired.parent.identity(),
        hold: c.retired.path.clone(),
        hold_parent: c.retired.wrapper.identity(),
        destination: c.displayed_destination.join(c.name),
        destination_parent: c.destination.identity(),
        source_root: metadata(&source.fd)?,
        target_root: metadata(&target.fd)?,
        hold_directory: metadata(&c.retired.wrapper.fd)?,
        source_manifest: stage.manifest,
        target_prefix: stage.prefix_digest,
        members,
    };
    manifest.validate()?;
    let cursor = TreeRetirementCursor::initial(&manifest)?;
    validate_remaining(c, &manifest, &cursor)?;
    Ok(manifest)
}
fn verify_context(c: &TreeRetirementContext<'_, '_>, m: &TreeRetirementManifest) -> io::Result<()> {
    (c.verify_routes)()?;
    cancelled(c.cancel)?;
    if c.retired.parent.identity() != m.original_parent
        || c.retired.wrapper.identity() != m.hold_parent
        || c.retired.path != m.hold
        || c.destination.identity() != m.destination_parent
        || c.displayed_destination.join(c.name) != m.destination
    {
        return Err(bad());
    }
    let held = metadata(&c.retired.wrapper.fd)?;
    if !stable_directory(held, m.hold_directory) || held.uid != rustix::process::geteuid().as_raw()
    {
        return Err(bad());
    }
    Ok(())
}
fn validate_target(
    c: &TreeRetirementContext<'_, '_>,
    m: &TreeRetirementManifest,
) -> io::Result<DirectoryHandle> {
    verify_context(c, m)?;
    let target = root_handle(c.destination, c.name)?.ok_or_else(bad)?;
    if metadata(&target.fd)? != m.target_root {
        return Err(bad());
    }
    let plan = plan_tree_copy(&m.destination, target.identity(), c.cancel).map_err(|_| bad())?;
    if plan.entries.len() != m.members.len() {
        return Err(bad());
    }
    for (index, (entry, member)) in plan.entries.iter().zip(&m.members).enumerate() {
        let relative = m.relative(index)?;
        if entry.relative != relative
            || entry.identity != member.target.metadata.file
            || observe_member(&target, &relative)? != member.target
        {
            return Err(bad());
        }
        if let Some(hash) = member.content
            && member.link.is_none_or(|leader| leader == index as u32)
            && hash_member(&target, &relative, member.target, c.cancel)? != hash
        {
            return Err(bad());
        }
    }
    if metadata(&target.fd)? != m.target_root {
        return Err(bad());
    }
    verify_context(c, m)?;
    Ok(target)
}
fn expected_parent(cursor: &TreeRetirementCursor, index: u32) -> io::Result<&TreeRetirementParent> {
    cursor
        .parents
        .binary_search_by_key(&index, |p| p.index)
        .ok()
        .map(|i| &cursor.parents[i])
        .ok_or_else(bad)
}
fn link_state(cursor: &TreeRetirementCursor, index: u32) -> io::Result<TreeRetirementLinkState> {
    cursor
        .links
        .binary_search_by_key(&index, |state| state.index)
        .ok()
        .map(|slot| cursor.links[slot])
        .ok_or_else(bad)
}
fn link_transition(now: NamespaceObservation, before: NamespaceObservation, removed: u32) -> bool {
    if removed == 1 {
        return crate::tree_copy_links::follows_link_removal(before, now);
    }
    let mut adjusted = now;
    adjusted.links = before.links;
    adjusted.metadata.ctime_seconds = before.metadata.ctime_seconds;
    adjusted.metadata.ctime_nanos = before.metadata.ctime_nanos;
    before.links.checked_sub(u64::from(removed)) == Some(now.links)
        && adjusted == before
        && (now.metadata.ctime_seconds, now.metadata.ctime_nanos)
            >= (before.metadata.ctime_seconds, before.metadata.ctime_nanos)
}
fn source_expected(
    m: &TreeRetirementManifest,
    cursor: &TreeRetirementCursor,
    index: usize,
) -> io::Result<NamespaceObservation> {
    let value = m.members[index].source;
    if let Some(group) = m.members[index].link {
        return link_state(cursor, group)?.observation.ok_or_else(bad);
    }
    Ok(if directory(value) {
        expected_parent(cursor, index as u32)?.observation
    } else {
        value
    })
}
fn pending_absent(
    c: &TreeRetirementContext<'_, '_>,
    m: &TreeRetirementManifest,
    cursor: &TreeRetirementCursor,
) -> io::Result<bool> {
    if cursor.completed == m.total() {
        return Ok(false);
    }
    let gate = match cursor.pending {
        Some(gate) => gate,
        None => return Ok(false),
    };
    if gate.ordinal == m.root_index() {
        return Ok(root_handle(&c.retired.wrapper, OsStr::new("item"))?.is_none());
    }
    let source = root_handle(&c.retired.wrapper, OsStr::new("item"))?.ok_or_else(bad)?;
    let index = m.members.len() - 1 - gate.ordinal as usize;
    let path = m.relative(index)?;
    let parent = pinned_child_dir(&source, path.parent().ok_or_else(bad)?).map_err(|_| bad())?;
    match fs::statat(
        &parent.fd,
        path.file_name().ok_or_else(bad)?,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Err(rustix::io::Errno::NOENT) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(error.into()),
    }
}
fn validate_remaining(
    c: &TreeRetirementContext<'_, '_>,
    m: &TreeRetirementManifest,
    cursor: &TreeRetirementCursor,
) -> io::Result<DirectoryHandle> {
    verify_context(c, m)?;
    m.validate()?;
    cursor.validate(m)?;
    let target = validate_target(c, m)?;
    let absent = pending_absent(c, m, cursor)?;
    let source = root_handle(&c.retired.wrapper, OsStr::new("item"))?;
    let source_absent = source.is_none();
    if cursor.completed == m.total() || cursor.completed == m.root_index() && absent {
        if source.is_some() {
            return Err(bad());
        }
    } else {
        let source = source.ok_or_else(bad)?;
        let count = m
            .members
            .len()
            .checked_sub(cursor.completed as usize + usize::from(absent))
            .ok_or_else(bad)?;
        let plan = plan_tree_copy(&m.hold, source.identity(), c.cancel).map_err(|_| bad())?;
        if plan.entries.len() != count {
            return Err(bad());
        }
        let pending_group = if absent {
            m.link_index(cursor.completed)?
        } else {
            None
        };
        let relaxed = if absent {
            Some(m.parent_index(cursor.completed)?)
        } else {
            None
        };
        let root = metadata(&source.fd)?;
        let root_expected = expected_parent(cursor, m.root_index())?.observation;
        if if relaxed == Some(m.root_index()) {
            !stable_directory(root, root_expected)
        } else {
            root != root_expected
        } {
            return Err(bad());
        }
        for (index, entry) in plan.entries.iter().enumerate() {
            let relative = m.relative(index)?;
            if entry.relative != relative || entry.identity != m.members[index].source.metadata.file
            {
                return Err(bad());
            }
            let actual = observe_member(&source, &relative)?;
            let expected = source_expected(m, cursor, index)?;
            if m.members[index].link.is_some() && m.members[index].link == pending_group {
                if !link_transition(actual, expected, 1) {
                    return Err(bad());
                }
            } else if if relaxed == Some(index as u32) {
                !stable_directory(actual, expected)
            } else {
                actual != expected
            } {
                return Err(bad());
            }
            if let Some(hash) = m.members[index].content
                && m.members[index]
                    .link
                    .is_none_or(|leader| leader == index as u32)
                && hash_member(&source, &relative, actual, c.cancel)? != hash
            {
                return Err(bad());
            }
        }
    }
    let wrapper = metadata(&c.retired.wrapper.fd)?;
    let expected = expected_parent(cursor, m.wrapper_index())?.observation;
    let relax = absent && cursor.completed == m.root_index();
    if if relax {
        !stable_directory(wrapper, expected)
    } else {
        wrapper != expected
    } {
        return Err(bad());
    }
    let directory = fs::openat(
        &c.retired.wrapper.fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut names = Vec::new();
    for entry in fs::Dir::read_from(&directory)? {
        let entry = entry?;
        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
            names.push(entry.file_name().to_bytes().to_vec());
        }
    }
    if if source_absent {
        !names.is_empty()
    } else {
        names != [b"item".to_vec()]
    } {
        return Err(bad());
    }
    verify_context(c, m)?;
    Ok(target)
}
fn parent_handle(
    c: &TreeRetirementContext<'_, '_>,
    m: &TreeRetirementManifest,
    index: u32,
) -> io::Result<DirectoryHandle> {
    if index == m.wrapper_index() {
        return DirectoryHandle::from_directory_fd(fs::openat(
            &c.retired.wrapper.fd,
            ".",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
    }
    let root = root_handle(&c.retired.wrapper, OsStr::new("item"))?.ok_or_else(bad)?;
    if index == m.root_index() {
        return Ok(root);
    }
    pinned_child_dir(&root, &m.relative(index as usize)?).map_err(|_| bad())
}
fn next_gate(
    c: &TreeRetirementContext<'_, '_>,
    m: &TreeRetirementManifest,
    cursor: &TreeRetirementCursor,
    target: &DirectoryHandle,
) -> io::Result<TreeRetirementGate> {
    verify_context(c, m)?;
    if obs(&stat(c.destination, c.name)?)? != m.target_root
        || metadata(&target.fd)? != m.target_root
    {
        return Err(bad());
    }
    let (expected, to, from_parent, target_parent) = gate_binding(m, cursor.completed)?;
    let source = match m.member_at(cursor.completed)? {
        None => metadata(
            &root_handle(&c.retired.wrapper, OsStr::new("item"))?
                .ok_or_else(bad)?
                .fd,
        )?,
        Some(_) => {
            let root = root_handle(&c.retired.wrapper, OsStr::new("item"))?.ok_or_else(bad)?;
            observe_member(
                &root,
                &m.relative(m.members.len() - 1 - cursor.completed as usize)?,
            )?
        }
    };
    let expected = if let Some(group) = m.link_index(cursor.completed)? {
        link_state(cursor, group)?.observation.ok_or_else(bad)?
    } else {
        expected
    };
    if !compatible(source, expected) {
        return Err(bad());
    }
    let target_observed = match m.member_at(cursor.completed)? {
        None => metadata(&target.fd)?,
        Some(_) => observe_member(
            target,
            &m.relative(m.members.len() - 1 - cursor.completed as usize)?,
        )?,
    };
    if target_observed != to {
        return Err(bad());
    }
    Ok(TreeRetirementGate {
        ordinal: cursor.completed,
        source_parent: from_parent,
        source,
        target_parent,
        target: to,
    })
}
pub(super) fn execute_retirement(
    c: &mut TreeRetirementContext<'_, '_>,
    journal: &TreeRetirementJournal,
) -> io::Result<TreeRetirementCursor> {
    let m = &journal.manifest;
    let mut cursor = journal.cursor.clone();
    let target = validate_remaining(c, m, &cursor)?;
    if cursor.completed == m.total() {
        c.retired.modified = true;
        c.retired.contains_item = false;
        return Ok(cursor);
    }
    while cursor.completed < m.total() {
        verify_context(c, m)?;
        let root_step = cursor.completed == m.root_index();
        let index = m.parent_index(cursor.completed)?;
        let parent = parent_handle(c, m, index)?;
        let parent_before = metadata(&parent.fd)?;
        let absent = pending_absent(c, m, &cursor)?;
        if !absent && parent_before != expected_parent(&cursor, index)?.observation {
            return Err(bad());
        }
        let group_index = m.link_index(cursor.completed)?;
        let current_member_index = if root_step {
            None
        } else {
            Some(m.members.len() - 1 - cursor.completed as usize)
        };
        let group_pin = if group_index.is_some() && !absent {
            let name = m
                .member_at(cursor.completed)?
                .ok_or_else(bad)?
                .name
                .as_os_str();
            Some(fs::openat2(
                &parent.fd,
                name,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                fs::ResolveFlags::BENEATH
                    | fs::ResolveFlags::NO_SYMLINKS
                    | fs::ResolveFlags::NO_XDEV,
            )?)
        } else {
            None
        };
        let gate = if absent {
            cursor.pending.ok_or_else(bad)?
        } else {
            next_gate(c, m, &cursor, &target)?
        };
        cursor.prepare(m, gate)?;
        (c.checkpoint)(MoveCheckpoint::TreeRetirementGate(gate))?;
        verify_context(c, m)?;
        if absent {
            validate_remaining(c, m, &cursor)?;
            c.retired.modified = true;
            if root_step {
                c.retired.contains_item = false;
            }
        } else {
            if next_gate(c, m, &cursor, &target)? != gate || metadata(&parent.fd)? != parent_before
            {
                return Err(bad());
            }
            if root_step {
                validate_target(c, m)?;
            }
            if !root_step {
                let member_index = m.members.len() - 1 - cursor.completed as usize;
                let member = &m.members[member_index];
                let path = m.relative(member_index)?;
                if let Some(expected) = member.content {
                    let source =
                        root_handle(&c.retired.wrapper, OsStr::new("item"))?.ok_or_else(bad)?;
                    if hash_member(&source, &path, gate.source, c.cancel)? != expected
                        || hash_member(&target, &path, gate.target, c.cancel)? != expected
                    {
                        return Err(bad());
                    }
                }
                if next_gate(c, m, &cursor, &target)? != gate
                    || metadata(&parent.fd)? != parent_before
                {
                    return Err(bad());
                }
            }

            let name = m
                .member_at(cursor.completed)?
                .map_or(OsStr::new("item"), |entry| entry.name.as_os_str());
            let flags = if directory(gate.source) {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            };
            verify_context(c, m)?;
            cancelled(c.cancel)?;
            let current_parent = parent_handle(c, m, index)?;
            if current_parent.identity() != parent.identity()
                || metadata(&current_parent.fd)? != parent_before
                || next_gate(c, m, &cursor, &target)? != gate
            {
                return Err(bad());
            }
            fs::unlinkat(&parent.fd, name, flags)?;
            c.retired.modified = true;
            if root_step {
                c.retired.contains_item = false;
            }
            (c.checkpoint)(MoveCheckpoint::TreeRetirementUnlinked(gate.ordinal))?;
        }
        parent.sync_entries()?;
        if root_step {
            c.retired.sync_namespace(SourceSyncPhase::Retired)?;
        }
        verify_context(c, m)?;
        let link = if let Some(index) = group_index {
            let previous = link_state(&cursor, index)?;
            let last = current_member_index == Some(index as usize);
            let observed = if let Some(pin) = &group_pin {
                let after = metadata(pin)?;
                if !link_transition(after, gate.source, 1) {
                    return Err(bad());
                }
                Some(after)
            } else if !last {
                let source =
                    root_handle(&c.retired.wrapper, OsStr::new("item"))?.ok_or_else(bad)?;
                let path = m.relative(index as usize)?;
                let observed = observe_member(&source, &path)?;
                if !link_transition(observed, previous.observation.ok_or_else(bad)?, 1)
                    || hash_member(&source, &path, observed, c.cancel)?
                        != m.members[index as usize].content.ok_or_else(bad)?
                {
                    return Err(bad());
                }
                Some(observed)
            } else {
                None
            };
            Some(TreeRetirementLinkState {
                index,
                removed: previous.removed + 1,
                observation: if last { None } else { observed },
            })
        } else {
            None
        };
        let receipt = TreeRetirementReceipt {
            link,
            ordinal: gate.ordinal,
            source_parent: metadata(&parent.fd)?,
        };
        if !stable_directory(receipt.source_parent, parent_before) {
            return Err(bad());
        }
        let name = m
            .member_at(cursor.completed)?
            .map_or(OsStr::new("item"), |entry| entry.name.as_os_str());
        match fs::statat(&parent.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => {}
            _ => return Err(bad()),
        }
        (c.checkpoint)(MoveCheckpoint::TreeRetirementSynced(gate.ordinal))?;
        verify_context(c, m)?;
        let current_parent = parent_handle(c, m, index)?;
        if current_parent.identity() != parent.identity()
            || metadata(&current_parent.fd)? != receipt.source_parent
            || obs(&stat(c.destination, c.name)?)? != m.target_root
        {
            return Err(bad());
        }
        match fs::statat(&current_parent.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => {}
            _ => return Err(bad()),
        }

        if let Some(delta) = receipt.link {
            if let Some(pin) = &group_pin
                && !link_transition(metadata(pin)?, gate.source, 1)
            {
                return Err(bad());
            }
            if let Some(expected) = delta.observation {
                let source =
                    root_handle(&c.retired.wrapper, OsStr::new("item"))?.ok_or_else(bad)?;
                if observe_member(&source, &m.relative(delta.index as usize)?)? != expected {
                    return Err(bad());
                }
            }
        }
        (c.checkpoint)(MoveCheckpoint::TreeRetirementAck(receipt))?;
        cursor.ack(m, receipt)?;
    }
    validate_remaining(c, m, &cursor)?;
    Ok(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn observation(device: u64, inode: u64, directory: bool) -> NamespaceObservation {
        NamespaceObservation {
            metadata: crate::CopyObservation {
                file: FileIdentity { device, inode },
                size: 3,
                mtime_seconds: 1,
                mtime_nanos: 0,
                ctime_seconds: 2,
                ctime_nanos: 0,
            },
            mode: if directory { 0o40700 } else { 0o100600 },
            uid: rustix::process::geteuid().as_raw(),
            gid: rustix::process::getegid().as_raw(),
            links: if directory { 2 } else { 1 },
        }
    }
    fn fixture() -> TreeRetirementManifest {
        TreeRetirementManifest {
            hard_links: false,
            original: PathBuf::from("/tmp/original"),
            original_parent: FileIdentity {
                device: 1,
                inode: 10,
            },
            hold: PathBuf::from("/tmp/.jwm-files-move-fixture/item"),
            hold_parent: FileIdentity {
                device: 1,
                inode: 11,
            },
            destination: PathBuf::from("/var/tmp/output"),
            destination_parent: FileIdentity {
                device: 2,
                inode: 10,
            },
            source_root: observation(1, 1, true),
            target_root: observation(2, 1, true),
            hold_directory: observation(1, 11, true),
            source_manifest: [3; 32],
            target_prefix: [4; 32],
            members: vec![
                TreeRetirementMember {
                    link: None,
                    parent: None,
                    name: OsString::from("a-dir"),
                    source: observation(1, 2, true),
                    target: observation(2, 2, true),
                    content: None,
                },
                TreeRetirementMember {
                    link: None,
                    parent: Some(0),
                    name: OsString::from_vec(b"native-\x80".to_vec()),
                    source: observation(1, 3, false),
                    target: observation(2, 3, false),
                    content: Some([9; 32]),
                },
            ],
        }
    }
    #[test]
    fn compact_manifest_and_cursor_roundtrip_and_malformed_budget_refusal() {
        let manifest = fixture();
        let encoded = manifest.encode().unwrap();
        assert_eq!(TreeRetirementManifest::decode(&encoded).unwrap(), manifest);
        let cursor = TreeRetirementCursor::initial(&manifest).unwrap();
        assert_eq!(
            TreeRetirementCursor::decode(&cursor.encode().unwrap()).unwrap(),
            cursor
        );
        for size in [0, 7, 32, encoded.len() - 1] {
            assert!(TreeRetirementManifest::decode(&encoded[..size]).is_err());
        }
        let mut extra = encoded.clone();
        extra.push(1);
        assert!(TreeRetirementManifest::decode(&extra).is_err());
        let mut invalid = manifest.clone();
        invalid.members[0].parent = Some(1);
        assert!(invalid.encode().is_err());
        let mut hardlink = manifest.clone();
        hardlink.members[1].source.links = 2;
        assert!(hardlink.validate().is_err());
        let mut source = manifest.clone();
        source.members[1].source.metadata.mtime_nanos = 7;
        assert_ne!(manifest.digest().unwrap(), source.digest().unwrap());
    }
    #[test]
    fn gates_require_exact_next_dynamic_directory_witness_and_acks_update_one_parent() {
        let manifest = fixture();
        let mut cursor = TreeRetirementCursor::initial(&manifest).unwrap();
        for ordinal in 0..manifest.total() {
            let (source, target, source_parent, target_parent) =
                gate_binding(&manifest, ordinal).unwrap();
            let source = if directory(source) {
                expected_parent(
                    &cursor,
                    if ordinal == manifest.root_index() {
                        manifest.root_index()
                    } else {
                        manifest.root_index() - 1 - ordinal
                    },
                )
                .unwrap()
                .observation
            } else {
                source
            };
            let gate = TreeRetirementGate {
                ordinal,
                source_parent,
                source,
                target_parent,
                target,
            };
            let mut wrong = gate;
            wrong.ordinal += 1;
            assert!(cursor.prepare(&manifest, wrong).is_err());
            cursor.prepare(&manifest, gate).unwrap();
            cursor.prepare(&manifest, gate).unwrap();
            let mut changed = gate;
            changed.target.mode ^= 1;
            assert!(cursor.prepare(&manifest, changed).is_err());
            let index = manifest.parent_index(ordinal).unwrap();
            let mut parent = expected_parent(&cursor, index).unwrap().observation;
            parent.metadata.mtime_nanos += 1;
            parent.metadata.ctime_nanos += 1;
            let receipt = TreeRetirementReceipt {
                link: None,
                ordinal,
                source_parent: parent,
            };
            cursor.ack(&manifest, receipt).unwrap();
            assert_eq!(cursor.completed, ordinal + 1);
            assert!(cursor.pending.is_none());
            assert_eq!(expected_parent(&cursor, index).unwrap().observation, parent);
            cursor.validate(&manifest).unwrap();
            assert!(cursor.ack(&manifest, receipt).is_err());
        }
        assert_eq!(cursor.completed, 3);
    }
    #[test]
    fn grouped_manifest_cursor_codec_and_known_unlink_delta_are_strict() {
        let mut manifest = fixture();
        manifest.hard_links = true;
        let mut source = manifest.members[1].source;
        source.links = 3;
        let mut target = manifest.members[1].target;
        target.links = 2;
        manifest.members[1].source = source;
        manifest.members[1].target = target;
        manifest.members[1].link = Some(1);
        let mut alias = manifest.members[1].clone();
        alias.name = OsString::from("z-alias");
        manifest.members.push(alias);
        manifest.validate().unwrap();
        let bytes = manifest.encode().unwrap();
        assert!(bytes.starts_with(b"JWMTRET2"));
        assert_eq!(TreeRetirementManifest::decode(&bytes).unwrap(), manifest);
        let mut cursor = TreeRetirementCursor::initial(&manifest).unwrap();
        assert_eq!(cursor.links.len(), 1);
        assert_eq!(
            TreeRetirementCursor::decode(&cursor.encode().unwrap()).unwrap(),
            cursor
        );
        let compact = TreeRetirementCursor {
            completed: 0,
            pending: None,
            parents: vec![],
            links: vec![],
        };
        assert!(compact.encode().unwrap().starts_with(b"JWMTCRS1"));
        for ordinal in 0..2 {
            let previous = cursor.links[0];
            let source = previous.observation.unwrap();
            let parent = manifest.members[0].source.metadata.file;
            let gate = TreeRetirementGate {
                ordinal,
                source_parent: parent,
                source,
                target_parent: manifest.members[0].target.metadata.file,
                target,
            };
            cursor.prepare(&manifest, gate).unwrap();
            let mut after = source;
            after.links -= 1;
            after.metadata.ctime_nanos += 1;
            let delta = TreeRetirementLinkState {
                index: 1,
                removed: ordinal + 1,
                observation: if ordinal == 1 { None } else { Some(after) },
            };
            let mut parent = expected_parent(&cursor, 0).unwrap().observation;
            parent.metadata.ctime_nanos += 1;
            parent.metadata.mtime_nanos += 1;
            let receipt = TreeRetirementReceipt {
                ordinal,
                source_parent: parent,
                link: Some(delta),
            };
            let mut bad = receipt;
            bad.link.as_mut().unwrap().removed += 1;
            assert!(cursor.ack(&manifest, bad).is_err());
            cursor.ack(&manifest, receipt).unwrap();
            cursor.validate(&manifest).unwrap();
        }
        assert!(cursor.links[0].observation.is_none());
        let mut standalone = manifest.clone();
        standalone.members[2].target.metadata.file.inode += 10;
        assert!(standalone.validate().is_err());
        let mut external = manifest.clone();
        external.members[1].target.links += 1;
        external.members[2].target.links += 1;
        assert!(external.validate().is_err());
    }
}
