use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::{
    COPY_BATCH_LIMIT, DirectoryHandle, DirectoryOrder, FileEntry, FileIdentity, FileKind, Location,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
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

    fn name_order_position(&self, entries: &[FileEntry]) -> Option<u32> {
        let non_directory = self.kind != FileKind::Directory;
        let start = entries.partition_point(|entry| {
            (
                entry.kind != FileKind::Directory,
                entry.name.as_encoded_bytes(),
            ) < (non_directory, self.name.as_encoded_bytes())
        });
        let mut matches = entries[start..]
            .iter()
            .enumerate()
            .take_while(|(_, entry)| {
                (entry.kind != FileKind::Directory) == non_directory && entry.name == self.name
            })
            .filter(|(_, entry)| self.matches(entry));
        let (offset, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        u32::try_from(start + offset).ok()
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
        let selected = gtk::Bitset::new_empty();
        if self.rows.is_empty() {
            return selected;
        }
        if order == DirectoryOrder::NameAscending {
            for row in &self.rows {
                if let Some(position) = row.name_order_position(entries) {
                    selected.add(position);
                }
            }
        } else {
            let expected: HashMap<_, _> = self
                .rows
                .iter()
                .map(|row| (row.name.as_os_str(), row))
                .collect();
            let mut found = HashMap::with_capacity(expected.len());
            for (position, entry) in entries.iter().enumerate() {
                if expected
                    .get(entry.name.as_os_str())
                    .is_some_and(|saved| saved.matches(entry))
                {
                    let Ok(position) = u32::try_from(position) else {
                        continue;
                    };
                    match found.entry(entry.name.as_os_str()) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(Some(position));
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot) => {
                            slot.insert(None);
                        }
                    }
                }
            }
            for position in found.values().flatten() {
                selected.add(*position);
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
    let restored = gtk::Bitset::new_empty();
    let mut next = 0;
    for position in positions(selected) {
        let Some(entry) = old.get(position as usize) else {
            break;
        };
        while next < new.len()
            && DirectoryOrder::NameAscending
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
            && entry == &new[next]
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
    fn selected_item(&self) -> Option<glib::Object>;
    fn set_selected(&self, position: u32);
    fn connect_selected_notify(
        &self,
        callback: impl Fn(&gtk::MultiSelection) + 'static,
    ) -> glib::SignalHandlerId;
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
    fn selected_item(&self) -> Option<glib::Object> {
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

    fn connect_selected_notify(
        &self,
        callback: impl Fn(&gtk::MultiSelection) + 'static,
    ) -> glib::SignalHandlerId {
        self.connect_selection_changed(move |selection, _, _| callback(selection))
    }
}

/// Local snapshots sort directories first, then native name bytes within each
/// group. Keep identity checks on the matching rows without scanning the GTK
/// thread's entire snapshot. A changing directory can yield repeated names.
fn find_named_row(
    entries: &[FileEntry],
    name: &OsStr,
    accept: impl Fn(&FileEntry) -> bool,
) -> Option<usize> {
    let bytes = name.as_encoded_bytes();
    for non_directory in [false, true] {
        let first = entries.partition_point(|entry| {
            (
                entry.kind != FileKind::Directory,
                entry.name.as_encoded_bytes(),
            ) < (non_directory, bytes)
        });
        let matches = entries[first..]
            .iter()
            .take_while(|e| (e.kind != FileKind::Directory) == non_directory && e.name == name);
        if let Some(offset) = matches.into_iter().position(&accept) {
            return Some(first + offset);
        }
    }
    None
}

/// Find the same observed row, never a row that inherited its old position
/// or a different pathname that happens to be a hard link.
fn find_restorable_row(before: &FileEntry, after: &[FileEntry]) -> Option<usize> {
    find_named_row(after, &before.name, |entry| {
        entry.location == before.location
            && entry.kind == before.kind
            && entry.identity == before.identity
    })
}

#[cfg(test)]
pub(crate) fn find_presented_row(
    entries: &[FileEntry],
    order: DirectoryOrder,
    name: &OsStr,
    accept: impl Fn(&FileEntry) -> bool,
) -> Option<usize> {
    if order == DirectoryOrder::NameAscending {
        find_named_row(entries, name, accept)
    } else {
        entries
            .iter()
            .position(|entry| entry.name == name && accept(entry))
    }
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
    if order == DirectoryOrder::NameAscending {
        for name in names {
            let mut found = None;
            for non_directory in [false, true] {
                let start = entries.partition_point(|entry| {
                    (
                        entry.kind != FileKind::Directory,
                        entry.name.as_encoded_bytes(),
                    ) < (non_directory, name.as_encoded_bytes())
                });
                for (offset, entry) in
                    entries[start..]
                        .iter()
                        .enumerate()
                        .take_while(|(_, entry)| {
                            (entry.kind != FileKind::Directory) == non_directory
                                && entry.name == *name
                        })
                {
                    if accept(entry) && found.replace(u32::try_from(start + offset).ok()?).is_some()
                    {
                        return None;
                    }
                }
            }
            *requested.get_mut(name.as_os_str())? = Some(found?);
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
    order: DirectoryOrder,
) -> gtk::Bitset {
    let restored = gtk::Bitset::new_empty();
    let previous = positions(selected).filter_map(|position| before.get(position as usize));
    if order == DirectoryOrder::NameAscending {
        for entry in previous {
            if let Some(position) = find_restorable_row(entry, after) {
                restored.add(position as u32);
            }
        }
    } else if !selected.is_empty() {
        fn key(entry: &FileEntry) -> (&Path, &OsStr, u8, Option<FileIdentity>) {
            let Location::Local(path) = &entry.location;
            (
                path.as_path(),
                entry.name.as_os_str(),
                entry.kind as u8,
                entry.identity,
            )
        }
        let chosen: HashSet<_> = previous.map(key).collect();
        for (position, entry) in after.iter().enumerate() {
            if chosen.contains(&key(entry)) {
                restored.add(position as u32);
            }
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
        assert!(
            SavedSelection::capture(&source, &gtk::Bitset::new_empty())
                .rows
                .is_empty()
        );
    }

    #[test]
    fn restores_raw_path_and_identity_at_the_new_position() {
        let selected = file("middle", 2);
        let changed = [file("first", 1), selected.clone(), file("tail", 3)];
        assert_eq!(find_restorable_row(&selected, &changed), Some(1));
        let changed = [
            file("ahead", 4),
            file("first", 1),
            selected.clone(),
            file("tail", 3),
        ];
        assert_eq!(find_restorable_row(&selected, &changed), Some(2));
    }

    #[test]
    fn does_not_select_a_replacement_or_hard_link_alias() {
        let selected = file("middle", 2);
        let changed = [file("linked", 2), file("middle", 42), file("tail", 3)];
        assert_eq!(find_restorable_row(&selected, &changed), None);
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
            find_named_row(&entries, OsStr::new("z-dir"), |_| true),
            Some(0)
        );
        assert_eq!(
            find_named_row(&entries, OsStr::new("a"), |e| e.identity.unwrap().inode
                == 3),
            Some(2)
        );
        assert_eq!(
            find_named_row(&entries, &entries[3].name, |_| true),
            Some(3)
        );
        assert_eq!(
            find_named_row(&entries, OsStr::new("missing"), |_| true),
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
            if order == DirectoryOrder::NameAscending {
                // Equal native names remain adjacent in the non-directory group.
                ambiguous.sort_by(|left, right| {
                    (left.kind != FileKind::Directory, &left.name)
                        .cmp(&(right.kind != FileKind::Directory, &right.name))
                });
            }
            assert!(reveal_rows(&ambiguous, order, &names, |_| true).is_none());
        }
        let witnessed = [file("same", 2), file("same", 3)];
        for order in [
            DirectoryOrder::NameAscending,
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
