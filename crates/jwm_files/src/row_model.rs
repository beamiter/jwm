//! A snapshot-backed GListModel that only constructs row objects on demand.
use gtk4::prelude::*;
use gtk4::{gio, glib};
use jwm_file_core::{FileEntry, FileKind, Location, display_native_name};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

#[derive(Default)]
struct CutVisuals {
    paths: HashSet<PathBuf>,
    bound: HashMap<usize, (glib::WeakRef<gtk4::Widget>, PathBuf)>,
}

thread_local! {
    static CUT_VISUALS: RefCell<CutVisuals> = RefCell::new(CutVisuals::default());
}

pub(crate) fn sync_cut_paths(paths: HashSet<PathBuf>) {
    CUT_VISUALS.with_borrow_mut(|state| {
        state.paths = paths;
        state.bound.retain(|_, (widget, path)| {
            let Some(widget) = widget.upgrade() else {
                return false;
            };
            if state.paths.contains(path) {
                widget.add_css_class("jwm-entry-cut");
            } else {
                widget.remove_css_class("jwm-entry-cut");
            }
            true
        });
    });
}

pub(crate) fn bind_cut_visual(widget: &gtk4::Widget, path: &Path) {
    let key = widget.as_ptr() as usize;
    CUT_VISUALS.with_borrow_mut(|state| {
        if state.paths.contains(path) {
            widget.add_css_class("jwm-entry-cut");
        } else {
            widget.remove_css_class("jwm-entry-cut");
        }
        state
            .bound
            .insert(key, (widget.downgrade(), path.to_path_buf()));
    });
}

pub(crate) fn unbind_cut_visual(widget: &gtk4::Widget) {
    let key = widget.as_ptr() as usize;
    widget.remove_css_class("jwm-entry-cut");
    CUT_VISUALS.with_borrow_mut(|state| {
        state.bound.remove(&key);
    });
}

#[derive(Clone, Copy)]
pub(crate) struct FileIcon {
    pub(crate) name: &'static str,
    class: &'static str,
}

impl FileIcon {
    fn for_entry(kind: FileKind, filename: &OsStr) -> Self {
        let (name, class) = match kind {
            FileKind::Directory => ("folder-symbolic", "jwm-kind-folder"),
            FileKind::Symlink => ("insert-link-symbolic", "jwm-kind-link"),
            FileKind::Other => ("dialog-question-symbolic", "jwm-kind-other"),
            FileKind::Regular => {
                let extension = Path::new(filename)
                    .extension()
                    .and_then(OsStr::to_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                match extension.as_str() {
                    "zip" | "7z" | "rar" | "tar" | "tgz" | "gz" | "bz2" | "tbz" | "tbz2" | "xz"
                    | "txz" | "zst" => ("package-x-generic-symbolic", "jwm-kind-archive"),
                    "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "heic" | "svg" | "bmp"
                    | "tif" | "tiff" => ("image-x-generic-symbolic", "jwm-kind-image"),
                    "mp3" | "flac" | "aac" | "m4a" | "wav" | "ogg" | "opus" => {
                        ("audio-x-generic-symbolic", "jwm-kind-audio")
                    }
                    "mp4" | "mkv" | "mov" | "webm" | "avi" | "m4v" | "mpeg" => {
                        ("video-x-generic-symbolic", "jwm-kind-video")
                    }
                    "pdf" | "odt" | "doc" | "docx" | "rtf" | "epub" => {
                        ("x-office-document-symbolic", "jwm-kind-document")
                    }
                    "csv" | "tsv" | "xls" | "xlsx" | "ods" => {
                        ("x-office-spreadsheet-symbolic", "jwm-kind-sheet")
                    }
                    "odp" | "ppt" | "pptx" => ("x-office-presentation-symbolic", "jwm-kind-slides"),
                    "otf" | "ttf" | "woff" | "woff2" => {
                        ("font-x-generic-symbolic", "jwm-kind-font")
                    }
                    "rs" | "py" | "go" | "sh" | "c" | "h" | "cpp" | "hpp" | "js" | "jsx" | "ts"
                    | "tsx" | "java" | "css" | "html" | "json" | "toml" | "yaml" | "yml" => {
                        ("utilities-terminal-symbolic", "jwm-kind-code")
                    }
                    _ => ("text-x-generic-symbolic", "jwm-kind-file"),
                }
            }
        };
        Self { name, class }
    }

    pub(crate) fn apply(self, image: &gtk4::Image) {
        image.set_css_classes(&["jwm-file-icon", self.class]);
        image.set_icon_name(Some(self.name));
    }
}

pub(crate) struct RowPresentation {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) hidden: bool,
    pub(crate) kind: FileKind,
    pub(crate) bytes: Option<u64>,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) icon: FileIcon,
}

impl RowPresentation {
    pub(crate) fn list_label(&self) -> String {
        let prefix = match self.kind {
            FileKind::Directory => "▸ ",
            FileKind::Symlink => "↪ ",
            _ => "",
        };
        format!("{prefix}{}", self.name)
    }
}

#[derive(Default)]
struct Rows {
    entries: Arc<Vec<FileEntry>>,
    #[cfg(test)]
    provisional: bool,
    live: HashMap<u32, glib::WeakRef<glib::BoxedAnyObject>>,
    // Keep realized prefix rows alive across the views' model swap. Their
    // first request returns them to the regular weak cache.
    prefix_handoff: HashMap<u32, glib::BoxedAnyObject>,
    sweep_at: usize,
}

mod imp {
    use super::*;
    use gio::subclass::prelude::*;

    #[derive(Default)]
    pub struct FileRowModel {
        pub(super) state: RefCell<Rows>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileRowModel {
        const NAME: &'static str = "JwmFileRowModel";
        type Type = super::FileRowModel;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for FileRowModel {}

    impl ListModelImpl for FileRowModel {
        fn item_type(&self) -> glib::Type {
            glib::BoxedAnyObject::static_type()
        }

        fn n_items(&self) -> u32 {
            self.state
                .borrow()
                .entries
                .len()
                .try_into()
                .unwrap_or(u32::MAX)
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let mut state = self.state.borrow_mut();
            if let Some(item) = state.live.get(&position).and_then(glib::WeakRef::upgrade) {
                return Some(item.upcast());
            }
            let item = if let Some(item) = state.prefix_handoff.remove(&position) {
                item
            } else {
                let entry = state.entries.get(position as usize)?;
                let Location::Local(path) = &entry.location;
                glib::BoxedAnyObject::new(RowPresentation {
                    name: display_native_name(&entry.name),
                    path: path.clone(),
                    hidden: entry.name.as_encoded_bytes().starts_with(b"."),
                    kind: entry.kind,
                    bytes: entry.bytes,
                    modified: entry.modified,
                    icon: FileIcon::for_entry(entry.kind, &entry.name),
                })
            };
            // GListModel requires stable objects while anyone still owns
            // them. Dead weak slots are pruned; we never own unused rows.
            if state.live.len() >= state.sweep_at {
                state.live.retain(|_, weak| weak.upgrade().is_some());
                state.sweep_at = state.live.len().saturating_mul(2).max(512);
            }
            state.live.insert(position, item.downgrade());
            Some(item.upcast())
        }
    }
}

glib::wrapper! {
    pub struct FileRowModel(ObjectSubclass<imp::FileRowModel>) @implements gio::ListModel;
}

impl FileRowModel {
    pub(crate) fn new() -> Self {
        glib::Object::new()
    }

    #[cfg(test)]
    pub(crate) fn mark_provisional(&self) {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        self.imp().state.borrow_mut().provisional = true;
    }

    #[cfg(test)]
    pub(crate) fn is_provisional(&self) -> bool {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        self.imp().state.borrow().provisional
    }

    pub(crate) fn represents(&self, entries: &Arc<Vec<FileEntry>>) -> bool {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        Arc::ptr_eq(&self.imp().state.borrow().entries, entries)
    }

    #[cfg(test)]
    pub(crate) fn native_name_at(&self, position: u32) -> Option<std::ffi::OsString> {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        Some(
            self.imp()
                .state
                .borrow()
                .entries
                .get(position as usize)?
                .name
                .clone(),
        )
    }

    pub(crate) fn replace(&self, entries: Arc<Vec<FileEntry>>) {
        self.replace_with_handoff(entries, HashMap::new());
    }

    pub(crate) fn replace_reusing_prefix(&self, entries: Arc<Vec<FileEntry>>, prefix: &Self) {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        let handoff = {
            let preview = prefix.imp().state.borrow();
            preview
                .live
                .iter()
                .filter_map(|(&position, row)| {
                    let index = position as usize;
                    let entry = entries.get(index)?;
                    if entry.identity.is_none() || entry != preview.entries.get(index)? {
                        return None;
                    }
                    Some((position, row.upgrade()?))
                })
                .collect()
        };
        self.replace_with_handoff(entries, handoff);
    }

    fn replace_with_handoff(
        &self,
        entries: Arc<Vec<FileEntry>>,
        prefix_handoff: HashMap<u32, glib::BoxedAnyObject>,
    ) {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        #[cfg(all(test, target_os = "linux"))]
        let started = crate::bench_ui::listing_trace_start();
        #[cfg(all(test, target_os = "linux"))]
        let reused = prefix_handoff.len();
        let old_count = self.n_items();
        {
            let mut state = self.imp().state.borrow_mut();
            state.entries = entries;
            state.live.clear();
            state.prefix_handoff = prefix_handoff;
            state.sweep_at = 512;
        }
        let new_count = self.n_items();
        if old_count != 0 || new_count != 0 {
            self.items_changed(0, old_count, new_count);
        }
        #[cfg(all(test, target_os = "linux"))]
        if let Some(start) = started {
            eprintln!(
                "files-list-model old_rows={old_count} new_rows={new_count} replace_notify_ms={:.3} reused_prefix_rows={reused}",
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glib::subclass::prelude::ObjectSubclassIsExt;
    use jwm_file_core::{FileIdentity, Location};
    use std::{cell::Cell, path::PathBuf, rc::Rc};

    fn entry(name: String, kind: FileKind) -> FileEntry {
        FileEntry {
            location: Location::Local(PathBuf::from(&name)),
            name: name.into(),
            kind,
            identity: None,
            bytes: None,
            modified: None,
        }
    }

    #[test]
    fn snapshot_has_full_large_count_without_prebuilding_row_objects() {
        let model = FileRowModel::new();
        let entries = Arc::new(
            (0..100_000)
                .map(|i| entry(format!("entry-{i}"), FileKind::Regular))
                .collect(),
        );
        let changed = Rc::new(Cell::new(None));
        model.connect_items_changed({
            let changed = changed.clone();
            move |_, position, removed, added| changed.set(Some((position, removed, added)))
        });
        model.replace(entries);
        assert_eq!(changed.get(), Some((0, 0, 100_000)));
        assert_eq!(model.n_items(), 100_000);
        assert!(model.imp().state.borrow().live.is_empty());
        assert!(model.item(100_000).is_none());
        let last = model
            .item(99_999)
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap();
        assert_eq!(last.borrow::<RowPresentation>().name, "entry-99999");
        assert_eq!(
            Some(last.clone().upcast::<glib::Object>()),
            model.item(99_999)
        );
        for i in 0..2048 {
            assert!(model.item(i).is_some());
        }
        assert!(model.imp().state.borrow().live.len() <= 512);
        assert_eq!(Some(last.upcast::<glib::Object>()), model.item(99_999));
    }

    #[test]
    fn presentation_kind_is_not_inferred_from_filename_and_snapshot_drops_old_cache() {
        let model = FileRowModel::new();
        model.replace(Arc::new(vec![entry("▸ 文件".into(), FileKind::Regular)]));
        let old = model
            .item(0)
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap();
        assert_eq!(old.borrow::<RowPresentation>().kind, FileKind::Regular);
        assert_eq!(old.borrow::<RowPresentation>().list_label(), "▸ 文件");
        model.replace(Arc::new(vec![entry("文件".into(), FileKind::Directory)]));
        let next = model
            .item(0)
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap();
        assert_ne!(old, next);
        assert_eq!(next.borrow::<RowPresentation>().kind, FileKind::Directory);
    }

    #[test]
    fn prefix_handoff_protects_rows_until_first_request_or_next_snapshot() {
        let prefix = FileRowModel::new();
        let rows = FileRowModel::new();
        let mut first = entry("first".into(), FileKind::Regular);
        first.identity = Some(FileIdentity {
            device: 1,
            inode: 1,
        });
        let mut second = entry("second".into(), FileKind::Regular);
        second.identity = Some(FileIdentity {
            device: 1,
            inode: 2,
        });
        let entries = Arc::new(vec![first, second]);
        prefix.replace(entries.clone());
        let first = prefix.item(0).unwrap();
        let second = prefix.item(1).unwrap();
        let first_weak = first.downgrade();
        let second_weak = second.downgrade();

        rows.replace_reusing_prefix(entries.clone(), &prefix);
        drop((first, second, prefix));
        assert!(first_weak.upgrade().is_some());
        assert!(second_weak.upgrade().is_some());
        assert_eq!(rows.item(0), first_weak.upgrade());
        assert!(first_weak.upgrade().is_none());
        rows.replace(entries);
        assert!(second_weak.upgrade().is_none());
    }

    #[test]
    fn file_icons_respect_native_suffixes_and_observed_kinds() {
        use std::os::unix::ffi::OsStrExt;
        for (kind, bytes, icon) in [
            (
                FileKind::Regular,
                b"raw-\xff.TAR.GZ".as_slice(),
                "package-x-generic-symbolic",
            ),
            (FileKind::Regular, b"\xfe.JpG", "image-x-generic-symbolic"),
            (
                FileKind::Regular,
                b"data.TSV",
                "x-office-spreadsheet-symbolic",
            ),
            (
                FileKind::Regular,
                b"image.png.bak",
                "text-x-generic-symbolic",
            ),
            (
                FileKind::Regular,
                b"invalid.\xff",
                "text-x-generic-symbolic",
            ),
            (FileKind::Directory, b"folder.zip", "folder-symbolic"),
            (FileKind::Symlink, b"link.jpg", "insert-link-symbolic"),
        ] {
            assert_eq!(
                FileIcon::for_entry(kind, OsStr::from_bytes(bytes)).name,
                icon
            );
        }
    }

    #[test]
    fn row_labels_distinguish_native_bytes_replacement_and_literal_escape() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let names = [
            OsString::from_vec(b"raw-\x80.txt".to_vec()),
            OsString::from("raw-�.txt"),
            OsString::from(r"raw-\x80.txt"),
        ];
        let model = FileRowModel::new();
        model.replace(Arc::new(
            names
                .iter()
                .map(|name| {
                    let mut row = entry("placeholder".into(), FileKind::Regular);
                    row.name = name.clone();
                    row.location = Location::Local(name.into());
                    row
                })
                .collect(),
        ));
        let labels = (0..3)
            .map(|index| {
                let row = model
                    .item(index)
                    .and_downcast::<glib::BoxedAnyObject>()
                    .unwrap();
                assert_eq!(
                    model.native_name_at(index).as_ref(),
                    Some(&names[index as usize])
                );
                row.borrow::<RowPresentation>().list_label()
            })
            .collect::<Vec<_>>();
        assert_eq!(labels, [r"raw-\x80.txt", "raw-�.txt", r"raw-\\x80.txt"]);
    }
}
