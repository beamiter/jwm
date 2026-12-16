//! Exact local drags with standard URI export for other applications (COPY only).
use crate::{
    Shared, copy_ui, remote_upload::SelectedSource, selection::PrimarySelectionExt, trash_ui,
};
use gtk::{gdk, glib, prelude::*};
use gtk4 as gtk;
use jwm_file_core::{FileEntry, FileKind};
use std::{
    cell::{Cell, RefCell},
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

struct Pending {
    view: Weak<RefCell<crate::Browser>>,
    selection: Option<glib::WeakRef<gtk::MultiSelection>>,
    rows: Arc<Vec<FileEntry>>,
    index: u32,
    source: copy_ui::StashedCopy,
    kind: FileKind,
}

impl Pending {
    fn capture_selection(state: &Shared, selection: &gtk::MultiSelection) -> Option<Self> {
        Self::capture(state, selection.selected(), Some(selection), None)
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
            view: Rc::downgrade(state),
            selection: selection.map(|selection| selection.downgrade()),
            rows: browser.entries.clone(),
            index,
            kind: entry.kind,
            source: copy_ui::StashedCopy {
                parent: browser.parent.as_ref()?.clone(),
                path: browser.path().clone(),
                name: entry.name.clone(),
                identity: entry.identity?,
            },
        })
    }

    fn still_current_in_other_window(&self, target: &Shared) -> bool {
        !self.view.ptr_eq(&Rc::downgrade(target)) && self.still_current()
    }

    fn still_current(&self) -> bool {
        let Some(view) = self.view.upgrade() else {
            return false;
        };
        if self.selection.as_ref().is_some_and(|selected| {
            selected
                .upgrade()
                .is_none_or(|selected| selected.selected() != self.index)
        }) {
            return false;
        }
        let Ok(browser) = view.try_borrow() else {
            return false;
        };
        browser.pending.is_none()
            && !browser.dialog_open
            && Arc::ptr_eq(&browser.entries, &self.rows)
            && browser.path() == &self.source.path
            && browser
                .parent
                .as_ref()
                .is_some_and(|parent| Arc::ptr_eq(parent, &self.source.parent))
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

pub(super) fn upload_source(drag: &gdk::Drag) -> Option<Result<SelectedSource, &'static str>> {
    ACTIVE.with_borrow(|active| {
        let offer = active.as_ref().filter(|offer| is_ours(offer, drag))?;
        let pending = &offer.pending;
        let source = &pending.source;
        Some(if pending.kind == FileKind::Regular {
            Ok(SelectedSource::observed(
                source.path.join(&source.name),
                source.parent.identity(),
                source.identity,
            ))
        } else {
            Err("请拖入要上传的本地普通文件。")
        })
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
    prepare: impl Fn(f64, f64) -> Option<Pending> + 'static,
) -> gtk::DragSource {
    let source = gtk::DragSource::new();
    source.set_actions(gdk::DragAction::COPY);
    let prepared = Rc::new(RefCell::new(None::<Pending>));
    source.connect_prepare({
        let prepared = prepared.clone();
        move |_, x, y| {
            let pending = prepare(x, y);
            let content = pending.as_ref().and_then(|pending| {
                let native = crate::system_transfer::provider(
                    &[pending.source.path.join(&pending.source.name)],
                    false,
                )
                .ok()?;
                Some(gdk::ContentProvider::new_union(&[
                    gdk::ContentProvider::for_value(&OFFER.to_value()),
                    native,
                ]))
            });
            prepared.replace(pending);
            content
        }
    });
    source.connect_drag_begin(move |_, drag| {
        if let Some(pending) = prepared.take() {
            let preview = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            preview.add_css_class("jwm-file-drag-preview");
            let icon = gtk::Image::new();
            crate::row_model::FileIcon::for_entry(pending.kind, &pending.source.name).apply(&icon);
            icon.set_pixel_size(20);
            let name = gtk::Label::new(Some(&jwm_file_core::display_native_name(
                &pending.source.name,
            )));
            name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            name.set_max_width_chars(28);
            preview.append(&icon);
            preview.append(&name);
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
            .then_some((index, bound, selection))
        }
    });

    let pressed = Rc::new(glib::WeakRef::<glib::Object>::new());
    let activate = Rc::new(Cell::new(false));
    let source = install_source(view, {
        let (state, model) = (Rc::downgrade(state), model.downgrade());
        let (pressed, activate, hit) = (pressed.clone(), activate.clone(), hit.clone());
        move |x, y| {
            activate.set(false);
            let (index, bound, selection) = hit(x, y)?;
            if pressed.upgrade().as_ref() != Some(&bound) {
                return None;
            }
            let pending = Pending::capture(
                &state.upgrade()?,
                index,
                None,
                Some((&model.upgrade()?, &bound)),
            )?;
            if !selection.is_selected(index) {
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
        let (pressed, activate, hit) = (pressed.clone(), activate.clone(), hit.clone());
        move |click, count, x, y| {
            let bound = hit(x, y).map(|(_, bound, _)| bound);
            let double_click = count == 2
                && bound.is_some()
                && pressed.upgrade() == bound
                && !click
                    .current_event_state()
                    .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK);
            pressed.set(bound.as_ref());
            activate.set(double_click && click.set_state(gtk::EventSequenceState::Claimed));
        }
    });
    click.connect_released(move |click, _, x, y| {
        if activate.replace(false)
            && let Some((index, bound, _)) = hit(x, y)
            && pressed.upgrade().as_ref() == Some(&bound)
            && let Some(view) = click.widget()
        {
            view.emit_by_name::<()>("activate", &[&index]);
        }
    });
    view.add_controller(click.clone());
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

    // Keep coordinate hit testing identical for drag-and-drop: only the picked
    // widget and its ancestors can identify the registered item child.
    fn row_ancestor(&self, view: &gtk::Widget, descendant: &gtk::Widget) -> Option<gtk::ListItem> {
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
                && identity != offer.pending.source.identity
                && identity != offer.pending.source.parent.identity()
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
            (folder.kind == FileKind::Directory
                && accepts_destination(drag, folder.source.identity))
            .then_some(ViewDrop {
                state,
                rows: folder.rows,
                folder: Some((item, folder.source)),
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
                Some((_, folder)) => copy_ui::dispatch_drop_into_folder(
                    &site.state,
                    &status,
                    folder,
                    pending.source,
                    pending.kind,
                ),
                None => dispatch_current(&site.state, &status, pending),
            })
        };
        let accepted = dispatch().unwrap_or(false);
        targets.clear_highlight();
        accepted
    });
    view.add_controller(target);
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
        move |_, _| Pending::capture_selection(&state.upgrade()?, &selection.upgrade()?)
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
                    handle.set_tooltip_text(Some(&format!(
                        "{SOURCE}：{}",
                        trash_ui::display_path(&pending.source.name)
                    )));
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
    match pending.kind {
        FileKind::Regular => {
            copy_ui::dispatch_regular_copy(state, status, parent, path, pending.source, false)
        }
        FileKind::Directory => {
            if parent.identity() == pending.source.parent.identity() {
                copy_ui::notice(status, "请选择不同的目标目录。同名项目不会被覆盖。");
                return false;
            }
            copy_ui::dispatch_tree_copy(state, status, parent, path, pending.source)
        }
        _ => false,
    }
}
