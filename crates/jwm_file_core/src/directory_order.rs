use crate::{Cancellation, FileEntry, FileKind, ListError};
use std::{cmp::Ordering, collections::BinaryHeap, ffi::OsStr, time::SystemTime, vec::IntoIter};

/// Presentation order for a completed directory snapshot. Every order retains
/// directories before other entries and uses native filename bytes for ties.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DirectoryOrder {
    #[default]
    NameAscending,
    NameDescending,
    SizeAscending,
    SizeDescending,
    ModifiedAscending,
    ModifiedDescending,
}

/// The metadata used to order a directory row, independent of its provider.
pub struct DirectorySortKey<'a> {
    pub is_directory: bool,
    pub name: &'a OsStr,
    pub bytes: Option<u64>,
    pub modified: Option<SystemTime>,
}

impl<'a> From<&'a FileEntry> for DirectorySortKey<'a> {
    fn from(entry: &'a FileEntry) -> Self {
        Self {
            is_directory: entry.kind == FileKind::Directory,
            name: &entry.name,
            bytes: entry.bytes,
            modified: entry.modified,
        }
    }
}

impl DirectoryOrder {
    fn compare(self, left: &FileEntry, right: &FileEntry) -> Ordering {
        self.compare_keys(left.into(), right.into())
    }

    pub fn compare_keys(self, left: DirectorySortKey<'_>, right: DirectorySortKey<'_>) -> Ordering {
        let directories = right.is_directory.cmp(&left.is_directory);
        if directories != Ordering::Equal {
            return directories;
        }
        let name = || {
            left.name
                .as_encoded_bytes()
                .cmp(right.name.as_encoded_bytes())
        };
        let primary = match self {
            Self::NameAscending => return name(),
            Self::NameDescending => return name().reverse(),
            Self::SizeAscending => known_first(left.bytes, right.bytes, false),
            Self::SizeDescending => known_first(left.bytes, right.bytes, true),
            Self::ModifiedAscending => known_first(left.modified, right.modified, false),
            Self::ModifiedDescending => known_first(left.modified, right.modified, true),
        };
        primary.then_with(name)
    }
}

fn known_first<T: Ord>(left: Option<T>, right: Option<T>, descending: bool) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => {
            let compared = left.cmp(&right);
            if descending {
                compared.reverse()
            } else {
                compared
            }
        }
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

struct Head {
    entry: FileEntry,
    run: usize,
    order: DirectoryOrder,
}

impl Ord for Head {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order
            .compare(&self.entry, &other.entry)
            .then(self.run.cmp(&other.run))
            .reverse()
    }
}

impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Head {}

/// Sort on the scan worker in bounded runs. Cancellation is checked between
/// sort runs and merged entries, including when the provider ignores it.
pub(crate) fn sort_entries(
    mut entries: Vec<FileEntry>,
    order: DirectoryOrder,
    cancel: &Cancellation,
) -> Result<Vec<FileEntry>, ListError> {
    const RUN: usize = 1024;
    cancel.check()?;
    let count = entries.len();
    if count <= RUN {
        entries.sort_unstable_by(|left, right| order.compare(left, right));
        cancel.check()?;
        return Ok(entries);
    }
    let mut source = entries.into_iter();
    let mut runs: Vec<IntoIter<FileEntry>> = Vec::with_capacity(count.div_ceil(RUN));
    loop {
        let mut run: Vec<_> = source.by_ref().take(RUN).collect();
        if run.is_empty() {
            break;
        }
        cancel.check()?;
        run.sort_unstable_by(|left, right| order.compare(left, right));
        runs.push(run.into_iter());
    }
    let mut ready = BinaryHeap::with_capacity(runs.len());
    for (run, entries) in runs.iter_mut().enumerate() {
        if let Some(entry) = entries.next() {
            ready.push(Head { entry, run, order });
        }
    }
    let mut sorted = Vec::with_capacity(count);
    while let Some(Head { entry, run, .. }) = ready.pop() {
        cancel.check()?;
        sorted.push(entry);
        if let Some(entry) = runs[run].next() {
            ready.push(Head { entry, run, order });
        }
    }
    cancel.check()?;
    Ok(sorted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Location;
    use std::{
        ffi::OsString,
        time::{Duration, UNIX_EPOCH},
    };

    fn row(
        name: impl Into<OsString>,
        kind: FileKind,
        bytes: Option<u64>,
        time: Option<u64>,
    ) -> FileEntry {
        let name = name.into();
        FileEntry {
            location: Location::Local(name.clone().into()),
            name,
            kind,
            bytes,
            modified: time.map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds)),
            identity: None,
        }
    }

    #[test]
    fn every_order_keeps_directory_groups_known_values_and_native_ties() {
        use std::os::unix::ffi::OsStringExt;
        let entries = vec![
            row("missing", FileKind::Symlink, None, None),
            row("b", FileKind::Regular, Some(2), Some(3)),
            row("a", FileKind::Regular, Some(2), Some(1)),
            row(
                OsString::from_vec(vec![0x80]),
                FileKind::Regular,
                Some(4),
                Some(2),
            ),
            row("dir-z", FileKind::Directory, None, Some(3)),
            row("dir-a", FileKind::Directory, None, Some(1)),
        ];
        let raw = OsString::from_vec(vec![0x80]);
        let cases = [
            (
                DirectoryOrder::NameAscending,
                vec![
                    "dir-a".into(),
                    "dir-z".into(),
                    "a".into(),
                    "b".into(),
                    "missing".into(),
                    raw.clone(),
                ],
            ),
            (
                DirectoryOrder::NameDescending,
                vec![
                    "dir-z".into(),
                    "dir-a".into(),
                    raw.clone(),
                    "missing".into(),
                    "b".into(),
                    "a".into(),
                ],
            ),
            (
                DirectoryOrder::SizeAscending,
                vec![
                    "dir-a".into(),
                    "dir-z".into(),
                    "a".into(),
                    "b".into(),
                    raw.clone(),
                    "missing".into(),
                ],
            ),
            (
                DirectoryOrder::SizeDescending,
                vec![
                    "dir-a".into(),
                    "dir-z".into(),
                    raw.clone(),
                    "a".into(),
                    "b".into(),
                    "missing".into(),
                ],
            ),
            (
                DirectoryOrder::ModifiedAscending,
                vec![
                    "dir-a".into(),
                    "dir-z".into(),
                    "a".into(),
                    raw.clone(),
                    "b".into(),
                    "missing".into(),
                ],
            ),
            (
                DirectoryOrder::ModifiedDescending,
                vec![
                    "dir-z".into(),
                    "dir-a".into(),
                    "b".into(),
                    raw,
                    "a".into(),
                    "missing".into(),
                ],
            ),
        ];
        for (order, expected) in cases {
            let sorted = sort_entries(entries.clone(), order, &Cancellation::default()).unwrap();
            assert_eq!(
                sorted
                    .into_iter()
                    .map(|entry| entry.name)
                    .collect::<Vec<_>>(),
                expected,
                "{order:?}"
            );
        }
    }

    #[test]
    fn merging_multiple_runs_is_complete_and_cancellation_never_returns_a_partial_order() {
        let entries: Vec<_> = (0..10_000)
            .rev()
            .map(|index| {
                row(
                    format!("{index:05}"),
                    FileKind::Regular,
                    Some(index % 7),
                    None,
                )
            })
            .collect();
        let sorted = sort_entries(
            entries.clone(),
            DirectoryOrder::SizeAscending,
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(sorted.len(), entries.len());
        assert!(sorted.windows(2).all(|pair| {
            DirectoryOrder::SizeAscending.compare(&pair[0], &pair[1]) != Ordering::Greater
        }));
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(matches!(
            sort_entries(entries, DirectoryOrder::SizeAscending, &cancel),
            Err(ListError::Cancelled)
        ));
    }
}
