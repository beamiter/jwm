use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::{COPY_BATCH_LIMIT, DirectoryHandle, FileEntry, FileIdentity, FileKind};
use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
    sync::Arc,
};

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
    fn selected_item(&self) -> Option<glib::Object>;
    fn set_selected(&self, position: u32);
    fn connect_selected_notify(
        &self,
        callback: impl Fn(&gtk::MultiSelection) + 'static,
    ) -> glib::SignalHandlerId;
}

impl PrimarySelectionExt for gtk::MultiSelection {
    // Opening, previewing, renaming and properties require exactly one item.
    fn selected(&self) -> u32 {
        let selected = self.selection();
        if selected.size() == 1 {
            selected.minimum()
        } else {
            gtk::INVALID_LIST_POSITION
        }
    }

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
pub(crate) fn find_named_row(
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
pub(crate) fn find_restorable_row(before: &FileEntry, after: &[FileEntry]) -> Option<usize> {
    find_named_row(after, &before.name, |entry| {
        entry.location == before.location
            && entry.kind == before.kind
            && entry.identity == before.identity
    })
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
}
