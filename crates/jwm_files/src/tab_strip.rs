use crate::{
    remote_location::RemoteLocation,
    tabs::{TabId, Tabs},
};
use glib::translate::ToGlibPtr;
use gtk::{glib, prelude::*};
use gtk4 as gtk;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
};

pub(super) const PINNED_CLASS: &str = "jwm-files-tab-pinned";
type Presentation = (TabId, Vec<TabLabel>, Vec<bool>, bool);

#[derive(PartialEq, Eq)]
pub(super) struct TabLabel {
    pub(super) id: TabId,
    pub(super) title: String,
    pub(super) location: String,
}

pub(super) fn describe_tabs<'a>(
    locations: impl IntoIterator<Item = (TabId, &'a Path, Option<&'a RemoteLocation>)>,
) -> Vec<TabLabel> {
    let locations: Vec<_> = locations.into_iter().collect();
    let native: Vec<_> = locations
        .iter()
        .filter(|(_, _, remote)| remote.is_none())
        .map(|(id, path, _)| (*id, path.to_path_buf()))
        .collect();
    let mut names = tab_labels(&native).into_iter();
    locations
        .into_iter()
        .map(|(id, path, remote)| {
            let (title, location) = remote.map_or_else(
                || {
                    (
                        names.next().expect("a label for each native tab"),
                        display_path(path),
                    )
                },
                |remote| (remote.label(), remote.uri()),
            );
            TabLabel {
                id,
                title,
                location,
            }
        })
        .collect()
}

struct ActiveReveal {
    scroll: glib::WeakRef<gtk::ScrolledWindow>,
    buttons: glib::WeakRef<gtk::Box>,
    target: RefCell<Option<(u64, glib::WeakRef<gtk::Box>)>>,
    version: Cell<u64>,
    pending: Cell<Option<u64>>,
}

impl ActiveReveal {
    fn request(self: &Rc<Self>) {
        const LAYOUT_FRAMES: u8 = 24;
        let ticket = self.version.get().wrapping_add(1);
        self.version.set(ticket);
        let Some(scroll) = self.scroll.upgrade().filter(|scroll| scroll.is_mapped()) else {
            return;
        };
        if self.pending.get().is_some() || self.target.borrow().is_none() {
            return;
        }
        self.pending.set(Some(ticket));
        let weak = Rc::downgrade(self);
        let version = Cell::new(ticket);
        let first_frame = Cell::new(true);
        let remaining = Cell::new(LAYOUT_FRAMES);
        scroll.add_tick_callback(move |scroll, _| {
            let Some(reveal) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if reveal.pending.get() != Some(ticket) {
                return glib::ControlFlow::Break;
            }
            let stop = || {
                reveal.pending.set(None);
                glib::ControlFlow::Break
            };
            let current_version = reveal.version.get();
            if version.replace(current_version) != current_version {
                first_frame.set(true);
                remaining.set(LAYOUT_FRAMES);
            }
            if !scroll.is_mapped() || remaining.get() == 0 {
                return stop();
            }
            remaining.set(remaining.get() - 1);
            if first_frame.replace(false) {
                return glib::ControlFlow::Continue;
            }
            let (Some(buttons), Some((id, item))) = (
                reveal.buttons.upgrade(),
                reveal
                    .target
                    .borrow()
                    .as_ref()
                    .map(|(id, item)| (*id, item.upgrade())),
            ) else {
                return stop();
            };
            let Some(item) = item else { return stop() };
            if !item.is_mapped()
                || item.parent().as_ref() != Some(buttons.upcast_ref())
                || item_tab_id(&item) != Some(id)
            {
                return stop();
            }
            let Some(bounds) = item.compute_bounds(&buttons) else {
                return glib::ControlFlow::Continue;
            };
            let adjustment = scroll.hadjustment();
            let page = adjustment.page_size();
            let left = f64::from(bounds.x());
            let width = f64::from(bounds.width());
            let right = left + width;
            if page <= 0.0 || width <= 0.0 || right > adjustment.upper() + 1.0 {
                return glib::ControlFlow::Continue;
            }
            let current = adjustment.value();
            let target = if width >= page {
                current.clamp(left, right - page)
            } else if left < current {
                left
            } else if right > current + page {
                right - page
            } else {
                current
            };
            let maximum = (adjustment.upper() - page).max(adjustment.lower());
            if target > maximum + 1.0 {
                return glib::ControlFlow::Continue;
            }
            adjustment.set_value(target.clamp(adjustment.lower(), maximum));
            stop()
        });
    }
}

struct TabDrag {
    owner: Weak<()>,
    tab: TabId,
}

fn dragged_tab(value: &glib::Value, owner: &Weak<()>, target: TabId) -> Option<TabId> {
    owner.upgrade()?;
    let boxed = value.get::<glib::BoxedAnyObject>().ok()?;
    let token = boxed.try_borrow::<TabDrag>().ok()?;
    (Weak::ptr_eq(owner, &token.owner) && token.tab != target).then_some(token.tab)
}

fn tab_id(button: &gtk::Button) -> Option<u64> {
    button.action_target_value()?.get()
}

fn item_button(item: &gtk::Box) -> Option<gtk::Button> {
    item.first_child()?.downcast::<gtk::Button>().ok()
}

fn item_close_button(item: &gtk::Box) -> Option<gtk::Button> {
    item.first_child()?
        .next_sibling()?
        .downcast::<gtk::Button>()
        .ok()
}

fn item_tab_id(item: &gtk::Box) -> Option<u64> {
    tab_id(&item_button(item)?)
}

fn tab_button_parts(button: &gtk::Button) -> Option<(gtk::Image, gtk::Label)> {
    let content = button.child()?.downcast::<gtk::Box>().ok()?;
    let pin_icon = content.first_child()?.downcast::<gtk::Image>().ok()?;
    let label = pin_icon.next_sibling()?.downcast::<gtk::Label>().ok()?;
    Some((pin_icon, label))
}

fn schedule_tab_action(button: &gtk::Button, name: &'static str, parameter: glib::Variant) {
    let button = button.downgrade();
    // A reorder or close can move the button delivering the input event.
    // Let GTK finish that event before changing its widget hierarchy.
    glib::idle_add_local_once(move || {
        if let Some(button) = button.upgrade().filter(|button| button.is_mapped()) {
            let _ = button.activate_action(name, Some(&parameter));
        }
    });
}

fn install_tab_input(button: &gtk::Button, id: TabId, owner: &Rc<()>) {
    let source = gtk::DragSource::new();
    source.set_actions(gtk::gdk::DragAction::MOVE);
    source.connect_prepare({
        let (owner, button) = (Rc::downgrade(owner), button.downgrade());
        move |_, _, _| {
            owner.upgrade()?;
            let button = button.upgrade()?;
            if !button.is_mapped() || button.parent().is_none() {
                return None;
            }
            let token = glib::BoxedAnyObject::new(TabDrag {
                owner: owner.clone(),
                tab: id,
            });
            Some(gtk::gdk::ContentProvider::for_value(&token.to_value()))
        }
    });
    button.add_controller(source);
    let target = gtk::DropTarget::new(
        glib::BoxedAnyObject::static_type(),
        gtk::gdk::DragAction::MOVE,
    );
    target.connect_drop({
        let (owner, button) = (Rc::downgrade(owner), button.downgrade());
        move |_, value, x, _| {
            let Some(source) = dragged_tab(value, &owner, id) else {
                return false;
            };
            let Some(button) = button.upgrade().filter(|button| button.is_mapped()) else {
                return false;
            };
            let Some(item_box) = button.parent() else {
                return false;
            };
            let Some(parent) = item_box.parent() else {
                return false;
            };
            let mut child = parent.first_child();
            let mut source_pinned = None;
            while let Some(widget) = child {
                child = widget.next_sibling();
                if let Some(candidate) = widget
                    .downcast_ref::<gtk::Box>()
                    .and_then(item_button)
                    .filter(|candidate| tab_id(candidate) == Some(source.action_parameter()))
                {
                    source_pinned = Some(candidate.has_css_class(PINNED_CLASS));
                }
            }
            if source_pinned != Some(button.has_css_class(PINNED_CLASS)) {
                return false;
            }
            let after = x >= f64::from(button.width()) / 2.0;
            let action = (source.action_parameter(), id.action_parameter(), after).to_variant();
            schedule_tab_action(&button, "win.move-tab", action);
            true
        }
    });
    button.add_controller(target);
    let middle = gtk::GestureClick::new();
    middle.set_button(2);
    middle.set_propagation_phase(gtk::PropagationPhase::Capture);
    middle.connect_pressed({
        let button = button.downgrade();
        move |gesture, _, _, _| {
            let Some(button) = button.upgrade().filter(|button| button.is_mapped()) else {
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if button.has_css_class(PINNED_CLASS) {
                return;
            }
            schedule_tab_action(
                &button,
                "win.close-tab-by-id",
                id.action_parameter().to_variant(),
            );
        }
    });
    button.add_controller(middle);
}

fn install_tab_file_drop(
    button: &gtk::Button,
    raw_id: u64,
    state_weak: &Weak<RefCell<crate::Browser>>,
    status_weak: &glib::WeakRef<gtk::Label>,
) {
    let (Some(state), Some(status)) = (state_weak.upgrade(), status_weak.upgrade()) else {
        return;
    };
    let resolve_state = state_weak.clone();
    crate::drop_copy_ui::install_dynamic_path_drop(
        button,
        move || {
            let state = resolve_state.upgrade()?;
            let browser = state.try_borrow().ok()?;
            let (id, path) = browser
                .tabs
                .iter()
                .find(|(id, _)| id.action_parameter() == raw_id)?;
            if browser
                .tabs
                .tab(id)
                .is_some_and(|tab| tab.remote.is_some() || tab.knowledge.active)
            {
                return None;
            }
            Some(path.to_path_buf())
        },
        &state,
        &status,
    );
}

fn display_path(path: &Path) -> String {
    jwm_file_core::display_native_name(path.as_os_str())
}

fn suffix(path: &Path, depth: usize) -> String {
    let mut tail = path.components().rev().take(depth).collect::<Vec<_>>();
    if tail.is_empty() {
        return display_path(path);
    }
    tail.reverse();
    let tail: PathBuf = tail
        .into_iter()
        .map(|segment| segment.as_os_str())
        .collect();
    display_path(&tail)
}

pub(super) fn tab_labels(paths: &[(TabId, PathBuf)]) -> Vec<String> {
    let mut labels: Vec<_> = paths.iter().map(|(_, path)| suffix(path, 1)).collect();
    let counts: Vec<_> = paths
        .iter()
        .map(|(_, path)| path.components().count())
        .collect();
    for depth in 2..=counts.iter().copied().max().unwrap_or_default() {
        let previous = labels.clone();
        let mut changed = false;
        for (index, label) in labels.iter_mut().enumerate() {
            if counts[index] >= depth
                && previous
                    .iter()
                    .enumerate()
                    .any(|(peer, name)| peer != index && name == &previous[index])
            {
                *label = suffix(&paths[index].1, depth);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // Repeated paths can represent distinct navigation histories. Give them
    // a stable numeric marker without deriving any actions from the label.
    let previous = labels.clone();
    for (index, label) in labels.iter_mut().enumerate() {
        if previous
            .iter()
            .enumerate()
            .any(|(peer, name)| peer != index && name == &previous[index])
        {
            *label = format!(
                "〔{}〕{}",
                paths[index].0.action_parameter(),
                previous[index]
            );
        }
    }
    labels
}

// GTK's stable C API exposes this from 4.0. gtk4-rs's convenience
// wrapper is gated at 4.10. Keep the existing library floor.
#[link(name = "gtk-4")]
unsafe extern "C" {
    fn gtk_accessible_update_state_value(
        accessible: *mut gtk::ffi::GtkAccessible,
        number: std::ffi::c_int,
        states: *mut gtk::ffi::GtkAccessibleState,
        values: *const glib::gobject_ffi::GValue,
    );

    #[cfg(test)]
    fn gtk_test_accessible_check_state(
        accessible: *mut gtk::ffi::GtkAccessible,
        state: gtk::ffi::GtkAccessibleState,
        ...
    ) -> *mut std::ffi::c_char;
}

fn set_selected(button: &gtk::Button, selected: bool) {
    let mut state = gtk::ffi::GTK_ACCESSIBLE_STATE_SELECTED;
    // GTK encodes optional booleans as gint: -1 undefined, 0 false, 1 true.
    let value = i32::from(selected).to_value();
    // SAFETY: button implements GtkAccessible and stays live. Both arrays
    // have exactly one valid value; GTK borrows them for the call only.
    unsafe {
        gtk_accessible_update_state_value(
            button.as_ptr().cast(),
            1,
            &mut state,
            value.to_glib_none().0,
        );
    }
}

fn install_wheel_scrolling(scroll: &gtk::ScrolledWindow) {
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
    let adjustment = scroll.hadjustment();
    wheel.connect_scroll(move |controller, horizontal, vertical| {
        let direction = controller
            .current_event()
            .and_then(|event| event.downcast::<gtk::gdk::ScrollEvent>().ok())
            .map(|event| event.direction());
        // Leave horizontal wheels, trackpad gestures and Shift+wheel to GTK.
        if horizontal != 0.0
            || controller
                .current_event_state()
                .contains(gtk::gdk::ModifierType::SHIFT_MASK)
            || !matches!(
                direction,
                Some(gtk::gdk::ScrollDirection::Up | gtk::gdk::ScrollDirection::Down)
            )
        {
            return glib::Propagation::Proceed;
        }
        let lower = adjustment.lower();
        let upper = (adjustment.upper() - adjustment.page_size()).max(lower);
        let current = adjustment.value();
        let step = if controller
            .widget()
            .is_some_and(|widget| widget.direction() == gtk::TextDirection::Rtl)
        {
            -48.0
        } else {
            48.0
        };
        let target = (current + vertical * step).clamp(lower, upper);
        if target == current {
            return glib::Propagation::Proceed;
        }
        adjustment.set_value(target);
        glib::Propagation::Stop
    });
    scroll.add_controller(wheel);
}

#[cfg(test)]
pub(super) fn assert_selected(button: &gtk::Button, selected: bool) {
    // SAFETY: GTK expects a single promoted gint for its SELECTED state.
    // A non-null diagnostic is a newly allocated string owned by the caller.
    let failure: Option<glib::GString> = unsafe {
        glib::translate::from_glib_full(gtk_test_accessible_check_state(
            button.as_ptr().cast(),
            gtk::ffi::GTK_ACCESSIBLE_STATE_SELECTED,
            i32::from(selected),
        ))
    };
    assert!(
        failure.is_none(),
        "tab a11y selected={selected}: {failure:?}"
    );
}

type FileDropTarget = (Weak<RefCell<crate::Browser>>, glib::WeakRef<gtk::Label>);

pub(super) struct TabStrip {
    pub(super) container: gtk::Box,
    pub(super) pin_current: gtk::gio::SimpleAction,
    pub(super) switcher: crate::tab_switcher::Switcher,
    close: gtk::Button,
    close_guard: gtk::Box,
    buttons: gtk::Box,
    shown: RefCell<Option<Presentation>>,
    owner: Rc<()>,
    context: Rc<crate::tab_context::Context>,
    reveal: Rc<ActiveReveal>,
    knowledge: RefCell<Option<Rc<crate::knowledge_ui::View>>>,
    file_drop: RefCell<Option<FileDropTarget>>,
}

impl TabStrip {
    pub(super) fn new() -> Self {
        let container = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        container.set_margin_start(8);
        container.set_margin_end(8);
        container.set_visible(false);
        let buttons = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(2)
            .accessible_role(gtk::AccessibleRole::TabList)
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .child(&buttons)
            .build();
        scroll.set_widget_name("jwm-files-tab-strip-scroll");
        install_wheel_scrolling(&scroll);
        // Double-clicking empty space in the tab strip opens a new tab.
        {
            let dbl = gtk::GestureClick::new();
            dbl.set_button(gtk::gdk::BUTTON_PRIMARY);
            let scroll_weak = scroll.downgrade();
            dbl.connect_pressed(move |gesture, count, x, y| {
                if count != 2 {
                    return;
                }
                let Some(scroll) = scroll_weak.upgrade() else {
                    return;
                };
                let mut hit = scroll.pick(x, y, gtk::PickFlags::DEFAULT);
                let mut on_tab = false;
                while let Some(widget) = hit {
                    if widget.has_css_class("jwm-tab-item") {
                        on_tab = true;
                        break;
                    }
                    if widget == *scroll.upcast_ref::<gtk::Widget>() {
                        break;
                    }
                    hit = widget.parent();
                }
                if !on_tab {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    let _ = WidgetExt::activate_action(&scroll, "win.new-tab", None);
                }
            });
            scroll.add_controller(dbl);
        }
        let reveal = Rc::new(ActiveReveal {
            scroll: scroll.downgrade(),
            buttons: buttons.downgrade(),
            target: RefCell::new(None),
            version: Cell::new(0),
            pending: Cell::new(None),
        });
        scroll.connect_map({
            let reveal = reveal.clone();
            move |_| reveal.request()
        });
        scroll.connect_unmap({
            let reveal = reveal.clone();
            move |_| reveal.pending.set(None)
        });
        scroll.hadjustment().connect_page_size_notify({
            let reveal = Rc::downgrade(&reveal);
            move |_| {
                if let Some(reveal) = reveal.upgrade() {
                    reveal.request();
                }
            }
        });
        container.append(&scroll);
        let switcher = crate::tab_switcher::Switcher::new();
        switcher.button.add_css_class("jwm-tab-control");
        switcher.button.set_has_frame(false);
        container.append(&switcher.button);
        let add = gtk::Button::from_icon_name("list-add-symbolic");
        add.add_css_class("jwm-tab-control");
        add.set_has_frame(false);
        add.set_action_name(Some("win.new-tab"));
        add.set_tooltip_text(Some("新建标签页（Ctrl+T）"));
        container.append(&add);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("jwm-tab-control");
        close.set_has_frame(false);
        close.set_action_name(Some("win.close-tab"));
        close.set_tooltip_text(Some("关闭当前标签页（Ctrl+W）"));
        // GtkActionHelper may update the button's own sensitivity when the
        // window action is installed. A non-action parent keeps model policy
        // authoritative even across action-group changes.
        let close_guard = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        close_guard.append(&close);
        container.append(&close_guard);
        let pin_current =
            gtk::gio::SimpleAction::new_stateful("pin-current-tab", None, &false.to_variant());
        let owner = Rc::new(());
        let context = crate::tab_context::Context::new(&owner);
        Self {
            container,
            pin_current,
            switcher,
            close,
            close_guard,
            buttons,
            shown: RefCell::new(None),
            owner,
            context,
            reveal,
            knowledge: RefCell::new(None),
            file_drop: RefCell::new(None),
        }
    }

    pub(super) fn set_file_drop(&self, state: &crate::Shared, status: &gtk::Label) {
        let pair = (Rc::downgrade(state), status.downgrade());
        self.file_drop.replace(Some(pair.clone()));
        let mut child = self.buttons.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Ok(item) = widget.downcast::<gtk::Box>()
                && let Some(button) = item_button(&item)
                && let Some(raw_id) = tab_id(&button)
            {
                install_tab_file_drop(&button, raw_id, &pair.0, &pair.1);
            }
        }
    }

    pub(super) fn set_knowledge(&self, knowledge: Rc<crate::knowledge_ui::View>) {
        self.knowledge.replace(Some(knowledge));
    }

    pub(super) fn sync(&self, tabs: &Tabs) {
        if let Some(knowledge) = self.knowledge.borrow().as_ref() {
            knowledge.sync(tabs);
        }
        self.context.update(tabs);
        let active = tabs.active_id();
        let active_changed = self
            .shown
            .borrow()
            .as_ref()
            .is_some_and(|(previous, ..)| *previous != active);
        if active_changed
            && let Some(owner) = self
                .container
                .root()
                .and_downcast::<gtk::ApplicationWindow>()
        {
            crate::preview_ui::active_tab_changed(&owner, active);
        }
        let mut paths = describe_tabs(tabs.iter().map(|(id, path)| {
            (
                id,
                path,
                tabs.tab(id)
                    .and_then(|tab| tab.remote.as_ref())
                    .map(|remote| remote.location()),
            )
        }));
        for entry in &mut paths {
            if tabs.tab(entry.id).is_some_and(|tab| tab.knowledge.active) {
                entry.title = format!("知识库 · {}", entry.title);
            }
        }
        let pinned = paths
            .iter()
            .map(|entry| tabs.tab(entry.id).is_some_and(|tab| tab.pinned))
            .collect::<Vec<_>>();
        let active_pinned = tabs.tab(active).is_some_and(|tab| tab.pinned);
        if self
            .pin_current
            .state()
            .and_then(|state| state.get::<bool>())
            != Some(active_pinned)
        {
            self.pin_current.set_state(&active_pinned.to_variant());
        }
        let next = (active, paths, pinned, tabs.can_close(active));
        if self.shown.borrow().as_ref() == Some(&next) {
            return;
        }
        self.switcher.update(tabs);
        let mut existing = Vec::new();
        let mut child = self.buttons.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Ok(item) = widget.downcast::<gtk::Box>() {
                if let Some(id) = item_tab_id(&item)
                    && next
                        .1
                        .iter()
                        .any(|wanted| wanted.id.action_parameter() == id)
                {
                    existing.push((id, item));
                } else {
                    self.buttons.remove(&item);
                }
            }
        }
        let multi_tabs = next.1.len() > 1;
        let mut previous = None::<gtk::Box>;
        for (
            TabLabel {
                id,
                title: name,
                location,
            },
            pinned,
        ) in next.1.iter().zip(&next.2)
        {
            let item = existing
                .iter()
                .find(|(existing, _)| *existing == id.action_parameter())
                .map(|(_, item)| item.clone())
                .unwrap_or_else(|| {
                    let item = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                    item.add_css_class("jwm-tab-item");
                    let content = gtk::Box::new(gtk::Orientation::Horizontal, 5);
                    let pin_icon = gtk::Image::from_icon_name("view-pin-symbolic");
                    pin_icon.set_pixel_size(13);
                    pin_icon.add_css_class("jwm-tab-pin-icon");
                    pin_icon.set_visible(false);
                    let label = gtk::Label::new(None);
                    label.set_max_width_chars(22);
                    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                    content.append(&pin_icon);
                    content.append(&label);
                    let button = gtk::Button::builder()
                        .child(&content)
                        .has_frame(false)
                        .accessible_role(gtk::AccessibleRole::Tab)
                        .build();
                    button.add_css_class("jwm-tab");
                    button.set_action_target_value(Some(&id.action_parameter().to_variant()));
                    button.set_action_name(Some("win.activate-tab"));
                    install_tab_input(&button, *id, &self.owner);
                    if let Some((state_weak, status_weak)) = self.file_drop.borrow().as_ref() {
                        install_tab_file_drop(
                            &button,
                            id.action_parameter(),
                            state_weak,
                            status_weak,
                        );
                    }
                    crate::tab_context::install(&button, *id, &self.context);
                    let close_btn = gtk::Button::from_icon_name("window-close-symbolic");
                    close_btn.add_css_class("flat");
                    close_btn.add_css_class("jwm-tab-close");
                    close_btn.set_valign(gtk::Align::Center);
                    close_btn.set_tooltip_text(Some("关闭此标签页"));
                    close_btn.set_action_target_value(Some(&id.action_parameter().to_variant()));
                    close_btn.set_action_name(Some("win.close-tab-by-id"));
                    crate::browser_chrome::accessible_text(&close_btn, "关闭标签页", None);
                    item.append(&button);
                    item.append(&close_btn);
                    self.buttons.append(&item);
                    item
                });
            let Some(button) = item_button(&item) else {
                continue;
            };
            if let Some((pin_icon, label)) = tab_button_parts(&button) {
                pin_icon.set_visible(*pinned);
                // Long names keep enough room to read before the strip scrolls.
                label.set_width_chars(name.chars().count().min(12) as i32);
                label.set_text(name);
            }
            if let Some(close_btn) = item_close_button(&item) {
                close_btn.set_visible(!*pinned && multi_tabs);
            }
            let current = *id == active;
            let path_text = location;
            let tooltip = match (current, *pinned) {
                (true, true) => format!("当前固定标签页：{path_text}"),
                (false, true) => format!("固定标签页：{path_text}"),
                (true, false) => format!("当前标签页：{path_text}"),
                (false, false) => path_text.clone(),
            };
            if *pinned {
                button.add_css_class(PINNED_CLASS);
                item.add_css_class("jwm-tab-item-pinned");
            } else {
                button.remove_css_class(PINNED_CLASS);
                item.remove_css_class("jwm-tab-item-pinned");
            }
            button.set_tooltip_text(Some(&tooltip));
            set_selected(&button, current);
            if current {
                button.add_css_class("suggested-action");
                button.add_css_class("jwm-tab-active");
                item.add_css_class("jwm-tab-item-active");
                self.reveal
                    .target
                    .replace(Some((id.action_parameter(), item.downgrade())));
            } else {
                button.remove_css_class("suggested-action");
                button.remove_css_class("jwm-tab-active");
                item.remove_css_class("jwm-tab-item-active");
            }
            self.buttons.reorder_child_after(&item, previous.as_ref());
            previous = Some(item);
        }
        self.close_guard.set_sensitive(next.3);
        self.close.set_sensitive(next.3);
        self.container
            .set_visible(next.1.len() > 1 || next.2.iter().any(|pinned| *pinned));
        self.shown.replace(Some(next));
        self.reveal.request();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_token_rejects_foreign_owner_type_self_and_retired_strip() {
        let owner = Rc::new(());
        let weak = Rc::downgrade(&owner);
        let source = TabId::from_action_parameter(1);
        let target = TabId::from_action_parameter(2);
        let foreign_owner = Rc::new(());
        let value = glib::BoxedAnyObject::new(TabDrag {
            owner: weak.clone(),
            tab: source,
        })
        .to_value();
        assert_eq!(dragged_tab(&value, &weak, target), Some(source));
        assert_eq!(dragged_tab(&value, &weak, source), None);
        assert_eq!(
            dragged_tab(&value, &Rc::downgrade(&foreign_owner), target),
            None
        );
        assert_eq!(dragged_tab(&"foreign text".to_value(), &weak, target), None);
        assert_eq!(
            dragged_tab(
                &glib::BoxedAnyObject::new("foreign boxed data").to_value(),
                &weak,
                target
            ),
            None
        );
        drop(owner);
        assert_eq!(dragged_tab(&value, &weak, target), None);
    }

    #[test]
    #[ignore = "requires a private GTK display for tab widgets"]
    fn reorder_activation_and_background_close_keep_surviving_tab_widgets() {
        gtk::init().unwrap();
        let mut tabs = Tabs::new("/first".into());
        let first = tabs.active_id();
        assert!(tabs.new_next());
        let second = tabs.active_id();
        assert!(tabs.new_next());
        let third = tabs.active_id();
        let strip = TabStrip::new();
        strip.sync(&tabs);
        let widgets = || {
            let mut buttons = Vec::new();
            let mut child = strip.buttons.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                let item = widget.downcast::<gtk::Box>().unwrap();
                let button = item_button(&item).unwrap();
                buttons.push((tab_id(&button).unwrap(), button, item));
            }
            buttons
        };
        let original = widgets();
        assert!(tabs.move_tab(first, third, true));
        strip.sync(&tabs);
        assert_eq!(
            widgets().iter().map(|(id, ..)| *id).collect::<Vec<_>>(),
            [
                second.action_parameter(),
                third.action_parameter(),
                first.action_parameter()
            ]
        );
        assert!(tabs.activate(second));
        strip.sync(&tabs);
        assert!(tabs.close(first));
        strip.sync(&tabs);
        for (id, button, _) in widgets() {
            assert_eq!(
                original.iter().find(|(old, ..)| *old == id).unwrap().1,
                button
            );
            assert_eq!(
                button.has_css_class("suggested-action"),
                id == second.action_parameter()
            );
        }
        assert!(
            original
                .iter()
                .find(|(id, ..)| *id == first.action_parameter())
                .unwrap()
                .2
                .parent()
                .is_none()
        );
        assert_eq!(tabs.active_id(), second);
    }

    #[test]
    #[ignore = "requires a private GTK display for tab widgets"]
    fn pinned_strip_marks_a11y_name_and_keeps_the_only_tab_visible() {
        gtk::init().unwrap();
        let mut tabs = Tabs::new("/pinned".into());
        let pinned = tabs.active_id();
        let strip = TabStrip::new();
        strip.sync(&tabs);
        assert!(!strip.container.is_visible());
        assert!(tabs.set_pinned(pinned, true));
        strip.sync(&tabs);
        assert!(strip.container.is_visible());
        assert_eq!(strip.pin_current.state().unwrap().get::<bool>(), Some(true));
        assert!(!strip.close.is_sensitive());
        let item = strip
            .buttons
            .first_child()
            .unwrap()
            .downcast::<gtk::Box>()
            .unwrap();
        let button = item_button(&item).unwrap();
        let (pin_icon, label) = tab_button_parts(&button).unwrap();
        assert!(button.has_css_class(PINNED_CLASS));
        assert!(pin_icon.is_visible());
        assert_eq!(label.text(), "pinned");
        assert!(!item_close_button(&item).unwrap().is_visible());
        assert_eq!(
            button.tooltip_text().as_deref(),
            Some("当前固定标签页：/pinned")
        );
        assert_selected(&button, true);
        assert!(tabs.new_next_at("/ordinary".into()));
        strip.sync(&tabs);
        assert_eq!(
            strip.pin_current.state().unwrap().get::<bool>(),
            Some(false)
        );
        assert!(strip.close.is_sensitive());
        assert_eq!(
            button.tooltip_text().as_deref(),
            Some("固定标签页：/pinned")
        );
        assert!(tabs.activate(pinned));
        strip.sync(&tabs);
        assert!(!strip.close.is_sensitive());
        assert!(tabs.set_pinned(pinned, false));
        strip.sync(&tabs);
        assert!(!button.has_css_class(PINNED_CLASS));
        assert!(!pin_icon.is_visible());
        assert_eq!(label.text(), "pinned");
        assert!(item_close_button(&item).unwrap().is_visible());
        assert!(strip.close.is_sensitive());
    }

    #[test]
    fn colliding_basenames_gain_only_the_context_they_need() {
        let paths = ["/work/jwm/src", "/work/companion/src", "/var/tmp/dist"];
        let paths = paths
            .into_iter()
            .enumerate()
            .map(|(n, p)| (TabId::from_action_parameter(n as u64 + 1), PathBuf::from(p)))
            .collect::<Vec<_>>();
        assert_eq!(tab_labels(&paths), ["jwm/src", "companion/src", "dist"]);
    }

    #[test]
    fn identical_paths_keep_distinct_stable_visual_ids() {
        let paths = ["/work/src", "/work/src", "/other/src"];
        let paths = paths
            .into_iter()
            .enumerate()
            .map(|(n, p)| (TabId::from_action_parameter(n as u64 + 1), PathBuf::from(p)))
            .collect::<Vec<_>>();
        let names = tab_labels(&paths);
        assert!(names[0].starts_with("〔1〕"));
        assert!(names[1].starts_with("〔2〕"));
        assert_eq!(names[2], "other/src");
    }

    #[test]
    fn native_basename_labels_remain_distinct_without_numeric_markers() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let paths = [
            PathBuf::from(OsStr::from_bytes(b"/work/raw-\x80")),
            PathBuf::from("/work/raw-�"),
            PathBuf::from(r"/work/raw-\x80"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, path)| (TabId::from_action_parameter(index as u64 + 1), path))
        .collect::<Vec<_>>();
        assert_eq!(tab_labels(&paths), [r"raw-\x80", "raw-�", r"raw-\\x80"]);
    }
}
