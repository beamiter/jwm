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
    rc::Rc,
};

const MAX_SELECTION: usize = 2000;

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
    selected: RefCell<Vec<SourceFile>>,
    checks: RefCell<Vec<(PathBuf, glib::WeakRef<gtk::CheckButton>)>>,
    updating: Cell<bool>,
    busy: Cell<bool>,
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
            updating: Cell::default(),
            busy: Cell::default(),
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
        if selection.is_empty() {
            return;
        }
        let indexes: HashMap<_, _> = selection
            .iter()
            .enumerate()
            .map(|(index, file)| (file.full.clone(), index))
            .collect();
        for file in files {
            if let Some(&index) = indexes.get(&file.full) {
                let selected = &mut selection[index];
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
        for file in self
            .selected
            .borrow_mut()
            .iter_mut()
            .filter(|file| file.full == path)
        {
            file.identity = identity;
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
        self.checks.borrow_mut().clear();
    }

    pub(super) fn check(self: &Rc<Self>, file: &SourceFile) -> gtk::CheckButton {
        let check = gtk::CheckButton::new();
        check.set_widget_name("jwm-knowledge-source-batch-check");
        check.set_tooltip_text(Some(&format!(
            "选择 {}",
            super::display_path(&file.relative)
        )));
        check.set_visible(self.active());
        check.set_sensitive(!self.busy.get());
        check.set_active(
            self.selected
                .borrow()
                .iter()
                .any(|selected| selected.full == file.full),
        );
        self.checks
            .borrow_mut()
            .push((file.full.clone(), check.downgrade()));
        let weak = Rc::downgrade(self);
        let file = file.clone();
        check.connect_toggled(move |check| {
            let Some(pane) = weak.upgrade().filter(|pane| !pane.updating.get()) else {
                return;
            };
            let mut selected = pane.selected.borrow_mut();
            if check.is_active() {
                if selected.len() < MAX_SELECTION
                    && !selected.iter().any(|value| value.full == file.full)
                {
                    selected.push(file.clone());
                }
            } else {
                selected.retain(|value| value.full != file.full);
            }
            drop(selected);
            pane.refresh();
        });
        check
    }

    fn refresh(&self) {
        let selected = self.selected.borrow();
        let count = selected.len();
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
        self.select_page.set_sensitive(!self.busy.get());
        self.toggle.set_sensitive(!self.busy.get());
        self.updating.set(true);
        self.checks.borrow_mut().retain(|(path, weak)| {
            let Some(check) = weak.upgrade() else {
                return false;
            };
            check.set_visible(self.active());
            check.set_sensitive(!self.busy.get());
            check.set_active(selected.iter().any(|file| &file.full == path));
            true
        });
        self.updating.set(false);
    }

    fn files(&self) -> Vec<SourceFile> {
        self.selected.borrow().clone()
    }

    pub(super) fn connect(self: &Rc<Self>, view: &Rc<View>) {
        let weak = Rc::downgrade(self);
        self.toggle.connect_toggled(move |toggle| {
            if let Some(pane) = weak.upgrade() {
                if !toggle.is_active() {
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
        self.select_page.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else { return };
            let pane = &view.source_browser;
            let files = pane.files.borrow();
            let mut selected = pane.batch.selected.borrow_mut();
            for &index in pane.visible.borrow().iter() {
                let Some(file) = files.get(index) else {
                    continue;
                };
                if selected.len() < MAX_SELECTION
                    && !selected.iter().any(|entry| entry.full == file.full)
                {
                    selected.push(file.clone());
                }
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
    let weak = Rc::downgrade(pane);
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
            store
                .set_source_marks(space, &targets, patch)
                .map_err(error_text)
        },
        move |view, marks| {
            if let Some(pane) = weak.upgrade() {
                pane.busy.set(false);
                pane.refresh();
            }
            for mark in marks.iter().cloned().map(std::sync::Arc::new) {
                for file in view
                    .source_browser
                    .files
                    .borrow_mut()
                    .iter_mut()
                    .filter(|file| file.full == mark.path)
                {
                    file.mark = mark.clone();
                }
                for file in view
                    .source_browser
                    .batch
                    .selected
                    .borrow_mut()
                    .iter_mut()
                    .filter(|file| file.full == mark.path)
                {
                    file.mark = mark.clone();
                }
            }
            view.status
                .set_text(&format!("已更新 {} 份所选资料。", marks.len()));
            view.render_source_files(true, false);
        },
    );
    // `View::run` reports errors in the shared status. Its pending-state callback
    // re-enables the batch controls after both successful and failed work.
    let weak = Rc::downgrade(view);
    glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
        let Some(view) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if view.pending.borrow().is_none() {
            view.source_browser.batch.busy.set(false);
            view.source_browser.batch.refresh();
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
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
        until(|| list.row_at_index(2).is_some(), "all source files loaded");
        toggle.set_active(true);
        filter.set_text("alpha");
        until(
            || list.row_at_index(0).is_some() && list.row_at_index(1).is_none(),
            "first exact filtered source",
        );
        find::<gtk::CheckButton>(
            list.row_at_index(0).unwrap().upcast_ref(),
            "jwm-knowledge-source-batch-check",
        )
        .unwrap()
        .set_active(true);
        assert!(count.text().starts_with("已选 1"));
        layout.set_active_id(Some("gallery"));
        filter.set_text("beta");
        let grid: gtk::FlowBox = named("jwm-knowledge-source-gallery").downcast().unwrap();
        until(
            || {
                grid.is_mapped()
                    && grid.child_at_index(0).is_some()
                    && grid.child_at_index(1).is_none()
            },
            "gallery reflects next filter",
        );
        find::<gtk::CheckButton>(
            grid.child_at_index(0).unwrap().upcast_ref(),
            "jwm-knowledge-source-batch-check",
        )
        .unwrap()
        .set_active(true);
        assert!(count.text().starts_with("已选 2"));
        filter.set_text("unselected");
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
        window.close();
    }
}
