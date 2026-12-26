use crate::{Cancellation, FileEntry, FileKind, ListError};
use std::{cmp::Ordering, collections::BinaryHeap, ffi::OsStr, time::SystemTime};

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

// A nonempty suffix of a sorted run. Its position in the input also
// breaks ties between runs in their original order.
struct Head<'a> {
    run: &'a [FileEntry],
    position: usize,
    order: DirectoryOrder,
}

impl Ord for Head<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order
            .compare(&self.run[0], &other.run[0])
            .then(self.position.cmp(&other.position))
            .reverse()
    }
}

impl PartialOrd for Head<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Head<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Head<'_> {}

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
    let mut ready = BinaryHeap::with_capacity(count.div_ceil(RUN));
    for (index, run) in entries.chunks_mut(RUN).enumerate() {
        cancel.check()?;
        run.sort_unstable_by(|left, right| order.compare(left, right));
        ready.push(Head {
            run,
            position: index * RUN,
            order,
        });
    }

    // Merge positions, not whole FileEntry values. The heap borrows each
    // sorted run and only its root changes when a successor is available.
    let mut destinations = vec![0; count];
    for target in 0..count {
        cancel.check()?;
        let mut head = ready.peek_mut().expect("one head per unfinished run");
        destinations[head.position] = target;
        if head.run.len() > 1 {
            head.run = &head.run[1..];
            head.position += 1;
        } else {
            std::collections::binary_heap::PeekMut::pop(head);
        }
    }

    // Move each entry together with its destination. Every swap puts one
    // entry in its final slot, even for a cycle spanning the entire list.
    for i in 0..count {
        cancel.check()?;
        while destinations[i] != i {
            cancel.check()?;
            let j = destinations[i];
            entries.swap(i, j);
            destinations.swap(i, j);
        }
    }
    // Keep the compact snapshot previously provided by the output buffer.
    drop(destinations);
    entries.shrink_to_fit();
    cancel.check()?;
    Ok(entries)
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
    fn uneven_runs_match_a_whole_sort_for_all_orders_and_reuse_the_row_buffer() {
        use std::os::unix::ffi::OsStringExt;
        // Interleave groups, ties, missing metadata and a final one-row run.
        let entries: Vec<_> = (0..4097u64)
            .map(|i| {
                let mut name = format!("{:05}", (i * 227) % 4097).into_bytes();
                if i % 5 == 0 {
                    name.insert(0, 0x80);
                }
                row(
                    OsString::from_vec(name),
                    if i % 11 == 0 {
                        FileKind::Directory
                    } else {
                        FileKind::Regular
                    },
                    (i % 7 != 0).then_some(i % 13),
                    (i % 3 != 0).then_some(i % 17),
                )
            })
            .collect();
        for order in [
            DirectoryOrder::NameAscending,
            DirectoryOrder::NameDescending,
            DirectoryOrder::SizeAscending,
            DirectoryOrder::SizeDescending,
            DirectoryOrder::ModifiedAscending,
            DirectoryOrder::ModifiedDescending,
        ] {
            let mut expected = entries.clone();
            expected.sort_unstable_by(|left, right| order.compare(left, right));
            let input = entries.clone().into_boxed_slice().into_vec();
            let original = input.as_ptr();
            let sorted = sort_entries(input, order, &Cancellation::default()).unwrap();
            assert_eq!(sorted.as_ptr(), original);
            assert_eq!(sorted, expected, "{order:?}");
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
