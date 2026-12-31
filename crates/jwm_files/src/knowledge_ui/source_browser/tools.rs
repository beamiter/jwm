//! Actions on the source files shown in Knowledge.

use super::{catalog::SourceFile, preview};
mod basket;
mod difference;
mod media_compare;
use crate::knowledge_ui::{View, display_path};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::store::{AssetLabel, SourceMark, SpaceId};
pub(in crate::knowledge_ui) use media_compare::Controls as MediaCompareControls;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
};

const COMPARISON_CHOICES: usize = 200;

pub(super) struct Pane {
    toolbar: gtk::Box,
    previous: gtk::Button,
    next: gtk::Button,
    compare: gtk::Button,
    pin: gtk::Button,
    fullscreen: gtk::Button,
    close: gtk::Button,
    menu: gtk::Popover,
    copy_path: gtk::Button,
    copy_link: gtk::Button,
    reveal: gtk::Button,
    system_open: gtk::Button,
    new_preview: gtk::Button,
    export: gtk::Button,
    basket: basket::Basket,
    windows: RefCell<Vec<Weak<Session>>>,
}

impl Pane {
    pub(super) fn new() -> Self {
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        toolbar.set_widget_name("jwm-knowledge-source-tools");
        let previous = icon("go-previous-symbolic", "上一份资料");
        let next = icon("go-next-symbolic", "下一份资料");
        let compare = gtk::Button::with_label("对比");
        compare.set_widget_name("jwm-knowledge-source-compare");
        let pin = icon("list-add-symbolic", "加入或移出对比篮");
        pin.set_widget_name("jwm-knowledge-source-compare-pin");
        let fullscreen = icon("view-fullscreen-symbolic", "全屏预览");
        let close = icon("window-close-symbolic", "关闭预览");
        close.set_widget_name("jwm-knowledge-source-close-preview");
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .build();
        crate::browser_chrome::accessible_text(&more, "资料操作", None);
        let menu = gtk::Popover::new();
        let actions = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let copy_path = gtk::Button::with_label("复制文件路径");
        let copy_link = gtk::Button::with_label("复制 Markdown 引用");
        let reveal = gtk::Button::with_label("在 Files 中定位");
        let system_open = gtk::Button::with_label("用系统应用打开");
        system_open.set_widget_name("jwm-knowledge-source-system-open");
        let new_preview = gtk::Button::with_label("在新窗口预览");
        new_preview.set_widget_name("jwm-knowledge-source-new-preview");
        let export = gtk::Button::with_label("导出当前资料清单…");
        export.set_widget_name("jwm-knowledge-source-export");
        for button in [
            &copy_path,
            &copy_link,
            &reveal,
            &system_open,
            &new_preview,
            &export,
        ] {
            actions.append(button);
        }
        menu.set_child(Some(&actions));
        more.set_popover(Some(&menu));
        for widget in [
            previous.upcast_ref::<gtk::Widget>(),
            next.upcast_ref(),
            compare.upcast_ref(),
            pin.upcast_ref(),
            fullscreen.upcast_ref(),
            more.upcast_ref(),
            close.upcast_ref(),
        ] {
            toolbar.append(widget);
        }
        toolbar.set_visible(false);
        Self {
            toolbar,
            previous,
            next,
            compare,
            pin,
            fullscreen,
            close,
            menu,
            copy_path,
            copy_link,
            reveal,
            system_open,
            new_preview,
            export,
            basket: basket::Basket::new(),
            windows: RefCell::default(),
        }
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.toolbar
    }

    pub(super) fn basket_widget(&self) -> &gtk::Box {
        self.basket.widget()
    }

    pub(super) fn basket_set_space(&self, space: Option<SpaceId>) {
        self.basket.set_space(space);
    }

    pub(super) fn basket_update_identity(
        &self,
        path: &Path,
        identity: jwm_file_core::FileIdentity,
    ) {
        self.basket.update_identity(path, identity);
    }

    pub(super) fn set_active(&self, active: bool) {
        self.toolbar.set_visible(active);
    }

    pub(super) fn set_results_ready(&self, ready: bool) {
        for button in [&self.previous, &self.next, &self.compare, &self.export] {
            button.set_sensitive(ready);
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        self.basket.connect(view);
        for (button, forward) in [(&self.previous, false), (&self.next, true)] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.step_source_preview(forward);
                }
            });
        }
        for (button, action) in [
            (&self.compare, compare as fn(&Rc<View>)),
            (&self.pin, pin),
            (&self.fullscreen, fullscreen),
            (&self.close, dismiss),
            (&self.copy_path, copy_path),
            (&self.copy_link, copy_link),
            (&self.reveal, reveal),
            (&self.system_open, system_open),
            (&self.new_preview, new_preview),
            (&self.export, export),
        ] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.source_browser.tools.menu.popdown();
                    action(&view);
                }
            });
        }
        let controller = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(view);
        controller.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(view) = weak
                    .upgrade()
                    .filter(|view| view.source_browser.showing_preview())
            {
                view.dismiss_source_preview();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        view.source_browser.reader.add_controller(controller);
    }

    pub(super) fn media_paths(&self) -> Vec<PathBuf> {
        self.windows
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .flat_map(|session| {
                session
                    .slots
                    .iter()
                    .filter_map(|slot| slot.preview.media_path())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub(super) fn release_media(&self, under: &dyn Fn(&Path) -> bool) {
        for session in self.windows.borrow().iter().filter_map(Weak::upgrade) {
            for slot in &session.slots {
                if slot.preview.media_path().as_deref().is_some_and(under) {
                    slot.preview.show_error(crate::device_release::PREPARING);
                }
            }
        }
    }
}

fn pin(view: &Rc<View>) {
    if let (Some(space), Some(file)) = (
        view.current().and_then(|state| state.space),
        view.source_browser.selected_file(),
    ) {
        view.source_browser.tools.basket.toggle(space, file);
    }
}

fn dismiss(view: &Rc<View>) {
    view.dismiss_source_preview();
}

fn icon(name: &str, label: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(name);
    button.set_tooltip_text(Some(label));
    crate::browser_chrome::accessible_text(&button, label, None);
    button
}

fn copy_path(view: &Rc<View>) {
    if let Some(file) = view.source_browser.selected_file() {
        view.reader.clipboard().set_text(&display_path(&file.full));
        view.status.set_text("已复制文件路径。");
    }
}

fn copy_link(view: &Rc<View>) {
    if let Some(file) = view.source_browser.selected_file() {
        view.reader.clipboard().set_text(&reference(&file));
        view.status.set_text("已复制 Markdown 引用。");
    }
}

fn reference(file: &SourceFile) -> String {
    let name = display_path(Path::new(
        file.relative
            .file_name()
            .unwrap_or(file.relative.as_os_str()),
    ));
    let name = name
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]");
    let uri = gio::File::for_path(&file.full).uri();
    format!("[{name}](<{uri}>)")
}

fn reveal(view: &Rc<View>) {
    let (Some(file), Ok(program)) = (view.source_browser.selected_file(), std::env::current_exe())
    else {
        return;
    };
    let command = [
        program.as_os_str(),
        "--reveal".as_ref(),
        file.full.as_os_str(),
    ];
    match gio::Subprocess::newv(&command, gio::SubprocessFlags::NONE) {
        Ok(process) => process.wait_async(gio::Cancellable::NONE, |_| {}),
        Err(error) => view.status.set_text(&format!("无法定位文件：{error}")),
    }
}

fn new_preview(view: &Rc<View>) {
    if let (Some(space), Some(file)) = (
        view.current().and_then(|state| state.space),
        view.source_browser.selected_file(),
    ) {
        preview_file(view, space, file);
    }
}

fn system_open(view: &Rc<View>) {
    let (Some(space), Some(file)) = (
        view.current().and_then(|state| state.space),
        view.source_browser.selected_file(),
    ) else {
        return;
    };
    system_open_file(view, space, file);
}

pub(in crate::knowledge_ui) fn system_open_file(view: &Rc<View>, space: SpaceId, file: SourceFile) {
    let hold = match crate::device_release::hold_transfer(&[&file.full]) {
        Ok(hold) => hold,
        Err(error) => {
            view.status.set_text(error);
            return;
        }
    };
    let uri = gio::File::for_path(&file.full).uri();
    let weak = Rc::downgrade(view);
    glib::spawn_future_local(async move {
        let _hold = hold;
        let verify = file.clone();
        let checked = gio::spawn_blocking(move || preview::verify_original(space, &verify)).await;
        let Some(view) = weak
            .upgrade()
            .filter(|view| view.current().and_then(|state| state.space) == Some(space))
        else {
            return;
        };
        match checked {
            Ok(Ok(())) => match gio::AppInfo::launch_default_for_uri_future(
                &uri,
                None::<&gio::AppLaunchContext>,
            )
            .await
            {
                Ok(()) => {
                    remember(&view, space, &file);
                    view.status.set_text("已用系统应用打开原文件。");
                }
                Err(error) => view.status.set_text(&format!("无法打开原文件。{error}")),
            },
            Ok(Err(error)) => view.status.set_text(&format!("无法打开原文件。{error}")),
            Err(_) => view.status.set_text("无法核对原文件。"),
        }
    });
}

fn export(view: &Rc<View>) {
    let pane = &view.source_browser;
    if pane.filter_pending() {
        return;
    }
    // The inventory and the projection belong together. Keep both until
    // cancellation or report generation, without cloning every path on GTK.
    let files = pane.files.borrow().clone();
    let rows = pane.filtered.borrow().clone();
    export_summary(view, rows.len(), move || {
        review_summary(rows.iter().map(|&index| &files[index]))
    });
}

pub(super) fn export_files(view: &Rc<View>, files: Vec<SourceFile>) {
    export_summary(view, files.len(), move || review_summary(&files));
}

fn export_summary(
    view: &Rc<View>,
    count: usize,
    summary: impl FnOnce() -> String + Send + 'static,
) {
    if count == 0 {
        view.status.set_text("当前视图没有可导出的资料。");
        return;
    }
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let dialog = gtk::FileChooserNative::builder()
        .title("导出知识库资料清单")
        .action(gtk::FileChooserAction::Save)
        .transient_for(&parent)
        .modal(true)
        .accept_label("导出")
        .cancel_label("取消")
        .build();
    dialog.set_current_name("knowledge-assets.md");
    let weak = Rc::downgrade(view);
    let tab = view.displayed.get();
    let space = view.current().and_then(|state| state.space);
    let current = move || {
        weak.upgrade().filter(|view| {
            view.displayed.get() == tab
                && view
                    .current()
                    .is_some_and(|state| state.shows_source_files() && state.space == space)
        })
    };
    crate::knowledge_ui::present_export(&dialog, move |destination| async move {
        if let Some(view) = current() {
            view.status.set_text("正在导出 Markdown 资料清单…");
        }
        let report = gio::spawn_blocking(move || summary().into_bytes()).await;
        let result = match report {
            Ok(report) => destination
                .replace_contents_future(
                    report,
                    None,
                    false,
                    gio::FileCreateFlags::REPLACE_DESTINATION,
                )
                .await
                .map(|_| ())
                .map_err(|(_, error)| format!("导出失败：{error}")),
            Err(_) => Err("无法生成资料清单。".to_owned()),
        };
        if let Some(view) = current() {
            match result {
                Ok(()) => view.status.set_text("已导出 Markdown 资料清单。"),
                Err(error) => view.status.set_text(&error),
            }
        }
    });
}

fn review_summary<'a>(files: impl IntoIterator<Item = &'a SourceFile>) -> String {
    let mut groups = BTreeMap::<&Path, Vec<&SourceFile>>::new();
    let mut count = 0;
    let mut starred = 0;
    for file in files {
        let project = super::project_path(file).unwrap_or(&file.root);
        groups.entry(project).or_default().push(file);
        count += 1;
        starred += usize::from(file.mark.starred);
    }
    let mut report = format!(
        "# 知识库复盘摘要\n\n{} 个项目 · {count} 个文件 · {starred} 个星标文件\n\n",
        groups.len()
    );
    for (project, files) in groups {
        let name = display_path(Path::new(
            project.file_name().unwrap_or(project.as_os_str()),
        ));
        let _ = writeln!(report, "## {}\n\n{} 个文件\n", md_text(&name), files.len());
        if let Some(file) = files.iter().find(|file| file.project_mark.path == project) {
            if file.project_mark.starred || file.project_mark.label != AssetLabel::None {
                let _ = writeln!(
                    report,
                    "{}\n",
                    mark_suffix(&file.project_mark).trim_start_matches(" · ")
                );
            }
            for line in file.project_mark.note.lines() {
                let _ = writeln!(report, "> {}", md_text(line));
            }
            if !file.project_mark.note.is_empty() {
                report.push('\n');
            }
        }
        for file in files {
            let _ = writeln!(
                report,
                "- {} · {}{}",
                reference(file),
                file.category.label(),
                mark_suffix(&file.mark)
            );
            for line in file.mark.note.lines() {
                let _ = writeln!(report, "  > {}", md_text(line));
            }
        }
        report.push('\n');
    }
    report
}

fn mark_suffix(mark: &SourceMark) -> String {
    let mut result = String::new();
    if mark.starred {
        result.push_str(" · 星标");
    }
    if mark.label != AssetLabel::None {
        let _ = write!(result, " · {}", mark.label.label());
    }
    result
}

fn md_text(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for ch in value.chars() {
        if "\\`*_{}[]()<>#+-.!|&".contains(ch) {
            result.push('\\');
        }
        result.push(ch);
    }
    result
}

struct Slot {
    preview: preview::Pane,
    epoch: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
    changed: RefCell<Option<Box<dyn Fn()>>>,
}

impl Slot {
    fn new() -> Rc<Self> {
        let preview = preview::Pane::new();
        preview.widget().set_margin_top(8);
        preview.widget().set_margin_bottom(8);
        preview.widget().set_margin_start(10);
        preview.widget().set_margin_end(10);
        let slot = Rc::new(Self {
            preview,
            epoch: Cell::default(),
            cancel: RefCell::default(),
            changed: RefCell::default(),
        });
        let weak = Rc::downgrade(&slot);
        slot.preview.connect_media_replaced(move || {
            if let Some(slot) = weak.upgrade() {
                slot.notify_changed();
            }
        });
        slot
    }

    fn cancel(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    fn open(self: &Rc<Self>, space: SpaceId, file: SourceFile) {
        self.open_mode(space, file, false);
    }

    fn open_mode(self: &Rc<Self>, space: SpaceId, file: SourceFile, edit: bool) {
        self.cancel();
        self.preview.show_loading(&file.full);
        self.notify_changed();
        let hold = match crate::device_release::hold_transfer(&[&file.full]) {
            Ok(hold) => hold,
            Err(error) => {
                self.preview.show_error(error);
                return;
            }
        };
        let cancel = Cancellation::default();
        self.cancel.replace(Some(cancel.clone()));
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result = gio::spawn_blocking(move || preview::load(space, &file, &cancel)).await;
            let Some(slot) = weak.upgrade().filter(|slot| slot.epoch.get() == epoch) else {
                return;
            };
            slot.cancel.take();
            match result {
                Ok(Ok(loaded)) => {
                    slot.preview.show(loaded);
                    if edit {
                        slot.preview.begin_live_edit();
                    }
                }
                Ok(Err(error)) => slot.preview.show_error(&error),
                Err(_) => slot.preview.show_error("无法读取资料预览。"),
            }
            slot.notify_changed();
        });
    }

    fn notify_changed(&self) {
        if let Some(callback) = self.changed.borrow().as_ref() {
            callback();
        }
    }
}

struct Session {
    slots: Vec<Rc<Slot>>,
}

fn window(view: &Rc<View>, title: &str, slots: Vec<Rc<Slot>>) -> Option<gtk::Window> {
    let parent = view.reader.root().and_downcast::<gtk::Window>()?;
    let window = gtk::Window::builder()
        .title(title)
        .modal(true)
        .default_width(1100)
        .default_height(720)
        .build();
    jwm_content_ui::forms::bind_transient_window(&window, &parent);
    crate::browser_chrome::style(&window);
    let keys = gtk::EventControllerKey::new();
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape
            && let Some(window) = weak.upgrade()
        {
            window.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);
    for slot in &slots {
        let weak = Rc::downgrade(view);
        slot.preview
            .connect_source_saved(move |space, path, identity| {
                if let Some(view) = weak.upgrade() {
                    view.apply_source_replacement(space, &path, identity);
                }
            });
    }
    let session = Rc::new(Session { slots });
    let mut windows = view.source_browser.tools.windows.borrow_mut();
    windows.retain(|window| window.strong_count() > 0);
    windows.push(Rc::downgrade(&session));
    // Retaining a closed GtkWindow must not keep work or media alive.
    window.connect_unrealize(move |_| {
        for slot in &session.slots {
            slot.cancel();
            slot.preview.clear();
        }
    });
    view.source_browser.preview.pause_media();
    Some(window)
}

fn fullscreen(view: &Rc<View>) {
    let (Some(space), Some(file)) = (
        view.current().and_then(|state| state.space),
        view.source_browser.selected_file(),
    ) else {
        return;
    };
    show_single(view, space, file, true, false);
}

pub(super) fn preview_file(view: &Rc<View>, space: SpaceId, file: SourceFile) {
    show_single(view, space, file, false, false);
}

impl View {
    pub(in crate::knowledge_ui) fn open_created_canvas(
        self: &Rc<Self>,
        space: SpaceId,
        file: SourceFile,
    ) {
        show_single(self, space, file, false, true);
    }
}

fn show_single(view: &Rc<View>, space: SpaceId, file: SourceFile, fullscreen: bool, edit: bool) {
    let slot = Slot::new();
    let title = if fullscreen {
        "全屏资料预览"
    } else {
        "资料预览"
    };
    let Some(window) = window(view, title, vec![slot.clone()]) else {
        return;
    };
    remember(view, space, &file);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let close = gtk::Button::with_label(if fullscreen {
        "退出全屏"
    } else {
        "返回资料列表"
    });
    close.set_halign(gtk::Align::End);
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    body.append(&close);
    body.append(slot.preview.widget());
    window.set_child(Some(&body));
    if fullscreen {
        window.fullscreen();
    }
    window.present();
    slot.open_mode(space, file, edit);
}

fn compare(view: &Rc<View>) {
    if view.source_browser.filter_pending() {
        return;
    }
    let Some(first) = view.source_browser.selected_file() else {
        return;
    };
    // Choose the best partner from the entire result set, but only clone
    // the bounded set of rows the comparison window can actually show.
    let files = {
        let inventory = view.source_browser.files.borrow();
        let filtered = view.source_browser.filtered.borrow();
        let others = filtered
            .iter()
            .map(|&index| &inventory[index])
            .filter(|file| file.full != first.full);
        let Some(second) = others
            .clone()
            .find(|file| file.category == first.category)
            .or_else(|| others.clone().next())
        else {
            view.status.set_text("至少需要两份资料才能对比。");
            return;
        };
        [&first, second]
            .into_iter()
            .chain(others.filter(|file| file.full != second.full))
            .take(COMPARISON_CHOICES)
            .cloned()
            .collect()
    };
    open_comparison(view, files);
}

pub(super) fn compare_files(view: &Rc<View>, files: &[SourceFile]) {
    if files.len() >= 2 {
        open_comparison(
            view,
            files.iter().take(COMPARISON_CHOICES).cloned().collect(),
        );
    }
}

fn open_comparison(view: &Rc<View>, mut files: Vec<SourceFile>) {
    let Some(space) = view.current().and_then(|state| state.space) else {
        return;
    };
    files.truncate(COMPARISON_CHOICES);
    let files = Rc::new(files);
    let left = Slot::new();
    let right = Slot::new();
    let Some(window) = window(view, "同屏对比", vec![left.clone(), right.clone()]) else {
        return;
    };
    for file in files.iter().take(2) {
        remember(view, space, file);
    }
    let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    toolbar.set_margin_start(8);
    toolbar.set_margin_end(8);
    toolbar.set_margin_top(8);
    let left_choice = compare_choice(view, &files, &left, space, 0, "左侧资料");
    let right_choice = compare_choice(view, &files, &right, space, 1, "右侧资料");
    toolbar.append(&left_choice);
    toolbar.append(&right_choice);
    let swap = icon("object-flip-horizontal-symbolic", "交换左右资料");
    swap.connect_clicked({
        let (left, right) = (left_choice.clone(), right_choice.clone());
        move |_| {
            let old = left.selected();
            left.set_selected(right.selected());
            right.set_selected(old);
        }
    });
    toolbar.append(&swap);
    let scroll_lock = gtk::CheckButton::with_label("同步滚动");
    scroll_lock.set_widget_name("jwm-knowledge-compare-scroll-lock");
    bind_scroll_lock(&left, &right, &scroll_lock);
    toolbar.append(&scroll_lock);
    let difference = gtk::ToggleButton::with_label("差异");
    difference.set_widget_name("jwm-knowledge-comparison-difference");
    toolbar.append(&difference);
    body.append(&toolbar);
    let media = media_compare::Controls::new(&left, &right);
    body.append(media.widget());
    let closing_media = media.clone();
    window.connect_unrealize(move |_| closing_media.close());
    let panes = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(left.preview.widget())
        .end_child(right.preview.widget())
        .position(540)
        .vexpand(true)
        .build();
    let diff = difference::Pane::new();
    let stack = gtk::Stack::builder()
        .vexpand(true)
        .hhomogeneous(false)
        .build();
    stack.add_named(&panes, Some("split"));
    stack.add_named(diff.widget(), Some("diff"));
    let render = {
        let (left_choice, right_choice, files, stack, diff, difference) = (
            left_choice.downgrade(),
            right_choice.downgrade(),
            files.clone(),
            stack.downgrade(),
            diff.clone(),
            difference.downgrade(),
        );
        Rc::new(move || {
            let (Some(left), Some(right), Some(stack), Some(toggle)) = (
                left_choice.upgrade(),
                right_choice.upgrade(),
                stack.upgrade(),
                difference.upgrade(),
            ) else {
                return;
            };
            media.set_visible(!toggle.is_active());
            if toggle.is_active() {
                stack.set_visible_child_name("diff");
                if let (Some(left), Some(right)) = (
                    files.get(left.selected() as usize),
                    files.get(right.selected() as usize),
                ) {
                    diff.show(space, left.clone(), right.clone());
                }
            } else {
                diff.cancel();
                stack.set_visible_child_name("split");
            }
        })
    };
    let render_diff = render.clone();
    difference.connect_toggled(move |_| render_diff());
    for chooser in [left_choice, right_choice] {
        let render = render.clone();
        chooser.connect_selected_notify(move |_| render());
    }
    window.connect_unrealize(move |_| diff.cancel());
    body.append(&stack);
    window.set_child(Some(&body));
    window.present();
}

fn bind_scroll_lock(left: &Slot, right: &Slot, enabled: &gtk::CheckButton) {
    let (Some(left), Some(right)) = (left.preview.text_scroll(), right.preview.text_scroll())
    else {
        return;
    };
    let syncing = Rc::new(Cell::new(false));
    for (source, target) in [(&left, &right), (&right, &left)] {
        let (weak_target, weak_enabled, syncing) =
            (target.downgrade(), enabled.downgrade(), syncing.clone());
        source.connect_value_changed(move |source| {
            if syncing.get() {
                return;
            }
            let Some(target) = weak_target.upgrade() else {
                return;
            };
            if weak_enabled
                .upgrade()
                .is_none_or(|enabled| !enabled.is_active())
            {
                return;
            }
            let source_span = source.upper() - source.page_size() - source.lower();
            let target_span = target.upper() - target.page_size() - target.lower();
            if source_span <= 0.0 || target_span <= 0.0 {
                return;
            }
            let fraction = ((source.value() - source.lower()) / source_span).clamp(0.0, 1.0);
            syncing.set(true);
            target.set_value(target.lower() + fraction * target_span);
            syncing.set(false);
        });
    }
}

fn compare_choice(
    view: &Rc<View>,
    files: &Rc<Vec<SourceFile>>,
    slot: &Rc<Slot>,
    space: SpaceId,
    position: u32,
    label: &str,
) -> gtk::DropDown {
    let labels: Vec<_> = files
        .iter()
        .map(|file| display_path(&file.relative))
        .collect();
    let raw: Vec<_> = labels.iter().map(String::as_str).collect();
    let chooser = gtk::DropDown::from_strings(&raw);
    chooser.set_hexpand(true);
    chooser.set_enable_search(true);
    crate::browser_chrome::accessible_text(&chooser, label, None);
    chooser.set_selected(position);
    slot.open(space, files[position as usize].clone());
    let files = files.clone();
    let weak = Rc::downgrade(slot);
    let view = Rc::downgrade(view);
    chooser.connect_selected_notify(move |chooser| {
        if let Some(slot) = weak.upgrade()
            && let Some(file) = files.get(chooser.selected() as usize)
        {
            slot.open(space, file.clone());
            if let Some(view) = view.upgrade() {
                remember(&view, space, file);
            }
        }
    });
    chooser
}

fn remember(view: &Rc<View>, space: SpaceId, file: &SourceFile) {
    if let Some(root) = view
        .catalog
        .borrow()
        .roots
        .iter()
        .find(|root| root.path == file.root)
    {
        view.remember_recent_local(space, root.clone(), file.full.clone(), file.identity);
    }
}

impl View {
    pub(in crate::knowledge_ui) fn compare_local_files(self: &Rc<Self>, files: &[SourceFile]) {
        compare_files(self, files);
    }
}

pub(in crate::knowledge_ui) use difference::Pane as DifferencePane;

impl View {
    pub(in crate::knowledge_ui) fn comparison_source_saved(
        self: &Rc<Self>,
        space: SpaceId,
        path: &Path,
        identity: jwm_file_core::FileIdentity,
    ) {
        self.apply_source_replacement(space, path, identity);
    }
}
