//! Independent cursor-based filename and path search over the space's saved locations.

use super::{
    View, asset_marks, clear_rows, combo, federated_sources as sources, history_search as model,
    remote_sources, scroll, source_browser::preview,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::results::current_row_index;
use jwm_file_core::Cancellation;
use jwm_knowledge::store::SpaceId;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::from_icon_name("document-open-recent-symbolic");
    button.set_widget_name("jwm-knowledge-history");
    button.set_tooltip_text(Some(
        "全库历史：按文件名或路径查询已保存位置，可从最早的资料开始翻页",
    ));
    crate::browser_chrome::accessible_text(&button, "全库历史", None);
    button.set_sensitive(false);
    button
}

pub(super) fn connect(view: &Rc<View>, button: &gtk::Button) {
    let weak = Rc::downgrade(view);
    button.connect_clicked(move |_| {
        if let Some(view) = weak.upgrade() {
            present(&view);
        }
    });
}

struct Position {
    request: model::Request,
    starts: Vec<Option<model::Cursor>>,
    next: Option<model::Cursor>,
}

struct Pane {
    window: glib::WeakRef<gtk::Window>,
    parent: glib::WeakRef<gtk::ApplicationWindow>,
    view: Weak<View>,
    space: SpaceId,
    query: gtk::Entry,
    scope: gtk::ComboBoxText,
    kind: gtk::ComboBoxText,
    order: gtk::ComboBoxText,
    tracked: gtk::CheckButton,
    case_sensitive: gtk::CheckButton,
    submit: gtk::Button,
    cancel: gtk::Button,
    summary: gtk::Label,
    coverage: gtk::Label,
    coverage_details: gtk::Expander,
    results: gtk::ListBox,
    previous: gtk::Button,
    next: gtk::Button,
    page: gtk::Label,
    locate: gtk::Button,
    copy: gtk::Button,
    system: gtk::Button,
    preview_stack: gtk::Stack,
    local: preview::Pane,
    local_marks: Rc<asset_marks::Pane>,
    remote: Rc<remote_sources::Embedded>,
    position: RefCell<Option<Position>>,
    hits: RefCell<Vec<sources::Hit>>,
    pending: RefCell<Option<gio::Cancellable>>,
    loading_preview: RefCell<Option<Cancellation>>,
    rendering: Cell<bool>,
}

fn present(view: &Rc<View>) {
    let (Some(state), Some(parent)) = (
        view.current(),
        view.reader.root().and_downcast::<gtk::ApplicationWindow>(),
    ) else {
        return;
    };
    let Some(space) = state.space else { return };
    let window = gtk::Window::builder()
        .title("全库历史")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(1100)
        .default_height(740)
        .build();
    window.set_application(parent.application().as_ref());
    window.set_widget_name("jwm-knowledge-history-window");
    crate::browser_chrome::style(&window);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    let search_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let query = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("输入文件名或路径")
        .max_length(4096)
        .build();
    query.set_widget_name("jwm-knowledge-history-query");
    crate::browser_chrome::accessible_text(&query, "全库历史查询", None);
    let submit = control("查询", "submit");
    submit.add_css_class("suggested-action");
    let cancel = control("停止查询", "cancel");
    cancel.set_visible(false);
    let close = control("关闭", "close");
    for widget in [
        query.upcast_ref::<gtk::Widget>(),
        submit.upcast_ref(),
        cancel.upcast_ref(),
        close.upcast_ref(),
    ] {
        search_bar.append(widget);
    }
    body.append(&search_bar);

    let filters = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .min_children_per_line(2)
        .max_children_per_line(5)
        .column_spacing(6)
        .row_spacing(4)
        .build();
    let scope = combo("jwm-knowledge-history-scope", "历史资料位置");
    scope.set_tooltip_text(Some("查询已保存位置下的八层子目录"));
    scope.append(Some("all"), "全部位置");
    let catalog = view.catalog.borrow();
    for root in &catalog.roots {
        let source = sources::Source::Local(root.clone());
        scope.append(Some(&source.key()), &source.label());
    }
    for uri in &catalog.remote_roots {
        if let Some(Ok(root)) = crate::remote_location::RemoteLocation::parse(uri) {
            let source = sources::Source::Sftp(root);
            scope.append(Some(&source.key()), &source.label());
        }
    }
    drop(catalog);
    scope.set_active_id(Some("all"));
    for renderer in scope.cells() {
        if let Ok(renderer) = renderer.downcast::<gtk::CellRendererText>() {
            renderer.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            renderer.set_max_width_chars(28);
        }
    }
    let kind = combo("jwm-knowledge-history-kind", "历史资料类型");
    for (id, label) in sources::KINDS {
        kind.append(Some(id), label);
    }
    kind.set_active_id(Some("all"));
    let order = combo("jwm-knowledge-history-sort", "历史资料排序");
    order.append(Some("newest"), "最近修改");
    order.append(Some("oldest"), "最早修改");
    order.set_active_id(Some("newest"));
    let tracked = gtk::CheckButton::with_label("仅 Git 已跟踪");
    tracked.set_widget_name("jwm-knowledge-history-tracked");
    let case_sensitive = gtk::CheckButton::with_label("区分大小写");
    for widget in [
        scope.upcast_ref::<gtk::Widget>(),
        kind.upcast_ref(),
        order.upcast_ref(),
        tracked.upcast_ref(),
        case_sensitive.upcast_ref(),
    ] {
        filters.insert(widget, -1);
    }
    body.append(&filters);

    let summary = caption("jwm-knowledge-history-summary");
    body.append(&summary);
    let coverage = caption("jwm-knowledge-history-coverage");
    let coverage_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(64)
        .max_content_height(180)
        .propagate_natural_height(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&coverage)
        .build();
    let coverage_details = gtk::Expander::builder()
        .label("来源覆盖与状态")
        .child(&coverage_scroll)
        .build();
    coverage_details.set_widget_name("jwm-knowledge-history-coverage-details");
    coverage_details.set_visible(false);
    body.append(&coverage_details);

    let results = gtk::ListBox::new();
    results.set_widget_name("jwm-knowledge-history-results");
    results.add_css_class("jwm-knowledge-list");
    results.set_activate_on_single_click(false);
    let empty = gtk::Label::new(Some("没有符合条件的资料。"));
    empty.add_css_class("dim-label");
    results.set_placeholder(Some(&empty));
    let result_scroll = scroll(&results);
    result_scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
    result_scroll.set_min_content_width(220);
    result_scroll.set_vexpand(true);
    let listing = gtk::Box::new(gtk::Orientation::Vertical, 6);
    listing.append(&result_scroll);
    let paging = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let previous = control("上一页", "previous");
    let next = control("下一页", "next");
    let page = caption("jwm-knowledge-history-page");
    page.set_hexpand(true);
    paging.append(&previous);
    paging.append(&page);
    paging.append(&next);
    listing.append(&paging);

    let lookup = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let action_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let locate = control("在来源中定位", "locate");
    let copy = control("复制位置", "copy");
    let system = control("用系统应用打开", "system-open");
    action_bar.append(&locate);
    action_bar.append(&copy);
    action_bar.append(&system);
    lookup.append(&action_bar);
    let preview_stack = gtk::Stack::builder()
        .hhomogeneous(false)
        .vhomogeneous(false)
        .vexpand(true)
        .hexpand(true)
        .build();
    let local = preview::Pane::new();
    let local_marks = asset_marks::Pane::new();
    let reader = gtk::Box::new(gtk::Orientation::Vertical, 6);
    reader.append(local_marks.widget());
    reader.append(local.widget());
    preview_stack.add_named(&reader, Some("local"));
    let remote = remote_sources::Embedded::new(view);
    preview_stack.add_named(remote.widget(), Some("sftp"));
    lookup.append(&preview_stack);
    remote.set_space(Some(space));
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .vexpand(true)
        .start_child(&listing)
        .end_child(&lookup)
        .resize_start_child(false)
        .position(320)
        .build();
    body.append(&split);
    window.set_child(Some(&body));

    let pane = Rc::new(Pane {
        window: window.downgrade(),
        parent: parent.downgrade(),
        view: Rc::downgrade(view),
        space,
        query,
        scope,
        kind,
        order,
        tracked,
        case_sensitive,
        submit,
        cancel,
        summary,
        coverage,
        coverage_details,
        results,
        previous,
        next,
        page,
        locate,
        copy,
        system,
        preview_stack,
        local,
        local_marks,
        remote,
        position: RefCell::default(),
        hits: RefCell::default(),
        pending: RefCell::default(),
        loading_preview: RefCell::default(),
        rendering: Cell::default(),
    });
    pane.bind(&window, &close);
    window.present();
    pane.query.grab_focus();
    pane.submit();
}

impl Pane {
    fn bind(self: &Rc<Self>, window: &gtk::Window, close: &gtk::Button) {
        let pane = self.clone();
        window.connect_destroy(move |_| pane.stop());
        let weak_window = window.downgrade();
        close.connect_clicked(move |_| {
            if let Some(window) = weak_window.upgrade() {
                window.close();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(pane) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == gtk::gdk::Key::Escape {
                if let Some(window) = pane.window.upgrade() {
                    window.close();
                }
                return glib::Propagation::Stop;
            }
            if key == gtk::gdk::Key::f
                && modifiers & gtk::accelerator_get_default_mod_mask()
                    == gtk::gdk::ModifierType::CONTROL_MASK
            {
                pane.query.grab_focus();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);

        let weak = Rc::downgrade(self);
        self.submit.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.submit();
            }
        });
        let weak = Rc::downgrade(self);
        self.query.connect_activate(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.submit();
            }
        });
        for combo in [&self.scope, &self.kind, &self.order] {
            let weak = Rc::downgrade(self);
            combo.connect_changed(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.submit();
                }
            });
        }
        for toggle in [&self.tracked, &self.case_sensitive] {
            let weak = Rc::downgrade(self);
            toggle.connect_toggled(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.submit();
                }
            });
        }
        for (button, forward) in [(&self.previous, false), (&self.next, true)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.turn(forward);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.cancel.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.cancel_query();
                pane.summary.set_text("已停止历史查询。");
                pane.sync();
                if let Some(index) = pane.selected_index() {
                    pane.open_preview(index, false);
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.results.connect_row_selected(move |list, selected| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.rendering.get()) {
                pane.sync();
                if let Some(index) = selected.and_then(|row| current_row_index(list, row)) {
                    pane.open_preview(index as usize, true);
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.results.connect_row_activated(move |list, row| {
            if let Some(pane) = weak.upgrade()
                && let Some(index) = current_row_index(list, row)
            {
                pane.locate(index as usize);
            }
        });
        let weak = Rc::downgrade(self);
        self.locate.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade()
                && let Some(index) = pane.selected_index()
            {
                pane.locate(index);
            }
        });
        let weak = Rc::downgrade(self);
        self.copy.connect_clicked(move |button| {
            if let Some(pane) = weak.upgrade()
                && let Some(index) = pane.selected_index()
                && let Some(hit) = pane.hits.borrow().get(index)
            {
                button.clipboard().set_text(&hit.target.key());
            }
        });
        let weak = Rc::downgrade(self);
        self.system.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade()
                && let Some(index) = pane.selected_index()
            {
                pane.system_open(index);
            }
        });
    }

    fn selected_index(&self) -> Option<usize> {
        self.results.selected_row().map(|row| row.index() as usize)
    }

    fn owner(&self) -> Option<Rc<View>> {
        self.view
            .upgrade()
            .filter(|view| view.current().and_then(|state| state.space) == Some(self.space))
    }

    fn submit(self: &Rc<Self>) {
        let request = model::Request {
            query: self.query.text().trim().to_owned(),
            scope: match self.scope.active_id().as_deref() {
                Some(key) if key != "all" => sources::Scope::Source(key.to_owned()),
                _ => sources::Scope::All,
            },
            kind: self
                .kind
                .active_id()
                .map_or_else(|| "all".to_owned(), |kind| kind.into()),
            tracked: self.tracked.is_active(),
            oldest: self.order.active_id().as_deref() == Some("oldest"),
            case_sensitive: self.case_sensitive.is_active(),
        };
        self.run(request, vec![None]);
    }

    fn turn(self: &Rc<Self>, forward: bool) {
        if self.pending.borrow().is_some() {
            return;
        }
        let (request, starts) = {
            let position = self.position.borrow();
            let Some(position) = position.as_ref() else {
                return;
            };
            let mut starts = position.starts.clone();
            if forward {
                let Some(next) = position.next.clone() else {
                    return;
                };
                starts.push(Some(next));
            } else if starts.len() > 1 {
                starts.pop();
            } else {
                return;
            }
            (position.request.clone(), starts)
        };
        self.run(request, starts);
    }

    fn run(self: &Rc<Self>, request: model::Request, starts: Vec<Option<model::Cursor>>) {
        let Some(parent) = self.parent.upgrade().filter(|_| self.owner().is_some()) else {
            return;
        };
        self.cancel_query();
        self.clear_preview();
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        self.summary.set_text("正在读取已保存位置…");
        self.sync();
        let space = self.space;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let after = starts.last().and_then(Option::as_ref);
            let result = model::search(space, &parent, &request, after, &cancel).await;
            let Some(pane) = weak.upgrade().filter(|pane| {
                !cancel.is_cancelled()
                    && pane.pending.borrow().as_ref() == Some(&cancel)
                    && pane.owner().is_some()
            }) else {
                return;
            };
            pane.pending.take();
            match result {
                Ok(page) => {
                    pane.position.replace(Some(Position {
                        request,
                        starts,
                        next: page.next,
                    }));
                    pane.render(page.hits, page.coverage, page.partial);
                }
                Err(error) => {
                    if matches!(error, model::PageError::CursorInvalidated) {
                        pane.invalidate_navigation();
                    } else if let Some(index) = pane.selected_index() {
                        pane.open_preview(index, false);
                    }
                    pane.summary.set_text(&error.to_string());
                }
            }
            pane.sync();
        });
    }

    fn invalidate_navigation(&self) {
        self.clear_preview();
        self.position.take();
        self.rendering.set(true);
        self.hits.borrow_mut().clear();
        clear_rows(&self.results);
        self.rendering.set(false);
        self.page.set_text("");
        self.coverage.set_text("");
        self.coverage_details.set_expanded(false);
        self.coverage_details.set_visible(false);
    }

    fn render(
        self: &Rc<Self>,
        hits: Vec<sources::Hit>,
        coverage: Vec<model::Coverage>,
        partial: bool,
    ) {
        self.rendering.set(true);
        clear_rows(&self.results);
        for item in &hits {
            self.results.append(&history_row(item));
        }
        self.hits.replace(hits);
        let first = self.results.row_at_index(0);
        self.results.select_row(first.as_ref());
        self.rendering.set(false);
        let count = self.hits.borrow().len();
        let page = self
            .position
            .borrow()
            .as_ref()
            .map_or(0, |state| state.starts.len());
        self.page.set_text(&format!("第 {page} 页"));
        let extra = if partial { " · 覆盖不完整" } else { "" };
        self.summary.set_text(&format!(
            "{count} 项资料 · {} 个位置{extra}",
            coverage.len()
        ));
        self.coverage_details.set_visible(!coverage.is_empty());
        let coverage = coverage
            .iter()
            .map(|entry| {
                let partial = if entry.partial || entry.git_partial {
                    " · 部分覆盖"
                } else {
                    ""
                };
                let errors = if entry.errors.is_empty() {
                    String::new()
                } else {
                    format!("\n{}", entry.errors.join("\n"))
                };
                format!(
                    "{} · 已核对 {} 项{partial}{errors}",
                    entry.source.label(),
                    entry.observed
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        self.coverage
            .set_text(&format!("每个位置查询八层子目录。\n\n{coverage}"));
        if first.is_some() {
            self.open_preview(0, false);
        }
    }

    fn sync(&self) {
        let busy = self.pending.borrow().is_some();
        let position = self.position.borrow();
        self.cancel.set_visible(busy);
        self.results.set_sensitive(!busy);
        self.previous
            .set_sensitive(!busy && position.as_ref().is_some_and(|pos| pos.starts.len() > 1));
        self.next
            .set_sensitive(!busy && position.as_ref().is_some_and(|pos| pos.next.is_some()));
        let selected = !busy && self.selected_index().is_some();
        self.locate.set_sensitive(selected);
        self.copy.set_sensitive(selected);
        self.system.set_sensitive(selected);
    }

    fn cancel_query(&self) {
        if let Some(cancel) = self.pending.take() {
            cancel.cancel();
        }
    }

    fn clear_preview(&self) {
        if let Some(cancel) = self.loading_preview.take() {
            cancel.cancel();
        }
        self.remote.stop();
        self.local_marks.clear();
        self.local.clear();
        self.preview_stack.set_visible_child_name("local");
    }

    fn stop(&self) {
        self.cancel_query();
        self.clear_preview();
    }

    fn open_preview(self: &Rc<Self>, index: usize, remember: bool) {
        let Some(view) = self.owner() else { return };
        let Some(hit) = self.hits.borrow().get(index).cloned() else {
            return;
        };
        self.clear_preview();
        match hit.target {
            sources::Target::Local { root, file } => {
                let Some(hold) = view.hold(&file.full) else {
                    return;
                };
                let cancel = Cancellation::default();
                self.loading_preview.replace(Some(cancel.clone()));
                self.local.show_loading(&file.full);
                if remember {
                    view.remember_recent_local(
                        self.space,
                        root.clone(),
                        file.full.clone(),
                        file.identity,
                    );
                }
                self.local_marks.select(self.space, root, file.full.clone());
                let space = self.space;
                let weak = Rc::downgrade(self);
                glib::spawn_future_local(async move {
                    let _hold = hold;
                    let worker_cancel = cancel.clone();
                    let result =
                        gio::spawn_blocking(move || preview::load(space, &file, &worker_cancel))
                            .await;
                    let Some(pane) = weak
                        .upgrade()
                        .filter(|pane| cancel.check().is_ok() && pane.owner().is_some())
                    else {
                        return;
                    };
                    pane.loading_preview.take();
                    match result {
                        Ok(Ok(loaded)) => pane.local.show(loaded),
                        Ok(Err(error)) => pane.local.show_error(&error),
                        Err(_) => pane.local.show_error("无法读取本地预览。"),
                    }
                });
            }
            sources::Target::Sftp { root, target } => {
                self.preview_stack.set_visible_child_name("sftp");
                self.remote.preview_result(root, target, remember, None);
            }
        }
    }

    fn locate(&self, index: usize) {
        let Some(view) = self.owner() else { return };
        let Some(item) = self.hits.borrow().get(index).cloned() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window.close();
        match item.target {
            sources::Target::Local { file, .. } => view.locate_unified_local(self.space, *file),
            sources::Target::Sftp { root, target } => {
                view.unified_sources.reveal_remote(&view, root, target)
            }
        }
    }

    fn system_open(&self, index: usize) {
        let Some(view) = self.owner() else { return };
        let Some(item) = self.hits.borrow().get(index).cloned() else {
            return;
        };
        match item.target {
            sources::Target::Local { file, .. } => {
                super::source_browser::tools::system_open_file(&view, self.space, *file);
            }
            sources::Target::Sftp { root, target } => {
                if !self.remote.open_selected_file(root, target) {
                    self.summary
                        .set_text("远程文件正在核对，请在预览载入后打开。");
                }
            }
        }
    }
}

fn history_row(item: &sources::Hit) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
    body.set_margin_start(8);
    body.set_margin_end(8);
    body.set_margin_top(7);
    body.set_margin_bottom(7);
    let title = caption("jwm-knowledge-history-name");
    title.remove_css_class("dim-label");
    title.add_css_class("jwm-knowledge-row-title");
    title.set_text(&item.name);
    body.append(&title);
    let detail = caption("jwm-knowledge-history-detail");
    let git = if item.git_tracked {
        " · Git 已跟踪"
    } else {
        ""
    };
    let date = item
        .modified
        .and_then(|date| date.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|date| glib::DateTime::from_unix_local(date.as_secs().try_into().ok()?).ok())
        .and_then(|date| date.format("%Y-%m-%d %H:%M").ok())
        .map_or_else(String::new, |date| format!(" · {date}"));
    detail.set_text(&format!(
        "{}\n{} · {}{git}{date}",
        item.source.label(),
        item.relative,
        item.kind.label()
    ));
    detail.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    detail.set_lines(2);
    detail.set_tooltip_text(Some(&item.target.key()));
    body.append(&detail);
    row.set_child(Some(&body));
    row
}

fn caption(name: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build();
    label.set_widget_name(name);
    label.add_css_class("dim-label");
    label
}

fn control(label: &str, name: &str) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.set_widget_name(&format!("jwm-knowledge-history-{name}"));
    button
}

#[cfg(test)]
mod tests;
