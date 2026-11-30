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
        let id = match &destination {
            Destination::Refresh { path, parent } => self.scanner.submit_refresh_ordered(
                path.clone(),
                parent.clone(),
                ListOptions::default(),
                DirectoryOrder::default(),
            ),
            _ => self.scanner.submit(
                Location::Local(destination.path().to_path_buf()),
                ListOptions::default(),
            ),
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
        navigation: Navigation::default(),
        entries: Arc::default(),
        parent: None,
        watched: None,
        scan_epoch: 0,
        check: check.clone(),
    }));
    let pane = gtk::Box::new(gtk::Orientation::Vertical, 6);
    pane.set_hexpand(true);
    pane.set_vexpand(true);
    pane.set_width_request(230);
    pane.add_css_class(FOCUS_CLASS);
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let back = gtk::Button::with_label("后退");
    let forward = gtk::Button::with_label("前进");
    let up = gtk::Button::with_label("上一级");
    let reload = gtk::Button::with_label("刷新");
    for button in [&back, &forward, &up, &reload] {
        toolbar.append(button);
    }
    pane.append(&toolbar);
    let path = gtk::Label::new(None);
    path.set_xalign(0.0);
    path.set_selectable(true);
    path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    pane.append(&path);
    let status = gtk::Label::new(Some("对照目录"));
    status.set_xalign(0.0);
    status.set_wrap(true);
    pane.append(&status);
    let paste = gtk::Button::with_label("粘贴副本到此");
    paste.set_tooltip_text(Some(
        "先在主栏复制一个普通文件，再粘贴到此目录；不覆盖同名文件",
    ));
    paste.set_sensitive(false);
    pane.append(&paste);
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
    pane.append(&compare);
    let result = gtk::Label::new(Some(content_check::HINT));
    result.set_widget_name("jwm-files-content-comparison");
    result.set_xalign(0.0);
    result.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    result.set_lines(3);
    result.set_max_width_chars(40);
    result.set_selectable(true);
    pane.append(&result);
    check.attach(&result);
    let right_epoch = Rc::new(Cell::new(0u64));
    selection.connect_selected_notify({
        let (epoch, check) = (right_epoch.clone(), check.clone());
        move |_| {
            epoch.set(epoch.get().wrapping_add(1));
            check.invalidate();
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
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_margin_start(8);
        label.set_margin_top(3);
        label.set_margin_bottom(3);
        item.set_child(Some(&label));
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let (Some(row), Some(label)) = (
            item.item().and_downcast::<glib::BoxedAnyObject>(),
            item.child().and_downcast::<gtk::Label>(),
        ) {
            label.set_text(&row.borrow::<RowPresentation>().list_label());
        }
    });
    let listing = gtk::ListView::new(Some(selection.clone()), Some(factory));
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
                        Ok((state.path.clone(), state.entries.clone(), unreadable))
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
                Ok((committed, entries, unreadable)) => {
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
        },
    ))
}

struct OpenPane {
    worker: glib::JoinHandle<()>,
    state: Rc<RefCell<State>>,
}

#[derive(Clone)]
pub(super) struct Controller {
    pane: Rc<RefCell<Option<OpenPane>>>,
    split: glib::WeakRef<gtk::Paned>,
    check: Rc<content_check::Check>,
}

impl Controller {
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
    let action = gio::SimpleAction::new("comparison-pane", None);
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
    };
    let (split, status) = (split.downgrade(), status.downgrade());
    let source = source.clone();
    let (copy_buffer, copy_status) = (copy_buffer.clone(), copy_status.clone());
    let pane_controller = controller.clone();
    let active_check = check.clone();
    action.connect_activate(move |_, _| {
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
