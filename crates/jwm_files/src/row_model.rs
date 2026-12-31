//! A snapshot-backed GListModel that only constructs row objects on demand.
use gtk4::prelude::*;
use gtk4::{gio, glib};
use jwm_file_core::{FileEntry, FileKind, Location, display_native_name};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::SystemTime,
};

pub(crate) const MAX_COMBINED_CHANGE: usize = 1024;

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
        if !state.paths.is_empty() && state.paths.contains(path) {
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
    pub(crate) fn for_entry(kind: FileKind, filename: &OsStr) -> Self {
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

/// GtkMultiSelection requests one object per selected position, including
/// off-screen items. Defer the path copy, name escaping and icon lookup
/// until a consumer actually reads the presentation.
pub(crate) struct RowPresentation {
    pending: Cell<Option<(Rc<RowSource>, usize)>>,
    details: OnceCell<Box<RowDetails>>,
}

#[derive(Default)]
struct RowSource {
    entries: Arc<Vec<FileEntry>>,
    #[cfg(test)]
    rendered: Cell<usize>,
}

impl RowSource {
    fn new(entries: Arc<Vec<FileEntry>>) -> Rc<Self> {
        Rc::new(Self {
            entries,
            #[cfg(test)]
            rendered: Cell::new(0),
        })
    }
}

impl std::ops::Deref for RowPresentation {
    type Target = RowDetails;

    fn deref(&self) -> &Self::Target {
        self.resolve()
    }
}

impl RowPresentation {
    fn resolve(&self) -> &RowDetails {
        self.details.get_or_init(|| {
            let (source, position) = self.pending.take().expect("unresolved row has a source");
            let entry = &source.entries[position];
            #[cfg(test)]
            source.rendered.set(source.rendered.get() + 1);
            let Location::Local(path) = &entry.location;
            let name = display_native_name(&entry.name);
            let decorated_name = match entry.kind {
                FileKind::Directory => Some(format!("▸ {name}")),
                FileKind::Symlink => Some(format!("↪ {name}")),
                _ => None,
            };
            Box::new(RowDetails {
                name,
                decorated_name,
                kind_label: OnceCell::new(),
                path: path.clone(),
                hidden: entry.name.as_encoded_bytes().starts_with(b"."),
                kind: entry.kind,
                bytes: entry.bytes,
                modified: entry.modified,
                icon: FileIcon::for_entry(entry.kind, &entry.name),
            })
        })
    }
}

pub(crate) struct RowDetails {
    pub(crate) name: String,
    decorated_name: Option<String>,
    kind_label: OnceCell<String>,
    pub(crate) path: PathBuf,
    pub(crate) hidden: bool,
    pub(crate) kind: FileKind,
    pub(crate) bytes: Option<u64>,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) icon: FileIcon,
}

impl RowDetails {
    pub(crate) fn list_label(&self) -> &str {
        self.decorated_name.as_deref().unwrap_or(&self.name)
    }

    pub(crate) fn kind_label(&self) -> &str {
        self.kind_label
            .get_or_init(|| crate::primary_list::file_kind_label(self.kind, &self.path))
    }
}

#[derive(Default)]
struct Rows {
    source: Rc<RowSource>,
    // GListModel must return the same object while it has an owner. Move
    // the weak references between these indexes, never retain a second copy.
    sparse: HashMap<u32, glib::WeakRef<glib::BoxedAnyObject>>,
    direct: Vec<Option<glib::WeakRef<glib::BoxedAnyObject>>>,
    sweep_at: usize,
    #[cfg(test)]
    created: usize,
}

impl Rows {
    fn new(entries: Arc<Vec<FileEntry>>) -> Self {
        Self {
            source: RowSource::new(entries),
            sparse: HashMap::new(),
            direct: Vec::new(),
            sweep_at: 512,
            #[cfg(test)]
            created: 0,
        }
    }

    fn held(&self, position: u32) -> Option<glib::BoxedAnyObject> {
        let weak = if self.direct.is_empty() {
            self.sparse.get(&position)?
        } else {
            self.direct.get(position as usize)?.as_ref()?
        };
        weak.upgrade()
    }

    fn remember(&mut self, position: u32, item: &glib::BoxedAnyObject) {
        // Scroll-only directories keep sparse weak references. If a bulk
        // selection already holds a quarter of the listing, direct slots
        // avoid hashing every position again when a splice shifts the rows.
        if self.direct.is_empty() && self.sparse.len() >= self.sweep_at {
            self.sparse.retain(|_, weak| weak.upgrade().is_some());
            self.sweep_at = self.sparse.len().saturating_mul(2).max(512);
            let count = self.source.entries.len();
            if self.sparse.len() >= count.div_ceil(4).max(MAX_COMBINED_CHANGE) {
                self.direct.resize_with(count, || None);
                for (index, weak) in std::mem::take(&mut self.sparse) {
                    self.direct[index as usize] = Some(weak);
                }
            }
        }
        if self.direct.is_empty() {
            self.sparse.insert(position, item.downgrade());
        } else {
            let slot = &mut self.direct[position as usize];
            if let Some(weak) = slot {
                weak.set(Some(item));
            } else {
                *slot = Some(item.downgrade());
            }
        }
    }

    fn release_bulk_slots(&mut self) {
        // The pending count is a cheap lower bound. A scrolled view can
        // retain unread rows after deselection, and readers may already
        // have resolved a whole selection. Check both before shrinking.
        let retain_at = (self.direct.len() / 8).max(512);
        if self.direct.is_empty() || Rc::strong_count(&self.source) > retain_at {
            return;
        }
        let mut live = 0;
        for slot in &mut self.direct {
            if slot.as_ref().and_then(glib::WeakRef::upgrade).is_some() {
                live += 1;
                if live >= retain_at {
                    return;
                }
            } else {
                *slot = None;
            }
        }
        self.sparse.reserve(live);
        for (index, slot) in std::mem::take(&mut self.direct).into_iter().enumerate() {
            if let Some(weak) = slot {
                self.sparse.insert(index as u32, weak);
            }
        }
        self.sweep_at = live.saturating_mul(2).max(512);
    }

    /// Unread objects can outlive their directory. Detach the ones still
    /// held by GTK or another caller before the source goes away.
    fn visit_pending(&self, mut visit: impl FnMut(u32, &RowPresentation)) {
        if Rc::strong_count(&self.source) == 1 {
            return;
        }
        let sparse = self.sparse.iter().map(|(&position, weak)| (position, weak));
        let dense = self
            .direct
            .iter()
            .enumerate()
            .filter_map(|(index, row)| Some((index as u32, row.as_ref()?)));
        for (position, weak) in sparse.chain(dense) {
            if let Some(item) = weak.upgrade()
                && let Ok(row) = item.try_borrow::<RowPresentation>()
                && row.details.get().is_none()
            {
                visit(position, &row);
            }
            if Rc::strong_count(&self.source) == 1 {
                break;
            }
        }
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        self.visit_pending(|_, row| {
            row.resolve();
        });
    }
}

/// A watched listing can retain objects before and after one small splice.
/// Compare the actual path bytes, including native names and any separators.
/// Without an identity there is no evidence that a row can be retained.
fn unchanged(left: &FileEntry, right: &FileEntry) -> bool {
    let (Location::Local(a), Location::Local(b)) = (&left.location, &right.location);
    left.identity.is_some()
        && left.identity == right.identity
        && left.kind == right.kind
        && left.bytes == right.bytes
        && left.modified == right.modified
        && left.name == right.name
        && a.as_os_str() == b.as_os_str()
}

fn watched_splice(before: &[FileEntry], after: &[FileEntry]) -> Option<(u32, u32, u32)> {
    let (old, new) = (before.len(), after.len());
    if old.min(new) <= MAX_COMBINED_CHANGE
        || old.max(new) > u32::MAX as usize
        || old.abs_diff(new) > MAX_COMBINED_CHANGE
    {
        return None;
    }
    let start = before
        .iter()
        .zip(after)
        .take_while(|(a, b)| unchanged(a, b))
        .count();
    let end = before[start..]
        .iter()
        .rev()
        .zip(after[start..].iter().rev())
        .take_while(|(a, b)| unchanged(a, b))
        .count();
    let removed = old - start - end;
    let added = new - start - end;
    // Even a dirty notice with unchanged listing metadata can invalidate
    // preview content. Keep the normal reset for that case.
    (1..=MAX_COMBINED_CHANGE)
        .contains(&removed.max(added))
        .then_some((start as u32, removed as u32, added as u32))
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
                .source
                .entries
                .len()
                .try_into()
                .unwrap_or(u32::MAX)
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let mut state = self.state.borrow_mut();
            if let Some(item) = state.held(position) {
                return Some(item.upcast());
            }
            state.source.entries.get(position as usize)?;
            let item = glib::BoxedAnyObject::new(RowPresentation {
                pending: Cell::new(Some((state.source.clone(), position as usize))),
                details: OnceCell::new(),
            });
            #[cfg(test)]
            {
                state.created += 1;
            }
            state.remember(position, &item);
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

    pub(crate) fn represents(&self, entries: &Arc<Vec<FileEntry>>) -> bool {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        Arc::ptr_eq(&self.imp().state.borrow().source.entries, entries)
    }

    #[cfg(test)]
    pub(crate) fn created_rows(&self) -> usize {
        use glib::subclass::prelude::ObjectSubclassIsExt;
        self.imp().state.borrow().created
    }

    #[cfg(test)]
    pub(crate) fn rendered_rows(&self) -> usize {
        use glib::subclass::prelude::ObjectSubclassIsExt;
        self.imp().state.borrow().source.rendered.get()
    }

    #[cfg(test)]
    pub(crate) fn native_name_at(&self, position: u32) -> Option<std::ffi::OsString> {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        Some(
            self.imp()
                .state
                .borrow()
                .source
                .entries
                .get(position as usize)?
                .name
                .clone(),
        )
    }

    pub(crate) fn kind_at(&self, position: u32) -> Option<FileKind> {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        Some(
            self.imp()
                .state
                .borrow()
                .source
                .entries
                .get(position as usize)?
                .kind,
        )
    }

    /// Borrow the immutable directory data without constructing GTK row objects.
    pub(crate) fn snapshot(&self) -> Arc<Vec<FileEntry>> {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        Arc::clone(&self.imp().state.borrow().source.entries)
    }

    pub(crate) fn splits_replacement(&self, incoming: usize) -> bool {
        self.n_items() != 0 && incoming > MAX_COMBINED_CHANGE
    }

    /// Try one contiguous change to a large, unfiltered listing of the
    /// same directory. A sort change can also leave long ranges unchanged.
    pub(crate) fn splice_refresh(&self, entries: &Arc<Vec<FileEntry>>) -> bool {
        self.splice_refresh_if(entries, |_, _, _| true)
    }

    /// MultiSelection shifts untouched positions and unselects removed
    /// objects. Apply that change only if every retained position agrees
    /// with the verified selection. Return the projected selection so the
    /// caller can safely restore any changed rows after GTK notifications.
    pub(crate) fn splice_refresh_with_selection(
        &self,
        entries: &Arc<Vec<FileEntry>>,
        selection: &gtk4::MultiSelection,
        verified: &gtk4::Bitset,
    ) -> Option<gtk4::Bitset> {
        if verified.is_empty() || selection.model().as_ref() != Some(self.upcast_ref()) {
            return None;
        }
        let projected = selection.selection().copy();
        self.splice_refresh_if(entries, |start, removed, added| {
            projected.splice(start, removed, added);
            let retained = verified.copy();
            if added > 0 {
                retained.remove_range(start, added);
            }
            projected.equals(&retained)
        })
        .then_some(projected)
    }

    fn splice_refresh_if(
        &self,
        entries: &Arc<Vec<FileEntry>>,
        accept: impl FnOnce(u32, u32, u32) -> bool,
    ) -> bool {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        #[cfg(all(test, target_os = "linux"))]
        let started = crate::bench_ui::listing_trace_start();
        let (start, removed, added) = {
            let mut state = self.imp().state.borrow_mut();
            let Some(change @ (start, removed, added)) =
                watched_splice(&state.source.entries, entries)
            else {
                return false;
            };
            if !accept(start, removed, added) {
                return false;
            }
            let shift = |position: u32| {
                if position < start {
                    Some(position)
                } else if position >= start + removed {
                    Some(position - removed + added)
                } else {
                    None
                }
            };
            let source = RowSource::new(entries.clone());
            state.release_bulk_slots();
            // Only exact, unchanged rows can follow their new positions.
            // A removed row held outside the model keeps its old details.
            state.visit_pending(|position, row| {
                if let Some(next) = shift(position) {
                    row.pending.set(Some((source.clone(), next as usize)));
                } else {
                    row.resolve();
                }
            });
            if !state.direct.is_empty() {
                state.direct.splice(
                    start as usize..(start + removed) as usize,
                    (0..added).map(|_| None),
                );
            } else if removed == added {
                for position in start..start + removed {
                    state.sparse.remove(&position);
                }
            } else if start as usize != state.source.entries.len() {
                let mut shifted = HashMap::with_capacity(state.sparse.len());
                for (position, item) in std::mem::take(&mut state.sparse) {
                    if let Some(next) = shift(position) {
                        shifted.insert(next, item);
                    }
                }
                state.sparse = shifted;
            }
            state.source = source;
            #[cfg(test)]
            {
                state.created = 0;
            }
            change
        };
        self.items_changed(start, removed, added);
        #[cfg(all(test, target_os = "linux"))]
        if let Some(begin) = started {
            eprintln!(
                "files-list-splice start={start} removed={removed} added={added} compare_notify_ms={:.3}",
                begin.elapsed().as_secs_f64() * 1000.0
            );
        }
        true
    }

    /// On a combined remove/add GTK searches the entire new model for
    /// each view's old anchors. Split large swaps so list and grid only
    /// materialize their visible working sets.
    pub(crate) fn replace(&self, entries: Arc<Vec<FileEntry>>) {
        if self.splits_replacement(entries.len()) {
            let empty = Arc::default();
            self.publish(Arc::clone(&empty));
            // An items-changed listener can synchronously navigate elsewhere.
            if !self.represents(&empty) {
                return;
            }
        }
        self.publish(entries);
    }

    fn publish(&self, entries: Arc<Vec<FileEntry>>) {
        use glib::subclass::prelude::ObjectSubclassIsExt;

        #[cfg(all(test, target_os = "linux"))]
        let started = crate::bench_ui::listing_trace_start();
        let old_count = self.n_items();
        let retired = self.imp().state.replace(Rows::new(entries));
        let new_count = self.n_items();
        if old_count != 0 || new_count != 0 {
            self.items_changed(0, old_count, new_count);
        }
        drop(retired);
        #[cfg(all(test, target_os = "linux"))]
        if let Some(start) = started {
            eprintln!(
                "files-list-model old_rows={old_count} new_rows={new_count} replace_notify_ms={:.3}",
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glib::subclass::prelude::ObjectSubclassIsExt;
    use jwm_file_core::Location;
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

    fn witnessed(index: u64) -> FileEntry {
        let mut row = entry(format!("entry-{index:05}"), FileKind::Regular);
        row.identity = Some(jwm_file_core::FileIdentity {
            device: 42,
            inode: index + 10,
        });
        row
    }

    #[test]
    fn held_unread_rows_outlive_splice_replace_and_model_without_pinning_snapshots() {
        let model = FileRowModel::new();
        let listing = |count| Arc::new((0..count).map(witnessed).collect::<Vec<_>>());
        let initial = listing(2048);
        let old = Arc::downgrade(&initial);
        model.replace(initial);
        let item = |position| {
            model
                .item(position)
                .and_downcast::<glib::BoxedAnyObject>()
                .unwrap()
        };
        let held = item(500);
        let read = item(2);
        assert_eq!(model.rendered_rows(), 0);
        assert_eq!(read.borrow::<RowPresentation>().name, "entry-00002");
        assert_eq!(read.borrow::<RowPresentation>().name, "entry-00002");
        assert_eq!(model.rendered_rows(), 1);
        assert!(model.splice_refresh(&listing(2049)));
        assert!(old.upgrade().is_none());
        assert_eq!(held, item(500));
        assert_eq!(model.rendered_rows(), 0);
        assert_eq!(held.borrow::<RowPresentation>().name, "entry-00500");
        assert_eq!(model.rendered_rows(), 1);
        let old = Arc::downgrade(&model.snapshot());
        let tail = item(2048);
        model.replace(listing(12));
        assert!(old.upgrade().is_none());
        assert_eq!(tail.borrow::<RowPresentation>().name, "entry-02048");
        let old = Arc::downgrade(&model.snapshot());
        let last = item(11);
        drop(model);
        assert!(old.upgrade().is_none());
        assert_eq!(last.borrow::<RowPresentation>().name, "entry-00011");
    }

    #[test]
    fn watched_splices_shift_live_rows_and_retire_changed_objects() {
        let model = FileRowModel::new();
        let before = Arc::new((0..4096).map(witnessed).collect::<Vec<_>>());
        model.replace(before.clone());
        let first = model.item(0).unwrap();
        let changed = model.item(512).unwrap();
        let tail = model.item(513).unwrap();
        let last = model.item(4095).unwrap();
        let signal = Rc::new(Cell::new(None));
        model.connect_items_changed({
            let signal = signal.clone();
            move |model, index, removed, added| {
                signal.set(Some((index, removed, added, model.n_items())));
            }
        });
        let mut after = (*before).clone();
        after[512].modified = Some(SystemTime::UNIX_EPOCH);
        after.insert(512, witnessed(9000));
        let after = Arc::new(after);
        assert!(!model.splice_refresh_if(&after, |_, _, _| false));
        assert!(signal.get().is_none());
        assert!(model.represents(&before));
        assert_eq!(model.item(512).as_ref(), Some(&changed));
        assert!(model.splice_refresh(&after));
        assert_eq!(signal.take(), Some((512, 1, 2, 4097)));
        assert!(model.represents(&after));
        assert_eq!(model.item(0).as_ref(), Some(&first));
        assert_eq!(model.item(514).as_ref(), Some(&tail));
        assert_eq!(model.item(4096).as_ref(), Some(&last));
        assert_eq!(model.created_rows(), 0);
        let name = |item: &glib::Object| {
            item.downcast_ref::<glib::BoxedAnyObject>()
                .unwrap()
                .borrow::<RowPresentation>()
                .name
                .clone()
        };
        assert_eq!(name(&changed), "entry-00512");
        assert_eq!(model.rendered_rows(), 0);
        assert_eq!(name(&tail), "entry-00513");
        assert_eq!(model.rendered_rows(), 1);
        assert_ne!(model.item(512).as_ref(), Some(&changed));
        let replacement = model.item(513).unwrap();
        assert_ne!(replacement, changed);
        assert!(model.splice_refresh(&before));
        assert_eq!(signal.take(), Some((512, 2, 1, 4096)));
        assert_eq!(model.item(513), Some(tail));
        assert_eq!(model.item(4095), Some(last));
        assert_ne!(model.item(512), Some(replacement));
        assert!(model.item(4096).is_none());
        let mut prepended = (*before).clone();
        prepended.insert(0, witnessed(9001));
        assert!(model.splice_refresh(&Arc::new(prepended)));
        assert_eq!(signal.take(), Some((0, 0, 1, 4097)));
        assert_eq!(model.item(1).as_ref(), Some(&first));
        assert!(model.splice_refresh(&before));
        assert_eq!(signal.take(), Some((0, 1, 0, 4096)));
        assert_eq!(model.item(0), Some(first));
    }

    #[test]
    fn watched_splices_require_exact_witnesses_and_bounded_changes() {
        use std::os::unix::ffi::OsStringExt;
        let mut before = (0..4096).map(witnessed).collect::<Vec<_>>();
        before[8].location = Location::Local("folder/child".into());
        let mut after = before.clone();
        after[8].location = Location::Local("folder//child".into());
        assert_eq!(before[8].location, after[8].location);
        assert_eq!(watched_splice(&before, &after), Some((8, 1, 1)));
        after[7].name = std::ffi::OsString::from_vec(vec![0xff]);
        after[12].bytes = Some(42);
        assert_eq!(watched_splice(&before, &after), Some((7, 6, 6)));
        after[6].identity = Some(before[5].identity.unwrap());
        after[13].kind = FileKind::Symlink;
        assert_eq!(watched_splice(&before, &after), Some((6, 8, 8)));
        before[5].identity = None;
        after[5].identity = None;
        assert_eq!(watched_splice(&before, &after), Some((5, 9, 9)));
        assert!(watched_splice(&before[..128], &after[..128]).is_none());
        after[4000].modified = Some(SystemTime::UNIX_EPOCH);
        assert!(watched_splice(&before, &after).is_none());
        assert!(watched_splice(&before, &before[..2048]).is_none());
        before[5] = witnessed(5);
        assert!(watched_splice(&before, &before).is_none());
        let model = FileRowModel::new();
        let original = Arc::new(before);
        model.replace(original.clone());
        assert!(!model.splice_refresh(&Arc::new(after)));
        assert!(model.represents(&original));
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
        assert!(model.imp().state.borrow().sparse.is_empty());
        assert!(model.imp().state.borrow().direct.is_empty());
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
        assert!(model.imp().state.borrow().sparse.len() <= 512);
        assert!(model.imp().state.borrow().direct.is_empty());
        assert_eq!(Some(last.upcast::<glib::Object>()), model.item(99_999));
    }

    #[test]
    fn dense_live_rows_stay_weak_and_follow_watched_positions() {
        let model = FileRowModel::new();
        let before = Arc::new((0..8192).map(witnessed).collect::<Vec<_>>());
        model.replace(before.clone());
        let held = (0..4096)
            .map(|i| model.item(i).unwrap())
            .collect::<Vec<_>>();
        assert!(model.imp().state.borrow().sparse.is_empty());
        assert_eq!(model.imp().state.borrow().direct.len(), before.len());
        let mut next = (*before).clone();
        next.insert(0, witnessed(9000));
        assert!(model.splice_refresh(&Arc::new(next)));
        assert_eq!(model.item(2049).as_ref(), Some(&held[2048]));
        assert_eq!(model.rendered_rows(), 0);
        assert!(model.splice_refresh(&before));
        assert_eq!(model.item(2048).as_ref(), Some(&held[2048]));
        let mut appended = (*before).clone();
        appended.push(witnessed(9700));
        let appended = Arc::new(appended);
        assert!(model.splice_refresh(&appended));
        let tail = model
            .item(8192)
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap();
        assert!(model.splice_refresh(&before));
        assert_eq!(tail.borrow::<RowPresentation>().name, "entry-09700");
        assert!(model.item(8192).is_none());
        for object in &held {
            object
                .downcast_ref::<glib::BoxedAnyObject>()
                .unwrap()
                .borrow::<RowPresentation>()
                .resolve();
        }
        assert!(model.splice_refresh(&appended));
        assert_eq!(model.imp().state.borrow().direct.len(), appended.len());
        assert!(model.splice_refresh(&before));
        let weak = held[2048].downgrade();
        drop(held);
        assert!(weak.upgrade().is_none());
        assert_eq!(model.created_rows(), 0);
        let kept = model
            .item(2048)
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap();
        assert_eq!(kept.borrow::<RowPresentation>().name, "entry-02048");
        assert!(weak.upgrade().is_none());
        assert_eq!(model.created_rows(), 1);
        let unread = model.item(4096).unwrap();
        assert!(model.splice_refresh(&appended));
        assert!(model.imp().state.borrow().direct.is_empty());
        assert_eq!(model.imp().state.borrow().sparse.len(), 2);
        assert_eq!(model.item(2048), Some(kept.upcast()));
        assert_eq!(model.item(4096), Some(unread));
        assert_eq!(model.rendered_rows(), 0);
        model.replace(Arc::default());
        assert!(model.imp().state.borrow().direct.is_empty());
    }

    #[test]
    fn large_swaps_retire_old_rows_and_respect_reentrant_navigation() {
        let model = FileRowModel::new();
        model.replace(Arc::new(vec![entry("old".into(), FileKind::Regular)]));
        let next = Arc::new(
            (0..10_000)
                .map(|i| entry(format!("entry-{i}"), FileKind::Regular))
                .collect(),
        );
        let replacement = Arc::new(vec![entry("other".into(), FileKind::Regular)]);
        model.connect_items_changed({
            let replacement = replacement.clone();
            move |model, _, removed, added| {
                assert!(removed == 0 || added == 0);
                if removed != 0 {
                    assert_eq!(model.n_items(), 0);
                    model.replace(replacement.clone());
                }
            }
        });
        model.replace(next);
        assert!(model.represents(&replacement));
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
                row.borrow::<RowPresentation>().list_label().to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(labels, [r"raw-\x80.txt", "raw-�.txt", r"raw-\\x80.txt"]);
    }
}
