//! An independent local comparison view with an explicit copy destination.
//! It does not share the main view's navigation history.
use crate::selection::PrimarySelectionExt;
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
    DirectoryChange, DirectoryHandle, DirectoryOrder, FileEntry, FileKind, ListOptions,
    LocalProvider, Location, ScanId, ScanWorker,
};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

mod content_check;

pub(super) const FOCUS_CLASS: &str = "jwm-files-readonly-comparison";

struct State {
    scanner: ScanWorker,
    pending: Option<(ScanId, Destination)>,
    path: PathBuf,
    show_hidden: bool,
    navigation: Navigation,
    entries: Arc<Vec<FileEntry>>,
    parent: Option<Arc<DirectoryHandle>>,
    watched: Option<ScanId>,
    scan_epoch: u64,
    check: Rc<content_check::Check>,
}

impl State {
    fn request(&mut self, destination: Destination) -> bool {
        if crate::device_release::is_preparing(destination.path()) {
            return false;
        }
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
    back.set_sensitive(false);
    let forward = gtk::Button::with_label("前进");
    forward.set_sensitive(false);
    let up = gtk::Button::with_label("上一级");
    let reload = gtk::Button::with_label("刷新");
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
    path_stack.add_named(&path_entry, Some("entry"));
    path_stack.set_visible_child_name("label");
    path_row.append(&path_stack);

    let edit_path = gtk::Button::from_icon_name("document-edit-symbolic");
    edit_path.set_widget_name("jwm-files-comparison-edit-path");
    edit_path.add_css_class("flat");
    edit_path.set_tooltip_text(Some("编辑对照栏路径"));
    crate::browser_chrome::accessible_text(&edit_path, "编辑对照栏路径", None);
    path_row.append(&edit_path);

    let status = gtk::Label::new(Some("对照目录"));
    status.add_css_class("dim-label");
    status.set_xalign(1.0);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    path_row.append(&status);
    header.append(&path_row);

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
    let selection = gtk::SingleSelection::new(Some(model.clone()));
    selection.set_autoselect(false);
    selection.set_can_unselect(true);
    let compare = gtk::Button::with_label("比较文件内容");
    compare.set_tooltip_text(Some("只读比较两栏所选的普通文件，不修改文件"));
    compare.set_hexpand(true);
    actions.append(&compare);

    let copy_to_main = gtk::Button::with_label("复制到主栏");
    copy_to_main.set_widget_name("jwm-files-comparison-copy-to-main");
    copy_to_main.set_tooltip_text(Some(
        "将对照栏选中的普通文件复制到主栏当前目录；不覆盖同名文件",
    ));
    copy_to_main.set_sensitive(false);
    copy_to_main.connect_clicked({
        let (state, source, selection, buffer, copy_status) = (
            state.clone(),
            source.clone(),
            selection.clone(),
            buffer.clone(),
            copy_status.clone(),
        );
        move |_| {
            let selected_row = selection.selected();
            if selected_row == gtk::INVALID_LIST_POSITION {
                return;
            }
            let stashed = {
                let st = state.borrow();
                let Some(parent) = st.parent.clone().filter(|_| st.pending.is_none()) else {
                    return;
                };
                let Some(entry) = st.entries.get(selected_row as usize) else {
                    return;
                };
                if entry.kind != FileKind::Regular {
                    notice(&copy_status, "请先在对照栏选中一个普通文件。");
                    return;
                }
                let Some(identity) = entry.identity else {
                    return;
                };
                crate::copy_ui::StashedCopy {
                    parent,
                    path: st.path.clone(),
                    name: entry.name.clone(),
                    identity,
                }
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
            buffer.replace(Some(crate::copy_ui::StoredCopy::Single(stashed)));
            paste_into(&source, &buffer, &copy_status, main_parent, main_path);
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
    selection.connect_selected_notify({
        let (epoch, check, state, copy_to_main) = (
            right_epoch.clone(),
            check.clone(),
            state.clone(),
            copy_to_main.clone(),
        );
        move |sel| {
            epoch.set(epoch.get().wrapping_add(1));
            check.invalidate();
            let pos = sel.selected();
            let can_copy = pos != gtk::INVALID_LIST_POSITION
                && state
                    .borrow()
                    .entries
                    .get(pos as usize)
                    .is_some_and(|e| e.kind == FileKind::Regular && e.identity.is_some());
            copy_to_main.set_sensitive(can_copy);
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
                    || !right_model.represents(&target.entries)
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
                        &target.entries,
                        &target.path,
                        right.selected(),
                        (target.scan_epoch, right_epoch.get()),
                    )?,
                })
            });
        }
    });
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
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
        item.set_child(Some(&row));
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
                    label.set_text(&shown.list_label());
                    label.set_tooltip_text(Some(&shown.name));
                }
            }
        }
    });
    let listing = gtk::ListView::new(Some(selection.clone()), Some(factory));
    listing.set_widget_name("jwm-files-comparison-list");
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
        let listing_weak = listing.downgrade();
        middle.connect_pressed(move |gesture, _, x, y| {
            let Some(list_widget) = listing_weak.upgrade() else {
                return;
            };
            let Some(hit) = list_widget.pick(x, y, gtk::PickFlags::DEFAULT) else {
                return;
            };
            let mut cursor = Some(hit);
            let row_box = loop {
                let Some(widget) = cursor else {
                    break None;
                };
                if widget == *list_widget.upcast_ref::<gtk::Widget>() {
                    break None;
                }
                if widget.has_css_class("jwm-file-row") {
                    break Some(widget);
                }
                cursor = widget.parent();
            };
            let Some(row_box) = row_box else {
                return;
            };
            let Some(icon) = row_box.first_child() else {
                return;
            };
            let Some(label) = icon.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(name_tip) = label.tooltip_text() else {
                return;
            };
            let folder_path = {
                let Ok(state) = state_mid.try_borrow() else {
                    return;
                };
                if state.pending.is_some() {
                    return;
                }
                state
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.kind == FileKind::Directory
                            && jwm_file_core::display_native_name(&entry.name) == name_tip.as_str()
                    })
                    .map(|entry| state.path.join(&entry.name))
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
    pane.append(&scroll);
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
    edit_path.connect_clicked({
        let (state, path_stack, path_entry) =
            (state.clone(), path_stack.clone(), path_entry.clone());
        move |_| {
            if path_stack.visible_child_name().as_deref() == Some("entry") {
                path_stack.set_visible_child_name("label");
            } else {
                let current = jwm_file_core::display_native_name(state.borrow().path.as_os_str());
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
            path_stack.clone(),
        );
        move |entry| {
            let raw = entry.text();
            let trimmed = raw.trim();
            path_stack.set_visible_child_name("label");
            if !trimmed.is_empty() {
                navigate(
                    Destination::Visit(PathBuf::from(trimmed)),
                    &state,
                    &status,
                    &paste,
                );
            }
        }
    });
    let entry_keys = gtk::EventControllerKey::new();
    entry_keys.connect_key_pressed({
        let path_stack = path_stack.clone();
        move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                path_stack.set_visible_child_name("label");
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
                state.entries.get(row as usize).and_then(|entry| {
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
            let update = {
                let mut state = state.borrow_mut();
                let Some((reply, commit)) = state.scanner.take_reply_for_commit() else {
                    if state.pending.is_none()
                        && let Some(watch) = state.scanner.take_directory_change()
                        && state.watched == Some(watch.id)
                    {
                        if watch.change == DirectoryChange::Invalidated {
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
                match reply.result {
                    Ok(snapshot) => {
                        let committed = destination.path().to_path_buf();
                        if !state.navigation.accept(destination) {
                            paste.set_sensitive(state.parent.is_some());
                            wake.signal();
                            continue;
                        }
                        commit.commit();
                        state.path = committed;
                        state.watched = Some(id);
                        state.parent = snapshot.local_parent;
                        paste.set_sensitive(state.parent.is_some() && state.pending.is_none());
                        state.entries = Arc::new(snapshot.entries);
                        let unreadable = snapshot.skipped_entries;
                        let can_back = state.navigation.back().is_some();
                        let can_forward = state.navigation.forward().is_some();
                        Ok((
                            state.path.clone(),
                            state.entries.clone(),
                            unreadable,
                            can_back,
                            can_forward,
                        ))
                    }
                    Err(error) => {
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
                Ok((committed, entries, unreadable, can_back, can_forward)) => {
                    back.set_sensitive(can_back);
                    forward.set_sensitive(can_forward);
                    let text = jwm_file_core::display_native_name(committed.as_os_str());
                    path.set_text(&text);
                    path.set_tooltip_text(Some(&text));
                    selection.set_selected(gtk::INVALID_LIST_POSITION);
                    let count = entries.len();
                    model.replace(entries);
                    status.set_text(&if unreadable == 0 {
                        format!("对照目录 · {count} 项")
                    } else {
                        format!("对照目录 · {count} 项 · {unreadable} 项读取失败")
                    });
                }
                Err((error, guarded_refresh)) => {
                    if guarded_refresh {
                        selection.set_selected(gtk::INVALID_LIST_POSITION);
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
            state.parent = None;
            state.entries = Arc::default();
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
    let mut focused = gtk::prelude::GtkWindowExt::focus(window);
    while let Some(widget) = focused {
        if widget.has_css_class(FOCUS_CLASS) {
            return true;
        }
        focused = widget.parent();
    }
    false
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    split: &gtk::Paned,
    source: &crate::Shared,
    left_selection: &gtk::MultiSelection,
    status: &gtk::Label,
    copy_buffer: &CopyBuffer,
    copy_status: &gtk::Label,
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
