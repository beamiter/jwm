use jwm_file_core::{FileEntry, FileKind};
use std::ffi::OsStr;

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
