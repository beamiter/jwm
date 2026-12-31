//! Explicit source selections retained while paging and filtering.

use super::{Job, View, catalog::SourceFile, error_text, tools};
use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::open_indexed_preview;
use jwm_knowledge::{
    local_source,
    store::{AssetLabel, Root, SourceMarkPatch, SpaceId},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::Arc,
};

pub(super) const MAX_SELECTION: usize = 2000;

// Comparison and export preserve the order in which sources were checked.
// Page redraws and checkbox updates use an index instead of re-scanning up
// to 2,000 full paths for each displayed row.
#[derive(Default)]
struct Selection {
    files: Vec<SourceFile>,
    positions: HashMap<PathBuf, usize>,
}

impl Selection {
    fn add(&mut self, file: &SourceFile) {
        if self.files.len() < MAX_SELECTION && !self.positions.contains_key(&file.full) {
            self.positions.insert(file.full.clone(), self.files.len());
            self.files.push(file.clone());
        }
    }

    fn remove(&mut self, path: &std::path::Path) {
        let Some(index) = self.positions.remove(path) else {
            return;
        };
        self.files.remove(index);
        for other in self.positions.values_mut() {
            if *other > index {
                *other -= 1;
            }
        }
    }

    fn clear(&mut self) {
        self.files.clear();
        self.positions.clear();
    }
}

pub(super) struct Pane {
    page: gtk::Box,
    toggle: gtk::ToggleButton,
    bar: gtk::Box,
    count: gtk::Label,
    select_page: gtk::Button,
    clear: gtk::Button,
    star: gtk::Button,
    unstar: gtk::Button,
    label: gtk::ComboBoxText,
    apply_label: gtk::Button,
    compare: gtk::Button,
    export: gtk::Button,
    copy: gtk::Button,
    scope: Cell<Option<SpaceId>>,
    selected: RefCell<Selection>,
    checks: RefCell<Vec<(PathBuf, glib::WeakRef<gtk::CheckButton>)>>,
    deferred: RefCell<Vec<(glib::WeakRef<gtk::Box>, SourceFile)>>,
    updating: Cell<bool>,
    busy: Cell<bool>,
    page_ready: Cell<bool>,
    page_epoch: Cell<u64>,
}

impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let toggle = gtk::ToggleButton::with_label("批量管理");
        toggle.set_widget_name("jwm-knowledge-source-batch-toggle");
        toggle.set_halign(gtk::Align::Start);
        page.append(&toggle);
        let bar = gtk::Box::new(gtk::Orientation::Vertical, 4);
        bar.set_widget_name("jwm-knowledge-source-batch-bar");
        let first = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let count = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        count.set_widget_name("jwm-knowledge-source-batch-count");
        let select_page = gtk::Button::with_label("全选本页");
        select_page.set_widget_name("jwm-knowledge-source-batch-select-page");
        let clear = gtk::Button::with_label("清空");
        clear.set_widget_name("jwm-knowledge-source-batch-clear");
        first.append(&count);
        first.append(&select_page);
        first.append(&clear);
        bar.append(&first);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let star = gtk::Button::with_label("★ 收藏");
        star.set_widget_name("jwm-knowledge-source-batch-star");
        let unstar = gtk::Button::with_label("☆ 取消");
        unstar.set_widget_name("jwm-knowledge-source-batch-unstar");
        actions.append(&star);
        actions.append(&unstar);
        bar.append(&actions);
        let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let label = gtk::ComboBoxText::new();
        label.set_widget_name("jwm-knowledge-source-batch-label");
        label.set_hexpand(true);
        for choice in AssetLabel::ALL {
            label.append(Some(choice.id()), choice.label());
        }
        label.set_active_id(Some("important"));
        let apply_label = gtk::Button::with_label("应用状态");
        apply_label.set_widget_name("jwm-knowledge-source-batch-apply-label");
        status_row.append(&label);
        status_row.append(&apply_label);
        bar.append(&status_row);
        let output = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let compare = gtk::Button::with_label("对比所选");
        compare.set_widget_name("jwm-knowledge-source-batch-compare");
        let export = gtk::Button::with_label("导出摘要");
        export.set_widget_name("jwm-knowledge-source-batch-export");
        let copy = gtk::Button::with_label("复制路径");
        output.append(&compare);
        output.append(&export);
        output.append(&copy);
        bar.append(&output);
        page.append(&bar);
        let pane = Rc::new(Self {
            page,
            toggle,
            bar,
            count,
            select_page,
            clear,
            star,
            unstar,
            label,
            apply_label,
            compare,
            export,
            copy,
            scope: Cell::default(),
            selected: RefCell::default(),
            checks: RefCell::default(),
            deferred: RefCell::default(),
            updating: Cell::default(),
            busy: Cell::default(),
            page_ready: Cell::new(true),
            page_epoch: Cell::default(),
        });
        pane.refresh();
        pane
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }
    pub(super) fn active(&self) -> bool {
        self.toggle.is_active()
    }

    pub(super) fn reconcile(&self, files: &[SourceFile]) {
        let mut selection = self.selected.borrow_mut();
        if selection.files.is_empty() {
            return;
        }
        for file in files {
            if let Some(&index) = selection.positions.get(&file.full) {
                let selected = &mut selection.files[index];
                if file.identity == selected.identity
                    && file.root_identity == selected.root_identity
                {
                    selected.mark = file.mark.clone();
                    selected.project_mark = file.project_mark.clone();
                }
            }
        }
    }

    pub(super) fn replace_identity(
        &self,
        path: &std::path::Path,
        identity: jwm_file_core::FileIdentity,
    ) {
        let mut selection = self.selected.borrow_mut();
        if let Some(&index) = selection.positions.get(path) {
            selection.files[index].identity = identity;
        }
    }

    pub(super) fn set_scope(&self, space: Option<SpaceId>) {
        if self.scope.replace(space) != space {
            self.selected.borrow_mut().clear();
            self.toggle.set_active(false);
            self.refresh();
        }
    }

    pub(super) fn clear_checks(&self) {
        // The selections span pages, the check widgets only live on one.
        self.page_epoch.set(self.page_epoch.get().wrapping_add(1));
        self.checks.borrow_mut().clear();
        self.deferred.borrow_mut().clear();
    }

    pub(super) fn bind_check(self: &Rc<Self>, parent: &gtk::Box, file: &SourceFile) {
        // A normal page never needs a checkbox subtree. Create it on
        // entry to batch mode without replacing rows or moving focus.
        if self.active() {
            parent.prepend(&self.check(file.clone()));
        } else {
            self.deferred
                .borrow_mut()
                .push((parent.downgrade(), file.clone()));
        }
    }

    fn check(self: &Rc<Self>, file: SourceFile) -> gtk::CheckButton {
        let check = gtk::CheckButton::new();
        check.set_widget_name("jwm-knowledge-source-batch-check");
        check.set_tooltip_text(Some(&format!(
            "选择 {}",
            super::display_path(&file.relative)
        )));
        check.set_visible(self.active());
        check.set_sensitive(!self.busy.get());
        check.set_active(self.selected.borrow().positions.contains_key(&file.full));
        self.checks
            .borrow_mut()
            .push((file.full.clone(), check.downgrade()));
        let weak = Rc::downgrade(self);
        let epoch = self.page_epoch.get();
        check.connect_toggled(move |check| {
            let Some(pane) = weak.upgrade().filter(|pane| !pane.updating.get()) else {
                return;
            };
            // GTK can still dispatch a queued signal to a retired list or
            // gallery row. Only the current page may change the batch.
            if epoch != pane.page_epoch.get() {
                return;
            }
            if !pane.page_ready.get() || pane.busy.get() || !pane.active() {
                pane.refresh();
                return;
            }
            let mut selected = pane.selected.borrow_mut();
            if check.is_active() {
                selected.add(&file);
            } else {
                selected.remove(&file.full);
            }
            drop(selected);
            pane.refresh();
        });
        check
    }

    pub(super) fn set_page_ready(&self, ready: bool) {
        self.page_ready.set(ready);
        self.select_page
            .set_sensitive(ready && self.active() && !self.busy.get());
    }

    fn refresh(&self) {
        let selected = self.selected.borrow();
        let count = selected.files.len();
        self.bar.set_visible(self.active());
        self.toggle.set_label(if self.active() {
            "退出批量"
        } else {
            "批量管理"
        });
        self.count
            .set_text(&format!("已选 {count} / {MAX_SELECTION} 项"));
        let available = count > 0 && !self.busy.get();
        for button in [
            &self.star,
            &self.unstar,
            &self.apply_label,
            &self.export,
            &self.copy,
            &self.clear,
        ] {
            button.set_sensitive(available);
        }
        self.compare.set_sensitive(count >= 2 && !self.busy.get());
        self.select_page
            .set_sensitive(self.active() && !self.busy.get() && self.page_ready.get());
        self.toggle.set_sensitive(!self.busy.get());
        self.updating.set(true);
        self.checks.borrow_mut().retain(|(path, weak)| {
            let Some(check) = weak.upgrade() else {
                return false;
            };
            check.set_visible(self.active());
            check.set_sensitive(!self.busy.get());
            check.set_active(selected.positions.contains_key(path));
            true
        });
        self.updating.set(false);
    }

    fn files(&self) -> Vec<SourceFile> {
        self.selected.borrow().files.clone()
    }

    pub(super) fn connect(self: &Rc<Self>, view: &Rc<View>) {
        let weak = Rc::downgrade(self);
        self.toggle.connect_toggled(move |toggle| {
            if let Some(pane) = weak.upgrade() {
                if toggle.is_active() {
                    for (parent, file) in pane.deferred.take() {
                        if let Some(parent) = parent.upgrade() {
                            parent.prepend(&pane.check(file));
                        }
                    }
                } else {
                    pane.selected.borrow_mut().clear();
                }
                pane.refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.clear.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.selected.borrow_mut().clear();
                pane.refresh();
            }
        });
        let weak = Rc::downgrade(view);
        self.select_page.connect_clicked(move |button| {
            let Some(view) = weak.upgrade() else { return };
            let pane = &view.source_browser;
            if !button.is_sensitive() || !pane.batch.active() || pane.filter_pending() {
                return;
            }
            let files = pane.files.borrow();
            let mut selected = pane.batch.selected.borrow_mut();
            for &index in pane.visible.borrow().iter() {
                let Some(file) = files.get(index) else {
                    continue;
                };
                selected.add(file);
            }
            drop(selected);
            drop(files);
            pane.batch.refresh();
        });
        for (button, starred) in [(&self.star, true), (&self.unstar, false)] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    apply(
                        &view,
                        SourceMarkPatch {
                            starred: Some(starred),
                            ..SourceMarkPatch::default()
                        },
                    );
                }
            });
        }
        let weak = Rc::downgrade(view);
        self.apply_label.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(label) = AssetLabel::ALL.into_iter().find(|label| {
                    view.source_browser.batch.label.active_id().as_deref() == Some(label.id())
                })
            {
                apply(
                    &view,
                    SourceMarkPatch {
                        label: Some(label),
                        ..SourceMarkPatch::default()
                    },
                );
            }
        });
        let weak = Rc::downgrade(view);
        self.compare.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                tools::compare_files(&view, &view.source_browser.batch.files());
            }
        });
        let weak = Rc::downgrade(view);
        self.export.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                tools::export_files(&view, view.source_browser.batch.files());
            }
        });
        let weak = Rc::downgrade(view);
        self.copy.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                let text = view
                    .source_browser
                    .batch
                    .files()
                    .iter()
                    .map(|file| super::display_path(&file.full))
                    .collect::<Vec<_>>()
                    .join("\n");
                view.reader.clipboard().set_text(&text);
                view.status.set_text("已复制所选资料路径。");
            }
        });
    }
}

// View::run drops its completion on errors and superseded requests. Tie
// the disabled controls to that completion instead of polling global jobs.
struct BatchWrite(Weak<Pane>);

impl Drop for BatchWrite {
    fn drop(&mut self) {
        if let Some(pane) = self.0.upgrade() {
            pane.busy.set(false);
            pane.refresh();
        }
    }
}

fn apply(view: &Rc<View>, patch: SourceMarkPatch) {
    let pane = &view.source_browser.batch;
    if pane.busy.get() || view.pending.borrow().is_some() {
        return;
    }
    let Some(space) = view.current().and_then(|state| state.space) else {
        return;
    };
    let selected = pane.files();
    if selected.is_empty() {
        return;
    }
    let paths: Vec<_> = selected.iter().map(|file| file.full.as_path()).collect();
    let Ok(hold) = crate::device_release::hold_transfer(&paths) else {
        return;
    };
    pane.busy.set(true);
    pane.refresh();
    let write = BatchWrite(Rc::downgrade(pane));
    let stars_changed = patch.starred.is_some();
    view.run(
        Job::Write,
        Some(hold),
        move |mut store, cancel| {
            let roots = store.roots(space).map_err(error_text)?;
            let targets = selected
                .iter()
                .map(|file| {
                    cancel.check().map_err(error_text)?;
                    let root = roots
                        .iter()
                        .find(|root| root.path == file.root)
                        .ok_or("来源已从空间移除。")?;
                    let identity = local_source::root_identity(&root.path).map_err(error_text)?;
                    if identity.key_bytes().as_slice() != root.identity
                        || (identity.device, identity.inode)
                            != (file.root_identity.device, file.root_identity.inode)
                    {
                        return Err("来源目录已更改。".into());
                    }
                    open_indexed_preview(
                        &file.root,
                        file.root_identity,
                        &file.relative,
                        file.parent_identity,
                        file.identity,
                        &cancel,
                    )
                    .map_err(error_text)?;
                    Ok((root.clone(), file.full.clone()))
                })
                .collect::<Result<Vec<(Root, PathBuf)>, String>>()?;
            let marks = store
                .set_source_marks(space, &targets, patch)
                .map_err(error_text)?;
            Ok(marks
                .into_iter()
                .map(|mark| (mark.path.clone(), Arc::new(mark)))
                .collect::<HashMap<_, _>>())
        },
        move |view, marks| {
            for mark in marks.values() {
                if let Some(scan) = view.source_browser.scan.borrow().as_ref() {
                    scan.committed(mark);
                }
                view.source_browser.marks.apply_saved(space, mark);
            }
            // Walk the inventory once, including selected sources currently
            // hidden by another filter or root. Keep the same mark objects.
            {
                let mut files = view.source_browser.files_mut();
                let mut selected = view.source_browser.batch.selected.borrow_mut();
                for file in files.iter_mut().chain(selected.files.iter_mut()) {
                    if let Some(mark) = marks.get(&file.full) {
                        file.mark = mark.clone();
                    }
                }
            }
            if stars_changed {
                view.refresh_source_priority();
            }
            drop(write);
            view.status
                .set_text(&format!("已更新 {} 份所选资料。", marks.len()));
            view.render_source_files(super::SourceChange::Marks);
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk4::gio;
    use jwm_knowledge::store::Store;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    fn until(mut test: impl FnMut() -> bool, reason: &str) {
        let limit = Instant::now() + Duration::from_secs(15);
        while Instant::now() < limit {
            while glib::MainContext::default().pending() {
                glib::MainContext::default().iteration(false);
            }
            if test() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("{reason}");
    }
    fn find<T: IsA<gtk::Widget> + glib::object::IsClass>(
        widget: &gtk::Widget,
        name: &str,
    ) -> Option<T> {
        if widget.widget_name() == name
            && let Ok(value) = widget.clone().downcast::<T>()
        {
            return Some(value);
        }
        let mut child = widget.first_child();
        while let Some(value) = child {
            if let Some(found) = find(&value, name) {
                return Some(found);
            }
            child = value.next_sibling();
        }
        None
    }

    #[test]
    fn removing_then_readding_keeps_batch_order_and_positions() {
        let path = std::env::temp_dir().join(format!(
            "jwm-batch-order-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir_all(&path).unwrap();
        for name in ["first.txt", "second.txt", "third.txt"] {
            fs::write(path.join(name), "report").unwrap();
        }
        let root = Root {
            identity: local_source::root_identity(&path)
                .unwrap()
                .key_bytes()
                .to_vec(),
            path: path.clone(),
        };
        let files = super::super::catalog::scan_roots(
            &[root],
            &[],
            &jwm_file_core::Cancellation::default(),
        )
        .unwrap()
        .files;
        fs::remove_dir_all(path).unwrap();
        assert_eq!(files.len(), 3);
        let mut selected = Selection::default();
        for index in [2, 0, 1, 0] {
            selected.add(&files[index]);
        }
        selected.remove(&files[0].full);
        selected.remove(&files[0].full);
        selected.add(&files[0]);
        assert_eq!(selected.files.len(), 3);
        assert_eq!(selected.positions.len(), 3);
        for (index, original) in [2, 1, 0].into_iter().enumerate() {
            let path = &files[original].full;
            assert_eq!(&selected.files[index].full, path);
            assert_eq!(selected.positions[path], index);
        }
        selected.clear();
        assert!(selected.files.is_empty() && selected.positions.is_empty());
    }

    #[test]
    #[ignore = "requires isolated XDG data and native GTK display"]
    fn native_marks_follow_writes_without_switching_the_preview() {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()));
        gtk::init().unwrap();
        let source = data.join("review");
        fs::create_dir_all(&source).unwrap();
        let first = source.join("alpha.md");
        let second = source.join("beta.md");
        fs::write(&first, "Alpha").unwrap();
        fs::write(&second, "Beta").unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Review").unwrap();
        let identity = local_source::root_identity(&source).unwrap();
        store
            .allow_root(space, &source, &identity.key_bytes())
            .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.PreviewMarks")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &source,
            &source,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        window.set_default_size(1280, 900);
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        let named = |name| find::<gtk::Widget>(window.upcast_ref(), name).unwrap();
        let list: gtk::ListBox = named("jwm-knowledge-source-files").downcast().unwrap();
        let sort: gtk::ComboBoxText = named("jwm-knowledge-source-sort").downcast().unwrap();
        let mark: gtk::ComboBoxText = named("jwm-knowledge-source-mark").downcast().unwrap();
        let batch: gtk::ToggleButton = named("jwm-knowledge-source-batch-toggle")
            .downcast()
            .unwrap();
        let star: gtk::Button = named("jwm-knowledge-source-batch-star").downcast().unwrap();
        let preview = named("jwm-knowledge-source-collect").parent().unwrap();
        let single = find::<gtk::ToggleButton>(&preview, "jwm-knowledge-asset-star").unwrap();
        let detail = find::<gtk::Label>(&preview, "jwm-knowledge-source-preview-detail").unwrap();
        until(|| list.row_at_index(1).is_some(), "both reports loaded");
        assert!(sort.set_active_id(Some("name")));
        let select = |index| list.select_row(list.row_at_index(index).as_ref());
        select(0);
        until(
            || single.is_mapped() && single.is_sensitive() && detail.text() != "正在读取预览…",
            "first report marks loaded",
        );
        assert!(!single.is_active());
        batch.set_active(true);
        find::<gtk::CheckButton>(
            list.row_at_index(0).unwrap().upcast_ref(),
            "jwm-knowledge-source-batch-check",
        )
        .unwrap()
        .set_active(true);
        let reloaded = Rc::new(Cell::new(false));
        let watch = detail.connect_label_notify({
            let reloaded = reloaded.clone();
            move |detail| {
                if detail.text() == "正在读取预览…" {
                    reloaded.set(true);
                }
            }
        });
        star.emit_clicked();
        until(
            || star.is_sensitive() && single.is_sensitive(),
            "batch star saved",
        );
        detail.disconnect(watch);
        assert!(!reloaded.get(), "a mark update restarted the preview");
        assert!(store.source_mark(space, &first).unwrap().unwrap().starred);
        assert!(single.is_active(), "the preview missed the batch star");

        // Make the second half independent of the in-place update above by
        // reloading Alpha from disk before switching away during its save.
        select(1);
        until(
            || single.is_sensitive() && !single.is_active(),
            "second report loaded",
        );
        select(0);
        until(
            || single.is_sensitive() && single.is_active(),
            "first report reopened",
        );
        single.set_active(false);
        assert!(!single.is_sensitive());
        select(1);
        until(
            || single.is_sensitive() && store.source_mark(space, &first).unwrap().is_none(),
            "star removed from first report",
        );
        let selected = list.selected_row().unwrap().tooltip_text().unwrap();
        assert_eq!(selected, crate::knowledge_ui::display_path(&second));
        assert!(!single.is_active());
        assert!(store.source_mark(space, &second).unwrap().is_none());
        assert!(mark.set_active_id(Some("starred")));
        until(
            || list.row_at_index(0).is_none(),
            "the previous file left the starred filter",
        );
        window.close();
    }

    #[test]
    #[ignore = "requires isolated XDG data and native GTK display"]
    fn native_batch_selection_survives_filters_gallery_and_marks_exact_sources() {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG profile"));
        assert!(data.starts_with(std::env::temp_dir()));
        gtk::init().unwrap();
        let source = data.join("batch-corpus");
        fs::create_dir_all(&source).unwrap();
        for name in ["alpha.md", "beta.md", "unselected.txt"] {
            fs::write(source.join(name), format!("# {name}\n")).unwrap();
        }
        for name in ["alpha.md", "beta.md"] {
            fs::File::open(source.join(name))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(2))
                .unwrap();
        }
        for index in 0..79 {
            fs::write(
                source.join(format!("other-{index:02}.txt")),
                "Page selection fixture\n",
            )
            .unwrap();
        }
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Batch native").unwrap();
        let identity = local_source::root_identity(&source).unwrap();
        store
            .allow_root(space, &source, &identity.key_bytes())
            .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.BatchAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &source,
            &source,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        window.set_default_size(1280, 900);
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        let named = |name| find::<gtk::Widget>(window.upcast_ref(), name).unwrap();
        let list: gtk::ListBox = named("jwm-knowledge-source-files").downcast().unwrap();
        let toggle: gtk::ToggleButton = named("jwm-knowledge-source-batch-toggle")
            .downcast()
            .unwrap();
        let filter: gtk::Entry = named("jwm-knowledge-source-filter").downcast().unwrap();
        let layout: gtk::ComboBoxText = named("jwm-knowledge-source-layout").downcast().unwrap();
        let sort: gtk::ComboBoxText = named("jwm-knowledge-source-sort").downcast().unwrap();
        let star: gtk::Button = named("jwm-knowledge-source-batch-star").downcast().unwrap();
        let label: gtk::ComboBoxText = named("jwm-knowledge-source-batch-label")
            .downcast()
            .unwrap();
        let apply: gtk::Button = named("jwm-knowledge-source-batch-apply-label")
            .downcast()
            .unwrap();
        let count: gtk::Label = named("jwm-knowledge-source-batch-count")
            .downcast()
            .unwrap();
        let previous: gtk::Button = named("jwm-knowledge-source-previous-page")
            .downcast()
            .unwrap();
        until(|| list.row_at_index(2).is_some(), "all source files loaded");
        let title = |row: &gtk::ListBoxRow| {
            crate::knowledge_ui::tests::find::<gtk::Label>(row.upcast_ref(), &|label| {
                label.has_css_class("jwm-knowledge-row-title")
            })
            .unwrap()
            .text()
        };
        let first_two = || {
            let mut names = [0, 1].map(|i| {
                let row = list.row_at_index(i).unwrap();
                let label = row.tooltip_text().unwrap();
                let name = std::path::Path::new(label.as_str())
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert_eq!(title(&row), name);
                name.to_owned()
            });
            names.sort();
            names
        };
        // Birth times can tie for this entire fixture. Pick a known file
        // before reordering, then explicitly return from its new page.
        assert!(sort.set_active_id(Some("name")));
        if previous.is_sensitive() {
            previous.emit_clicked();
        }
        assert_eq!(first_two(), ["alpha.md", "beta.md"]);
        list.select_row(list.row_at_index(0).as_ref());
        assert!(sort.set_active_id(Some("priority")));
        assert_eq!(title(&list.selected_row().unwrap()), "alpha.md");
        assert!(previous.is_sensitive());
        assert!(list.row_at_index(2).is_none());
        previous.emit_clicked();
        assert!(list.row_at_index(79).is_some());
        assert_ne!(first_two(), ["alpha.md", "beta.md"]);
        let held = list.row_at_index(0).unwrap();
        let held_title = title(&held);
        assert!(
            find::<gtk::CheckButton>(held.upcast_ref(), "jwm-knowledge-source-batch-check")
                .is_none()
        );
        toggle.set_active(true);
        assert_eq!(list.row_at_index(0).unwrap(), held);
        assert!(
            find::<gtk::CheckButton>(held.upcast_ref(), "jwm-knowledge-source-batch-check")
                .unwrap()
                .is_visible()
        );
        filter.set_text("alpha");
        until(
            || list.row_at_index(0).is_some() && list.row_at_index(1).is_none(),
            "first exact filtered source",
        );
        assert_eq!(title(&held), held_title);
        assert!(held.parent().is_none());
        list.emit_by_name::<()>("row-activated", &[&held]);
        assert_eq!(title(&list.row_at_index(0).unwrap()), "alpha.md");
        let previous_check = find::<gtk::CheckButton>(
            list.row_at_index(0).unwrap().upcast_ref(),
            "jwm-knowledge-source-batch-check",
        )
        .unwrap();
        previous_check.set_active(true);
        assert!(count.text().starts_with("已选 1"));
        layout.set_active_id(Some("gallery"));
        // Replacing one query must never publish the intermediate empty
        // query as a full, actionable page.
        let summary: gtk::Label = named("jwm-knowledge-source-summary").downcast().unwrap();
        let full_page = Rc::new(Cell::new(false));
        let watch = summary.connect_label_notify({
            let full_page = full_page.clone();
            move |summary| {
                if summary.text().contains("82 个文件") {
                    full_page.set(true);
                }
            }
        });
        filter.set_text("beta");
        summary.disconnect(watch);
        assert!(!full_page.get(), "query replacement exposed all 82 files");
        let grid: gtk::FlowBox = named("jwm-knowledge-source-gallery").downcast().unwrap();
        until(
            || {
                grid.is_mapped()
                    && grid.child_at_index(0).is_some()
                    && grid.child_at_index(1).is_none()
            },
            "gallery reflects next filter",
        );
        let before = count.text();
        previous_check.set_active(false);
        let after = count.text();
        previous_check.set_active(true);
        let retired_card = grid.child_at_index(0).unwrap();
        find::<gtk::CheckButton>(
            retired_card.upcast_ref(),
            "jwm-knowledge-source-batch-check",
        )
        .unwrap()
        .set_active(true);
        assert!(count.text().starts_with("已选 2"));
        filter.set_text("unselected");
        assert!(retired_card.parent().is_none());
        let activation = Rc::new(Cell::new(false));
        let watch = list.connect_row_activated({
            let activation = activation.clone();
            move |_, _| activation.set(true)
        });
        grid.emit_by_name::<()>("child-activated", &[&retired_card]);
        list.disconnect(watch);
        assert!(
            !activation.get(),
            "a stale gallery card activated a new file"
        );
        until(
            || star.is_sensitive(),
            "batch enabled for hidden selected items",
        );
        star.emit_clicked();
        until(
            || {
                store
                    .source_marks(space)
                    .is_ok_and(|marks| marks.iter().filter(|mark| mark.starred).count() == 2)
            },
            "exact two source stars committed",
        );
        until(|| apply.is_sensitive(), "batch operation finished");
        label.set_active_id(Some("done"));
        apply.emit_clicked();
        until(
            || {
                store.source_marks(space).is_ok_and(|marks| {
                    marks
                        .iter()
                        .filter(|mark| mark.label == AssetLabel::Done)
                        .count()
                        == 2
                })
            },
            "exact two statuses committed",
        );
        assert!(
            store
                .source_mark(space, &source.join("unselected.txt"))
                .unwrap()
                .is_none()
        );
        assert!(store.documents(space, None).unwrap().is_empty());
        toggle.set_active(false);
        assert!(count.text().starts_with("已选 0"));
        toggle.set_active(true);
        layout.set_active_id(Some("list"));
        filter.set_text("");
        until(
            || list.row_at_index(79).is_some(),
            "full first page rendered",
        );
        let priority = first_two();
        eprintln!("retired checkbox {before} -> {after}, priority rows {priority:?}");
        assert_eq!(
            before, after,
            "a retired row cannot alter a saved batch selection"
        );
        assert_eq!(
            priority,
            ["alpha.md", "beta.md"],
            "batch stars must refresh priority order"
        );
        let page: gtk::Button = named("jwm-knowledge-source-batch-select-page")
            .downcast()
            .unwrap();
        let next: gtk::Button = named("jwm-knowledge-source-next-page").downcast().unwrap();
        page.emit_clicked();
        assert!(count.text().starts_with("已选 80 "));
        next.emit_clicked();
        until(
            || list.row_at_index(1).is_some() && list.row_at_index(2).is_none(),
            "last page rendered",
        );
        assert!(count.text().starts_with("已选 80 "));
        page.emit_clicked();
        assert!(count.text().starts_with("已选 82 "));
        toggle.set_active(false);
        assert!(count.text().starts_with("已选 0"));

        // The failed write must release controls without applying the old
        // selection to a replacement that has the same native path.
        toggle.set_active(true);
        filter.set_text("unselected");
        until(
            || list.row_at_index(0).is_some() && list.row_at_index(1).is_none(),
            "unselected file shown by itself",
        );
        page.emit_clicked();
        assert!(count.text().starts_with("已选 1 "));
        let replacement = source.join("unselected.txt");
        fs::rename(&replacement, source.join("saved-original")).unwrap();
        fs::write(&replacement, "replacement").unwrap();
        star.emit_clicked();
        assert!(!apply.is_sensitive());
        until(
            || apply.is_sensitive(),
            "controls recovered after refused replacement",
        );
        assert!(store.source_mark(space, &replacement).unwrap().is_none());
        window.close();
    }
}
