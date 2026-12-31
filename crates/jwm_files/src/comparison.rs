//! An independent local comparison view with an explicit copy destination.
//! It does not share the main view's navigation history.
use crate::selection::{self, PrimarySelectionExt};
use crate::selection_actions::{COMMANDS, Change};
use crate::{
    copy_ui::{CopyBuffer, notice, paste_into},
    navigation::{Destination, Navigation},
    row_model::{FileRowModel, RowPresentation},
    wake::Wake,
};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::{
    COPY_BATCH_LIMIT, DirectoryChange, DirectoryHandle, DirectoryOrder, FileEntry, FileKind,
    ListOptions, LocalProvider, Location, ScanId, ScanWorker,
};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

mod content_check;
mod filter;

pub(super) const FOCUS_CLASS: &str = "jwm-files-readonly-comparison";

struct State {
    scanner: ScanWorker,
    pending: Option<(ScanId, Destination)>,
    path: PathBuf,
    show_hidden: bool,
    navigation: Navigation,
    entries: Arc<Vec<FileEntry>>,
    visible: Arc<Vec<FileEntry>>,
    filter: filter::Query,
    unreadable: usize,
    parent: Option<Arc<DirectoryHandle>>,
    watched: Option<ScanId>,
    scan_epoch: u64,
    check: Rc<content_check::Check>,
}

impl State {
    fn status_text(&self) -> String {
        if self.filter.committed.trim().len() > jwm_file_core::NameQuery::MAX_BYTES {
            return format!(
                "筛选文字不能超过 {} 字节",
                jwm_file_core::NameQuery::MAX_BYTES
            );
        }
        let total = self.entries.len();
        let shown = self.visible.len();
        let filtered = !self.filter.committed.trim().is_empty();
        match (filtered, self.unreadable) {
            (false, 0) => format!("对照目录 · {total} 项"),
            (false, unreadable) => format!("对照目录 · {total} 项 · {unreadable} 项读取失败"),
            (true, 0) => format!("对照目录 · 筛选 {shown} / {total} 项"),
            (true, unreadable) => {
                format!("对照目录 · 筛选 {shown} / {total} 项 · {unreadable} 项读取失败")
            }
        }
    }

    fn request(&mut self, destination: Destination) -> bool {
        if crate::device_release::is_preparing(destination.path()) {
            return false;
        }
        self.filter.invalidate();
        self.scan_epoch = self.scan_epoch.wrapping_add(1);
        self.check.invalidate();
        let options = ListOptions {
            show_hidden: self.show_hidden,
        };
        let id = match &destination {
            Destination::Refresh { path, parent } => self.scanner.submit_refresh_ordered(
                path.clone(),
                parent.clone(),
                options,
                DirectoryOrder::default(),
            ),
            _ => self
                .scanner
                .submit(Location::Local(destination.path().to_path_buf()), options),
        };
        self.pending = Some((id, destination));
        true
    }
}

fn browse_widgets(
    initial: PathBuf,
    home: &Path,
    source: &crate::Shared,
    left_selection: &gtk::MultiSelection,
    check: &Rc<content_check::Check>,
    buffer: &CopyBuffer,
    copy_status: &gtk::Label,
) -> Result<(gtk::Box, OpenPane), std::io::Error> {
    let (wake, mut notifications) = Wake::channel();
    let scan_wake = wake.clone();
    let scanner = ScanWorker::start_notifying(LocalProvider, move || scan_wake.signal())?;
    let state = Rc::new(RefCell::new(State {
        scanner,
        pending: None,
        path: initial.clone(),
        show_hidden: false,
        navigation: Navigation::default(),
        entries: Arc::default(),
        visible: Arc::default(),
        filter: filter::Query::default(),
        unreadable: 0,
        parent: None,
        watched: None,
        scan_epoch: 0,
        check: check.clone(),
    }));
    let pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
    pane.set_hexpand(true);
    pane.set_vexpand(true);
    pane.set_width_request(260);
    pane.add_css_class(FOCUS_CLASS);
    pane.add_css_class("jwm-comparison-pane");

    let header = gtk::Box::new(gtk::Orientation::Vertical, 6);
    header.add_css_class("jwm-comparison-header");

    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let nav = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    nav.add_css_class("jwm-toolbar-group");
    let back = gtk::Button::with_label("后退");
    back.set_widget_name("jwm-files-comparison-back");
    back.set_sensitive(false);
    let forward = gtk::Button::with_label("前进");
    forward.set_widget_name("jwm-files-comparison-forward");
    forward.set_sensitive(false);
    let up = gtk::Button::with_label("上一级");
    up.set_widget_name("jwm-files-comparison-up");
    let reload = gtk::Button::with_label("刷新");
    reload.set_widget_name("jwm-files-comparison-reload");
    for button in [&back, &forward, &up, &reload] {
        nav.append(button);
    }
    toolbar.append(&nav);
    let sync_main = gtk::Button::from_icon_name("find-location-symbolic");
    sync_main.set_widget_name("jwm-files-comparison-sync");
    sync_main.set_tooltip_text(Some("同步到主栏当前目录"));
    crate::browser_chrome::accessible_text(&sync_main, "同步到主栏当前目录", None);
    toolbar.append(&sync_main);
    let swap_panes = gtk::Button::from_icon_name("object-flip-horizontal-symbolic");
    swap_panes.set_widget_name("jwm-files-comparison-swap");
    swap_panes.set_tooltip_text(Some("互换主栏与对照栏目录"));
    crate::browser_chrome::accessible_text(&swap_panes, "互换主栏与对照栏目录", None);
    toolbar.append(&swap_panes);
    let open_tab = gtk::Button::from_icon_name("tab-new-symbolic");
    open_tab.set_widget_name("jwm-files-comparison-open-tab");
    open_tab.set_tooltip_text(Some("在新标签页打开对照目录"));
    crate::browser_chrome::accessible_text(&open_tab, "在新标签页打开对照目录", None);
    toolbar.append(&open_tab);
    let hidden_toggle = gtk::ToggleButton::with_label("隐藏项");
    hidden_toggle.set_widget_name("jwm-files-comparison-hidden");
    hidden_toggle.set_tooltip_text(Some("在对照栏中显示或隐藏隐藏项"));
    toolbar.append(&hidden_toggle);
    let filter_toggle = gtk::ToggleButton::new();
    filter_toggle.set_icon_name("edit-find-symbolic");
    filter_toggle.set_widget_name("jwm-files-comparison-filter-toggle");
    filter_toggle.set_tooltip_text(Some("在对照栏按名称筛选（Ctrl+F）"));
    crate::browser_chrome::accessible_text(&filter_toggle, "在对照栏按名称筛选", Some("Ctrl+F"));
    toolbar.append(&filter_toggle);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    toolbar.append(&spacer);
    let close = gtk::Button::from_icon_name("window-close-symbolic");
    close.add_css_class("flat");
    close.set_action_name(Some("win.comparison-pane"));
    close.set_tooltip_text(Some("关闭目录对照栏（F3）"));
    crate::browser_chrome::accessible_text(&close, "关闭目录对照栏", Some("F3"));
    toolbar.append(&close);
    header.append(&toolbar);

    let path_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    path_row.add_css_class("jwm-comparison-path-box");
    let path_stack = gtk::Stack::builder()
        .hexpand(true)
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();
    let path = gtk::Label::new(None);
    path.add_css_class("jwm-comparison-path");
    path.set_xalign(0.0);
    path.set_hexpand(true);
    path.set_selectable(true);
    path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    path_stack.add_named(&path, Some("label"));
    let path_entry = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("输入本地目录路径后按 Enter 跳转")
        .build();
    path_entry.set_widget_name("jwm-files-comparison-path-entry");
    path_entry.add_css_class("jwm-comparison-path-entry");
    crate::browser_chrome::accessible_text(
        &path_entry,
        "对照栏目录路径",
        Some("Tab 补全本地目录，Enter 打开，Esc 取消。"),
    );
    path_stack.add_named(&path_entry, Some("entry"));
    path_stack.set_visible_child_name("label");
    path_row.append(&path_stack);

    let edit_path = gtk::Button::from_icon_name("document-edit-symbolic");
    edit_path.set_widget_name("jwm-files-comparison-edit-path");
    edit_path.add_css_class("flat");
    edit_path.set_tooltip_text(Some("编辑对照栏路径（Ctrl+L）"));
    crate::browser_chrome::accessible_text(&edit_path, "编辑对照栏路径", Some("Ctrl+L"));
    path_row.append(&edit_path);

    let status = gtk::Label::new(Some("对照目录"));
    status.set_widget_name("jwm-files-comparison-status");
    status.add_css_class("dim-label");
    status.set_xalign(1.0);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    path_row.append(&status);
    header.append(&path_row);

    let filter_entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .placeholder_text("按名称筛选对照目录（Esc 关闭）")
        .visible(false)
        .build();
    filter_entry.set_widget_name("jwm-files-comparison-filter");
    filter_entry.add_css_class("jwm-comparison-filter");
    crate::browser_chrome::accessible_text(
        &filter_entry,
        "按名称筛选对照目录",
        Some("Enter 聚焦匹配项，Esc 关闭筛选。"),
    );
    header.append(&filter_entry);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.add_css_class("jwm-comparison-actions");
    let paste = gtk::Button::with_label("粘贴副本到此");
    paste.set_tooltip_text(Some(
        "先在主栏复制一个普通文件，再粘贴到此目录；不覆盖同名文件",
    ));
    paste.set_sensitive(false);
    paste.set_hexpand(true);
    actions.append(&paste);
    paste.connect_clicked({
        let (state, source, buffer, copy_status) = (
            state.clone(),
            source.clone(),
            buffer.clone(),
            copy_status.clone(),
        );
        move |button| {
            let clipboard = gtk::prelude::WidgetExt::display(button).clipboard();
            if !crate::system_transfer::owns(&clipboard) {
                notice(&copy_status, "请在主文件列表粘贴其他应用的文件。");
                return;
            }
            let committed = {
                let state = state.borrow();
                state
                    .parent
                    .clone()
                    .filter(|_| state.pending.is_none())
                    .map(|parent| (parent, state.path.clone()))
            };
            if let Some((parent, path)) = committed {
                paste_into(&source, &buffer, &copy_status, parent, path);
            }
        }
    });

    let model = FileRowModel::new();
    let selection = gtk::MultiSelection::new(Some(model.clone()));
    let compare = gtk::Button::with_label("比较文件内容");
    compare.set_tooltip_text(Some("只读比较两栏所选的普通文件，不修改文件"));
    compare.set_hexpand(true);
    actions.append(&compare);

    let copy_from_main = gtk::Button::with_label("从主栏复制");
    copy_from_main.set_widget_name("jwm-files-comparison-copy-from-main");
    copy_from_main.set_tooltip_text(Some(
        "将主栏选中的一个或多个项目直接复制到对照栏当前目录；不覆盖同名文件",
    ));
    copy_from_main.set_sensitive(false);
    copy_from_main.connect_clicked({
        let (state, source, left_selection, copy_status) = (
            state.clone(),
            source.clone(),
            left_selection.clone(),
            copy_status.clone(),
        );
        move |_| {
            let selected = left_selection.selection();
            let count = selected.size();
            if count == 0 {
                notice(&copy_status, "请先在主栏选择要复制的项目。");
                return;
            }
            if count > COPY_BATCH_LIMIT as u64 {
                notice(
                    &copy_status,
                    &format!("每次最多复制 {COPY_BATCH_LIMIT} 个项目。"),
                );
                return;
            }
            let items: Option<Vec<(crate::copy_ui::StashedCopy, FileKind)>> = {
                let browser = source.borrow();
                if browser.pending.is_some() || browser.dialog_open {
                    return;
                }
                let Some(parent) = browser.parent.clone() else {
                    return;
                };
                selection::positions(&selected)
                    .map(|pos| {
                        let entry = browser.entries.get(pos as usize)?;
                        if entry.kind == FileKind::Other {
                            return None;
                        }
                        Some((
                            crate::copy_ui::StashedCopy {
                                parent: parent.clone(),
                                path: browser.path().clone(),
                                name: entry.name.clone(),
                                identity: entry.identity?,
                            },
                            entry.kind,
                        ))
                    })
                    .collect()
            };
            let Some(items) = items else {
                notice(&copy_status, "主栏选区包含无法核对或不支持的项目。");
                return;
            };
            let target = {
                let st = state.borrow();
                st.parent
                    .clone()
                    .filter(|_| st.pending.is_none())
                    .map(|parent| (parent, st.path.clone()))
            };
            let Some((target_parent, target_path)) = target else {
                notice(&copy_status, "请等待对照目录加载完成。");
                return;
            };
            dispatch_between_panes(&source, &copy_status, target_parent, target_path, items);
        }
    });
    actions.append(&copy_from_main);

    let copy_to_main = gtk::Button::with_label("复制到主栏");
    copy_to_main.set_widget_name("jwm-files-comparison-copy-to-main");
    copy_to_main.set_tooltip_text(Some(
        "将对照栏选中的一个或多个项目复制到主栏当前目录；不覆盖同名文件",
    ));
    copy_to_main.set_sensitive(false);
    copy_to_main.connect_clicked({
        let (state, source, selection, copy_status) = (
            state.clone(),
            source.clone(),
            selection.clone(),
            copy_status.clone(),
        );
        move |_| {
            let selected = selection.selection();
            let count = selected.size();
            if count == 0 {
                return;
            }
            if count > COPY_BATCH_LIMIT as u64 {
                notice(
                    &copy_status,
                    &format!("每次最多复制 {COPY_BATCH_LIMIT} 个项目。"),
                );
                return;
            }
            let items: Option<Vec<(crate::copy_ui::StashedCopy, FileKind)>> = {
                let st = state.borrow();
                let Some(parent) = st.parent.clone().filter(|_| st.pending.is_none()) else {
                    return;
                };
                selection::positions(&selected)
                    .map(|pos| {
                        let entry = st.visible.get(pos as usize)?;
                        if entry.kind == FileKind::Other {
                            return None;
                        }
                        Some((
                            crate::copy_ui::StashedCopy {
                                parent: parent.clone(),
                                path: st.path.clone(),
                                name: entry.name.clone(),
                                identity: entry.identity?,
                            },
                            entry.kind,
                        ))
                    })
                    .collect()
            };
            let Some(items) = items else {
                notice(&copy_status, "对照栏选区包含无法核对或不支持的项目。");
                return;
            };
            let main_dest = {
                let browser = source.borrow();
                browser
                    .parent
                    .clone()
                    .filter(|_| browser.pending.is_none())
                    .map(|parent| (parent, browser.path().clone()))
            };
            let Some((main_parent, main_path)) = main_dest else {
                notice(&copy_status, "请等待主栏目录加载完成。");
                return;
            };
            dispatch_between_panes(&source, &copy_status, main_parent, main_path, items);
        }
    });
    actions.append(&copy_to_main);
    header.append(&actions);

    let result = gtk::Label::new(Some(content_check::HINT));
    result.set_widget_name("jwm-files-content-comparison");
    result.add_css_class("jwm-comparison-result");
    result.set_xalign(0.0);
    result.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    result.set_lines(2);
    result.set_max_width_chars(44);
    result.set_selectable(true);
    header.append(&result);
    pane.append(&header);
    check.attach(&result);
    let right_epoch = Rc::new(Cell::new(0u64));
    let sync_copy_from_main = Rc::new({
        let (copy_from_main, state, left_selection) = (
            copy_from_main.downgrade(),
            Rc::downgrade(&state),
            left_selection.downgrade(),
        );
        move || {
            let (Some(btn), Some(state), Some(left_sel)) = (
                copy_from_main.upgrade(),
                state.upgrade(),
                left_selection.upgrade(),
            ) else {
                return;
            };
            let ready = {
                let Ok(st) = state.try_borrow() else {
                    return;
                };
                st.parent.is_some() && st.pending.is_none()
            };
            let count = left_sel.selection().size();
            let can = ready && count > 0 && count <= COPY_BATCH_LIMIT as u64;
            btn.set_sensitive(can);
            btn.set_label(&if count > 1 && can {
                format!("从主栏复制（{count}）")
            } else {
                "从主栏复制".into()
            });
        }
    });
    left_selection.connect_selected_notify({
        let sync = sync_copy_from_main.clone();
        move |_| sync()
    });
    selection.connect_selection_changed({
        let (epoch, check, state, copy_to_main) = (
            right_epoch.clone(),
            check.clone(),
            state.clone(),
            copy_to_main.clone(),
        );
        move |sel, _, _| {
            epoch.set(epoch.get().wrapping_add(1));
            check.invalidate();
            let selected = sel.selection();
            let count = selected.size();
            let can_copy = count > 0 && count <= COPY_BATCH_LIMIT as u64 && {
                let st = state.borrow();
                st.parent.is_some()
                    && st.pending.is_none()
                    && selection::positions(&selected).all(|pos| {
                        st.visible
                            .get(pos as usize)
                            .is_some_and(|e| e.kind != FileKind::Other && e.identity.is_some())
                    })
            };
            copy_to_main.set_sensitive(can_copy);
            copy_to_main.set_label(&if count > 1 && can_copy {
                format!("复制到主栏（{count}）")
            } else {
                "复制到主栏".into()
            });
        }
    });
    compare.connect_clicked({
        let (result, check) = (result.clone(), check.clone());
        let (left, right) = (left_selection.downgrade(), selection.downgrade());
        let (source, target) = (Rc::downgrade(source), Rc::downgrade(&state));
        move |button| {
            let (left, right) = (left.clone(), right.clone());
            let (source, target) = (source.clone(), target.clone());
            let (right_epoch, compare_check) = (right_epoch.clone(), Rc::downgrade(&check));
            check.start(button, &result, move || {
                let left = left.upgrade()?;
                let right = right.upgrade()?;
                let source = source.upgrade()?;
                let target = target.upgrade()?;
                let check = compare_check.upgrade()?;
                let source = source.borrow();
                let target = target.borrow();
                if source.pending.is_some() || target.pending.is_some() {
                    return None;
                }
                let left_model = left.model().and_downcast::<FileRowModel>()?;
                let right_model = right.model().and_downcast::<FileRowModel>()?;
                if !left_model.represents(&source.entries)
                    || !right_model.represents(&target.visible)
                {
                    return None;
                }
                Some(content_check::Pair {
                    left: content_check::Snapshot::selected(
                        source.parent.as_ref()?,
                        &source.entries,
                        source.path(),
                        left.selected(),
                        (
                            source.comparison_scan_epoch,
                            check.left_selection_epoch.get(),
                        ),
                    )?,
                    right: content_check::Snapshot::selected(
                        target.parent.as_ref()?,
                        &target.visible,
                        &target.path,
                        right.selected(),
                        (target.scan_epoch, right_epoch.get()),
                    )?,
                })
            });
        }
    });
    let row_targets = Rc::new(crate::drop_copy_ui::FolderRowTargets::default());
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup({
        let row_targets = row_targets.clone();
        move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("jwm-file-row");
            let icon = gtk::Image::new();
            icon.set_pixel_size(18);
            icon.set_margin_start(10);
            icon.set_can_target(false);
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_margin_end(8);
            label.set_margin_top(4);
            label.set_margin_bottom(4);
            row.append(&icon);
            row.append(&label);
            row_targets.setup(item, &row);
            item.set_child(Some(&row));
        }
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let (Some(row), Some(container)) = (
            item.item().and_downcast::<glib::BoxedAnyObject>(),
            item.child().and_downcast::<gtk::Box>(),
        ) {
            let shown = row.borrow::<RowPresentation>();
            if shown.hidden {
                container.add_css_class("jwm-entry-hidden");
            } else {
                container.remove_css_class("jwm-entry-hidden");
            }
            if shown.kind == FileKind::Symlink {
                container.add_css_class("jwm-entry-symlink");
            } else {
                container.remove_css_class("jwm-entry-symlink");
            }
            if let Some(icon) = container.first_child().and_downcast::<gtk::Image>() {
                shown.icon.apply(&icon);
                if let Some(label) = icon.next_sibling().and_downcast::<gtk::Label>() {
                    label.set_text(shown.list_label());
                    label.set_tooltip_text(Some(&shown.name));
                }
            }
        }
    });
    factory.connect_unbind({
        let row_targets = row_targets.clone();
        move |_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                row_targets.unbind(item);
            }
        }
    });
    factory.connect_teardown({
        let row_targets = row_targets.clone();
        move |_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                row_targets.teardown(item);
            }
        }
    });
    let listing = gtk::ListView::new(Some(selection.clone()), Some(factory));
    listing.set_widget_name("jwm-files-comparison-list");
    listing.set_enable_rubberband(true);
    {
        let state_drag = state.clone();
        crate::drop_copy_ui::install_pane_drag_source(
            &listing,
            &model,
            row_targets.clone(),
            move || {
                let st = state_drag.try_borrow().ok()?;
                if st.pending.is_some() {
                    return None;
                }
                Some(crate::drop_copy_ui::PaneSnapshot {
                    parent: st.parent.clone()?,
                    path: st.path.clone(),
                    rows: st.visible.clone(),
                })
            },
        );
    }
    if crate::drop_copy_ui::available() {
        let state_drop = state.clone();
        crate::drop_copy_ui::install_dynamic_directory_drop(
            &listing,
            move || {
                let state = state_drop.try_borrow().ok()?;
                if state.pending.is_some() {
                    return None;
                }
                Some((state.parent.clone()?, state.path.clone()))
            },
            source,
            copy_status,
        );
    }
    {
        let middle = gtk::GestureClick::new();
        middle.set_button(gtk::gdk::BUTTON_MIDDLE);
        middle.set_propagation_phase(gtk::PropagationPhase::Capture);
        let state_mid = state.clone();
        let model = model.clone();
        let row_targets = row_targets.clone();
        let listing_weak = listing.downgrade();
        middle.connect_pressed(move |gesture, _, x, y| {
            let Some(list_widget) = listing_weak.upgrade() else {
                return;
            };
            let Some(item) = row_targets.at(list_widget.upcast_ref(), x, y) else {
                return;
            };
            let folder_path = {
                let Ok(state) = state_mid.try_borrow() else {
                    return;
                };
                if state.pending.is_some()
                    || state.parent.is_none()
                    || !model.represents(&state.visible)
                    || item
                        .item()
                        .is_none_or(|object| Some(object) != model.item(item.position()))
                {
                    return;
                }
                state
                    .visible
                    .get(item.position() as usize)
                    .and_then(|entry| {
                        let Location::Local(path) = &entry.location;
                        (entry.kind == FileKind::Directory).then(|| path.clone())
                    })
            };
            if let Some(path) = folder_path {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                let bytes = path.as_os_str().as_encoded_bytes().to_vec();
                let _ = WidgetExt::activate_action(
                    &list_widget,
                    "win.open-path-in-tab",
                    Some(&bytes.to_variant()),
                );
            }
        });
        listing.add_controller(middle);
    }
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&listing)
        .build();
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&scroll));
    crate::type_ahead::install(
        &overlay,
        &[(listing.upcast_ref(), &row_targets)],
        &selection,
        &model,
        "jwm-files-comparison-type-ahead",
    );
    pane.append(&overlay);

    let filter = filter::Filter::install(
        &state,
        &filter_entry,
        &listing,
        &status,
        &model,
        &selection,
        &row_targets,
    );
    {
        filter_toggle.connect_toggled({
            let (filter_entry, listing, filter) =
                (filter_entry.clone(), listing.downgrade(), filter.clone());
            move |toggle| {
                let active = toggle.is_active();
                filter_entry.set_visible(active);
                if active {
                    filter_entry.grab_focus();
                } else {
                    if !filter_entry.text().is_empty() {
                        filter_entry.set_text("");
                    }
                    filter.apply(false);
                    if let Some(list) = listing.upgrade() {
                        list.grab_focus();
                    }
                }
            }
        });
        let filter_keys = gtk::EventControllerKey::new();
        filter_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        filter_keys.connect_key_pressed({
            let filter_toggle = filter_toggle.downgrade();
            move |_, key, _, _| {
                if key == gtk::gdk::Key::Escape
                    && let Some(toggle) = filter_toggle.upgrade()
                {
                    toggle.set_active(false);
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            }
        });
        filter_entry.add_controller(filter_keys);

        // Mouse side buttons (8 = Back, 9 = Forward) navigate comparison pane history.
        let side_buttons = gtk::GestureClick::new();
        side_buttons.set_button(0);
        side_buttons.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (back_weak, forward_weak) = (back.downgrade(), forward.downgrade());
        side_buttons.connect_pressed(move |gesture, _, _, _| {
            let target = match gesture.current_button() {
                8 => back_weak.upgrade(),
                9 => forward_weak.upgrade(),
                _ => return,
            };
            if let Some(btn) = target {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if btn.is_sensitive() {
                    btn.emit_clicked();
                }
            }
        });
        pane.add_controller(side_buttons);

        // Helpers shared by comparison keyboard shortcuts and right-click context menu.
        let copy_selected_paths = Rc::new({
            let (state, selection, copy_status, listing_weak, model) = (
                state.clone(),
                selection.clone(),
                copy_status.clone(),
                listing.downgrade(),
                model.clone(),
            );
            move |format| {
                let Some(list_widget) = listing_weak.upgrade() else {
                    return;
                };
                let selected = selection.selection();
                let count = selected.size();
                if count == 0 && matches!(format, crate::copy_ui::PathCopyFormat::Terminal) {
                    notice(&copy_status, "请选择要复制路径的项目。");
                    return;
                }
                if count > COPY_BATCH_LIMIT as u64 {
                    notice(
                        &copy_status,
                        &format!("一次最多复制 {COPY_BATCH_LIMIT} 个路径。"),
                    );
                    return;
                }
                let paths: Vec<PathBuf> = {
                    let st = state.borrow();
                    if st.pending.is_some()
                        || (matches!(format, crate::copy_ui::PathCopyFormat::Terminal)
                            && (st.parent.is_none()
                                || !model.represents(&st.visible)
                                || selection.model().as_ref() != Some(model.upcast_ref())))
                    {
                        return;
                    }
                    if count == 0 {
                        vec![st.path.clone()]
                    } else {
                        selection::positions(&selected)
                            .filter_map(|pos| {
                                st.visible
                                    .get(pos as usize)
                                    .map(|entry| st.path.join(&entry.name))
                            })
                            .collect()
                    }
                };
                crate::copy_ui::copy_paths_in_format(&list_widget, &paths, &copy_status, format);
            }
        });
        let copy_selected_names = Rc::new({
            let (state, selection, copy_status, listing_weak) = (
                state.clone(),
                selection.clone(),
                copy_status.clone(),
                listing.downgrade(),
            );
            move || {
                let Some(list_widget) = listing_weak.upgrade() else {
                    return;
                };
                let selected = selection.selection();
                let count = selected.size();
                if count == 0 {
                    notice(&copy_status, "请选择要复制名称的项目。");
                    return;
                }
                if count > COPY_BATCH_LIMIT as u64 {
                    notice(
                        &copy_status,
                        &format!("一次最多复制 {COPY_BATCH_LIMIT} 个名称。"),
                    );
                    return;
                }
                let names: Vec<String> = {
                    let st = state.borrow();
                    if st.pending.is_some() {
                        return;
                    }
                    selection::positions(&selected)
                        .filter_map(|pos| {
                            st.visible
                                .get(pos as usize)
                                .map(|entry| jwm_file_core::display_native_name(&entry.name))
                        })
                        .collect()
                };
                if names.is_empty() {
                    return;
                }
                WidgetExt::display(&list_widget)
                    .clipboard()
                    .set_text(&names.join("\n"));
                notice(
                    &copy_status,
                    &if names.len() == 1 {
                        "已复制名称。".to_string()
                    } else {
                        format!("已复制 {} 个名称。", names.len())
                    },
                );
            }
        });
        // The comparison pane owns its selection checkpoint independently of
        // the main view. GTK signals retire it on manual edits or rebinds.
        let previous = Rc::new(RefCell::new(None::<(gtk::Bitset, gtk::Bitset)>));
        selection.connect_selection_changed({
            let previous = previous.clone();
            move |_, _, _| {
                previous.take();
            }
        });
        selection.connect_model_notify({
            let previous = previous.clone();
            move |_| {
                previous.take();
            }
        });
        model.connect_items_changed({
            let previous = previous.clone();
            move |_, _, _, _| {
                previous.take();
            }
        });
        let remember_selection = Rc::new({
            let (previous, selection, model) = (previous.clone(), selection.clone(), model.clone());
            move |before: gtk::Bitset, snapshot: &Arc<Vec<FileEntry>>| {
                let after = selection.selection().copy();
                if model.represents(snapshot) && !before.equals(&after) {
                    previous.replace(Some((before, after)));
                }
            }
        });
        let bulk_change = Rc::new({
            let (selection, model, state, remember) = (
                selection.clone(),
                model.clone(),
                state.clone(),
                remember_selection.clone(),
            );
            move |change: Change| {
                let snapshot = {
                    let st = state.borrow();
                    if st.pending.is_some()
                        || !model.represents(&st.visible)
                        || selection.model().as_ref() != Some(model.upcast_ref())
                    {
                        return;
                    }
                    st.visible.clone()
                };
                let before = selection.selection().copy();
                change.apply(&selection, selection.n_items());
                remember(before, &snapshot);
            }
        });
        let restore_selection = Rc::new({
            let (previous, selection, model, state) = (
                previous.clone(),
                selection.clone(),
                model.clone(),
                state.clone(),
            );
            move || {
                let snapshot = {
                    let st = state.borrow();
                    if st.pending.is_some()
                        || !model.represents(&st.visible)
                        || selection.model().as_ref() != Some(model.upcast_ref())
                    {
                        return;
                    }
                    st.visible.clone()
                };
                let Some((before, after)) = previous.take() else {
                    return;
                };
                if crate::selection_actions::restore_bulk_selection(&selection, &before, &after)
                    && model.represents(&snapshot)
                {
                    previous.replace(Some((after, before)));
                }
            }
        });
        let select_same_kind = Rc::new({
            let (state, selection) = (state.clone(), selection.clone());
            let remember = remember_selection.clone();
            move || {
                let anchor = selection.selected();
                if anchor == gtk::INVALID_LIST_POSITION {
                    return;
                }
                let (matched, snapshot) = {
                    let st = state.borrow();
                    if st.pending.is_some() {
                        return;
                    }
                    (
                        crate::selection_actions::same_kind_positions(&st.visible, anchor as usize),
                        st.visible.clone(),
                    )
                };
                if matched.is_empty() {
                    return;
                }
                let next = gtk::Bitset::new_empty();
                for pos in matched {
                    next.add(pos);
                }
                let mask = gtk::Bitset::new_range(0, selection.n_items());
                let before = selection.selection().copy();
                selection.set_selection(&next, &mask);
                remember(before, &snapshot);
            }
        });
        let open_selected_folders_in_tabs = Rc::new({
            let (state, selection, listing_weak) =
                (state.clone(), selection.clone(), listing.downgrade());
            move || {
                let Some(list_widget) = listing_weak.upgrade() else {
                    return;
                };
                let selected = selection.selection();
                let paths: Vec<PathBuf> = {
                    let st = state.borrow();
                    if st.pending.is_some() {
                        return;
                    }
                    selection::positions(&selected)
                        .filter_map(|pos| {
                            let entry = st.visible.get(pos as usize)?;
                            (entry.kind == FileKind::Directory).then(|| st.path.join(&entry.name))
                        })
                        .take(8)
                        .collect()
                };
                for path in paths {
                    let bytes = path.as_os_str().as_encoded_bytes().to_vec();
                    let _ = WidgetExt::activate_action(
                        &list_widget,
                        "win.open-path-in-tab",
                        Some(&bytes.to_variant()),
                    );
                }
            }
        });

        // Keyboard shortcuts when comparison listing has focus.
        let list_keys = gtk::EventControllerKey::new();
        list_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let held = crate::selection_actions::restore_key_latch(&listing, &list_keys);
        list_keys.connect_key_pressed({
            let (bulk_change, restore_selection) = (bulk_change.clone(), restore_selection.clone());
            let (back, forward, up, reload) = (
                back.downgrade(),
                forward.downgrade(),
                up.downgrade(),
                reload.downgrade(),
            );
            let (copy_paths, copy_names, same_kind, open_folders) = (
                copy_selected_paths.clone(),
                copy_selected_names.clone(),
                select_same_kind.clone(),
                open_selected_folders_in_tabs.clone(),
            );
            let filter_toggle = filter_toggle.downgrade();
            move |_, key, code, modifiers| {
                use gtk::gdk::{Key, ModifierType};
                if held.get() == Some(code) {
                    return glib::Propagation::Stop;
                }
                let mods = modifiers & gtk::accelerator_get_default_mod_mask();
                if let Some(change) = Change::shortcut(key, mods) {
                    bulk_change(change);
                    return glib::Propagation::Stop;
                }
                match (key, mods) {
                    (Key::z | Key::Z, m)
                        if m == (ModifierType::CONTROL_MASK | ModifierType::ALT_MASK) =>
                    {
                        held.set(Some(code));
                        restore_selection();
                        glib::Propagation::Stop
                    }
                    (Key::Escape, m) if m.is_empty() => {
                        if let Some(toggle) = filter_toggle.upgrade().filter(|t| t.is_active()) {
                            toggle.set_active(false);
                            return glib::Propagation::Stop;
                        }
                        glib::Propagation::Proceed
                    }
                    (Key::m | Key::M, m)
                        if m == (ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK) =>
                    {
                        same_kind();
                        glib::Propagation::Stop
                    }
                    (Key::c | Key::C, m)
                        if m == (ModifierType::CONTROL_MASK
                            | ModifierType::ALT_MASK
                            | ModifierType::SHIFT_MASK) =>
                    {
                        copy_paths(crate::copy_ui::PathCopyFormat::Terminal);
                        glib::Propagation::Stop
                    }
                    (Key::c | Key::C, m)
                        if m == (ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK) =>
                    {
                        copy_paths(crate::copy_ui::PathCopyFormat::Plain);
                        glib::Propagation::Stop
                    }
                    (Key::c | Key::C, m)
                        if m == (ModifierType::CONTROL_MASK | ModifierType::ALT_MASK) =>
                    {
                        copy_names();
                        glib::Propagation::Stop
                    }
                    (Key::r | Key::R, ModifierType::CONTROL_MASK) => {
                        if let Some(btn) = reload.upgrade() {
                            btn.emit_clicked();
                        }
                        glib::Propagation::Stop
                    }
                    (Key::Return | Key::KP_Enter, ModifierType::CONTROL_MASK) => {
                        open_folders();
                        glib::Propagation::Stop
                    }
                    (Key::Left, ModifierType::ALT_MASK) => {
                        if let Some(btn) = back.upgrade()
                            && btn.is_sensitive()
                        {
                            btn.emit_clicked();
                        }
                        glib::Propagation::Stop
                    }
                    (Key::Right, ModifierType::ALT_MASK) => {
                        if let Some(btn) = forward.upgrade()
                            && btn.is_sensitive()
                        {
                            btn.emit_clicked();
                        }
                        glib::Propagation::Stop
                    }
                    (Key::Up, ModifierType::ALT_MASK) => {
                        if let Some(btn) = up.upgrade() {
                            btn.emit_clicked();
                        }
                        glib::Propagation::Stop
                    }
                    (Key::BackSpace, m) if m.is_empty() => {
                        if let Some(btn) = up.upgrade() {
                            btn.emit_clicked();
                        }
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            }
        });
        listing.add_controller(list_keys);

        // Right-click context menu on comparison list rows and empty canvas.
        let active_menu: Rc<RefCell<Option<gtk::PopoverMenu>>> = Rc::new(RefCell::new(None));
        listing.connect_destroy({
            let active_menu = active_menu.clone();
            move |_| {
                if let Some(popover) = active_menu.borrow_mut().take() {
                    popover.unparent();
                }
            }
        });
        let right_click = gtk::GestureClick::new();
        right_click.set_button(gtk::gdk::BUTTON_SECONDARY);
        right_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        right_click.connect_pressed({
            let (bulk_change, restore_selection, previous) = (
                bulk_change.clone(),
                restore_selection.clone(),
                previous.clone(),
            );
            let (state, selection, row_targets, listing_weak, copy_status, active_menu) = (
                state.clone(),
                selection.clone(),
                row_targets.clone(),
                listing.downgrade(),
                copy_status.clone(),
                active_menu,
            );
            let (copy_to_main, compare, reload, sync_main, open_tab, filter_toggle) = (
                copy_to_main.downgrade(),
                compare.downgrade(),
                reload.downgrade(),
                sync_main.downgrade(),
                open_tab.downgrade(),
                filter_toggle.downgrade(),
            );
            let (copy_paths, copy_names, same_kind, open_folders) = (
                copy_selected_paths.clone(),
                copy_selected_names.clone(),
                select_same_kind.clone(),
                open_selected_folders_in_tabs.clone(),
            );
            move |gesture, _, x, y| {
                let Some(list_widget) = listing_weak.upgrade() else {
                    return;
                };
                gesture.set_state(gtk::EventSequenceState::Claimed);
                list_widget.grab_focus();
                let hit_pos = row_targets
                    .at(list_widget.upcast_ref(), x, y)
                    .map(|item| item.position());
                if let Some(pos) = hit_pos
                    && !selection.is_selected(pos)
                {
                    selection.select_item(pos, true);
                }
                let selected = selection.selection();
                let count = selected.size();
                let menu = gio::Menu::new();
                let group = gio::SimpleActionGroup::new();

                if hit_pos.is_some() && count > 0 {
                    let (single_kind, any_folder, single_pos) = {
                        let st = state.borrow();
                        let mut single_kind = None;
                        let mut any_folder = false;
                        let mut first_pos = None;
                        for pos in selection::positions(&selected) {
                            if first_pos.is_none() {
                                first_pos = Some(pos);
                            }
                            if let Some(entry) = st.visible.get(pos as usize) {
                                if count == 1 {
                                    single_kind = Some(entry.kind);
                                }
                                if entry.kind == FileKind::Directory {
                                    any_folder = true;
                                }
                            }
                        }
                        (single_kind, any_folder, first_pos)
                    };
                    let primary_sec = gio::Menu::new();
                    if single_kind == Some(FileKind::Directory)
                        && let Some(pos) = single_pos
                    {
                        let act = gio::SimpleAction::new("open-folder", None);
                        let lw = list_widget.downgrade();
                        act.connect_activate(move |_, _| {
                            if let Some(lw) = lw.upgrade() {
                                lw.emit_by_name::<()>("activate", &[&pos]);
                            }
                        });
                        group.add_action(&act);
                        primary_sec.append(Some("进入目录"), Some("comp.open-folder"));
                    }
                    if any_folder {
                        let act = gio::SimpleAction::new("open-in-tab", None);
                        let f = open_folders.clone();
                        act.connect_activate(move |_, _| f());
                        group.add_action(&act);
                        primary_sec.append(
                            Some(if count == 1 {
                                "在新标签页打开"
                            } else {
                                "在新标签页打开选中文件夹"
                            }),
                            Some("comp.open-in-tab"),
                        );
                    }
                    if copy_to_main.upgrade().is_some_and(|b| b.is_sensitive()) {
                        let act = gio::SimpleAction::new("copy-to-main", None);
                        let btn = copy_to_main.clone();
                        act.connect_activate(move |_, _| {
                            if let Some(btn) = btn.upgrade()
                                && btn.is_sensitive()
                            {
                                btn.emit_clicked();
                            }
                        });
                        group.add_action(&act);
                        let label = if count > 1 {
                            format!("复制到主栏（{count} 项）")
                        } else {
                            "复制到主栏".to_string()
                        };
                        primary_sec.append(Some(&label), Some("comp.copy-to-main"));
                    }
                    if single_kind == Some(FileKind::Regular) {
                        let act = gio::SimpleAction::new("compare", None);
                        let btn = compare.clone();
                        act.connect_activate(move |_, _| {
                            if let Some(btn) = btn.upgrade() {
                                btn.emit_clicked();
                            }
                        });
                        group.add_action(&act);
                        primary_sec.append(Some("与主栏比较文件内容"), Some("comp.compare"));
                    }
                    if primary_sec.n_items() > 0 {
                        menu.append_section(None, &primary_sec);
                    }

                    let copy_sec = gio::Menu::new();
                    if count <= COPY_BATCH_LIMIT as u64 {
                        let act_path = gio::SimpleAction::new("copy-path", None);
                        let cp = copy_paths.clone();
                        act_path.connect_activate(move |_, _| {
                            cp(crate::copy_ui::PathCopyFormat::Plain)
                        });
                        group.add_action(&act_path);
                        copy_sec.append(Some("复制完整路径"), Some("comp.copy-path"));

                        let act_name = gio::SimpleAction::new("copy-name", None);
                        let cn = copy_names.clone();
                        act_name.connect_activate(move |_, _| cn());
                        group.add_action(&act_name);
                        copy_sec.append(Some("复制名称"), Some("comp.copy-name"));

                        let act_terminal = gio::SimpleAction::new("copy-terminal-arguments", None);
                        let cp = copy_paths.clone();
                        act_terminal.connect_activate(move |_, _| {
                            cp(crate::copy_ui::PathCopyFormat::Terminal)
                        });
                        group.add_action(&act_terminal);
                        copy_sec
                            .append(Some("复制为终端参数"), Some("comp.copy-terminal-arguments"));
                    }
                    if count == 1 {
                        let act_same = gio::SimpleAction::new("select-same-kind", None);
                        let sk = same_kind.clone();
                        act_same.connect_activate(move |_, _| sk());
                        group.add_action(&act_same);
                        copy_sec.append(Some("选择同类型/扩展名"), Some("comp.select-same-kind"));
                    }
                    if copy_sec.n_items() > 0 {
                        menu.append_section(None, &copy_sec);
                    }
                } else {
                    let dir_sec = gio::Menu::new();
                    let act_reload = gio::SimpleAction::new("reload", None);
                    let r = reload.clone();
                    act_reload.connect_activate(move |_, _| {
                        if let Some(btn) = r.upgrade() {
                            btn.emit_clicked();
                        }
                    });
                    group.add_action(&act_reload);
                    dir_sec.append(Some("刷新对照目录"), Some("comp.reload"));

                    let act_sync = gio::SimpleAction::new("sync-main", None);
                    let s = sync_main.clone();
                    act_sync.connect_activate(move |_, _| {
                        if let Some(btn) = s.upgrade() {
                            btn.emit_clicked();
                        }
                    });
                    group.add_action(&act_sync);
                    dir_sec.append(Some("同步到主栏当前目录"), Some("comp.sync-main"));

                    let act_tab = gio::SimpleAction::new("open-dir-in-tab", None);
                    let t = open_tab.clone();
                    act_tab.connect_activate(move |_, _| {
                        if let Some(btn) = t.upgrade() {
                            btn.emit_clicked();
                        }
                    });
                    group.add_action(&act_tab);
                    dir_sec.append(Some("在新标签页打开此目录"), Some("comp.open-dir-in-tab"));

                    let act_filter = gio::SimpleAction::new("filter", None);
                    let ft = filter_toggle.clone();
                    act_filter.connect_activate(move |_, _| {
                        if let Some(btn) = ft.upgrade() {
                            btn.set_active(true);
                        }
                    });
                    group.add_action(&act_filter);
                    dir_sec.append(Some("按名称筛选（Ctrl+F）"), Some("comp.filter"));

                    let act_dir_path = gio::SimpleAction::new("copy-dir-path", None);
                    let (st_c, status_c, lw_c) =
                        (state.clone(), copy_status.clone(), list_widget.downgrade());
                    act_dir_path.connect_activate(move |_, _| {
                        if let Some(lw) = lw_c.upgrade() {
                            let p = st_c.borrow().path.clone();
                            crate::copy_ui::copy_paths_to_clipboard(&lw, &[p], &status_c);
                        }
                    });
                    group.add_action(&act_dir_path);
                    dir_sec.append(Some("复制当前目录路径"), Some("comp.copy-dir-path"));
                    menu.append_section(None, &dir_sec);
                }

                let sel_sec = gio::Menu::new();
                for change in COMMANDS {
                    if count == 0 && matches!(change, Change::Clear) {
                        continue;
                    }
                    let action = gio::SimpleAction::new(change.action(), None);
                    let bulk_change = bulk_change.clone();
                    action.connect_activate(move |_, _| bulk_change(change));
                    group.add_action(&action);
                    sel_sec.append(
                        Some(change.label()),
                        Some(&format!("comp.{}", change.action())),
                    );
                }
                let restore = gio::SimpleAction::new("restore-selection", None);
                restore.set_enabled(previous.borrow().is_some());
                let restore_selection = restore_selection.clone();
                restore.connect_activate(move |_, _| restore_selection());
                group.add_action(&restore);
                sel_sec.append(
                    Some("恢复上次批量选区（Ctrl+Alt+Z）"),
                    Some("comp.restore-selection"),
                );
                menu.append_section(None, &sel_sec);

                let popover = crate::row_context::context_popup(
                    list_widget.upcast_ref(),
                    &active_menu,
                    "jwm-files-comparison-menu",
                    "comp",
                );
                popover.set_has_arrow(false);
                popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popover.insert_action_group("comp", Some(&group));
                popover.set_menu_model(Some(&menu));
                popover.popup();
            }
        });
        listing.add_controller(right_click);
    }
    let navigate = |destination: Destination,
                    state: &Rc<RefCell<State>>,
                    status: &gtk::Label,
                    paste: &gtk::Button| {
        if state.borrow_mut().request(destination) {
            paste.set_sensitive(false);
            status.set_text("正在读取对照目录…");
        } else {
            status.set_text(crate::device_release::PREPARING);
        }
    };
    sync_main.connect_clicked({
        let (source, state, status, paste) =
            (source.clone(), state.clone(), status.clone(), paste.clone());
        move |_| {
            let main_path = source.borrow().path().clone();
            navigate(Destination::Visit(main_path), &state, &status, &paste);
        }
    });
    swap_panes.connect_clicked({
        let (source, state, status, paste) =
            (source.clone(), state.clone(), status.clone(), paste.clone());
        move |button| {
            let main_path = source.borrow().path().clone();
            let comp_path = state.borrow().path.clone();
            if main_path == comp_path {
                return;
            }
            navigate(Destination::Visit(main_path), &state, &status, &paste);
            let bytes = comp_path.as_os_str().as_encoded_bytes().to_vec();
            let _ = WidgetExt::activate_action(
                button,
                "win.navigate-local-path",
                Some(&bytes.to_variant()),
            );
        }
    });
    open_tab.connect_clicked({
        let state = state.clone();
        move |button| {
            let comp_path = state.borrow().path.clone();
            let bytes = comp_path.as_os_str().as_encoded_bytes().to_vec();
            let _ = WidgetExt::activate_action(
                button,
                "win.open-path-in-tab",
                Some(&bytes.to_variant()),
            );
        }
    });
    let completion = crate::path_completion_ui::install_scoped(&path_entry, home, &status, {
        let state = Rc::downgrade(&state);
        move |_| {
            let state = state.upgrade()?;
            let state = state.try_borrow().ok()?;
            Some(crate::path_completion_ui::Scope::comparison(
                state.path.clone(),
                state.pending.as_ref().map(|(id, _)| *id),
                state.scan_epoch,
            ))
        }
    });
    edit_path.connect_clicked({
        let (state, path_stack, path_entry) =
            (state.clone(), path_stack.clone(), path_entry.clone());
        move |_| {
            if path_stack.visible_child_name().as_deref() == Some("entry") {
                path_stack.set_visible_child_name("label");
            } else {
                let (current, _) = crate::native_path::path_text(&state.borrow().path);
                path_entry.set_text(&current);
                path_stack.set_visible_child_name("entry");
                path_entry.grab_focus();
                path_entry.select_region(0, -1);
            }
        }
    });
    path_entry.connect_activate({
        let (state, status, paste, path_stack) = (
            state.clone(),
            status.clone(),
            paste.clone(),
            path_stack.downgrade(),
        );
        let home = home.to_path_buf();
        let listing = listing.downgrade();
        move |entry| {
            let Some(path_stack) = path_stack.upgrade() else {
                return;
            };
            let input = entry.text();
            if input.is_empty() {
                return;
            }
            let current = state.borrow().path.clone();
            // The single-line editor may represent native bytes as a file URI.
            // Keep an unedited route exact even when GIO normalizes its text.
            let path = if input.as_str() == crate::native_path::path_text(&current).0 {
                current
            } else {
                match crate::native_path::resolve_local_address(&input, &current, &home) {
                    Ok(path) => path,
                    Err(message) => {
                        completion.feedback(message.into());
                        return;
                    }
                }
            };
            path_stack.set_visible_child_name("label");
            navigate(Destination::Visit(path), &state, &status, &paste);
            if let Some(listing) = listing.upgrade() {
                listing.grab_focus();
            }
        }
    });
    let entry_keys = gtk::EventControllerKey::new();
    entry_keys.connect_key_pressed({
        let path_stack = path_stack.downgrade();
        let listing = listing.downgrade();
        move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(path_stack) = path_stack.upgrade()
            {
                path_stack.set_visible_child_name("label");
                if let Some(listing) = listing.upgrade() {
                    listing.grab_focus();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    path_entry.add_controller(entry_keys);
    hidden_toggle.connect_toggled({
        let (state, status, paste) = (state.clone(), status.clone(), paste.clone());
        move |toggle| {
            let destination = {
                let mut state = state.borrow_mut();
                let show_hidden = toggle.is_active();
                if state.show_hidden == show_hidden {
                    return;
                }
                state.show_hidden = show_hidden;
                Destination::Visit(state.path.clone())
            };
            navigate(destination, &state, &status, &paste);
        }
    });
    for (button, direction) in [(&back, 0), (&forward, 1), (&up, 2), (&reload, 3)] {
        let (state, status, paste) = (state.clone(), status.clone(), paste.clone());
        button.connect_clicked(move |_| {
            let destination = {
                let state = state.borrow();
                match direction {
                    0 => state.navigation.back(),
                    1 => state.navigation.forward(),
                    2 => state.path.parent().map(|p| Destination::Visit(p.into())),
                    _ => Some(Destination::Visit(state.path.clone())),
                }
            };
            if let Some(destination) = destination {
                navigate(destination, &state, &status, &paste);
            }
        });
    }
    listing.connect_activate({
        let (state, status, paste) = (state.clone(), status.clone(), paste.clone());
        move |_, row| {
            let destination = {
                let state = state.borrow();
                if state.pending.is_some() || state.parent.is_none() {
                    return;
                }
                state.visible.get(row as usize).and_then(|entry| {
                    let Location::Local(path) = &entry.location;
                    (entry.kind == FileKind::Directory).then(|| Destination::Visit(path.clone()))
                })
            };
            if let Some(destination) = destination {
                navigate(destination, &state, &status, &paste);
            }
        }
    });

    navigate(Destination::Visit(initial), &state, &status, &paste);
    let panel_state = state.clone();
    let worker = glib::MainContext::default().spawn_local(async move {
        while notifications.recv().await.is_ok() {
            let (reply, commit) = {
                let mut state = state.borrow_mut();
                let Some((reply, commit)) = state.scanner.take_reply_for_commit() else {
                    if state.pending.is_none()
                        && let Some(watch) = state.scanner.take_directory_change()
                        && state.watched == Some(watch.id)
                    {
                        if watch.change == DirectoryChange::Invalidated {
                            state.filter.invalidate();
                            state.parent = None;
                            state.watched = None;
                            state.check.invalidate();
                            paste.set_sensitive(false);
                            status.set_text("对照目录已变化，请刷新后再粘贴。");
                        } else if watch.change == DirectoryChange::Dirty
                            && let Some(parent) = state.parent.clone()
                        {
                            let target = Destination::Refresh {
                                path: state.path.clone(),
                                parent,
                            };
                            state.request(target);
                            paste.set_sensitive(false);
                        }
                    }
                    continue;
                };
                (reply, commit)
            };
            let result = match reply.result {
                Ok(mut snapshot) => {
                    let entries = Arc::new(std::mem::take(&mut snapshot.entries));
                    filter
                        .for_scan(reply.id, &entries)
                        .await
                        .map(|(text, visible)| (snapshot, entries, text, visible))
                        .map_err(str::to_owned)
                }
                Err(error) => Err(error.to_string()),
            };
            let update = {
                let mut state = state.borrow_mut();
                let Some((id, destination)) = state.pending.clone() else {
                    wake.signal();
                    continue;
                };
                if id != reply.id {
                    wake.signal();
                    continue;
                }
                state.pending = None;
                let guarded_refresh = matches!(&destination, Destination::Refresh { .. });
                match result {
                    Ok((snapshot, entries, text, visible)) => {
                        let committed = destination.path().to_path_buf();
                        if !state.navigation.accept(destination) {
                            state.filter.invalidate();
                            paste.set_sensitive(state.parent.is_some());
                            wake.signal();
                            continue;
                        }
                        let same_directory = state.path == committed
                            && state
                                .parent
                                .as_ref()
                                .zip(snapshot.local_parent.as_ref())
                                .is_some_and(|(previous, current)| {
                                    previous.identity() == current.identity()
                                });
                        commit.commit();
                        state.path = committed;
                        state.watched = Some(id);
                        state.parent = snapshot.local_parent;
                        paste.set_sensitive(state.parent.is_some() && state.pending.is_none());
                        state.entries = entries;
                        state.filter.committed = text;
                        state.visible = visible.clone();
                        state.unreadable = snapshot.skipped_entries;
                        let summary = state.status_text();
                        let can_back = state.navigation.back().is_some();
                        let can_forward = state.navigation.forward().is_some();
                        Ok((
                            state.path.clone(),
                            visible,
                            summary,
                            can_back,
                            can_forward,
                            same_directory,
                        ))
                    }
                    Err(error) => {
                        state.filter.invalidate();
                        if guarded_refresh {
                            state.parent = None;
                            state.watched = None;
                            state.check.invalidate();
                            drop(state.scanner.release_directory());
                        }
                        paste.set_sensitive(state.parent.is_some());
                        wake.signal();
                        Err((error, guarded_refresh))
                    }
                }
            };
            match update {
                Ok((committed, visible, summary, can_back, can_forward, same_directory)) => {
                    back.set_sensitive(can_back);
                    forward.set_sensitive(can_forward);
                    let text = jwm_file_core::display_native_name(committed.as_os_str());
                    path.set_text(&text);
                    path.set_tooltip_text(Some(&text));
                    replace_visible(&model, &selection, visible, same_directory);
                    status.set_text(&summary);
                    filter.focus_result();
                    sync_copy_from_main();
                }
                Err((error, guarded_refresh)) => {
                    filter.apply(false);
                    sync_copy_from_main();
                    if guarded_refresh {
                        selection.unselect_all();
                        status.set_text("对照目录已变化，请刷新后再粘贴。");
                    } else {
                        status.set_text(&format!("无法读取对照目录：{error}"));
                    }
                }
            }
        }
    });
    Ok((
        pane,
        OpenPane {
            worker,
            state: panel_state,
            list: listing.downgrade(),
        },
    ))
}

fn replace_visible(
    model: &FileRowModel,
    selection: &gtk::MultiSelection,
    visible: Arc<Vec<FileEntry>>,
    same_directory: bool,
) {
    let previous = model.snapshot();
    let restored = if same_directory {
        selection::remap_sorted(&previous, &selection.selection(), &visible)
    } else {
        gtk::Bitset::new_empty()
    };
    selection.unselect_all();
    if !model.represents(&previous) {
        return;
    }
    model.replace(visible.clone());
    if model.represents(&visible) && selection.model().as_ref() == Some(model.upcast_ref()) {
        selection.set_selection(&restored, &gtk::Bitset::new_range(0, model.n_items()));
    }
}

struct OpenPane {
    worker: glib::JoinHandle<()>,
    state: Rc<RefCell<State>>,
    list: glib::WeakRef<gtk::ListView>,
}

#[derive(Clone)]
pub(super) struct Controller {
    pane: Rc<RefCell<Option<OpenPane>>>,
    split: glib::WeakRef<gtk::Paned>,
    check: Rc<content_check::Check>,
    action: gio::SimpleAction,
}

impl Controller {
    pub(super) fn is_open(&self) -> bool {
        self.pane.borrow().is_some()
    }

    pub(super) fn focus_list(&self) -> bool {
        self.pane
            .borrow()
            .as_ref()
            .and_then(|open| open.list.upgrade())
            .is_some_and(|list| list.grab_focus())
    }

    pub(super) fn paths(&self) -> Vec<PathBuf> {
        let mut paths = self.check.paths();
        let pane = self.pane.borrow();
        let Some(pane) = pane.as_ref() else {
            return paths;
        };
        let state = pane.state.borrow();
        paths.push(state.path.clone());
        if let Some((_, destination)) = &state.pending {
            paths.push(destination.path().to_path_buf());
        }
        paths
    }

    fn close(&self) -> Option<std::sync::mpsc::Receiver<()>> {
        self.check.detach();
        let pane = self.pane.take()?;
        pane.worker.abort();
        let released = {
            let mut state = pane.state.borrow_mut();
            state.pending = None;
            state.filter.invalidate();
            state.parent = None;
            state.entries = Arc::default();
            state.visible = Arc::default();
            state.watched = None;
            state.scanner.release_directory()
        };
        if let Some(split) = self.split.upgrade() {
            split.set_end_child(None::<&gtk::Widget>);
        }
        self.action.set_state(&false.to_variant());
        Some(released)
    }

    pub(super) fn release_on_mount(
        &self,
        under: &dyn Fn(&Path) -> bool,
    ) -> Vec<std::sync::mpsc::Receiver<()>> {
        let mut releases = Vec::new();
        if let Some(released) = self.check.release_on_mount(under) {
            releases.push(released);
        }
        let pane_affected = self.pane.borrow().as_ref().is_some_and(|pane| {
            let state = pane.state.borrow();
            under(&state.path)
                || state
                    .pending
                    .as_ref()
                    .is_some_and(|(_, target)| under(target.path()))
        });
        if pane_affected && let Some(released) = self.close() {
            releases.push(released);
        }
        releases
    }
}

pub(super) fn has_focus(window: &impl IsA<gtk::Window>) -> bool {
    focused_pane(window).is_some()
}

fn focused_pane(window: &impl IsA<gtk::Window>) -> Option<gtk::Widget> {
    let mut focused = gtk::prelude::GtkWindowExt::focus(window);
    while let Some(widget) = focused {
        if widget.has_css_class(FOCUS_CLASS) {
            return (widget.is_mapped() && widget.root().is_some()).then_some(widget);
        }
        focused = widget.parent();
    }
    None
}

fn find_descendant_by_name(root: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
    let mut child = root.first_child();
    while let Some(widget) = child {
        if widget.widget_name() == name {
            return Some(widget);
        }
        if let Some(found) = find_descendant_by_name(&widget, name) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

pub(super) fn focus_filter_if_active(window: &impl IsA<gtk::Window>) -> bool {
    let Some(pane) = focused_pane(window) else {
        return false;
    };
    let Some(toggle) = find_descendant_by_name(&pane, "jwm-files-comparison-filter-toggle")
        .and_then(|w| w.downcast::<gtk::ToggleButton>().ok())
    else {
        return false;
    };
    toggle.set_active(true);
    if let Some(entry) = find_descendant_by_name(&pane, "jwm-files-comparison-filter")
        .and_then(|w| w.downcast::<gtk::SearchEntry>().ok())
    {
        entry.grab_focus();
        entry.select_region(0, -1);
    }
    true
}

pub(super) fn focus_path_if_active(window: &impl IsA<gtk::Window>) -> bool {
    let Some(pane) = focused_pane(window) else {
        return false;
    };
    if let Some(entry) = find_descendant_by_name(&pane, "jwm-files-comparison-path-entry")
        .and_then(|widget| widget.downcast::<gtk::Entry>().ok())
        && entry.is_mapped()
    {
        entry.grab_focus();
        entry.select_region(0, -1);
    } else {
        trigger_button_if_active(window, "jwm-files-comparison-edit-path");
    }
    true
}

pub(super) fn trigger_button_if_active(window: &impl IsA<gtk::Window>, button_name: &str) -> bool {
    let Some(pane) = focused_pane(window) else {
        return false;
    };
    if let Some(btn) =
        find_descendant_by_name(&pane, button_name).and_then(|w| w.downcast::<gtk::Button>().ok())
        && btn.is_sensitive()
    {
        btn.emit_clicked();
    }
    true
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    split: &gtk::Paned,
    source: &crate::Shared,
    left_selection: &gtk::MultiSelection,
    status: &gtk::Label,
    home: &Path,
    (copy_buffer, copy_status): (&CopyBuffer, &gtk::Label),
) -> Controller {
    let action = gio::SimpleAction::new_stateful("comparison-pane", None, &false.to_variant());
    let check = Rc::new(content_check::Check::default());
    left_selection.connect_selected_notify({
        let check = check.clone();
        move |_| check.observe_left()
    });
    let left_selection = left_selection.downgrade();
    let controller = Controller {
        pane: Rc::new(RefCell::new(None)),
        split: split.downgrade(),
        check: check.clone(),
        action: action.clone(),
    };
    let (split, status) = (split.downgrade(), status.downgrade());
    let source = source.clone();
    let (copy_buffer, copy_status) = (copy_buffer.clone(), copy_status.clone());
    let home = home.to_path_buf();
    let pane_controller = controller.clone();
    let active_check = check.clone();
    action.connect_activate(move |action, _| {
        if source.borrow().in_knowledge() {
            return;
        }
        let Some(split) = split.upgrade() else { return };
        if pane_controller.pane.borrow().is_some() {
            pane_controller.close();
            return;
        }
        let Some(left_selection) = left_selection.upgrade() else {
            return;
        };
        let path = source.borrow().path().clone();
        match browse_widgets(
            path,
            &home,
            &source,
            &left_selection,
            &active_check,
            &copy_buffer,
            &copy_status,
        ) {
            Ok((pane, open)) => {
                let midpoint = (split.width() / 2).max(230);
                split.set_end_child(Some(&pane));
                split.set_position(midpoint);
                pane_controller.pane.replace(Some(open));
                action.set_state(&true.to_variant());
            }
            Err(error) => {
                if let Some(status) = status.upgrade() {
                    status.set_text(&format!("无法打开对照栏：{error}"));
                }
            }
        }
    });
    window.add_action(&action);
    let destroy_controller = controller.clone();
    window.connect_destroy(move |_| {
        destroy_controller.close();
    });
    controller
}

fn dispatch_between_panes(
    source: &crate::Shared,
    copy_status: &gtk::Label,
    target_parent: Arc<DirectoryHandle>,
    target_path: PathBuf,
    items: Vec<(crate::copy_ui::StashedCopy, FileKind)>,
) {
    if items.is_empty() {
        return;
    }
    if items
        .iter()
        .all(|(item, _)| item.parent.identity() == target_parent.identity())
    {
        notice(copy_status, "请选择不同的目标目录。同名项目不会被覆盖。");
        return;
    }
    if items.len() == 1 {
        let (item, kind) = items.into_iter().next().unwrap();
        match kind {
            FileKind::Regular => {
                crate::copy_ui::dispatch_regular_copy(
                    source,
                    copy_status,
                    target_parent,
                    target_path,
                    item,
                    false,
                );
            }
            FileKind::Directory => {
                crate::copy_ui::dispatch_tree_copy(
                    source,
                    copy_status,
                    target_parent,
                    target_path,
                    item,
                );
            }
            _ => {
                crate::copy_ui::dispatch_drop_many_into_current(
                    source,
                    copy_status,
                    target_parent,
                    target_path,
                    vec![(item, kind)],
                );
            }
        }
    } else {
        crate::copy_ui::dispatch_drop_many_into_current(
            source,
            copy_status,
            target_parent,
            target_path,
            items,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::FileIdentity;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, time::SystemTime};

    fn entry(name: &OsStr, inode: u64) -> FileEntry {
        FileEntry {
            location: Location::Local(Path::new("/comparison").join(name)),
            name: name.to_owned(),
            kind: FileKind::Regular,
            identity: Some(FileIdentity { device: 1, inode }),
            bytes: Some(12),
            modified: Some(SystemTime::UNIX_EPOCH),
        }
    }

    #[test]
    #[ignore = "requires a private GTK display for comparison selection"]
    fn filtering_and_refresh_preserve_only_visible_native_witnesses() {
        gtk::init().unwrap();
        let raw = entry(OsStr::from_bytes(b"raw-\x80"), 2);
        let ordinary = entry(OsStr::new("ordinary"), 1);
        let original = Arc::new(vec![ordinary.clone(), raw.clone()]);
        let model = FileRowModel::new();
        let selected = gtk::MultiSelection::new(Some(model.clone()));
        model.replace(original.clone());
        selected.select_all();

        let filtered = Arc::new(vec![raw.clone()]);
        replace_visible(&model, &selected, filtered.clone(), true);
        assert_eq!(
            selection::positions(&selected.selection()).collect::<Vec<_>>(),
            [0]
        );
        assert_eq!(
            model.native_name_at(0).as_deref(),
            Some(raw.name.as_os_str())
        );

        replace_visible(&model, &selected, original.clone(), true);
        assert_eq!(
            selection::positions(&selected.selection()).collect::<Vec<_>>(),
            [1]
        );

        let replacement = entry(raw.name.as_os_str(), 99);
        let refreshed = Arc::new(vec![ordinary.clone(), replacement]);
        replace_visible(&model, &selected, refreshed.clone(), true);
        assert!(
            selected.selection().is_empty(),
            "a replacement with the same native name stays unselected"
        );

        selected.select_item(0, true);
        let mut changed = ordinary;
        changed.bytes = Some(13);
        replace_visible(&model, &selected, Arc::new(vec![changed]), true);
        assert!(
            selected.selection().is_empty(),
            "changed metadata invalidates a selection witness"
        );

        selected.select_all();
        replace_visible(&model, &selected, original, false);
        assert!(
            selected.selection().is_empty(),
            "navigation starts with no selected files"
        );

        let many = (0..512)
            .map(|i| entry(OsStr::new(&format!("file-{i:04}")), i))
            .collect::<Vec<_>>();
        model.replace(Arc::new(many.clone()));
        selected.select_all();
        let even = many.iter().step_by(2).cloned().collect();
        replace_visible(&model, &selected, Arc::new(even), true);
        assert_eq!(selected.selection().size(), 256);
        replace_visible(&model, &selected, Arc::new(many), true);
        assert!(selection::positions(&selected.selection()).eq((0..512).step_by(2)));
    }

    #[test]
    #[ignore = "requires a private GTK display for comparison selection"]
    fn invert_selection_uses_the_current_visible_model_only() {
        gtk::init().unwrap();
        let model = FileRowModel::new();
        let selected = gtk::MultiSelection::new(Some(model.clone()));
        model.replace(Arc::new(vec![
            entry(OsStr::new("a"), 1),
            entry(OsStr::new("b"), 2),
            entry(OsStr::new("c"), 3),
        ]));
        selected.select_item(1, true);
        Change::Invert.apply(&selected, selected.n_items());
        assert_eq!(
            selection::positions(&selected.selection()).collect::<Vec<_>>(),
            [0, 2]
        );
        Change::Invert.apply(&selected, selected.n_items());
        assert_eq!(
            selection::positions(&selected.selection()).collect::<Vec<_>>(),
            [1]
        );
        selected.select_all();
        Change::Invert.apply(&selected, selected.n_items());
        assert!(selected.selection().is_empty());
        Change::Invert.apply(&selected, selected.n_items());
        assert_eq!(selected.selection().size(), 3);
        model.replace(Arc::default());
        Change::Invert.apply(&selected, selected.n_items());
        assert!(selected.selection().is_empty());
    }
}
