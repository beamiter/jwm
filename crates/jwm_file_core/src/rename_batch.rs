//! Previewed, bounded same-directory no-replace renames in dependency order.
use crate::{
    COPY_BATCH_LIMIT, Cancellation, DirectoryHandle, FileIdentity, FileKind, RenameError,
    RenameReceipt,
};
use rustix::{
    fs::{self, AtFlags},
    io::Errno,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    ffi::{OsStr, OsString},
    fmt, io,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::Path,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenameBatchSource {
    pub name: OsString,
    pub identity: FileIdentity,
    pub kind: FileKind,
}

/// Literal byte operations. Empty prefix/suffix and an empty find/replace pair
/// are ignored. Replacement applies to every non-overlapping exact match.
/// Numbering follows the prefix and uses the original source selection order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RenameBatchRule {
    pub prefix: OsString,
    pub suffix: OsString,
    pub find: OsString,
    pub replace: OsString,
    pub numbering: Option<RenameBatchNumbering>,
}

/// Decimal sequence with a minimum width. Digits may be from one to ten.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RenameBatchNumbering {
    pub start: u32,
    pub digits: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenameBatchPreview {
    Ready,
    Unchanged,
    InvalidName,
    DuplicateTarget,
    OccupiedBySelection,
    DependencyCycle,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenameBatchEntry {
    pub source: RenameBatchSource,
    pub target: OsString,
    pub status: RenameBatchPreview,
}

/// Immutable preview that binds generated names to the caller's source
/// observations. Filesystem validation happens only on the executor worker.
#[derive(Clone, Debug)]
pub struct RenameBatchPlan {
    entries: Vec<RenameBatchEntry>,
    dependencies: Vec<Option<usize>>,
    execution_order: Vec<usize>,
}

impl RenameBatchPlan {
    pub fn entries(&self) -> &[RenameBatchEntry] {
        &self.entries
    }

    /// Changed entries in dependency-first execution order. Results from an
    /// executor remain aligned with entries(). Undo reverses this order.
    pub fn execution_order(&self) -> &[usize] {
        &self.execution_order
    }

    /// The selected source which must vacate this entry's target first.
    pub fn dependency_for(&self, index: usize) -> Option<usize> {
        self.dependencies.get(index).copied().flatten()
    }

    pub fn changed_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.source.name != entry.target)
            .count()
    }

    pub fn can_execute(&self) -> bool {
        self.changed_count() != 0
            && self.entries.iter().all(|entry| {
                matches!(
                    entry.status,
                    RenameBatchPreview::Ready | RenameBatchPreview::Unchanged
                )
            })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenameBatchInputError {
    InvalidCount,
    InvalidSource,
    DuplicateSource,
    InvalidRule,
    InvalidPlan,
}

impl fmt::Display for RenameBatchInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidCount => "expected a nonempty bounded rename selection",
            Self::InvalidSource => "expected ordinary observed single-basename sources",
            Self::DuplicateSource => "the same source name occurs more than once",
            Self::InvalidRule => "expected bounded rename rules and a valid numbering range",
            Self::InvalidPlan => "rename preview has conflicting or invalid target names",
        })
    }
}

impl std::error::Error for RenameBatchInputError {}

#[derive(Debug)]
pub enum RenameBatchItem {
    Renamed,
    Unchanged,
    ExistingTarget,
    Failed(RenameError),
    DependencyBlocked,
    NotStarted,
}

/// One result aligned with the accepted preview. Undo is offered only for a
/// successful output that still matches its original pinned source.
#[derive(Debug)]
pub struct RenameBatchRecordedItem {
    pub outcome: RenameBatchItem,
    pub receipt: Option<RenameReceipt>,
}

impl RenameBatchRecordedItem {
    fn without_receipt(outcome: RenameBatchItem) -> Self {
        Self {
            outcome,
            receipt: None,
        }
    }
}

/// Worker-side admission and observation around one dependency-ordered rename.
/// The executor may reject admission before invoking `rename`, and must invoke
/// it at most once. Returned receipts retain the original core identity checks.
pub trait RenameBatchExecutor {
    fn execute(
        &mut self,
        entry: &RenameBatchEntry,
        rename: &mut dyn FnMut() -> Result<RenameBatchRecordedItem, RenameError>,
    ) -> Result<RenameBatchRecordedItem, RenameError>;
}

struct RenameBatchStep {
    item: RenameBatchRecordedItem,
    verified: bool,
}

fn valid_name(name: &OsStr) -> bool {
    crate::mkdir::single_name(name) && name.len() <= 255
}

fn replacement(name: &[u8], find: &[u8], replace: &[u8]) -> Vec<u8> {
    if find.is_empty() {
        return name.to_vec();
    }
    let mut result = Vec::new();
    let mut remaining = name;
    while let Some(at) = remaining.windows(find.len()).position(|part| part == find) {
        result.extend_from_slice(&remaining[..at]);
        result.extend_from_slice(replace);
        remaining = &remaining[at + find.len()..];
    }
    result.extend_from_slice(remaining);
    result
}

fn target(source: &RenameBatchSource, rule: &RenameBatchRule, number: &str) -> OsString {
    let replaced = replacement(
        source.name.as_bytes(),
        rule.find.as_bytes(),
        rule.replace.as_bytes(),
    );
    let extension = if source.kind == FileKind::Directory {
        None
    } else {
        replaced
            .iter()
            .rposition(|byte| *byte == b'.')
            .filter(|at| *at > 0)
    };
    let split = extension.unwrap_or(replaced.len());
    let mut name = rule.prefix.as_bytes().to_vec();
    name.extend_from_slice(number.as_bytes());
    name.extend_from_slice(&replaced[..split]);
    name.extend_from_slice(rule.suffix.as_bytes());
    name.extend_from_slice(&replaced[split..]);
    OsString::from_vec(name)
}

/// Pure preview over native Unix names. Replace all literal matches first,
/// then add the prefix, optional original-order sequence, and suffix. File/link
/// suffixes precede the final extension. Directory suffixes append to the full
/// name. A leading dot by itself is part of the basename. No filesystem calls
/// are made here.
pub fn plan_rename_batch(
    sources: &[RenameBatchSource],
    rule: &RenameBatchRule,
) -> Result<RenameBatchPlan, RenameBatchInputError> {
    if sources.is_empty() || sources.len() > COPY_BATCH_LIMIT {
        return Err(RenameBatchInputError::InvalidCount);
    }
    let fields = [&rule.prefix, &rule.suffix, &rule.find, &rule.replace];
    if fields.iter().any(|field| field.len() > 255)
        || (rule.prefix.is_empty()
            && rule.suffix.is_empty()
            && rule.find.is_empty()
            && rule.numbering.is_none())
        || (rule.find.is_empty() && !rule.replace.is_empty())
    {
        return Err(RenameBatchInputError::InvalidRule);
    }
    let numbers = if let Some(numbering) = rule.numbering {
        if !(1..=10).contains(&numbering.digits) {
            return Err(RenameBatchInputError::InvalidRule);
        }
        // Selection count was bounded above, and all sequence values are
        // validated together before any target is generated.
        let last_offset =
            u32::try_from(sources.len() - 1).map_err(|_| RenameBatchInputError::InvalidCount)?;
        let last = numbering
            .start
            .checked_add(last_offset)
            .ok_or(RenameBatchInputError::InvalidRule)?;
        (numbering.start..=last)
            .map(|number| format!("{number:0width$}-", width = numbering.digits))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut selected = HashMap::with_capacity(sources.len());
    for (index, source) in sources.iter().enumerate() {
        if !valid_name(&source.name) || source.kind == FileKind::Other {
            return Err(RenameBatchInputError::InvalidSource);
        }
        if selected.insert(source.name.clone(), index).is_some() {
            return Err(RenameBatchInputError::DuplicateSource);
        }
    }
    let mut entries = Vec::with_capacity(sources.len());
    let mut targets = HashMap::<OsString, usize>::new();
    for (index, source) in sources.iter().enumerate() {
        let target = target(source, rule, numbers.get(index).map_or("", String::as_str));
        let status = if !valid_name(&target) {
            RenameBatchPreview::InvalidName
        } else if target == source.name {
            RenameBatchPreview::Unchanged
        } else {
            RenameBatchPreview::Ready
        };
        if status != RenameBatchPreview::InvalidName {
            *targets.entry(target.clone()).or_default() += 1;
        }
        entries.push(RenameBatchEntry {
            source: source.clone(),
            target,
            status,
        });
    }
    let unchanged = entries
        .iter()
        .filter(|entry| entry.status == RenameBatchPreview::Unchanged)
        .map(|entry| entry.target.clone())
        .collect::<HashSet<_>>();
    for entry in &mut entries {
        if entry.status == RenameBatchPreview::InvalidName {
            continue;
        }
        if targets.get(&entry.target).is_some_and(|count| *count > 1) {
            if entry.status == RenameBatchPreview::Unchanged {
                continue;
            }
            entry.status = if unchanged.contains(&entry.target) {
                RenameBatchPreview::OccupiedBySelection
            } else {
                RenameBatchPreview::DuplicateTarget
            };
        }
    }
    let dependencies = entries
        .iter()
        .map(|entry| {
            (entry.status == RenameBatchPreview::Ready)
                .then(|| selected.get(&entry.target).copied())
                .flatten()
        })
        .collect::<Vec<_>>();
    let execution_order = dependency_order(&mut entries, &dependencies);
    Ok(RenameBatchPlan {
        entries,
        dependencies,
        execution_order,
    })
}

fn dependency_order(
    entries: &mut [RenameBatchEntry],
    dependencies: &[Option<usize>],
) -> Vec<usize> {
    // Duplicate final targets were rejected already. Each selected source
    // can therefore have at most one eligible follower.
    let mut followers = vec![None; entries.len()];
    for (index, dependency) in dependencies.iter().enumerate() {
        if let Some(prerequisite) = dependency {
            followers[*prerequisite] = Some(index);
        }
    }
    let mut blocked = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.status != RenameBatchPreview::Ready)
        .map(|(index, _)| index)
        .collect::<VecDeque<_>>();
    while let Some(prerequisite) = blocked.pop_front() {
        if let Some(follower) = followers[prerequisite]
            && entries[follower].status == RenameBatchPreview::Ready
        {
            entries[follower].status = RenameBatchPreview::OccupiedBySelection;
            blocked.push_back(follower);
        }
    }
    let mut ready = entries
        .iter()
        .enumerate()
        .filter(|(index, entry)| {
            entry.status == RenameBatchPreview::Ready && dependencies[*index].is_none()
        })
        .map(|(index, _)| index)
        .collect::<BTreeSet<_>>();
    let mut execution_order = Vec::new();
    let mut scheduled = vec![false; entries.len()];
    while let Some(index) = ready.pop_first() {
        execution_order.push(index);
        scheduled[index] = true;
        if let Some(follower) = followers[index]
            && entries[follower].status == RenameBatchPreview::Ready
        {
            ready.insert(follower);
        }
    }
    // With unique targets and blocked chains removed, every unscheduled
    // component is a cycle with no free target.
    for (index, entry) in entries.iter_mut().enumerate() {
        if entry.status == RenameBatchPreview::Ready && !scheduled[index] {
            entry.status = RenameBatchPreview::DependencyCycle;
        }
    }
    execution_order
}

impl DirectoryHandle {
    /// Inspect candidate target names on the worker without modifying them.
    /// Includes dangling symlinks and hidden names. The GUI can block an
    /// already-conflicting preview, while execution still refuses late races.
    pub fn rename_batch_existing_targets(
        &self,
        displayed_path: &Path,
        plan: &RenameBatchPlan,
        cancel: &Cancellation,
    ) -> Result<Vec<OsString>, RenameError> {
        let cancelled = || RenameError::Io(io::ErrorKind::Interrupted.into());
        cancel.check().map_err(|_| cancelled())?;
        self.check_rename_batch_parent(displayed_path)?;
        let mut existing = Vec::new();
        for (index, entry) in plan
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.status == RenameBatchPreview::Ready)
        {
            cancel.check().map_err(|_| cancelled())?;
            match fs::statat(&self.fd, &entry.target, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => {
                    if let Some(prerequisite) = plan.dependency_for(index) {
                        let source = &plan.entries[prerequisite].source;
                        let kind = match fs::FileType::from_raw_mode(stat.st_mode) {
                            fs::FileType::Directory => FileKind::Directory,
                            fs::FileType::RegularFile => FileKind::Regular,
                            fs::FileType::Symlink => FileKind::Symlink,
                            _ => FileKind::Other,
                        };
                        if source.identity.device != stat.st_dev
                            || source.identity.inode != stat.st_ino
                            || source.kind != kind
                        {
                            return Err(RenameError::SourceChanged);
                        }
                    } else {
                        existing.push(entry.target.clone());
                    }
                }
                Err(Errno::NOENT) if plan.dependency_for(index).is_some() => {
                    return Err(RenameError::SourceChanged);
                }
                Err(Errno::NOENT) => {}
                Err(error) => return Err(RenameError::Io(error.into())),
            }
        }
        cancel.check().map_err(|_| cancelled())?;
        self.check_rename_batch_parent(displayed_path)?;
        Ok(existing)
    }

    /// Execute one accepted preview in dependency order. Each source is freshly pinned
    /// and checked on this worker, then renamed through the existing atomic
    /// no-replace operation. A changed parent stops the rest of the batch.
    /// Existing targets and changed sources are reported individually.
    /// Cancellation leaves already-renamed entries in place and unstarted
    /// entries marked accordingly. No staging names or automatic rollback.
    pub fn rename_batch_no_replace(
        &self,
        displayed_path: &Path,
        plan: &RenameBatchPlan,
        cancel: &Cancellation,
    ) -> Result<Vec<RenameBatchItem>, RenameBatchInputError> {
        self.rename_batch_using(displayed_path, plan, cancel, false, None)
            .map(|items| items.into_iter().map(|item| item.outcome).collect())
    }

    /// Execute the same no-replace batch while retaining each verified
    /// output's original O_PATH pin as an undo receipt. Results align with
    /// every preview entry, including unchanged and unstarted rows. A rename
    /// whose output cannot be verified remains Renamed with no receipt.
    pub fn rename_batch_recorded(
        &self,
        displayed_path: &Path,
        plan: &RenameBatchPlan,
        cancel: &Cancellation,
    ) -> Result<Vec<RenameBatchRecordedItem>, RenameBatchInputError> {
        self.rename_batch_using(displayed_path, plan, cancel, true, None)
    }

    /// Retain the normal preview, cancellation and dependency semantics while
    /// a worker executor journals each exact source/target before its syscall.
    pub fn rename_batch_recorded_with_executor(
        &self,
        displayed_path: &Path,
        plan: &RenameBatchPlan,
        cancel: &Cancellation,
        executor: &mut dyn RenameBatchExecutor,
    ) -> Result<Vec<RenameBatchRecordedItem>, RenameBatchInputError> {
        self.rename_batch_using(displayed_path, plan, cancel, true, Some(executor))
    }

    fn rename_batch_using(
        &self,
        displayed_path: &Path,
        plan: &RenameBatchPlan,
        cancel: &Cancellation,
        recorded: bool,
        mut executor: Option<&mut dyn RenameBatchExecutor>,
    ) -> Result<Vec<RenameBatchRecordedItem>, RenameBatchInputError> {
        if !plan.can_execute() {
            return Err(RenameBatchInputError::InvalidPlan);
        }
        let mut stopped = false;
        let mut items = plan
            .entries
            .iter()
            .map(|entry| {
                RenameBatchRecordedItem::without_receipt(
                    if entry.status == RenameBatchPreview::Unchanged {
                        RenameBatchItem::Unchanged
                    } else {
                        RenameBatchItem::NotStarted
                    },
                )
            })
            .collect::<Vec<_>>();
        let mut verified = vec![false; plan.entries.len()];
        for &index in &plan.execution_order {
            let entry = &plan.entries[index];
            if stopped || cancel.check().is_err() {
                break;
            }
            if plan
                .dependency_for(index)
                .is_some_and(|prerequisite| !verified[prerequisite])
            {
                items[index] =
                    RenameBatchRecordedItem::without_receipt(RenameBatchItem::DependencyBlocked);
                continue;
            }
            let outcome = if let Some(executor) = executor.as_deref_mut() {
                let mut invoked = false;
                executor
                    .execute(entry, &mut || {
                        if invoked {
                            return Err(RenameError::InvalidName);
                        }
                        invoked = true;
                        self.rename_batch_entry(displayed_path, entry, cancel, true)
                            .map(|step| step.item)
                    })
                    .map(|item| RenameBatchStep {
                        verified: item.receipt.is_some(),
                        item,
                    })
            } else {
                self.rename_batch_entry(displayed_path, entry, cancel, recorded)
            };
            let item = match outcome {
                Ok(step) => {
                    stopped = matches!(step.item.outcome, RenameBatchItem::NotStarted);
                    verified[index] = step.verified;
                    step.item
                }
                Err(RenameError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                    RenameBatchRecordedItem::without_receipt(RenameBatchItem::ExistingTarget)
                }
                Err(error) => {
                    stopped = matches!(error, RenameError::ParentChanged);
                    RenameBatchRecordedItem::without_receipt(RenameBatchItem::Failed(error))
                }
            };
            items[index] = item;
        }
        Ok(items)
    }

    fn rename_batch_entry(
        &self,
        displayed_path: &Path,
        entry: &RenameBatchEntry,
        cancel: &Cancellation,
        recorded: bool,
    ) -> Result<RenameBatchStep, RenameError> {
        self.check_rename_batch_parent(displayed_path)?;
        let source = &entry.source;
        let pin = self
            .pin_listed_item(displayed_path, &source.name, source.identity, source.kind)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    RenameError::SourceChanged
                } else {
                    RenameError::Io(error)
                }
            })?;
        if cancel.check().is_err() {
            return Ok(RenameBatchStep {
                item: RenameBatchRecordedItem::without_receipt(RenameBatchItem::NotStarted),
                verified: false,
            });
        }
        self.rename_child_no_replace(displayed_path, &source.name, source.identity, &entry.target)?;
        let receipt =
            self.completed_rename_receipt(&source.name, source.identity, &entry.target, pin);
        let verified = receipt.is_some();
        Ok(RenameBatchStep {
            item: RenameBatchRecordedItem {
                outcome: RenameBatchItem::Renamed,
                receipt: if recorded { receipt } else { None },
            },
            verified,
        })
    }

    fn check_rename_batch_parent(&self, displayed_path: &Path) -> Result<(), RenameError> {
        let current = Self::open(displayed_path).map_err(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) {
                RenameError::ParentChanged
            } else {
                RenameError::Io(error)
            }
        })?;
        if current.identity() != self.identity() {
            return Err(RenameError::ParentChanged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
        time::{SystemTime, UNIX_EPOCH},
    };

    fn source(name: &OsStr, kind: FileKind) -> RenameBatchSource {
        RenameBatchSource {
            name: name.to_owned(),
            kind,
            identity: FileIdentity {
                device: 1,
                inode: 2,
            },
        }
    }

    #[test]
    fn preview_preserves_raw_bytes_extensions_hidden_names_and_literal_matches() {
        let rule = RenameBatchRule {
            prefix: "prefix-".into(),
            suffix: "-copy".into(),
            find: "a".into(),
            replace: "b".into(),
            numbering: None,
        };
        let names = [
            source(OsStr::from_bytes(b"a-\x80.aa.gz"), FileKind::Regular),
            source(OsStr::new(".a"), FileKind::Regular),
            source(OsStr::new("a.folder"), FileKind::Directory),
            source(OsStr::new("a.txt"), FileKind::Symlink),
        ];
        let plan = plan_rename_batch(&names, &rule).unwrap();
        let actual: Vec<_> = plan
            .entries()
            .iter()
            .map(|entry| entry.target.as_bytes())
            .collect();
        assert_eq!(
            actual,
            [
                b"prefix-b-\x80.bb-copy.gz".as_slice(),
                b"prefix-.b-copy",
                b"prefix-b.folder-copy",
                b"prefix-b-copy.txt"
            ]
        );
        assert!(plan.can_execute());
    }

    #[test]
    fn numbering_follows_prefix_and_preserves_raw_stems_extensions_and_minimum_width() {
        let sources = [
            source(OsStr::from_bytes(b"draft-\x80.tar.gz"), FileKind::Regular),
            source(OsStr::new("folder.ext"), FileKind::Directory),
            source(OsStr::new("link.txt"), FileKind::Symlink),
        ];
        let plan = plan_rename_batch(
            &sources,
            &RenameBatchRule {
                prefix: "batch-".into(),
                suffix: "-copy".into(),
                find: "draft".into(),
                replace: "report".into(),
                numbering: Some(RenameBatchNumbering {
                    start: 0,
                    digits: 3,
                }),
            },
        )
        .unwrap();
        let actual = plan
            .entries()
            .iter()
            .map(|entry| entry.target.as_bytes())
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            [
                b"batch-000-report-\x80.tar-copy.gz".as_slice(),
                b"batch-001-folder.ext-copy",
                b"batch-002-link-copy.txt"
            ]
        );
        assert!(plan.can_execute());
        let maximum = plan_rename_batch(
            &sources[..1],
            &RenameBatchRule {
                numbering: Some(RenameBatchNumbering {
                    start: u32::MAX,
                    digits: 1,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            maximum.entries()[0].target.as_bytes(),
            b"4294967295-draft-\x80.tar.gz"
        );
    }

    #[test]
    fn numbering_validates_the_entire_sequence_and_width_before_planning() {
        let sources = (0..COPY_BATCH_LIMIT)
            .map(|index| source(OsStr::new(&format!("item-{index}")), FileKind::Regular))
            .collect::<Vec<_>>();
        for numbering in [
            RenameBatchNumbering {
                start: 0,
                digits: 0,
            },
            RenameBatchNumbering {
                start: 0,
                digits: 11,
            },
            RenameBatchNumbering {
                start: u32::MAX,
                digits: 10,
            },
        ] {
            assert!(matches!(
                plan_rename_batch(
                    &sources,
                    &RenameBatchRule {
                        numbering: Some(numbering),
                        ..Default::default()
                    }
                ),
                Err(RenameBatchInputError::InvalidRule)
            ));
        }
        let start = u32::MAX - u32::try_from(COPY_BATCH_LIMIT - 1).unwrap();
        let maximum = plan_rename_batch(
            &sources,
            &RenameBatchRule {
                numbering: Some(RenameBatchNumbering { start, digits: 10 }),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(maximum.can_execute());
        assert_eq!(
            maximum.entries().last().unwrap().target,
            OsString::from(format!("{}-item-{}", u32::MAX, COPY_BATCH_LIMIT - 1))
        );
        assert!(matches!(
            plan_rename_batch(
                &sources,
                &RenameBatchRule {
                    numbering: Some(RenameBatchNumbering {
                        start: start + 1,
                        digits: 10
                    }),
                    ..Default::default()
                }
            ),
            Err(RenameBatchInputError::InvalidRule)
        ));
    }

    #[test]
    fn numbering_assignment_stays_in_source_order_across_dependencies_and_unchanged_rows() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), b"first original").unwrap();
        fs::write(fixture.0.join("1-a"), b"second original").unwrap();
        let observed = fixture.plan(&[OsStr::new("a"), OsStr::new("1-a")]);
        let sources = observed
            .entries()
            .iter()
            .map(|entry| entry.source.clone())
            .collect::<Vec<_>>();
        let plan = plan_rename_batch(
            &sources,
            &RenameBatchRule {
                numbering: Some(RenameBatchNumbering {
                    start: 1,
                    digits: 1,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(plan.entries()[0].target, OsStr::new("1-a"));
        assert_eq!(plan.entries()[1].target, OsStr::new("2-1-a"));
        assert_eq!(plan.execution_order(), [1, 0]);
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let items = parent
            .rename_batch_recorded(&fixture.0, &plan, &Cancellation::default())
            .unwrap();
        assert!(
            items
                .iter()
                .all(|item| matches!(item.outcome, RenameBatchItem::Renamed))
        );
        assert_eq!(fs::read(fixture.0.join("1-a")).unwrap(), b"first original");
        assert_eq!(
            fs::read(fixture.0.join("2-1-a")).unwrap(),
            b"second original"
        );
        for &index in plan.execution_order().iter().rev() {
            assert!(
                items[index]
                    .receipt
                    .as_ref()
                    .unwrap()
                    .undo_verified(&parent, &fixture.0)
                    .unwrap()
            );
        }
        assert_eq!(fs::read(fixture.0.join("a")).unwrap(), b"first original");
        assert_eq!(fs::read(fixture.0.join("1-a")).unwrap(), b"second original");

        let unchanged = plan_rename_batch(
            &[
                source(OsStr::new("1-a"), FileKind::Regular),
                source(OsStr::new("b"), FileKind::Regular),
            ],
            &RenameBatchRule {
                find: "1-".into(),
                numbering: Some(RenameBatchNumbering {
                    start: 1,
                    digits: 1,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(unchanged.entries()[0].status, RenameBatchPreview::Unchanged);
        assert_eq!(unchanged.entries()[1].target, OsStr::new("2-b"));
        assert_eq!(unchanged.execution_order(), [1]);
    }

    #[test]
    fn preview_marks_duplicate_targets_selected_names_invalid_and_unchanged() {
        let removal = RenameBatchRule {
            find: "x".into(),
            ..Default::default()
        };
        let sources = [
            source(OsStr::new("ax"), FileKind::Regular),
            source(OsStr::new("axx"), FileKind::Regular),
        ];
        let plan = plan_rename_batch(&sources, &removal).unwrap();
        assert!(
            plan.entries()
                .iter()
                .all(|entry| entry.status == RenameBatchPreview::DuplicateTarget)
        );
        assert!(!plan.can_execute());
        let rule = RenameBatchRule {
            find: "a".into(),
            replace: "aa".into(),
            ..Default::default()
        };
        let sources = [
            source(OsStr::new("a"), FileKind::Regular),
            source(OsStr::new("aa"), FileKind::Regular),
            source(OsStr::new("b"), FileKind::Regular),
        ];
        let plan = plan_rename_batch(&sources, &rule).unwrap();
        assert_eq!(plan.entries()[0].status, RenameBatchPreview::Ready);
        assert_eq!(plan.dependency_for(0), Some(1));
        assert_eq!(plan.execution_order(), [1, 0]);
        assert_eq!(plan.entries()[2].status, RenameBatchPreview::Unchanged);
        assert!(plan.can_execute());
        let invalid = RenameBatchRule {
            prefix: "/".into(),
            ..Default::default()
        };
        assert_eq!(
            plan_rename_batch(&sources, &invalid).unwrap().entries()[0].status,
            RenameBatchPreview::InvalidName
        );
        let invalid = RenameBatchRule {
            prefix: OsString::from_vec(vec![b'x'; 255]),
            ..Default::default()
        };
        assert_eq!(
            plan_rename_batch(&sources, &invalid).unwrap().entries()[0].status,
            RenameBatchPreview::InvalidName
        );
    }

    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("jwm-rename-batch-{}-{nonce}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn plan(&self, names: &[&OsStr]) -> RenameBatchPlan {
            let sources = names
                .iter()
                .map(|name| {
                    let metadata = fs::symlink_metadata(self.0.join(name)).unwrap();
                    let kind = if metadata.is_dir() {
                        FileKind::Directory
                    } else if metadata.is_symlink() {
                        FileKind::Symlink
                    } else {
                        FileKind::Regular
                    };
                    RenameBatchSource {
                        name: name.to_os_string(),
                        kind,
                        identity: FileIdentity {
                            device: metadata.dev(),
                            inode: metadata.ino(),
                        },
                    }
                })
                .collect::<Vec<_>>();
            plan_rename_batch(
                &sources,
                &RenameBatchRule {
                    prefix: "new-".into(),
                    ..Default::default()
                },
            )
            .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn executor_preserves_raw_identity_directories_and_links_without_overwriting() {
        let fixture = Fixture::new();
        let raw = OsStr::from_bytes(b"a-\x80.txt");
        fs::write(fixture.0.join(raw), b"exact original").unwrap();
        fs::create_dir(fixture.0.join("folder")).unwrap();
        fs::write(fixture.0.join("folder/child"), b"contents").unwrap();
        symlink("missing", fixture.0.join("link")).unwrap();
        fs::write(fixture.0.join("conflict"), b"source").unwrap();
        fs::write(fixture.0.join("new-conflict"), b"unrelated existing").unwrap();
        let plan = fixture.plan(&[
            raw,
            OsStr::new("folder"),
            OsStr::new("link"),
            OsStr::new("conflict"),
        ]);
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let result = parent
            .rename_batch_no_replace(&fixture.0, &plan, &Cancellation::default())
            .unwrap();
        assert!(
            result[..3]
                .iter()
                .all(|item| matches!(item, RenameBatchItem::Renamed))
        );
        assert!(matches!(result[3], RenameBatchItem::ExistingTarget));
        for entry in &plan.entries()[..3] {
            assert_eq!(
                fs::symlink_metadata(fixture.0.join(&entry.target))
                    .unwrap()
                    .ino(),
                entry.source.identity.inode
            );
            assert!(!fixture.0.join(&entry.source.name).exists());
        }
        assert_eq!(
            fs::read(fixture.0.join("new-folder/child")).unwrap(),
            b"contents"
        );
        assert_eq!(
            fs::read_link(fixture.0.join("new-link")).unwrap(),
            Path::new("missing")
        );
        assert_eq!(
            fs::read(fixture.0.join("new-conflict")).unwrap(),
            b"unrelated existing"
        );
        assert_eq!(fs::read(fixture.0.join("conflict")).unwrap(), b"source");
    }

    #[test]
    fn executor_refuses_changed_sources_parent_and_cancel_without_rebinding() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), b"first").unwrap();
        fs::write(fixture.0.join("b"), b"second").unwrap();
        let plan = fixture.plan(&[OsStr::new("a"), OsStr::new("b")]);
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(
            parent
                .rename_batch_no_replace(&fixture.0, &plan, &cancel)
                .unwrap()
                .iter()
                .all(|item| matches!(item, RenameBatchItem::NotStarted))
        );
        fs::rename(fixture.0.join("a"), fixture.0.join("old-a")).unwrap();
        fs::write(fixture.0.join("a"), b"replacement").unwrap();
        let result = parent
            .rename_batch_no_replace(&fixture.0, &plan, &Cancellation::default())
            .unwrap();
        assert!(matches!(result[0], RenameBatchItem::Failed(_)));
        assert!(matches!(result[1], RenameBatchItem::Renamed));
        assert_eq!(fs::read(fixture.0.join("a")).unwrap(), b"replacement");
        let alternate = fixture.0.join("different-parent");
        fs::create_dir(&alternate).unwrap();
        let result = parent
            .rename_batch_no_replace(&alternate, &plan, &Cancellation::default())
            .unwrap();
        assert!(matches!(
            result[0],
            RenameBatchItem::Failed(RenameError::ParentChanged)
        ));
        assert!(matches!(result[1], RenameBatchItem::NotStarted));
    }

    #[test]
    fn target_inspection_reports_hidden_and_dangling_names_and_refuses_a_changed_parent() {
        let fixture = Fixture::new();
        for name in ["a", "b", "c"] {
            fs::write(fixture.0.join(name), b"source").unwrap();
        }
        let plan = fixture.plan(&[OsStr::new("a"), OsStr::new("b"), OsStr::new("c")]);
        symlink("missing", fixture.0.join("new-a")).unwrap();
        fs::write(fixture.0.join("new-b"), b"existing target").unwrap();
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        assert_eq!(
            parent
                .rename_batch_existing_targets(&fixture.0, &plan, &Cancellation::default())
                .unwrap(),
            [OsString::from("new-a"), OsString::from("new-b")]
        );
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(
            matches!(parent.rename_batch_existing_targets(&fixture.0, &plan, &cancel),
            Err(RenameError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        let different = fixture.0.join("different");
        fs::create_dir(&different).unwrap();
        assert!(matches!(
            parent.rename_batch_existing_targets(&different, &plan, &Cancellation::default()),
            Err(RenameError::ParentChanged)
        ));

        let hidden = plan_rename_batch(
            &[source(OsStr::new("a"), FileKind::Regular)],
            &RenameBatchRule {
                prefix: ".".into(),
                ..Default::default()
            },
        )
        .unwrap();
        symlink("missing", fixture.0.join(".a")).unwrap();
        assert_eq!(
            parent
                .rename_batch_existing_targets(&fixture.0, &hidden, &Cancellation::default())
                .unwrap(),
            [OsString::from(".a")]
        );
    }

    #[test]
    fn a_conflicting_preview_refuses_the_whole_batch_before_any_rename() {
        let fixture = Fixture::new();
        for name in ["a", "ax", "other"] {
            fs::write(fixture.0.join(name), name.as_bytes()).unwrap();
        }
        let observed = fixture.plan(&[OsStr::new("a"), OsStr::new("ax"), OsStr::new("other")]);
        let sources = observed
            .entries()
            .iter()
            .map(|entry| entry.source.clone())
            .collect::<Vec<_>>();
        let plan = plan_rename_batch(
            &sources,
            &RenameBatchRule {
                find: "x".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        assert_eq!(plan.changed_count(), 1);
        assert!(matches!(
            parent.rename_batch_no_replace(&fixture.0, &plan, &Cancellation::default()),
            Err(RenameBatchInputError::InvalidPlan)
        ));
        for name in ["a", "ax", "other"] {
            assert_eq!(fs::read(fixture.0.join(name)).unwrap(), name.as_bytes());
        }
        assert!(!fixture.0.join("aaaa").exists());
    }

    fn chain_plan(fixture: &Fixture, names: &[&OsStr]) -> RenameBatchPlan {
        let observed = fixture.plan(names);
        let sources = observed
            .entries()
            .iter()
            .map(|entry| entry.source.clone())
            .collect::<Vec<_>>();
        plan_rename_batch(
            &sources,
            &RenameBatchRule {
                prefix: "a".into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn acyclic_chain_executes_dependency_first_with_aligned_receipts_and_reverse_order_undo() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), b"first").unwrap();
        fs::write(fixture.0.join("aa"), b"second").unwrap();
        let plan = chain_plan(&fixture, &[OsStr::new("a"), OsStr::new("aa")]);
        assert!(plan.can_execute());
        assert_eq!(plan.execution_order(), [1, 0]);
        assert_eq!(plan.dependency_for(0), Some(1));
        assert_eq!(plan.dependency_for(1), None);
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        assert!(
            parent
                .rename_batch_existing_targets(&fixture.0, &plan, &Cancellation::default())
                .unwrap()
                .is_empty()
        );
        let items = parent
            .rename_batch_recorded(&fixture.0, &plan, &Cancellation::default())
            .unwrap();
        assert!(
            items
                .iter()
                .all(|item| matches!(item.outcome, RenameBatchItem::Renamed)
                    && item.receipt.is_some())
        );
        assert_eq!(fs::read(fixture.0.join("aa")).unwrap(), b"first");
        assert_eq!(fs::read(fixture.0.join("aaa")).unwrap(), b"second");
        assert!(
            matches!(items[1].receipt.as_ref().unwrap().undo_verified(&parent, &fixture.0),
            Err(RenameError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        for &index in plan.execution_order().iter().rev() {
            assert!(
                items[index]
                    .receipt
                    .as_ref()
                    .unwrap()
                    .undo_verified(&parent, &fixture.0)
                    .unwrap()
            );
            let entry = &plan.entries()[index];
            assert_eq!(
                fs::metadata(fixture.0.join(&entry.source.name))
                    .unwrap()
                    .ino(),
                entry.source.identity.inode
            );
        }
        assert_eq!(fs::read(fixture.0.join("a")).unwrap(), b"first");
        assert_eq!(fs::read(fixture.0.join("aa")).unwrap(), b"second");
        assert!(!fixture.0.join("aaa").exists());
        let unrecorded = parent
            .rename_batch_no_replace(&fixture.0, &plan, &Cancellation::default())
            .unwrap();
        assert!(
            unrecorded
                .iter()
                .all(|item| matches!(item, RenameBatchItem::Renamed))
        );
        assert_eq!(fs::read(fixture.0.join("aa")).unwrap(), b"first");
        assert_eq!(fs::read(fixture.0.join("aaa")).unwrap(), b"second");
    }

    #[test]
    fn failed_chain_prerequisite_blocks_only_followers_even_after_its_name_becomes_vacant() {
        for (failure, recorded) in [("collision", true), ("missing", true), ("missing", false)] {
            let fixture = Fixture::new();
            fs::write(fixture.0.join("a"), b"first").unwrap();
            fs::write(fixture.0.join("aa"), b"second").unwrap();
            fs::write(fixture.0.join("independent"), b"unrelated").unwrap();
            let plan = chain_plan(
                &fixture,
                &[OsStr::new("a"), OsStr::new("aa"), OsStr::new("independent")],
            );
            let parent = DirectoryHandle::open(&fixture.0).unwrap();
            assert!(
                parent
                    .rename_batch_existing_targets(&fixture.0, &plan, &Cancellation::default())
                    .unwrap()
                    .is_empty()
            );
            if failure == "collision" {
                fs::write(fixture.0.join("aaa"), b"late target").unwrap();
            } else {
                fs::rename(fixture.0.join("aa"), fixture.0.join("retained-aa")).unwrap();
            }
            let items = if recorded {
                parent
                    .rename_batch_recorded(&fixture.0, &plan, &Cancellation::default())
                    .unwrap()
            } else {
                parent
                    .rename_batch_no_replace(&fixture.0, &plan, &Cancellation::default())
                    .unwrap()
                    .into_iter()
                    .map(RenameBatchRecordedItem::without_receipt)
                    .collect()
            };
            assert!(matches!(
                items[0].outcome,
                RenameBatchItem::DependencyBlocked
            ));
            assert!(items[0].receipt.is_none() && items[1].receipt.is_none());
            if failure == "collision" {
                assert!(matches!(items[1].outcome, RenameBatchItem::ExistingTarget));
                assert_eq!(fs::read(fixture.0.join("aaa")).unwrap(), b"late target");
                assert_eq!(fs::read(fixture.0.join("aa")).unwrap(), b"second");
            } else {
                assert!(matches!(
                    items[1].outcome,
                    RenameBatchItem::Failed(RenameError::SourceChanged)
                ));
                assert!(
                    !fixture.0.join("aa").exists(),
                    "a skipped follower must leave the newly vacant name free"
                );
                assert_eq!(fs::read(fixture.0.join("retained-aa")).unwrap(), b"second");
            }
            assert!(matches!(items[2].outcome, RenameBatchItem::Renamed));
            assert_eq!(items[2].receipt.is_some(), recorded);
            assert_eq!(fs::read(fixture.0.join("a")).unwrap(), b"first");
            assert_eq!(
                fs::read(fixture.0.join("aindependent")).unwrap(),
                b"unrelated"
            );
        }
    }

    #[test]
    fn chain_target_preflight_requires_the_original_prerequisite_identity_and_kind() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), b"first").unwrap();
        fs::write(fixture.0.join("aa"), b"second").unwrap();
        let plan = chain_plan(&fixture, &[OsStr::new("a"), OsStr::new("aa")]);
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        fs::rename(fixture.0.join("aa"), fixture.0.join("retained-aa")).unwrap();
        fs::write(fixture.0.join("aa"), b"replacement").unwrap();
        assert!(matches!(
            parent.rename_batch_existing_targets(&fixture.0, &plan, &Cancellation::default()),
            Err(RenameError::SourceChanged)
        ));
        fs::remove_file(fixture.0.join("aa")).unwrap();
        assert!(matches!(
            parent.rename_batch_existing_targets(&fixture.0, &plan, &Cancellation::default()),
            Err(RenameError::SourceChanged)
        ));
        symlink("retained-aa", fixture.0.join("aa")).unwrap();
        assert!(matches!(
            parent.rename_batch_existing_targets(&fixture.0, &plan, &Cancellation::default()),
            Err(RenameError::SourceChanged)
        ));
        assert_eq!(fs::read(fixture.0.join("a")).unwrap(), b"first");
    }

    #[test]
    fn cycles_and_unchanged_selected_occupants_cannot_become_executable_plans() {
        let mut entries = vec![
            RenameBatchEntry {
                source: source(OsStr::new("a"), FileKind::Regular),
                target: "b".into(),
                status: RenameBatchPreview::Ready,
            },
            RenameBatchEntry {
                source: source(OsStr::new("b"), FileKind::Regular),
                target: "a".into(),
                status: RenameBatchPreview::Ready,
            },
            RenameBatchEntry {
                source: source(OsStr::new("free"), FileKind::Regular),
                target: "new-free".into(),
                status: RenameBatchPreview::Ready,
            },
        ];
        let dependencies = vec![Some(1), Some(0), None];
        let execution_order = dependency_order(&mut entries, &dependencies);
        assert_eq!(execution_order, [2]);
        assert_eq!(entries[0].status, RenameBatchPreview::DependencyCycle);
        assert_eq!(entries[1].status, RenameBatchPreview::DependencyCycle);
        assert!(
            !(RenameBatchPlan {
                entries,
                dependencies,
                execution_order
            })
            .can_execute()
        );
        let unchanged = plan_rename_batch(
            &[
                source(OsStr::new("a"), FileKind::Regular),
                source(OsStr::new("b"), FileKind::Regular),
            ],
            &RenameBatchRule {
                find: "a".into(),
                replace: "b".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            unchanged.entries()[0].status,
            RenameBatchPreview::OccupiedBySelection
        );
        assert_eq!(unchanged.entries()[1].status, RenameBatchPreview::Unchanged);
        assert!(!unchanged.can_execute());
    }

    #[test]
    fn recorded_batch_undo_preserves_raw_names_kinds_and_original_identity() {
        let fixture = Fixture::new();
        let raw = OsStr::from_bytes(b"raw-%\x80.txt");
        fs::write(fixture.0.join(raw), b"exact bytes").unwrap();
        fs::create_dir(fixture.0.join("folder")).unwrap();
        fs::write(fixture.0.join("folder/child"), b"nested contents").unwrap();
        symlink("missing", fixture.0.join("link")).unwrap();
        let plan = fixture.plan(&[raw, OsStr::new("folder"), OsStr::new("link")]);
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let items = parent
            .rename_batch_recorded(&fixture.0, &plan, &Cancellation::default())
            .unwrap();
        assert_eq!(items.len(), plan.entries().len());
        for item in &items {
            assert!(matches!(item.outcome, RenameBatchItem::Renamed));
            assert_eq!(
                item.receipt.as_ref().unwrap().directory_identity(),
                parent.identity()
            );
        }
        fs::write(fixture.0.join(raw), b"new conflicting file").unwrap();
        assert!(
            matches!(items[0].receipt.as_ref().unwrap().undo_verified(&parent, &fixture.0),
            Err(RenameError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(
            fs::read(fixture.0.join(raw)).unwrap(),
            b"new conflicting file"
        );
        fs::remove_file(fixture.0.join(raw)).unwrap();
        for (entry, item) in plan.entries().iter().zip(items) {
            assert!(
                item.receipt
                    .unwrap()
                    .undo_verified(&parent, &fixture.0)
                    .unwrap()
            );
            assert_eq!(
                fs::symlink_metadata(fixture.0.join(&entry.source.name))
                    .unwrap()
                    .ino(),
                entry.source.identity.inode
            );
            assert!(fs::symlink_metadata(fixture.0.join(&entry.target)).is_err());
        }
        assert_eq!(fs::read(fixture.0.join(raw)).unwrap(), b"exact bytes");
        assert_eq!(
            fs::read(fixture.0.join("folder/child")).unwrap(),
            b"nested contents"
        );
        assert_eq!(
            fs::read_link(fixture.0.join("link")).unwrap(),
            Path::new("missing")
        );
    }

    #[test]
    fn recorded_batch_conflicts_changed_sources_unchanged_and_cancel_have_no_receipts() {
        let fixture = Fixture::new();
        for name in ["a.txt", "b.txt", "c.txt", "unchanged"] {
            fs::write(fixture.0.join(name), name.as_bytes()).unwrap();
        }
        let observed = fixture.plan(&[
            OsStr::new("a.txt"),
            OsStr::new("b.txt"),
            OsStr::new("c.txt"),
            OsStr::new("unchanged"),
        ]);
        let sources = observed
            .entries()
            .iter()
            .map(|entry| entry.source.clone())
            .collect::<Vec<_>>();
        let plan = plan_rename_batch(
            &sources,
            &RenameBatchRule {
                find: ".".into(),
                replace: "-".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let cancel = Cancellation::default();
        cancel.cancel();
        let cancelled = parent
            .rename_batch_recorded(&fixture.0, &plan, &cancel)
            .unwrap();
        assert!(cancelled.iter().all(|item| item.receipt.is_none()));
        assert!(
            cancelled[..3]
                .iter()
                .all(|item| matches!(item.outcome, RenameBatchItem::NotStarted))
        );
        assert!(matches!(cancelled[3].outcome, RenameBatchItem::Unchanged));
        assert!(
            parent
                .rename_batch_existing_targets(&fixture.0, &plan, &Cancellation::default())
                .unwrap()
                .is_empty()
        );
        // Both changes happen after the accepted target inspection.
        fs::rename(fixture.0.join("b.txt"), fixture.0.join("retained-b")).unwrap();
        fs::write(fixture.0.join("b.txt"), b"replacement source").unwrap();
        symlink("missing", fixture.0.join("c-txt")).unwrap();
        let items = parent
            .rename_batch_recorded(&fixture.0, &plan, &Cancellation::default())
            .unwrap();
        assert!(matches!(items[0].outcome, RenameBatchItem::Renamed));
        assert!(items[0].receipt.is_some());
        assert!(matches!(items[1].outcome, RenameBatchItem::Failed(_)));
        assert!(matches!(items[2].outcome, RenameBatchItem::ExistingTarget));
        assert!(matches!(items[3].outcome, RenameBatchItem::Unchanged));
        assert!(items[1..].iter().all(|item| item.receipt.is_none()));
        assert_eq!(
            fs::read(fixture.0.join("b.txt")).unwrap(),
            b"replacement source"
        );
        assert_eq!(fs::read(fixture.0.join("retained-b")).unwrap(), b"b.txt");
        assert_eq!(
            fs::read_link(fixture.0.join("c-txt")).unwrap(),
            Path::new("missing")
        );
    }

    #[test]
    fn recorded_undo_refuses_a_replaced_output_and_drops_unverified_receipt_authority() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), b"original").unwrap();
        let plan = fixture.plan(&[OsStr::new("a")]);
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let mut items = parent
            .rename_batch_recorded(&fixture.0, &plan, &Cancellation::default())
            .unwrap();
        let receipt = items.pop().unwrap().receipt.unwrap();
        fs::rename(fixture.0.join("new-a"), fixture.0.join("retained-original")).unwrap();
        fs::write(fixture.0.join("new-a"), b"replacement").unwrap();
        assert!(matches!(
            receipt.undo_verified(&parent, &fixture.0),
            Err(RenameError::SourceChanged)
        ));
        assert!(!fixture.0.join("a").exists());
        assert_eq!(fs::read(fixture.0.join("new-a")).unwrap(), b"replacement");
        assert_eq!(
            fs::read(fixture.0.join("retained-original")).unwrap(),
            b"original"
        );

        // Exercise the shared post-publication receipt check after an
        // interposed replacement, without turning syscall success into error.
        fs::write(fixture.0.join("b"), b"second original").unwrap();
        let metadata = fs::metadata(fixture.0.join("b")).unwrap();
        let identity = FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let pin = parent
            .pin_listed_item(&fixture.0, OsStr::new("b"), identity, FileKind::Regular)
            .unwrap();
        parent
            .rename_child_no_replace(&fixture.0, OsStr::new("b"), identity, OsStr::new("new-b"))
            .unwrap();
        fs::rename(fixture.0.join("new-b"), fixture.0.join("retained-b")).unwrap();
        fs::write(fixture.0.join("new-b"), b"new replacement").unwrap();
        assert!(
            parent
                .completed_rename_receipt(OsStr::new("b"), identity, OsStr::new("new-b"), pin)
                .is_none()
        );
        assert_eq!(
            fs::read(fixture.0.join("retained-b")).unwrap(),
            b"second original"
        );
        assert_eq!(
            fs::read(fixture.0.join("new-b")).unwrap(),
            b"new replacement"
        );
    }

    #[test]
    fn journal_executor_gates_each_dependency_once_and_preserves_independent_receipts() {
        struct Executor {
            attempted: Vec<OsString>,
        }
        impl RenameBatchExecutor for Executor {
            fn execute(
                &mut self,
                entry: &RenameBatchEntry,
                rename: &mut dyn FnMut() -> Result<RenameBatchRecordedItem, RenameError>,
            ) -> Result<RenameBatchRecordedItem, RenameError> {
                self.attempted.push(entry.source.name.clone());
                if entry.source.name == OsStr::new("aa") {
                    return Err(RenameError::Io(io::Error::other(
                        "journal admission rejected",
                    )));
                }
                let item = rename()?;
                assert!(
                    matches!(rename(), Err(RenameError::InvalidName)),
                    "one admitted step must never execute twice"
                );
                Ok(item)
            }
        }
        let fixture = Fixture::new();
        for name in ["a", "aa", "x"] {
            fs::write(fixture.0.join(name), name.as_bytes()).unwrap();
        }
        let plan = chain_plan(
            &fixture,
            &[OsStr::new("a"), OsStr::new("aa"), OsStr::new("x")],
        );
        let parent = DirectoryHandle::open(&fixture.0).unwrap();
        let mut executor = Executor {
            attempted: Vec::new(),
        };
        let items = parent
            .rename_batch_recorded_with_executor(
                &fixture.0,
                &plan,
                &Cancellation::default(),
                &mut executor,
            )
            .unwrap();
        assert!(matches!(
            items[0].outcome,
            RenameBatchItem::DependencyBlocked
        ));
        assert!(matches!(items[1].outcome, RenameBatchItem::Failed(_)));
        assert!(matches!(items[2].outcome, RenameBatchItem::Renamed));
        assert!(items[2].receipt.is_some());
        assert!(!executor.attempted.contains(&OsString::from("a")));
        assert_eq!(fs::read(fixture.0.join("a")).unwrap(), b"a");
        assert_eq!(fs::read(fixture.0.join("aa")).unwrap(), b"aa");
        assert_eq!(fs::read(fixture.0.join("ax")).unwrap(), b"x");
        assert!(!fixture.0.join("aaa").exists());
    }
}
