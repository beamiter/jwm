//! Exact local drags with standard URI export for other applications (COPY only).
use crate::{
    Shared, copy_ui, remote_upload::SelectedSource, selection::PrimarySelectionExt, trash_ui,
};
use gtk::{gdk, glib, prelude::*};
use gtk4 as gtk;
use jwm_file_core::{COPY_BATCH_LIMIT, DirectoryHandle, FileEntry, FileKind};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
};

const OFFER: u64 = 1;
pub(super) const SOURCE: &str = "拖拽复制所选项目";
pub(super) const TARGET: &str = "拖到这里复制到当前目录";

pub(super) fn available() -> bool {
    gdk::Display::default().is_some_and(|display| {
        matches!(
            display.type_().name(),
            "GdkX11Display" | "GdkWaylandDisplay"
        )
    })
}

struct DraggedItem {
    index: u32,
    source: copy_ui::StashedCopy,
    kind: FileKind,
}

pub(super) struct PaneSnapshot {
    pub(super) parent: Arc<DirectoryHandle>,
    pub(super) path: PathBuf,
    pub(super) rows: Arc<Vec<FileEntry>>,
}

type PaneSnapshotFn = Rc<dyn Fn() -> Option<PaneSnapshot>>;

enum DragOrigin {
    Browser(Weak<RefCell<crate::Browser>>),
    ExternalPane(PaneSnapshotFn),
}

struct Pending {
    origin: DragOrigin,
    selection: Option<glib::WeakRef<gtk::MultiSelection>>,
    rows: Arc<Vec<FileEntry>>,
    items: Vec<DraggedItem>,
}

impl Pending {
    fn primary(&self) -> &DraggedItem {
        &self.items[0]
    }

    fn capture_selection(state: &Shared, selection: &gtk::MultiSelection) -> Option<Self> {
        let selected = selection.selection();
        let count = selected.size();
        if count == 0 || count > COPY_BATCH_LIMIT as u64 {
            return None;
        }
        let browser = state.try_borrow().ok()?;
        if browser.pending.is_some() || browser.dialog_open {
            return None;
        }
        let parent = browser.parent.as_ref()?.clone();
        let path = browser.path().clone();
        let mut items = Vec::with_capacity(count as usize);
        for index in crate::selection::positions(&selected) {
            let entry = browser.entries.get(index as usize)?;
            if !matches!(entry.kind, FileKind::Regular | FileKind::Directory) {
                return None;
            }
            items.push(DraggedItem {
                index,
                kind: entry.kind,
                source: copy_ui::StashedCopy {
                    parent: parent.clone(),
                    path: path.clone(),
                    name: entry.name.clone(),
                    identity: entry.identity?,
                },
            });
        }
        (!items.is_empty()).then_some(Self {
            origin: DragOrigin::Browser(Rc::downgrade(state)),
            selection: Some(selection.downgrade()),
            rows: browser.entries.clone(),
            items,
        })
    }

    fn capture_view_drag(
        state: &Shared,
        index: u32,
        selection: &gtk::MultiSelection,
        bound: (&crate::row_model::FileRowModel, &glib::Object),
        was_selected: bool,
        preserved: Option<&gtk::Bitset>,
    ) -> Option<Self> {
        let active_bitset = if was_selected {
            preserved
                .filter(|bitset| bitset.size() > 1 && bitset.contains(index))
                .cloned()
                .or_else(|| {
                    let current = selection.selection();
                    (current.size() > 1 && current.contains(index)).then_some(current)
                })
        } else {
            None
        };
        if let Some(selected) = active_bitset {
            let count = selected.size();
            if count > 1 && count <= COPY_BATCH_LIMIT as u64 {
                let browser = state.try_borrow().ok()?;
                if browser.pending.is_some() || browser.dialog_open {
                    return None;
                }
                let (model, bound_obj) = bound;
                if !model.represents(&browser.entries)
                    || model.item(index).as_ref() != Some(bound_obj)
                {
                    return None;
                }
                let parent = browser.parent.as_ref()?.clone();
                let path = browser.path().clone();
                let mut items = Vec::with_capacity(count as usize);
                // Put the clicked item first so drag previews show it as the lead item.
                let mut indices: Vec<u32> = crate::selection::positions(&selected).collect();
                if let Some(pos) = indices.iter().position(|&candidate| candidate == index) {
                    indices.swap(0, pos);
                }
                let mut all_valid = true;
                for item_index in indices {
                    let Some(entry) = browser.entries.get(item_index as usize) else {
                        all_valid = false;
                        break;
                    };
                    let Some(identity) = entry.identity else {
                        all_valid = false;
                        break;
                    };
                    if !matches!(entry.kind, FileKind::Regular | FileKind::Directory) {
                        all_valid = false;
                        break;
                    }
                    items.push(DraggedItem {
                        index: item_index,
                        kind: entry.kind,
                        source: copy_ui::StashedCopy {
                            parent: parent.clone(),
                            path: path.clone(),
                            name: entry.name.clone(),
                            identity,
                        },
                    });
                }
                if all_valid && !items.is_empty() {
                    return Some(Self {
                        origin: DragOrigin::Browser(Rc::downgrade(state)),
                        selection: None,
                        rows: browser.entries.clone(),
                        items,
                    });
                }
            }
        }
        Self::capture(state, index, None, Some(bound))
    }

    fn capture(
        state: &Shared,
        index: u32,
        selection: Option<&gtk::MultiSelection>,
        bound: Option<(&crate::row_model::FileRowModel, &glib::Object)>,
    ) -> Option<Self> {
        let browser = state.try_borrow().ok()?;
        if browser.pending.is_some() || browser.dialog_open {
            return None;
        }
        if let Some((model, bound)) = bound
            && (!model.represents(&browser.entries) || model.item(index).as_ref() != Some(bound))
        {
            return None;
        }
        let entry = browser.entries.get(index as usize)?;
        if !matches!(entry.kind, FileKind::Regular | FileKind::Directory) {
            return None;
        }
        Some(Self {
            origin: DragOrigin::Browser(Rc::downgrade(state)),
            selection: selection.map(|selection| selection.downgrade()),
            rows: browser.entries.clone(),
            items: vec![DraggedItem {
                index,
                kind: entry.kind,
                source: copy_ui::StashedCopy {
                    parent: browser.parent.as_ref()?.clone(),
                    path: browser.path().clone(),
                    name: entry.name.clone(),
                    identity: entry.identity?,
                },
            }],
        })
    }

    fn capture_pane_drag(
        snapshot_fn: &PaneSnapshotFn,
        index: u32,
        selection: &gtk::MultiSelection,
        bound: (&crate::row_model::FileRowModel, &glib::Object),
        was_selected: bool,
        preserved: Option<&gtk::Bitset>,
    ) -> Option<Self> {
        let snap = snapshot_fn()?;
        let (model, bound_obj) = bound;
        if !model.represents(&snap.rows) || model.item(index).as_ref() != Some(bound_obj) {
            return None;
        }
        let active_bitset = if was_selected {
            preserved
                .filter(|bitset| bitset.size() > 1 && bitset.contains(index))
                .cloned()
                .or_else(|| {
                    let current = selection.selection();
                    (current.size() > 1 && current.contains(index)).then_some(current)
                })
        } else {
            None
        };
        let mut indices: Vec<u32> = if let Some(selected) = active_bitset {
            let count = selected.size();
            if count > 1 && count <= COPY_BATCH_LIMIT as u64 {
                crate::selection::positions(&selected).collect()
            } else {
                vec![index]
            }
        } else {
            vec![index]
        };
        if let Some(pos) = indices.iter().position(|&candidate| candidate == index) {
            indices.swap(0, pos);
        }
        let mut items = Vec::with_capacity(indices.len());
        for item_index in indices {
            let entry = snap.rows.get(item_index as usize)?;
            if !matches!(entry.kind, FileKind::Regular | FileKind::Directory) {
                return None;
            }
            items.push(DraggedItem {
                index: item_index,
                kind: entry.kind,
                source: copy_ui::StashedCopy {
                    parent: snap.parent.clone(),
                    path: snap.path.clone(),
                    name: entry.name.clone(),
                    identity: entry.identity?,
                },
            });
        }
        (!items.is_empty()).then_some(Self {
            origin: DragOrigin::ExternalPane(Rc::clone(snapshot_fn)),
            selection: None,
            rows: snap.rows,
            items,
        })
    }

    fn still_current_in_other_window(&self, target: &Shared) -> bool {
        match &self.origin {
            DragOrigin::Browser(view) => {
                !view.ptr_eq(&Rc::downgrade(target)) && self.still_current()
            }
            DragOrigin::ExternalPane(_) => self.still_current(),
        }
    }

    fn still_current(&self) -> bool {
        if self.selection.as_ref().is_some_and(|selected| {
            selected.upgrade().is_none_or(|selected| {
                let current = selected.selection();
                current.size() != self.items.len() as u64
                    || self.items.iter().any(|item| !current.contains(item.index))
            })
        }) {
            return false;
        }
        let first = self.primary();
        match &self.origin {
            DragOrigin::Browser(view) => {
                let Some(view) = view.upgrade() else {
                    return false;
                };
                let Ok(browser) = view.try_borrow() else {
                    return false;
                };
                browser.pending.is_none()
                    && !browser.dialog_open
                    && Arc::ptr_eq(&browser.entries, &self.rows)
                    && browser.path() == &first.source.path
                    && browser
                        .parent
                        .as_ref()
                        .is_some_and(|parent| Arc::ptr_eq(parent, &first.source.parent))
            }
            DragOrigin::ExternalPane(snapshot_fn) => snapshot_fn().is_some_and(|snap| {
                Arc::ptr_eq(&snap.rows, &self.rows)
                    && snap.path == first.source.path
                    && Arc::ptr_eq(&snap.parent, &first.source.parent)
            }),
        }
    }

    fn into_sources(self) -> Vec<(copy_ui::StashedCopy, FileKind)> {
        self.items
            .into_iter()
            .map(|item| (item.source, item.kind))
            .collect()
    }
}

struct Offer {
    drag: glib::WeakRef<gdk::Drag>,
    pending: Pending,
}

thread_local! {
    static ACTIVE: RefCell<Option<Offer>> = const { RefCell::new(None) };
}

fn is_ours(offer: &Offer, drag: &gdk::Drag) -> bool {
    offer.drag.upgrade().as_ref() == Some(drag)
}

pub(super) fn is_active_drag(drag: &gdk::Drag) -> bool {
    ACTIVE.with_borrow(|active| active.as_ref().is_some_and(|offer| is_ours(offer, drag)))
}

pub(super) fn upload_sources(
    drag: &gdk::Drag,
) -> Option<Result<Vec<SelectedSource>, &'static str>> {
    ACTIVE.with_borrow(|active| {
        let offer = active.as_ref().filter(|offer| is_ours(offer, drag))?;
        let pending = &offer.pending;
        if pending
            .items
            .iter()
            .any(|item| item.kind != FileKind::Regular)
        {
            return Some(Err("请拖入要上传的本地普通文件。"));
        }
        let sources = pending
            .items
            .iter()
            .map(|item| {
                SelectedSource::observed(
                    item.source.path.join(&item.source.name),
                    item.source.parent.identity(),
                    item.source.identity,
                )
            })
            .collect();
        Some(Ok(sources))
    })
}

fn take_offer(drag: &gdk::Drag) -> Option<Pending> {
    ACTIVE.with_borrow_mut(|active| {
        if !is_ours(active.as_ref()?, drag) {
            return None;
        }
        active.take().map(|offer| offer.pending)
    })
}

fn install_source(
    widget: &impl IsA<gtk::Widget>,
    prepare: impl Fn(&gtk::DragSource, f64, f64) -> Option<Pending> + 'static,
) -> gtk::DragSource {
    let source = gtk::DragSource::new();
    source.set_actions(gdk::DragAction::COPY);
    let prepared = Rc::new(RefCell::new(None::<Pending>));
    source.connect_prepare({
        let prepared = prepared.clone();
        move |source, x, y| {
            let pending = prepare(source, x, y);
            let content = pending.as_ref().and_then(|pending| {
                let paths: Vec<_> = pending
                    .items
                    .iter()
                    .map(|item| item.source.path.join(&item.source.name))
                    .collect();
                let native = crate::system_transfer::provider(&paths, false).ok()?;
                Some(gdk::ContentProvider::new_union(&[
                    gdk::ContentProvider::for_value(&OFFER.to_value()),
                    native,
                ]))
            });
            // End the list's competing rubberband while the press event is
            // still available. GtkDragSource resets controllers before
            // drag-begin, which is too late for GTK 4.6 to finish the band.
            // A gutter press or a rejected offer must still allow selection.
            if content.is_some() {
                source.set_state(gtk::EventSequenceState::Claimed);
            }
            prepared.replace(pending);
            content
        }
    });
    source.connect_drag_begin(move |_, drag| {
        if let Some(pending) = prepared.take() {
            let first = pending.primary();
            let preview = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            preview.add_css_class("jwm-file-drag-preview");
            let icon = gtk::Image::new();
            crate::row_model::FileIcon::for_entry(first.kind, &first.source.name).apply(&icon);
            icon.set_pixel_size(20);
            let name = gtk::Label::new(Some(&jwm_file_core::display_native_name(
                &first.source.name,
            )));
            name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            name.set_max_width_chars(28);
            preview.append(&icon);
            preview.append(&name);
            if pending.items.len() > 1 {
                let badge = gtk::Label::new(Some(&format!("共 {} 项", pending.items.len())));
                badge.add_css_class("jwm-drag-count-badge");
                badge.add_css_class("jwm-numeric");
                preview.append(&badge);
            }
            gtk::DragIcon::for_drag(drag).set_child(Some(&preview));
            drag.set_hotspot(-10, -12);
            ACTIVE.with_borrow_mut(|active| {
                active.replace(Offer {
                    drag: drag.downgrade(),
                    pending,
                });
            });
        }
    });
    source.connect_drag_cancel(|_, drag, _| {
        take_offer(drag);
        false
    });
    source.connect_drag_end(|_, drag, _| {
        take_offer(drag);
    });
    widget.add_controller(source.clone());
    source
}

pub(super) type RowDragView = Rc<RefCell<Weak<RefCell<crate::Browser>>>>;

/// In ListView, distinguish dragging on a row's primary content area from
/// dragging on the trailing blank area (right-hand whitespace or metadata
/// columns), which starts rubber-band marquee selection when the row was not
/// already selected.
fn pointer_on_list_drag_content(view: &gtk::Widget, item: &gtk::ListItem, x: f64) -> bool {
    let Some(row) = item.child() else {
        return true;
    };
    let Some(icon) = row.first_child() else {
        return true;
    };
    let Some(label) = icon.next_sibling().and_downcast::<gtk::Label>() else {
        return true;
    };
    let Some(bounds) = label.compute_bounds(view) else {
        return true;
    };
    let (text_w, _) = label.layout().pixel_size();
    let text_right = bounds.x() + (text_w as f32).min(bounds.width()) + 24.0;
    let content_right = text_right.max(bounds.x() + bounds.width() * 0.62);
    (x as f32) <= content_right
}

/// One pair of gestures per view, independent of recycled rows and grid tiles.
/// GTK normally activates on the second press. Defer that press until release
/// so an immediate drag after selecting a file cannot also open it.
fn install_view_source(
    view: &gtk::Widget,
    model: &crate::row_model::FileRowModel,
    state: &Shared,
    rows: Rc<FolderRowTargets>,
) {
    let hit = Rc::new({
        let (view, model) = (view.downgrade(), model.downgrade());
        move |x, y| {
            let view = view.upgrade().filter(|view| view.is_mapped())?;
            let model = model.upgrade()?;
            let selection = view
                .property::<Option<gtk::SelectionModel>>("model")
                .and_downcast::<gtk::MultiSelection>()?;
            let item = rows.at(&view, x, y)?;
            let bound = item.item()?;
            let index = item.position();
            (selection.model().as_ref() == Some(model.upcast_ref())
                && model.item(index).as_ref() == Some(&bound))
            .then_some((index, bound, selection, item))
        }
    });

    let pressed = Rc::new(glib::WeakRef::<glib::Object>::new());
    let was_selected = Rc::new(Cell::new(false));
    let pressed_selection = Rc::new(RefCell::new(None::<gtk::Bitset>));
    let empty_press = Rc::new(Cell::new(None::<(f64, f64)>));
    let activate = Rc::new(Cell::new(false));
    let source = install_source(view, {
        let (state, model, view_weak) = (Rc::downgrade(state), model.downgrade(), view.downgrade());
        let (pressed, was_selected, pressed_selection, empty_press, activate, hit) = (
            pressed.clone(),
            was_selected.clone(),
            pressed_selection.clone(),
            empty_press.clone(),
            activate.clone(),
            hit.clone(),
        );
        move |source, x, y| {
            activate.set(false);
            empty_press.set(None);
            // Ctrl+Drag / Shift+Drag always belong to rubber-band selection.
            if source.current_event().is_some_and(|event| {
                event
                    .modifier_state()
                    .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK)
            }) {
                pressed_selection.borrow_mut().take();
                return None;
            }
            let (index, bound, selection, item) = hit(x, y)?;
            if pressed.upgrade().as_ref() != Some(&bound) {
                pressed_selection.borrow_mut().take();
                return None;
            }
            // In a full ListView, dragging from the blank whitespace to the right
            // of an unselected filename starts rubber-band selection instead of
            // dragging that single file.
            if view_weak
                .upgrade()
                .is_some_and(|view| view.is::<gtk::ListView>() && !was_selected.get())
                && let Some(view) = view_weak.upgrade()
                && !pointer_on_list_drag_content(&view, &item, x)
            {
                pressed_selection.borrow_mut().take();
                return None;
            }
            let preserved = pressed_selection.borrow_mut().take();
            let pending = Pending::capture_view_drag(
                &state.upgrade()?,
                index,
                &selection,
                (&model.upgrade()?, &bound),
                was_selected.get(),
                preserved.as_ref(),
            )?;
            if let Some(preserved) = preserved
                && pending.items.len() > 1
            {
                // Restore the multi-selection if GTK's item press handler collapsed it.
                let mask = gtk::Bitset::new_range(0, selection.n_items());
                selection.set_selection(&preserved, &mask);
            } else if !was_selected.get() && !selection.is_selected(index) {
                selection.set_selected(index);
            }
            pending.still_current().then_some(pending)
        }
    });
    source.set_propagation_phase(gtk::PropagationPhase::Capture);
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed({
        let (pressed, was_selected, pressed_selection, empty_press, activate, hit) = (
            pressed.clone(),
            was_selected.clone(),
            pressed_selection.clone(),
            empty_press.clone(),
            activate.clone(),
            hit.clone(),
        );
        move |click, count, x, y| {
            let modified = click
                .current_event_state()
                .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK);
            if let Some((index, bound, selection, _)) = hit(x, y) {
                empty_press.set(None);
                // Record selection before GTK's item click handler mutates it.
                let selected_now = selection.is_selected(index);
                was_selected.set(selected_now);
                let current = selection.selection();
                if count == 1 && selected_now && current.size() > 1 && !modified {
                    pressed_selection.replace(Some(current.copy()));
                } else {
                    pressed_selection.replace(None);
                }
                let double_click =
                    count == 2 && pressed.upgrade().as_ref() == Some(&bound) && !modified;
                // A deferred DragSource::prepare can run without a current
                // GDK event. Never arm file dragging on a selection modifier.
                pressed.set((!modified).then_some(&bound));
                activate.set(double_click && click.set_state(gtk::EventSequenceState::Claimed));
            } else {
                was_selected.set(false);
                pressed_selection.replace(None);
                pressed.set(None);
                activate.set(false);
                // GTK normally opens a grid cell on the second press, even
                // if the pointer is outside the smaller painted file tile.
                if count >= 2
                    && click
                        .widget()
                        .is_some_and(|view| view.is::<gtk::GridView>())
                {
                    click.set_state(gtk::EventSequenceState::Claimed);
                }
                if count == 1 && !modified {
                    empty_press.set(Some((x, y)));
                } else {
                    empty_press.set(None);
                }
            }
        }
    });
    click.connect_released({
        let (pressed, pressed_selection, empty_press, activate, hit) = (
            pressed.clone(),
            pressed_selection.clone(),
            empty_press.clone(),
            activate.clone(),
            hit.clone(),
        );
        move |click, _, x, y| {
            pressed_selection.borrow_mut().take();
            if activate.replace(false)
                && let Some((index, bound, _, _)) = hit(x, y)
                && pressed.upgrade().as_ref() == Some(&bound)
                && let Some(view) = click.widget()
            {
                view.emit_by_name::<()>("activate", &[&index]);
                return;
            }
            if let Some((px, py)) = empty_press.take()
                && (x - px).hypot(y - py) < 8.0
                && hit(x, y).is_none()
                && let Some(view) = click.widget()
                && let Some(selection) = view
                    .property::<Option<gtk::SelectionModel>>("model")
                    .and_downcast::<gtk::MultiSelection>()
            {
                selection.unselect_all();
                view.grab_focus();
            }
        }
    });
    view.add_controller(click.clone());
    click.group_with(&source);

    // Middle-clicking a folder opens it directly in a new tab.
    let middle = gtk::GestureClick::new();
    middle.set_button(gdk::BUTTON_MIDDLE);
    middle.set_propagation_phase(gtk::PropagationPhase::Capture);
    middle.connect_pressed({
        let (state, hit) = (Rc::downgrade(state), hit.clone());
        move |gesture, _, x, y| {
            let Some((index, _, _, _)) = hit(x, y) else {
                return;
            };
            let Some(state) = state.upgrade() else {
                return;
            };
            let folder_path = {
                let Ok(browser) = state.try_borrow() else {
                    return;
                };
                if browser.pending.is_some() || browser.dialog_open {
                    return;
                }
                browser
                    .entries
                    .get(index as usize)
                    .filter(|entry| entry.kind == FileKind::Directory)
                    .map(|entry| browser.path().join(&entry.name))
            };
            if let Some(path) = folder_path
                && let Some(view) = gesture.widget()
            {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                let bytes = path.as_os_str().as_encoded_bytes().to_vec();
                let _ = WidgetExt::activate_action(
                    &view,
                    "win.open-path-in-tab",
                    Some(&bytes.to_variant()),
                );
            }
        }
    });
    view.add_controller(middle);
}

/// Enable rubber-band-friendly multi-file drag-and-drop and empty-canvas click
/// clear on an independent file pane (such as the comparison dual-pane).
pub(super) fn install_pane_drag_source(
    view: &gtk::ListView,
    model: &crate::row_model::FileRowModel,
    rows: Rc<FolderRowTargets>,
    snapshot: impl Fn() -> Option<PaneSnapshot> + 'static,
) {
    let snapshot: PaneSnapshotFn = Rc::new(snapshot);
    let view_widget = view.upcast_ref::<gtk::Widget>();
    let hit = Rc::new({
        let (view, model) = (view_widget.downgrade(), model.downgrade());
        move |x, y| {
            let view = view.upgrade().filter(|view| view.is_mapped())?;
            let model = model.upgrade()?;
            let selection = view
                .property::<Option<gtk::SelectionModel>>("model")
                .and_downcast::<gtk::MultiSelection>()?;
            let item = rows.at(&view, x, y)?;
            let bound = item.item()?;
            let index = item.position();
            (selection.model().as_ref() == Some(model.upcast_ref())
                && model.item(index).as_ref() == Some(&bound))
            .then_some((index, bound, selection, item))
        }
    });

    let pressed = Rc::new(glib::WeakRef::<glib::Object>::new());
    let was_selected = Rc::new(Cell::new(false));
    let pressed_selection = Rc::new(RefCell::new(None::<gtk::Bitset>));
    let empty_press = Rc::new(Cell::new(None::<(f64, f64)>));
    let activate = Rc::new(Cell::new(false));
    let source = install_source(view_widget, {
        let (snapshot, model, view_weak) = (snapshot, model.downgrade(), view_widget.downgrade());
        let (pressed, was_selected, pressed_selection, empty_press, activate, hit) = (
            pressed.clone(),
            was_selected.clone(),
            pressed_selection.clone(),
            empty_press.clone(),
            activate.clone(),
            hit.clone(),
        );
        move |source, x, y| {
            activate.set(false);
            empty_press.set(None);
            if source.current_event().is_some_and(|event| {
                event
                    .modifier_state()
                    .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK)
            }) {
                pressed_selection.borrow_mut().take();
                return None;
            }
            let (index, bound, selection, item) = hit(x, y)?;
            if pressed.upgrade().as_ref() != Some(&bound) {
                pressed_selection.borrow_mut().take();
                return None;
            }
            if !was_selected.get()
                && let Some(view) = view_weak.upgrade()
                && !pointer_on_list_drag_content(&view, &item, x)
            {
                pressed_selection.borrow_mut().take();
                return None;
            }
            let preserved = pressed_selection.borrow_mut().take();
            let pending = Pending::capture_pane_drag(
                &snapshot,
                index,
                &selection,
                (&model.upgrade()?, &bound),
                was_selected.get(),
                preserved.as_ref(),
            )?;
            if let Some(preserved) = preserved
                && pending.items.len() > 1
            {
                let mask = gtk::Bitset::new_range(0, selection.n_items());
                selection.set_selection(&preserved, &mask);
            } else if !was_selected.get() && !selection.is_selected(index) {
                selection.set_selected(index);
            }
            pending.still_current().then_some(pending)
        }
    });
    source.set_propagation_phase(gtk::PropagationPhase::Capture);

    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed({
        let (pressed, was_selected, pressed_selection, empty_press, activate, hit) = (
            pressed.clone(),
            was_selected.clone(),
            pressed_selection.clone(),
            empty_press.clone(),
            activate.clone(),
            hit.clone(),
        );
        move |click, count, x, y| {
            let modified = click
                .current_event_state()
                .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK);
            if let Some((index, bound, selection, _)) = hit(x, y) {
                empty_press.set(None);
                let selected_now = selection.is_selected(index);
                was_selected.set(selected_now);
                let current = selection.selection();
                if count == 1 && selected_now && current.size() > 1 && !modified {
                    pressed_selection.replace(Some(current.copy()));
                } else {
                    pressed_selection.replace(None);
                }
                let double_click =
                    count == 2 && pressed.upgrade().as_ref() == Some(&bound) && !modified;
                // A deferred DragSource::prepare can run without a current
                // GDK event. Never arm file dragging on a selection modifier.
                pressed.set((!modified).then_some(&bound));
                activate.set(double_click && click.set_state(gtk::EventSequenceState::Claimed));
            } else {
                was_selected.set(false);
                pressed_selection.replace(None);
                pressed.set(None);
                activate.set(false);
                if count == 1 && !modified {
                    empty_press.set(Some((x, y)));
                } else {
                    empty_press.set(None);
                }
            }
        }
    });
    click.connect_released(move |click, _, x, y| {
        pressed_selection.borrow_mut().take();
        if activate.replace(false)
            && let Some((index, bound, _, _)) = hit(x, y)
            && pressed.upgrade().as_ref() == Some(&bound)
            && let Some(view) = click.widget()
        {
            view.emit_by_name::<()>("activate", &[&index]);
            return;
        }
        if let Some((px, py)) = empty_press.take()
            && (x - px).hypot(y - py) < 8.0
            && hit(x, y).is_none()
            && let Some(view) = click.widget()
            && let Some(selection) = view
                .property::<Option<gtk::SelectionModel>>("model")
                .and_downcast::<gtk::MultiSelection>()
        {
            selection.unselect_all();
            view.grab_focus();
        }
    });
    view_widget.add_controller(click.clone());
    click.group_with(&source);
}

#[derive(Default)]
pub(super) struct FolderRowTargets {
    view: glib::WeakRef<gtk::Widget>,
    rows: RefCell<std::collections::HashMap<usize, glib::WeakRef<gtk::ListItem>>>,
    hover: RefCell<Option<ViewHover>>,
    watching_geometry: Cell<bool>,
}

struct ViewHover {
    drag: glib::WeakRef<gdk::Drag>,
    rows: std::sync::Weak<Vec<FileEntry>>,
    active: Option<HoverSpot>,
    invalidated: bool,
}

enum HoverSpot {
    Background,
    Folder(glib::WeakRef<gtk::ListItem>, (f32, f32, f32, f32)),
}

impl HoverSpot {
    fn item(&self) -> Option<gtk::ListItem> {
        match self {
            Self::Folder(item, _) => item.upgrade(),
            Self::Background => None,
        }
    }
}

impl FolderRowTargets {
    pub(super) fn setup(&self, item: &gtk::ListItem, child: &impl IsA<gtk::Widget>) {
        let key = child.upcast_ref::<gtk::Widget>().as_ptr() as usize;
        self.rows.borrow_mut().insert(key, item.downgrade());
    }

    pub(super) fn teardown(&self, item: &gtk::ListItem) {
        if let Some(child) = item.child() {
            self.rows.borrow_mut().remove(&(child.as_ptr() as usize));
        }
        self.unbind(item);
    }

    pub(super) fn at(&self, list: &gtk::Widget, x: f64, y: f64) -> Option<gtk::ListItem> {
        let hit = list.pick(x, y, gtk::PickFlags::DEFAULT)?;
        self.row_ancestor(list, &hit)
    }

    /// Visit allocated items without realizing the directory's offscreen rows.
    pub(super) fn visit_mapped(
        &self,
        view: &gtk::Widget,
        mut visit: impl FnMut(u32, gtk::graphene::Rect),
    ) {
        for item in self
            .rows
            .borrow()
            .values()
            .filter_map(glib::WeakRef::upgrade)
        {
            if item.position() != gtk::INVALID_LIST_POSITION
                && let Some(child) = item.child()
                && child.is_mapped()
                && child.is_ancestor(view)
                && let Some(bounds) = child.compute_bounds(view)
            {
                visit(item.position(), bounds);
            }
        }
    }

    // Keep coordinate hit testing identical for drag-and-drop: only the picked
    // widget and its ancestors can identify the registered item child.
    pub(super) fn row_ancestor(
        &self,
        view: &gtk::Widget,
        descendant: &gtk::Widget,
    ) -> Option<gtk::ListItem> {
        let rows = self.rows.borrow();
        let mut hit = descendant.clone();
        while &hit != view {
            if let Some(item) = rows
                .get(&(hit.as_ptr() as usize))
                .and_then(glib::WeakRef::upgrade)
                && item.child().as_ref() == Some(&hit)
            {
                return Some(item);
            }
            hit = hit.parent()?;
        }
        None
    }

    /// Locate an already-realized row from a focused descendant. GTK can focus
    /// the internal cell containing the registered child rather than the child
    /// itself; handle that direct-parent case without reading the data model.
    pub(super) fn for_widget(
        &self,
        view: &gtk::Widget,
        focused: &gtk::Widget,
    ) -> Option<gtk::ListItem> {
        if focused == view || !focused.is_ancestor(view) {
            return None;
        }
        if let Some(item) = self.row_ancestor(view, focused) {
            return Some(item);
        }
        self.rows.borrow().iter().find_map(|(key, weak)| {
            let item = weak.upgrade()?;
            let child = item.child()?;
            (child.as_ptr() as usize == *key && child.parent().as_ref() == Some(focused))
                .then_some(item)
        })
    }

    /// Search only currently realized cells, never all model positions. Callers
    /// must still compare the item's object against the active model's object.
    pub(super) fn realized_position(
        &self,
        view: &gtk::Widget,
        position: u32,
    ) -> Option<gtk::ListItem> {
        self.rows.borrow().iter().find_map(|(key, weak)| {
            let item = weak.upgrade()?;
            let child = item.child()?;
            (item.position() == position
                && child.as_ptr() as usize == *key
                && child.is_ancestor(view))
            .then_some(item)
        })
    }

    fn set_highlight(item: &gtk::ListItem, active: bool) {
        if let Some(label) = item.child() {
            if active {
                label.set_state_flags(gtk::StateFlags::DROP_ACTIVE, false);
            } else {
                label.unset_state_flags(gtk::StateFlags::DROP_ACTIVE);
            }
        }
    }

    pub(super) fn unbind(&self, item: &gtk::ListItem) {
        let active = {
            let mut hover = self.hover.borrow_mut();
            hover.as_mut().is_some_and(|hover| {
                if hover.active.as_ref().and_then(HoverSpot::item).as_ref() != Some(item) {
                    return false;
                }
                hover.invalidated = true;
                hover.active = None;
                true
            })
        };
        if active {
            Self::set_highlight(item, false);
            if let Some(view) = self.view.upgrade() {
                view.unset_state_flags(gtk::StateFlags::DROP_ACTIVE);
            }
        }
    }

    fn clear_highlight(&self) {
        let old = self
            .hover
            .borrow_mut()
            .as_mut()
            .and_then(|hover| hover.active.take())
            .and_then(|spot| spot.item());
        if let Some(old) = old {
            Self::set_highlight(&old, false);
        }
    }

    fn bounds(item: &gtk::ListItem, view: &gtk::Widget) -> Option<(f32, f32, f32, f32)> {
        let bounds = item.child()?.compute_bounds(view)?;
        Some((bounds.x(), bounds.y(), bounds.width(), bounds.height()))
    }

    fn invalidate_moved(&self, view: &gtk::Widget) -> bool {
        let active =
            self.hover
                .borrow()
                .as_ref()
                .and_then(|hover| match hover.active.as_ref()? {
                    HoverSpot::Folder(item, bounds) => Some((item.upgrade()?, *bounds)),
                    HoverSpot::Background => None,
                });
        if let Some((item, bounds)) = active {
            if Self::bounds(&item, view) == Some(bounds) {
                return true;
            }
            // Scrolling or GridView reflow can move an already bound target.
            self.unbind(&item);
        }
        false
    }

    fn watch_geometry(self: &Rc<Self>, view: &gtk::Widget) {
        if self.watching_geometry.replace(true) {
            return;
        }
        let targets = Rc::downgrade(self);
        view.add_tick_callback(move |view, _| {
            if let Some(targets) = targets.upgrade() {
                if targets.invalidate_moved(view) {
                    return glib::ControlFlow::Continue;
                }
                targets.watching_geometry.set(false);
            }
            glib::ControlFlow::Break
        });
    }

    fn update(
        self: &Rc<Self>,
        drag: &gdk::Drag,
        item: Option<&gtk::ListItem>,
        rows: &Arc<Vec<FileEntry>>,
    ) -> bool {
        let Some(view) = self.view.upgrade() else {
            return false;
        };
        self.invalidate_moved(&view);
        if self.accepts(drag, item, rows) {
            return true;
        }
        let spot = match item {
            Some(item) => {
                let Some(bounds) = Self::bounds(item, &view) else {
                    self.clear_highlight();
                    return false;
                };
                HoverSpot::Folder(item.downgrade(), bounds)
            }
            None => HoverSpot::Background,
        };
        let weak_rows = Arc::downgrade(rows);
        let allowed = {
            let mut hover = self.hover.borrow_mut();
            if let Some(old) = hover.as_mut()
                && old.drag.upgrade().as_ref() == Some(drag)
            {
                if !old.rows.ptr_eq(&weak_rows) {
                    old.invalidated = true;
                }
                !old.invalidated
            } else {
                true
            }
        };
        self.clear_highlight();
        if !allowed {
            return false;
        }
        self.hover.replace(Some(ViewHover {
            drag: drag.downgrade(),
            rows: weak_rows,
            active: Some(spot),
            invalidated: false,
        }));
        if let Some(item) = item {
            Self::set_highlight(item, true);
            self.watch_geometry(&view);
        }
        true
    }

    fn accepts(
        &self,
        drag: &gdk::Drag,
        item: Option<&gtk::ListItem>,
        rows: &Arc<Vec<FileEntry>>,
    ) -> bool {
        self.hover.borrow().as_ref().is_some_and(|hover| {
            !hover.invalidated
                && hover.drag.upgrade().as_ref() == Some(drag)
                && hover.rows.ptr_eq(&Arc::downgrade(rows))
                && match (&hover.active, item) {
                    (Some(HoverSpot::Background), None) => true,
                    (Some(HoverSpot::Folder(held, _)), Some(item)) => {
                        held.upgrade().as_ref() == Some(item)
                    }
                    _ => false,
                }
        })
    }
}

fn accepts_destination(drag: &gdk::Drag, identity: jwm_file_core::FileIdentity) -> bool {
    ACTIVE.with_borrow(|active| {
        active.as_ref().is_some_and(|offer| {
            is_ours(offer, drag)
                && offer.pending.still_current()
                && identity != offer.pending.primary().source.parent.identity()
                && offer
                    .pending
                    .items
                    .iter()
                    .all(|item| identity != item.source.identity)
        })
    })
}

fn accepts_path_destination(drag: &gdk::Drag, target_path: &Path) -> bool {
    ACTIVE.with_borrow(|active| {
        active.as_ref().is_some_and(|offer| {
            is_ours(offer, drag)
                && offer.pending.still_current()
                && target_path != offer.pending.primary().source.path
                && offer.pending.items.iter().all(|item| {
                    if item.kind != FileKind::Directory {
                        return true;
                    }
                    let source_dir = item.source.path.join(&item.source.name);
                    !target_path.starts_with(&source_dir)
                })
        })
    })
}

// Only a direct hit on the view background may target its directory. A
// rejected file, gap inside a cell, or stale tile must never fall back to it.
struct ViewDrop {
    state: Shared,
    rows: Arc<Vec<FileEntry>>,
    folder: Option<(gtk::ListItem, copy_ui::StashedCopy)>,
}

impl ViewDrop {
    fn item(&self) -> Option<&gtk::ListItem> {
        self.folder.as_ref().map(|(item, _)| item)
    }
}

fn target_drag(target: &gtk::DropTarget) -> Option<gdk::Drag> {
    target.property::<Option<gdk::Drop>>("drop")?.drag()
}

pub(super) fn install_view(
    view: &impl IsA<gtk::Widget>,
    model: &crate::row_model::FileRowModel,
    state: &Shared,
    status: &gtk::Label,
    rows: Option<Rc<FolderRowTargets>>,
) {
    // The empty-folder panel covers the middle of the viewport. It has no
    // file items of its own and can only receive a current-directory drop.
    let empty_panel = rows.is_none();
    if let Some(rows) = &rows {
        install_view_source(view.upcast_ref(), model, state, rows.clone());
    }
    let targets = rows.unwrap_or_default();
    // The view, unlike a recycled row or tile, can still answer the native drop.
    targets.view.set(Some(view.upcast_ref()));
    let target = gtk::DropTarget::new(u64::static_type(), gdk::DragAction::COPY);
    target.set_preload(true);
    let state = Rc::downgrade(state);
    target.connect_accept(|_, drop| {
        drop.actions() == gdk::DragAction::COPY
            && drop.drag().is_some_and(|drag| is_active_drag(&drag))
    });
    let capture = Rc::new({
        let model = model.downgrade();
        let targets = targets.clone();
        move |target: &gtk::DropTarget, drag: &gdk::Drag, x: f64, y: f64| {
            let (model, state) = (model.upgrade()?, state.upgrade()?);
            let view = target.widget()?;
            let hit = view.pick(x, y, gtk::PickFlags::DEFAULT)?;
            if empty_panel || hit == view {
                let rows = {
                    let browser = state.try_borrow().ok()?;
                    if browser.pending.is_some()
                        || browser.dialog_open
                        || (empty_panel && !browser.entries.is_empty())
                        || !model.represents(&browser.entries)
                        || !accepts_destination(drag, browser.parent.as_ref()?.identity())
                    {
                        return None;
                    }
                    browser.entries.clone()
                };
                return Some(ViewDrop {
                    state,
                    rows,
                    folder: None,
                });
            }
            let item = targets.row_ancestor(&view, &hit)?;
            let bound = item.item()?;
            let folder = Pending::capture(&state, item.position(), None, Some((&model, &bound)))?;
            let (kind, folder_source) = {
                let first = folder.primary();
                (first.kind, first.source.clone())
            };
            (kind == FileKind::Directory && accepts_destination(drag, folder_source.identity))
                .then_some(ViewDrop {
                    state,
                    rows: folder.rows,
                    folder: Some((item, folder_source)),
                })
        }
    });
    let indicate = Rc::new({
        let (capture, targets) = (capture.clone(), targets.clone());
        move |target: &gtk::DropTarget, x: f64, y: f64| {
            let selected = target_drag(target).is_some_and(|drag| {
                capture(target, &drag, x, y)
                    .is_some_and(|site| targets.update(&drag, site.item(), &site.rows))
            });
            if selected {
                gdk::DragAction::COPY
            } else {
                targets.clear_highlight();
                gdk::DragAction::empty()
            }
        }
    });
    target.connect_enter({
        let indicate = indicate.clone();
        move |target, x, y| indicate(target, x, y)
    });
    target.connect_motion(move |target, x, y| indicate(target, x, y));
    target.connect_leave({
        let targets = targets.clone();
        move |_| targets.clear_highlight()
    });
    let status = status.downgrade();
    target.connect_drop(move |target, marker, x, y| {
        let dispatch = || {
            if !marker.get::<u64>().is_ok_and(|value| value == OFFER) {
                return None;
            }
            let drag = target_drag(target)?;
            let site = capture(target, &drag, x, y)?;
            if !targets.accepts(&drag, site.item(), &site.rows)
                || (site.folder.is_some() && !targets.invalidate_moved(&target.widget()?))
            {
                return None;
            }
            let status = status.upgrade()?;
            let pending = take_offer(&drag)?;
            Some(match site.folder {
                Some((_, folder)) => dispatch_into_folder(&site.state, &status, folder, pending),
                None => dispatch_current(&site.state, &status, pending),
            })
        };
        let accepted = dispatch().unwrap_or(false);
        targets.clear_highlight();
        accepted
    });
    view.add_controller(target);
}

/// Allow dropping internal JWM Files copy drags onto a fixed target directory
/// (such as a breadcrumb ancestor button or sidebar place shortcut).
pub(super) fn install_path_drop(
    widget: &impl IsA<gtk::Widget>,
    target_path: PathBuf,
    state: &Shared,
    status: &gtk::Label,
) {
    install_dynamic_path_drop(widget, move || Some(target_path.clone()), state, status);
}

/// Allow dropping internal JWM Files copy drags onto a widget whose target
/// local directory can change dynamically (such as a tab button or recycled
/// directory tree row).
pub(super) fn install_dynamic_path_drop(
    widget: &impl IsA<gtk::Widget>,
    resolve_path: impl Fn() -> Option<PathBuf> + 'static,
    state: &Shared,
    status: &gtk::Label,
) {
    let resolve_path = Rc::new(resolve_path);
    let target = gtk::DropTarget::new(u64::static_type(), gdk::DragAction::COPY);
    target.set_preload(true);
    target.connect_accept({
        let resolve_path = resolve_path.clone();
        move |_, drop| {
            drop.actions() == gdk::DragAction::COPY
                && drop.drag().is_some_and(|drag| {
                    resolve_path().is_some_and(|path| accepts_path_destination(&drag, &path))
                })
        }
    });
    let state_weak = Rc::downgrade(state);
    let status_weak = status.downgrade();
    target.connect_drop(move |target, marker, _, _| {
        if !marker.get::<u64>().is_ok_and(|value| value == OFFER) {
            return false;
        }
        let Some(drag) = target_drag(target) else {
            return false;
        };
        let Some(target_path) = resolve_path() else {
            return false;
        };
        if !accepts_path_destination(&drag, &target_path) {
            return false;
        }
        let (Some(state), Some(status)) = (state_weak.upgrade(), status_weak.upgrade()) else {
            return false;
        };
        let Some(pending) = take_offer(&drag) else {
            return false;
        };
        copy_ui::dispatch_drop_into_path(&state, &status, target_path, pending.into_sources())
    });
    widget.add_controller(target);
}

/// Allow dropping internal JWM Files copy drags onto a dynamically navigated
/// local directory pane (such as the comparison pane).
pub(super) fn install_dynamic_directory_drop(
    widget: &impl IsA<gtk::Widget>,
    resolve: impl Fn() -> Option<(Arc<DirectoryHandle>, PathBuf)> + 'static,
    state: &Shared,
    status: &gtk::Label,
) {
    let resolve = Rc::new(resolve);
    let target = gtk::DropTarget::new(u64::static_type(), gdk::DragAction::COPY);
    target.set_preload(true);
    target.connect_accept({
        let resolve = resolve.clone();
        move |_, drop| {
            drop.actions() == gdk::DragAction::COPY
                && drop.drag().is_some_and(|drag| {
                    resolve().is_some_and(|(parent, path)| {
                        accepts_destination(&drag, parent.identity())
                            && accepts_path_destination(&drag, &path)
                    })
                })
        }
    });
    let state_weak = Rc::downgrade(state);
    let status_weak = status.downgrade();
    target.connect_drop(move |target, marker, _, _| {
        if !marker.get::<u64>().is_ok_and(|value| value == OFFER) {
            return false;
        }
        let Some(drag) = target_drag(target) else {
            return false;
        };
        let Some((parent, path)) = resolve() else {
            return false;
        };
        if !accepts_destination(&drag, parent.identity()) || !accepts_path_destination(&drag, &path)
        {
            return false;
        }
        let (Some(state), Some(status)) = (state_weak.upgrade(), status_weak.upgrade()) else {
            return false;
        };
        let Some(pending) = take_offer(&drag) else {
            return false;
        };
        dispatch_into_directory(&state, &status, parent, path, pending)
    });
    widget.add_controller(target);
}

pub(super) fn install(
    source_handle: &gtk::Label,
    destination: &gtk::Label,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    install_source(source_handle, {
        let state = Rc::downgrade(state);
        let selection = selection.downgrade();
        move |_, _, _| Pending::capture_selection(&state.upgrade()?, &selection.upgrade()?)
    });

    let target = gtk::DropTarget::new(u64::static_type(), gdk::DragAction::COPY);
    target.connect_accept({
        let state = state.clone();
        move |_, drop| {
            drop.actions() == gdk::DragAction::COPY
                && drop.drag().is_some_and(|drag| {
                    ACTIVE.with_borrow(|active| {
                        active.as_ref().is_some_and(|offer| {
                            is_ours(offer, &drag)
                                && offer.pending.still_current_in_other_window(&state)
                        })
                    })
                })
        }
    });
    target.connect_drop({
        let (state, status) = (state.clone(), status.clone());
        move |target, marker, _, _| {
            // The 4.0 property is available without changing gtk-rs feature
            // requirements; get_current_drop() requires the v4_4 feature.
            let Some(drop) = target.property::<Option<gdk::Drop>>("drop") else {
                return false;
            };
            if !marker.get::<u64>().is_ok_and(|value| value == OFFER)
                || drop.actions() != gdk::DragAction::COPY
            {
                return false;
            }
            let Some(drag) = drop.drag() else {
                return false;
            };
            take_offer(&drag).is_some_and(|pending| dispatch_current(&state, &status, pending))
        }
    });
    destination.add_controller(target);
    crate::system_transfer::install_drop(destination, state, status);

    let update = Rc::new({
        let (handle, state, selection) = (
            source_handle.downgrade(),
            Rc::downgrade(state),
            selection.downgrade(),
        );
        move || {
            if let (Some(handle), Some(state), Some(selection)) =
                (handle.upgrade(), state.upgrade(), selection.upgrade())
            {
                let pending = Pending::capture_selection(&state, &selection);
                handle.set_visible(pending.is_some());
                if let Some(pending) = pending {
                    if pending.items.len() == 1 {
                        handle.set_text(SOURCE);
                        handle.set_tooltip_text(Some(&format!(
                            "{SOURCE}：{}",
                            trash_ui::display_path(&pending.primary().source.name)
                        )));
                    } else {
                        let count = pending.items.len();
                        handle.set_text(&format!("{SOURCE}（{count} 项）"));
                        handle.set_tooltip_text(Some(&format!("{SOURCE}：{count} 个项目")));
                    }
                }
            }
        }
    });
    update();
    selection.connect_selected_notify(move |_| {
        // GTK notifies inline while the model refresh holds the browser mutably.
        // Observe the committed source selection only after that refresh returns.
        let update = update.clone();
        glib::idle_add_local_once(move || update());
    });
}

fn dispatch_into_folder(
    state: &Shared,
    status: &gtk::Label,
    folder: copy_ui::StashedCopy,
    pending: Pending,
) -> bool {
    if pending.items.len() == 1 {
        let item = pending.items.into_iter().next().unwrap();
        copy_ui::dispatch_drop_into_folder(state, status, folder, item.source, item.kind)
    } else {
        copy_ui::dispatch_drop_many_into_folder(state, status, folder, pending.into_sources())
    }
}

fn dispatch_into_directory(
    state: &Shared,
    status: &gtk::Label,
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    pending: Pending,
) -> bool {
    if pending.items.len() == 1 {
        let item = pending.items.into_iter().next().unwrap();
        match item.kind {
            FileKind::Regular => {
                copy_ui::dispatch_regular_copy(state, status, parent, path, item.source, false)
            }
            FileKind::Directory => {
                if parent.identity() == item.source.parent.identity() {
                    copy_ui::notice(status, "请选择不同的目标目录。同名项目不会被覆盖。");
                    return false;
                }
                copy_ui::dispatch_tree_copy(state, status, parent, path, item.source)
            }
            _ => false,
        }
    } else {
        copy_ui::dispatch_drop_many_into_current(
            state,
            status,
            parent,
            path,
            pending.into_sources(),
        )
    }
}

fn dispatch_current(state: &Shared, status: &gtk::Label, pending: Pending) -> bool {
    if !pending.still_current_in_other_window(state) {
        return false;
    }
    let target = {
        let Ok(browser) = state.try_borrow() else {
            return false;
        };
        if browser.pending.is_some() || browser.dialog_open {
            return false;
        }
        browser
            .parent
            .as_ref()
            .map(|parent| (parent.clone(), browser.path().clone()))
    };
    let Some((parent, path)) = target else {
        return false;
    };
    // true only acknowledges enqueue; the terminal receipt is separate.
    dispatch_into_directory(state, status, parent, path, pending)
}
