use gtk4::{self as gtk, prelude::*};
use jwm_file_core::{
    COPY_BATCH_LIMIT, DirectoryHandle, DirectoryOrder, DirectorySortKey, FileEntry, FileIdentity,
    FileKind, Location,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::SystemTime,
};

#[derive(Clone, Default)]
pub(crate) struct SavedSelection {
    rows: Vec<SavedRow>,
}

#[derive(Clone)]
struct SavedRow {
    name: OsString,
    kind: FileKind,
    identity: FileIdentity,
    bytes: Option<u64>,
    modified: Option<SystemTime>,
}

impl SavedRow {
    fn matches(&self, entry: &FileEntry) -> bool {
        entry.name == self.name
            && entry.kind == self.kind
            && entry.identity == Some(self.identity)
            && entry.bytes == self.bytes
            && entry.modified == self.modified
    }
}

impl SavedSelection {
    pub(crate) fn capture(entries: &[FileEntry], selected: &gtk::Bitset) -> Self {
        if selected.size() > COPY_BATCH_LIMIT as u64 {
            return Self::default();
        }
        let mut names = HashSet::with_capacity(selected.size() as usize);
        let mut rows = Vec::with_capacity(selected.size() as usize);
        for position in positions(selected) {
            let Some(entry) = entries.get(position as usize) else {
                return Self::default();
            };
            let Some(identity) = entry.identity else {
                return Self::default();
            };
            if !names.insert(entry.name.as_os_str()) {
                return Self::default();
            }
            rows.push(SavedRow {
                name: entry.name.clone(),
                kind: entry.kind,
                identity,
                bytes: entry.bytes,
                modified: entry.modified,
            });
        }
        Self { rows }
    }

    pub(crate) fn rows_for(&self, entries: &[FileEntry], order: DirectoryOrder) -> gtk::Bitset {
        if !direct_lookup(order, self.rows.len()) {
            return restore_by_name(
                entries,
                self.rows.len(),
                self.rows.iter().map(|row| (row.name.as_os_str(), row)),
                SavedRow::matches,
            );
        }
        let selected = gtk::Bitset::new_empty();
        for row in &self.rows {
            if let Some(position) =
                find_presented_row(entries, order, &row.name, |entry| row.matches(entry))
                && let Ok(position) = u32::try_from(position)
            {
                selected.add(position);
            }
        }
        selected
    }
}

/// Restore a selection between two name-ascending views of the same folder.
/// Large selections need no per-name copies or persistent operation records.
pub(super) fn remap_sorted(
    old: &[FileEntry],
    selected: &gtk::Bitset,
    new: &[FileEntry],
) -> gtk::Bitset {
    if selected.size() <= COPY_BATCH_LIMIT as u64 {
        return SavedSelection::capture(old, selected).rows_for(new, DirectoryOrder::NameAscending);
    }
    merge_name_selection(
        old,
        positions(selected),
        new,
        DirectoryOrder::NameAscending,
        FileEntry::eq,
    )
}

fn merge_name_selection(
    old: &[FileEntry],
    selected: impl Iterator<Item = u32>,
    new: &[FileEntry],
    order: DirectoryOrder,
    matches: impl Fn(&FileEntry, &FileEntry) -> bool,
) -> gtk::Bitset {
    debug_assert!(name_ordered(order));
    let restored = gtk::Bitset::new_empty();
    let mut next = 0;
    for position in selected {
        let Some(entry) = old.get(position as usize) else {
            break;
        };
        while next < new.len()
            && order
                .compare_keys((&new[next]).into(), entry.into())
                .is_lt()
        {
            next += 1;
        }
        if next == new.len() {
            break;
        }
        // Skip ambiguous names in a scan racing a directory change.
        let unique = |rows: &[FileEntry], index: usize| {
            (index == 0 || rows[index - 1].name != entry.name)
                && rows
                    .get(index + 1)
                    .is_none_or(|after| after.name != entry.name)
        };
        if entry.identity.is_some()
            && matches(entry, &new[next])
            && unique(old, position as usize)
            && unique(new, next)
        {
            restored.add(next as u32);
        }
    }
    restored
}

#[derive(Clone)]
pub(crate) struct ObservedRow {
    pub(crate) name: OsString,
    pub(crate) kind: FileKind,
    pub(crate) identity: FileIdentity,
}

#[derive(Clone)]
pub(crate) struct ObservedSelection {
    pub(crate) parent: Arc<DirectoryHandle>,
    pub(crate) path: PathBuf,
    pub(crate) rows: Vec<ObservedRow>,
}

pub(crate) fn observe(
    browser: &crate::Browser,
    selection: &gtk::MultiSelection,
) -> Result<ObservedSelection, String> {
    let parent = browser
        .parent
        .as_ref()
        .filter(|_| browser.pending.is_none())
        .ok_or("请等目录加载完成。")?;
    let selected = selection.selection();
    if selected.is_empty() {
        return Err("请先在主文件列表选择项目。".into());
    }
    if selected.size() > COPY_BATCH_LIMIT as u64 {
        return Err(format!("每次最多操作 {COPY_BATCH_LIMIT} 个项目。"));
    }
    let rows = positions(&selected)
        .map(|position| {
            let row = browser.entries.get(position as usize)?;
            (row.kind != FileKind::Other).then_some(ObservedRow {
                name: row.name.clone(),
                identity: row.identity?,
                kind: row.kind,
            })
        })
        .collect::<Option<_>>()
        .ok_or("选区中有特殊文件或无法核对的项目。")?;
    Ok(ObservedSelection {
        parent: parent.clone(),
        path: browser.path().clone(),
        rows,
    })
}

pub(crate) fn positions(selected: &gtk::Bitset) -> impl Iterator<Item = u32> + '_ {
    gtk::BitsetIter::init_first(selected)
        .into_iter()
        .flat_map(|(remaining, first)| std::iter::once(first).chain(remaining))
}

pub(crate) trait PrimarySelectionExt {
    fn selected(&self) -> u32;
    #[cfg(test)]
    fn selected_item(&self) -> Option<gtk::glib::Object>;
    fn set_selected(&self, position: u32);
    fn connect_selected_notify(&self, callback: impl Fn(&gtk::MultiSelection) + 'static);
}

impl PrimarySelectionExt for gtk::MultiSelection {
    // Callers that act on one item need an unambiguous selection.
    fn selected(&self) -> u32 {
        let selected = self.selection();
        if selected.size() == 1 {
            selected.minimum()
        } else {
            gtk::INVALID_LIST_POSITION
        }
    }

    #[cfg(test)]
    fn selected_item(&self) -> Option<gtk::glib::Object> {
        let position = self.selected();
        (position != gtk::INVALID_LIST_POSITION)
            .then(|| self.item(position))
            .flatten()
    }

    fn set_selected(&self, position: u32) {
        if position == gtk::INVALID_LIST_POSITION {
            self.unselect_all();
        } else {
            self.select_item(position, true);
        }
    }

    fn connect_selected_notify(&self, callback: impl Fn(&gtk::MultiSelection) + 'static) {
        // A splice can move or remove selected items. MultiSelection
        // reports this through items-changed alone.
        let callback = Rc::new(callback);
        self.connect_items_changed({
            let callback = callback.clone();
            move |selection, _, _, _| callback(selection)
        });
        self.connect_selection_changed(move |selection, _, _| callback(selection));
    }
}

fn name_ordered(order: DirectoryOrder) -> bool {
    matches!(
        order,
        DirectoryOrder::NameAscending | DirectoryOrder::NameDescending
    )
}

// Name order has a binary lookup. On size or modification order a few
// direct name comparisons are cheaper than hashing every row of a large
// listing. Keep larger requests linear with one index of selected names.
fn direct_lookup(order: DirectoryOrder, requested: usize) -> bool {
    name_ordered(order) || requested <= 4
}

/// Directory-first grouping is common to both directions. Search the two
/// equal ranges with the provider's exact comparison, including raw bytes.
/// A changing directory can yield repeated names, so inspect every witness.
fn named_rows<'a>(
    entries: &'a [FileEntry],
    name: &'a OsStr,
    order: DirectoryOrder,
) -> impl Iterator<Item = (usize, &'a FileEntry)> + 'a {
    debug_assert!(name_ordered(order));
    [true, false].into_iter().flat_map(move |is_directory| {
        let start = entries.partition_point(|entry| {
            order
                .compare_keys(
                    entry.into(),
                    DirectorySortKey {
                        is_directory,
                        name,
                        bytes: None,
                        modified: None,
                    },
                )
                .is_lt()
        });
        entries[start..]
            .iter()
            .take_while(move |entry| {
                (entry.kind == FileKind::Directory) == is_directory && entry.name == name
            })
            .enumerate()
            .map(move |(offset, entry)| (start + offset, entry))
    })
}

fn find_presented_row(
    entries: &[FileEntry],
    order: DirectoryOrder,
    name: &OsStr,
    accept: impl Fn(&FileEntry) -> bool,
) -> Option<usize> {
    fn unique<'a>(
        rows: impl Iterator<Item = (usize, &'a FileEntry)>,
        accept: impl Fn(&FileEntry) -> bool,
    ) -> Option<usize> {
        let mut matches = rows.filter(|(_, entry)| accept(entry));
        let (position, _) = matches.next()?;
        matches.next().is_none().then_some(position)
    }
    if name_ordered(order) {
        unique(named_rows(entries, name, order), accept)
    } else {
        unique(
            entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.name == name),
            accept,
        )
    }
}

/// Restore only a unique witness for each requested native name. Keep
/// pointers to the observed rows, never copies of their names or paths.
fn restore_by_name<'a, T: 'a>(
    entries: &[FileEntry],
    count: usize,
    previous: impl Iterator<Item = (&'a OsStr, &'a T)>,
    accept: impl Fn(&T, &FileEntry) -> bool,
) -> gtk::Bitset {
    struct Candidate<'a, T> {
        // None means the request or a matching observation was ambiguous.
        row: Option<&'a T>,
        position: Option<u32>,
    }
    let selected = gtk::Bitset::new_empty();
    if entries.is_empty() || count == 0 {
        return selected;
    }
    // GTK selection iterators have no lower size hint. Reserve the actual
    // selection size so a large metadata-ordered refresh only indexes once.
    let mut requested = HashMap::with_capacity(count);
    for (name, row) in previous {
        requested
            .entry(name)
            .and_modify(|candidate: &mut Candidate<'_, T>| candidate.row = None)
            .or_insert(Candidate {
                row: Some(row),
                position: None,
            });
    }
    // Set bits in listing order and withdraw the first if a second witness
    // matches. No arbitrary-order traversal of the whole map is needed.
    for (position, entry) in entries.iter().enumerate() {
        if let Some(candidate) = requested.get_mut(entry.name.as_os_str())
            && let Some(row) = candidate.row
            && accept(row, entry)
            && let Ok(position) = u32::try_from(position)
        {
            if let Some(first) = candidate.position.replace(position) {
                selected.remove(first);
                candidate.row = None;
            } else {
                selected.add(position);
            }
        }
    }
    selected
}

/// A refresh can change size or mtime. It must never transfer selection
/// to a replacement, an unverified row or a different hard-link alias.
fn same_observation(before: &FileEntry, after: &FileEntry) -> bool {
    let (Location::Local(a), Location::Local(b)) = (&before.location, &after.location);
    before.identity.is_some()
        && before.identity == after.identity
        && before.name == after.name
        && before.kind == after.kind
        && a.as_os_str() == b.as_os_str()
}

fn find_restorable_row(
    before: &FileEntry,
    after: &[FileEntry],
    order: DirectoryOrder,
) -> Option<usize> {
    find_presented_row(after, order, &before.name, |entry| {
        same_observation(before, entry)
    })
}

/// Resolve a complete native-name selection and keep the first request as its
/// visible anchor. A witness can distinguish an accepted row from stale names.
pub(crate) fn reveal_rows(
    entries: &[FileEntry],
    order: DirectoryOrder,
    names: &[OsString],
    accept: impl Fn(&FileEntry) -> bool,
) -> Option<(u32, gtk::Bitset)> {
    let first = names.first()?;
    let mut requested = HashMap::with_capacity(names.len());
    for name in names {
        if requested.insert(name.as_os_str(), None::<u32>).is_some() {
            return None;
        }
    }
    if direct_lookup(order, names.len()) {
        for name in names {
            let position = find_presented_row(entries, order, name, &accept)?;
            *requested.get_mut(name.as_os_str())? = Some(u32::try_from(position).ok()?);
        }
    } else {
        for (position, entry) in entries.iter().enumerate() {
            if let Some(found) = requested.get_mut(entry.name.as_os_str())
                && accept(entry)
                && found.replace(u32::try_from(position).ok()?).is_some()
            {
                return None;
            }
        }
    }
    let anchor = requested.get(first.as_os_str()).copied().flatten()?;
    let selected = gtk::Bitset::new_empty();
    for position in requested.values() {
        selected.add((*position)?);
    }
    Some((anchor, selected))
}

pub(crate) fn restore_rows(
    before: &[FileEntry],
    after: &[FileEntry],
    selected: &gtk::Bitset,
    before_order: DirectoryOrder,
    order: DirectoryOrder,
) -> gtk::Bitset {
    // Merge dense name-ordered listings in one pass. Sparse selections
    // can skip almost all of the listing.
    let count = selected.size() as usize;
    let dense = count > (before.len().max(after.len()) / 16).max(COPY_BATCH_LIMIT);
    if dense && name_ordered(before_order) && name_ordered(order) {
        if before_order == order {
            return merge_name_selection(
                before,
                positions(selected),
                after,
                order,
                same_observation,
            );
        }
        // Both directions list directories first. Reverse each group
        // independently so the merge follows the incoming name order.
        let split = before.partition_point(|entry| entry.kind == FileKind::Directory);
        let reversed = (0..split)
            .rev()
            .chain((split..before.len()).rev())
            .filter_map(|index| u32::try_from(index).ok())
            .filter(|index| selected.contains(*index));
        return merge_name_selection(before, reversed, after, order, same_observation);
    }
    let previous = positions(selected).map_while(|position| before.get(position as usize));
    // Metadata order has no common sequence to merge. Index a dense
    // selection once instead of searching both kind groups per row.
    if dense || !direct_lookup(order, count) {
        return restore_by_name(
            after,
            before.len().min(count),
            previous.map(|entry| (entry.name.as_os_str(), entry)),
            same_observation,
        );
    }
    let restored = gtk::Bitset::new_empty();
    for entry in previous {
        if let Some(position) = find_restorable_row(entry, after, order)
            && let Ok(position) = u32::try_from(position)
        {
            restored.add(position);
        }
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::{FileIdentity, FileKind, Location};

    fn file(name: &str, inode: u64) -> FileEntry {
        FileEntry {
            location: Location::Local(name.into()),
            name: name.into(),
            kind: FileKind::Regular,
            identity: Some(FileIdentity { device: 1, inode }),
            bytes: None,
            modified: None,
        }
    }

    #[test]
    #[ignore = "requires a private GTK display for selection bitsets"]
    fn saved_selection_restores_native_witnesses_and_rejects_changes_without_truncation() {
        use std::{os::unix::ffi::OsStringExt, time::Duration};
        gtk::init().unwrap();
        let mut raw = file("raw", 2);
        raw.name = OsString::from_vec(b"raw-\x80".to_vec());
        raw.location = Location::Local(PathBuf::from(&raw.name));
        raw.bytes = Some(17);
        raw.modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10));
        let source = [file("a", 1), raw.clone(), file("z", 3)];
        let saved = SavedSelection::capture(&source, &gtk::Bitset::new_range(0, 3));
        let ascending = [
            file("0-early", 9),
            source[0].clone(),
            raw.clone(),
            source[2].clone(),
        ];
        assert_eq!(
            positions(&saved.rows_for(&ascending, DirectoryOrder::NameAscending))
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        let mut alias = raw.clone();
        alias.name = "raw-alias".into();
        alias.location = Location::Local(PathBuf::from(&alias.name));
        let descending = [file("z", 42), raw.clone(), alias.clone(), source[0].clone()];
        assert_eq!(
            positions(&saved.rows_for(&descending, DirectoryOrder::NameDescending))
                .collect::<Vec<_>>(),
            [1, 3],
            "descending lookup must reject both a replaced path and a hard link"
        );
        let metadata_order = [raw.clone(), source[0].clone(), alias, file("z", 42)];
        assert_eq!(
            positions(&saved.rows_for(&metadata_order, DirectoryOrder::SizeDescending))
                .collect::<Vec<_>>(),
            [0, 1]
        );
        let mut modified = raw.clone();
        modified.modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(11));
        assert_eq!(
            positions(&saved.rows_for(
                &[modified, source[0].clone(), source[2].clone()],
                DirectoryOrder::ModifiedDescending,
            ))
            .collect::<Vec<_>>(),
            [1, 2]
        );
        let mut resized = raw.clone();
        resized.bytes = Some(18);
        assert!(
            saved
                .rows_for(&[resized], DirectoryOrder::SizeAscending)
                .is_empty()
        );
        assert_eq!(
            positions(&saved.rows_for(
                &[source[0].clone(), raw.clone(), raw.clone()],
                DirectoryOrder::NameAscending,
            ))
            .collect::<Vec<_>>(),
            [0],
            "an ambiguous observed basename must not restore two rows"
        );
        assert!(
            saved
                .rows_for(&[raw.clone(), raw], DirectoryOrder::NameDescending)
                .is_empty(),
            "the same ambiguity rules apply to descending name order"
        );
        let many = (0..=COPY_BATCH_LIMIT)
            .map(|index| file(&format!("item-{index:03}"), index as u64))
            .collect::<Vec<_>>();
        let oversized =
            SavedSelection::capture(&many, &gtk::Bitset::new_range(0, many.len() as u32));
        assert!(
            oversized.rows.is_empty(),
            "an oversized group is not truncated"
        );
        assert!(
            oversized
                .rows_for(&many, DirectoryOrder::SizeDescending)
                .is_empty()
        );

        // Both directory-first name orders must agree with an individual
        // lookup for each selected file after a watched rescan.
        for order in [
            DirectoryOrder::NameAscending,
            DirectoryOrder::NameDescending,
        ] {
            let mut before = many.clone();
            before[1].kind = FileKind::Directory;
            before[7].kind = FileKind::Directory;
            let mut after = before.clone();
            after[2].bytes = Some(1024);
            after[3].identity = None;
            after[5] = file("item-005", 5000);
            after.push(before[8].clone());
            after.push(file("item-005-alias", 5));
            after.remove(10);
            let compare = |a: &FileEntry, b: &FileEntry| order.compare_keys(a.into(), b.into());
            before.sort_by(compare);
            after.sort_by(compare);
            let all = gtk::Bitset::new_range(0, before.len() as u32);
            let merged = restore_rows(&before, &after, &all, order, order);
            let expected = gtk::Bitset::new_empty();
            for row in &before {
                if let Some(position) = find_restorable_row(row, &after, order) {
                    expected.add(position as u32);
                }
            }
            assert!(merged.equals(&expected));
            assert_eq!(merged.size(), all.size() - 4);

            let opposite = if order == DirectoryOrder::NameAscending {
                DirectoryOrder::NameDescending
            } else {
                DirectoryOrder::NameAscending
            };
            before.sort_by(|a, b| opposite.compare_keys(a.into(), b.into()));
            let reversed = restore_rows(&before, &after, &all, opposite, order);
            assert!(reversed.equals(&expected));

            let changed = DirectoryOrder::SizeDescending;
            before.sort_by(|a, b| changed.compare_keys(a.into(), b.into()));
            let reordered = restore_rows(&before, &after, &all, changed, order);
            assert!(reordered.equals(&expected));
        }
        assert!(
            SavedSelection::capture(&source, &gtk::Bitset::new_empty())
                .rows
                .is_empty()
        );

        // Exercise both the sparse and indexed lookup in metadata order.
        // Live selection follows size changes. A saved view needs the
        // original metadata as well. Neither accepts an ambiguous witness.
        let original = [
            file("a", 1),
            file("b", 2),
            file("c", 3),
            file("d", 4),
            file("e", 5),
            file("f", 6),
        ];
        let all = gtk::Bitset::new_range(0, original.len() as u32);
        let saved = SavedSelection::capture(&original, &all);
        let mut resized = original[2].clone();
        resized.bytes = Some(100);
        let current = [
            resized,
            original[0].clone(),
            original[0].clone(),
            file("b", 99),
            file("d-alias", 4),
            original[4].clone(),
            original[5].clone(),
        ];
        let order = DirectoryOrder::SizeDescending;
        let restore = |wanted: &gtk::Bitset| {
            positions(&restore_rows(&original, &current, wanted, order, order)).collect::<Vec<_>>()
        };
        assert_eq!(restore(&gtk::Bitset::new_range(0, 3)), [0]);
        assert_eq!(restore(&all), [0, 5, 6]);
        assert_eq!(
            positions(&saved.rows_for(&current, order)).collect::<Vec<_>>(),
            [5, 6]
        );
        let mut repeated = original.to_vec();
        repeated.extend([original[2].clone(), original[2].clone()]);
        let oversized = gtk::Bitset::new_range(0, 100_000);
        let wanted = [0, 1, 3, 4, 5];
        assert_eq!(
            positions(&restore_rows(
                &original, &repeated, &oversized, order, order
            ))
            .collect::<Vec<_>>(),
            wanted,
            "a third observation must not restore an ambiguous name"
        );
        assert_eq!(
            positions(&restore_rows(
                &repeated, &original, &oversized, order, order
            ))
            .collect::<Vec<_>>(),
            wanted,
            "repeated requests must not select a single remaining alias"
        );
        assert_eq!(
            positions(&saved.rows_for(&repeated, order)).collect::<Vec<_>>(),
            wanted
        );
        let names = original
            .iter()
            .map(|row| row.name.clone())
            .collect::<Vec<_>>();
        assert!(reveal_rows(&current, order, &names, |_| true).is_none());
        assert_eq!(
            reveal_rows(&original, order, &names, |_| true)
                .unwrap()
                .1
                .size(),
            all.size()
        );
    }

    #[test]
    fn restores_raw_path_and_identity_at_the_new_position() {
        let selected = file("middle", 2);
        let changed = [file("first", 1), selected.clone(), file("tail", 3)];
        assert_eq!(
            find_restorable_row(&selected, &changed, DirectoryOrder::NameAscending),
            Some(1)
        );
        let changed = [
            file("ahead", 4),
            file("first", 1),
            selected.clone(),
            file("tail", 3),
        ];
        assert_eq!(
            find_restorable_row(&selected, &changed, DirectoryOrder::NameAscending),
            Some(2)
        );
    }

    #[test]
    fn does_not_select_a_replacement_or_hard_link_alias() {
        let selected = file("middle", 2);
        let changed = [file("linked", 2), file("middle", 42), file("tail", 3)];
        assert_eq!(
            find_restorable_row(&selected, &changed, DirectoryOrder::NameAscending),
            None
        );
    }

    #[test]
    fn refresh_requires_one_exact_native_observation() {
        let mut observed = file("same", 7);
        observed.location = Location::Local("folder/same".into());
        let mut changed_path = observed.clone();
        changed_path.location = Location::Local("folder//same".into());
        let mut unknown = observed.clone();
        unknown.identity = None;
        for order in [
            DirectoryOrder::NameAscending,
            DirectoryOrder::NameDescending,
            DirectoryOrder::SizeDescending,
            DirectoryOrder::ModifiedAscending,
        ] {
            assert_eq!(
                find_restorable_row(&observed, std::slice::from_ref(&changed_path), order),
                None
            );
            assert_eq!(
                find_restorable_row(&unknown, std::slice::from_ref(&unknown), order),
                None
            );
            assert_eq!(
                find_restorable_row(&observed, &[observed.clone(), observed.clone()], order),
                None
            );
        }
    }

    #[test]
    fn reveal_uses_native_name_order_across_both_kind_groups() {
        use std::os::unix::ffi::OsStringExt;
        let mut directory = file("z-dir", 1);
        directory.kind = FileKind::Directory;
        let mut raw = file("unused", 4);
        raw.name = std::ffi::OsString::from_vec(vec![0xff]);
        let entries = [directory, file("a", 2), file("a", 3), raw];
        assert_eq!(
            find_presented_row(
                &entries,
                DirectoryOrder::NameAscending,
                OsStr::new("z-dir"),
                |_| true
            ),
            Some(0)
        );
        assert_eq!(
            find_presented_row(
                &entries,
                DirectoryOrder::NameAscending,
                OsStr::new("a"),
                |e| e.identity.unwrap().inode == 3
            ),
            Some(2)
        );
        assert_eq!(
            find_presented_row(
                &entries,
                DirectoryOrder::NameAscending,
                &entries[3].name,
                |_| true
            ),
            Some(3)
        );
        assert_eq!(
            find_presented_row(
                &entries,
                DirectoryOrder::NameAscending,
                OsStr::new("missing"),
                |_| true
            ),
            None
        );
    }

    #[test]
    fn reveal_matches_native_bytes_and_identity_in_a_metadata_ordered_list() {
        use std::os::unix::ffi::OsStringExt;
        let mut left = file("replace-left", 1);
        left.name = OsString::from_vec(b"duplicate-\x80".to_vec());
        let mut right = file("replace-right", 2);
        right.name = OsString::from_vec(b"duplicate-\x81".to_vec());
        let entries = [right.clone(), file("middle", 3), left.clone()];
        assert_eq!(
            find_presented_row(
                &entries,
                DirectoryOrder::ModifiedDescending,
                &left.name,
                |row| { row.identity == left.identity }
            ),
            Some(2)
        );
        assert_eq!(
            find_presented_row(
                &entries,
                DirectoryOrder::ModifiedDescending,
                &left.name,
                |row| { row.identity == right.identity }
            ),
            None
        );
    }

    #[test]
    #[ignore = "requires a private GTK display for native selection bitsets"]
    fn reveal_selects_all_exact_native_names_with_first_requested_anchor() {
        use std::os::unix::ffi::OsStringExt;
        gtk::init().unwrap();
        let mut raw = file("unused", 4);
        raw.name = OsString::from_vec(b"raw-\x80.txt".to_vec());
        let mut folder = file("folder", 1);
        folder.kind = FileKind::Directory;
        let ascending = [folder, file("a", 2), file("middle", 3), raw.clone()];
        let names = [raw.name.clone(), OsString::from("a")];
        for (order, entries, anchor, positions) in [
            (
                DirectoryOrder::NameAscending,
                ascending.to_vec(),
                3,
                vec![1, 3],
            ),
            (
                DirectoryOrder::NameDescending,
                vec![
                    ascending[0].clone(),
                    raw.clone(),
                    ascending[2].clone(),
                    ascending[1].clone(),
                ],
                1,
                vec![1, 3],
            ),
            (
                DirectoryOrder::ModifiedDescending,
                vec![
                    raw.clone(),
                    ascending[2].clone(),
                    ascending[1].clone(),
                    ascending[0].clone(),
                ],
                0,
                vec![0, 2],
            ),
        ] {
            let (actual_anchor, selected) = reveal_rows(&entries, order, &names, |_| true).unwrap();
            assert_eq!(actual_anchor, anchor);
            assert_eq!(super::positions(&selected).collect::<Vec<_>>(), positions);
            assert!(reveal_rows(&entries, order, &[], |_| true).is_none());
            assert!(
                reveal_rows(
                    &entries,
                    order,
                    &[raw.name.clone(), OsString::from("missing")],
                    |_| true
                )
                .is_none()
            );
            assert!(
                reveal_rows(
                    &entries,
                    order,
                    &[raw.name.clone(), raw.name.clone()],
                    |_| true
                )
                .is_none()
            );
            let mut ambiguous = entries;
            ambiguous.push(raw.clone());
            if name_ordered(order) {
                // Equal native names remain adjacent in the non-directory group.
                ambiguous.sort_by(|left, right| order.compare_keys(left.into(), right.into()));
            }
            assert!(reveal_rows(&ambiguous, order, &names, |_| true).is_none());
        }
        let witnessed = [file("same", 2), file("same", 3)];
        for order in [
            DirectoryOrder::NameAscending,
            DirectoryOrder::NameDescending,
            DirectoryOrder::SizeDescending,
        ] {
            let (anchor, selected) = reveal_rows(&witnessed, order, &["same".into()], |entry| {
                entry.identity.unwrap().inode == 3
            })
            .unwrap();
            assert_eq!(anchor, 1);
            assert_eq!(super::positions(&selected).collect::<Vec<_>>(), [1]);
        }
    }
}
