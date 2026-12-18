//! Tab-local context actions bound to one live strip presentation.
use crate::tabs::{TabId, Tabs};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
};

#[derive(PartialEq, Eq)]
struct PresentedTab {
    id: TabId,
    path: PathBuf,
    remote: Option<crate::remote_location::RemoteLocation>,
    pinned: bool,
    close: bool,
    close_others: bool,
    close_right: bool,
}

#[derive(PartialEq, Eq)]
struct Presentation {
    active: TabId,
    tabs: Vec<PresentedTab>,
    reopen: bool,
    duplicate: bool,
}

pub(super) struct Context {
    owner: Weak<()>,
    presentation: RefCell<Option<Presentation>>,
    revision: Cell<u64>,
    next_open: Cell<u64>,
    popups: RefCell<Vec<glib::WeakRef<gtk::PopoverMenu>>>,
}

impl Context {
    pub(super) fn new(owner: &Rc<()>) -> Rc<Self> {
        Rc::new(Self {
            owner: Rc::downgrade(owner),
            presentation: RefCell::new(None),
            revision: Cell::new(0),
            next_open: Cell::new(1),
            popups: RefCell::new(Vec::new()),
        })
    }

    pub(super) fn update(&self, tabs: &Tabs) {
        let next = Presentation {
            active: tabs.active_id(),
            tabs: tabs
                .iter()
                .map(|(id, path)| PresentedTab {
                    id,
                    path: path.to_path_buf(),
                    remote: tabs
                        .tab(id)
                        .and_then(|tab| tab.remote.as_ref())
                        .map(|remote| remote.location().clone()),
                    pinned: tabs.tab(id).is_some_and(|tab| tab.pinned),
                    close: tabs.can_close(id),
                    close_others: tabs.can_close_others(id),
                    close_right: tabs.can_close_right(id),
                })
                .collect(),
            reopen: tabs.can_reopen_latest(),
            duplicate: tabs.can_open_tabs(1),
        };
        if self.presentation.borrow().as_ref() == Some(&next) {
            return;
        }
        self.presentation.replace(Some(next));
        self.revision.set(self.revision.get().wrapping_add(1));
        self.popups.borrow_mut().retain(|popup| {
            if let Some(popup) = popup.upgrade() {
                popup.popdown();
                true
            } else {
                false
            }
        });
    }

    fn enabled(&self, anchor: TabId, name: &str) -> bool {
        let shown = self.presentation.borrow();
        let Some(shown) = shown.as_ref() else {
            return false;
        };
        let Some(tab) = shown.tabs.iter().find(|tab| tab.id == anchor) else {
            return false;
        };
        match name {
            "close" => tab.close,
            "close-others" => tab.close_others,
            "close-right" => tab.close_right,
            "move-window" => shown.tabs.len() > 1 && tab.remote.is_none(),
            "toggle-pin" => true,
            "reopen" => shown.reopen,
            "duplicate" => shown.duplicate,
            _ => false,
        }
    }

    fn open(
        self: &Rc<Self>,
        button: &gtk::Button,
        anchor: TabId,
        current: &Rc<RefCell<Option<gtk::PopoverMenu>>>,
        scope: &Rc<Cell<Option<u64>>>,
        x: f64,
        y: f64,
    ) {
        if self.owner.upgrade().is_none()
            || !button.is_mapped()
            || !self
                .presentation
                .borrow()
                .as_ref()
                .is_some_and(|shown| shown.tabs.iter().any(|tab| tab.id == anchor))
        {
            return;
        }
        let Some(next) = self.next_open.get().checked_add(1) else {
            return;
        };
        let token = self.next_open.replace(next);
        let revision = self.revision.get();
        let popup = current
            .borrow_mut()
            .get_or_insert_with(|| {
                let popup = jwm_content_ui::menu::from_model(None::<&gio::Menu>);
                popup.set_widget_name("jwm-files-tab-menu");
                popup.set_parent(button);
                self.popups.borrow_mut().push(popup.downgrade());
                popup.connect_closed({
                    let scope = scope.clone();
                    move |popup| {
                        let (popup, scope) = (popup.downgrade(), scope.clone());
                        glib::idle_add_local_once(move || {
                            if let Some(popup) = popup.upgrade().filter(|popup| !popup.is_visible())
                            {
                                scope.set(None);
                                popup.insert_action_group("tab", None::<&gio::SimpleActionGroup>);
                                popup.set_menu_model(None::<&gio::Menu>);
                            }
                        });
                    }
                });
                popup
            })
            .clone();
        let menu = gio::Menu::new();
        let actions = gio::SimpleActionGroup::new();
        let pin_label = if self
            .presentation
            .borrow()
            .as_ref()
            .is_some_and(|shown| shown.tabs.iter().any(|tab| tab.id == anchor && tab.pinned))
        {
            "取消固定"
        } else {
            "固定标签页"
        };
        for (name, label, forward) in [
            ("toggle-pin", pin_label, "win.toggle-pin-tab"),
            ("duplicate", "复制标签页", "win.duplicate-tab-by-id"),
            ("move-window", "移到新窗口", "win.move-tab-to-window"),
            ("close", "关闭标签页", "win.close-tab-by-id"),
            ("close-others", "关闭其他标签页", "win.close-other-tabs"),
            ("close-right", "关闭右侧标签页", "win.close-tabs-to-right"),
            ("reopen", "恢复关闭的标签页", "win.reopen-tab"),
        ] {
            menu.append(Some(label), Some(&format!("tab.{name}")));
            let action = gio::SimpleAction::new(name, None);
            action.set_enabled(self.enabled(anchor, name));
            let (context, button, popup, scope) = (
                Rc::downgrade(self),
                button.downgrade(),
                popup.downgrade(),
                scope.clone(),
            );
            action.connect_activate(move |_, _| {
                if scope.get() != Some(token) {
                    return;
                }
                scope.set(None);
                if let Some(popup) = popup.upgrade() {
                    popup.popdown();
                }
                let (context, button) = (context.clone(), button.clone());
                glib::idle_add_local_once(move || {
                    let (Some(context), Some(button)) = (context.upgrade(), button.upgrade())
                    else {
                        return;
                    };
                    if context.owner.upgrade().is_none()
                        || context.revision.get() != revision
                        || context.next_open.get() != token + 1
                        || !button.is_mapped()
                        || !context.enabled(anchor, name)
                    {
                        return;
                    }
                    let parameter =
                        (name != "reopen").then(|| anchor.action_parameter().to_variant());
                    let _ = button.activate_action(forward, parameter.as_ref());
                });
            });
            actions.add_action(&action);
        }
        scope.set(Some(token));
        popup.insert_action_group("tab", Some(&actions));
        popup.set_menu_model(Some(&menu));
        popup.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popup.popup();
    }
}

pub(super) fn install(button: &gtk::Button, id: TabId, context: &Rc<Context>) {
    let current = Rc::new(RefCell::new(None::<gtk::PopoverMenu>));
    let scope = Rc::new(Cell::new(None));
    button.connect_unmap({
        let (current, scope) = (current.clone(), scope.clone());
        move |_| {
            scope.set(None);
            if let Some(popup) = current.borrow().as_ref() {
                popup.popdown();
            }
        }
    });
    button.connect_destroy({
        let (current, scope) = (current.clone(), scope.clone());
        move |_| {
            scope.set(None);
            if let Some(popup) = current.take() {
                popup.insert_action_group("tab", None::<&gio::SimpleActionGroup>);
                popup.set_menu_model(None::<&gio::Menu>);
                popup.unparent();
            }
        }
    });
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_SECONDARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed({
        let (button, context, current, scope) = (
            button.downgrade(),
            Rc::downgrade(context),
            current.clone(),
            scope.clone(),
        );
        move |gesture, _, x, y| {
            let (Some(button), Some(context)) = (button.upgrade(), context.upgrade()) else {
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            context.open(&button, id, &current, &scope, x, y);
        }
    });
    button.add_controller(click);
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    #[cfg(test)]
    keys.set_name(Some("jwm-files-tab-context-keys"));
    keys.connect_key_pressed({
        let (button, context) = (button.downgrade(), Rc::downgrade(context));
        move |_, key, _, modifiers| {
            let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
            if !((key == gdk::Key::Menu && modifiers.is_empty())
                || (key == gdk::Key::F10 && modifiers == gdk::ModifierType::SHIFT_MASK))
            {
                return glib::Propagation::Proceed;
            }
            let (Some(button), Some(context)) = (button.upgrade(), context.upgrade()) else {
                return glib::Propagation::Proceed;
            };
            if !button.has_focus() {
                return glib::Propagation::Proceed;
            }
            context.open(
                &button,
                id,
                &current,
                &scope,
                f64::from(button.width()) / 2.0,
                f64::from(button.height()),
            );
            glib::Propagation::Stop
        }
    });
    button.add_controller(keys);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_changes_revoke_context_and_follow_model_close_capabilities() {
        let owner = Rc::new(());
        let context = Context::new(&owner);
        let mut tabs = Tabs::new("/pinned".into());
        let pinned = tabs.active_id();
        context.update(&tabs);
        let revision = context.revision.get();
        assert!(tabs.set_pinned(pinned, true));
        context.update(&tabs);
        assert!(context.revision.get() > revision);
        assert!(context.enabled(pinned, "toggle-pin"));
        assert!(!context.enabled(pinned, "close"));
        assert!(!context.enabled(pinned, "move-window"));
        assert!(tabs.new_next_at("/ordinary".into()));
        let ordinary = tabs.active_id();
        context.update(&tabs);
        assert!(!context.enabled(pinned, "close"));
        assert!(context.enabled(pinned, "close-others"));
        assert!(context.enabled(pinned, "close-right"));
        assert!(context.enabled(pinned, "move-window"));
        assert!(context.enabled(ordinary, "close"));
        assert!(!context.enabled(ordinary, "close-others"));
        let revision = context.revision.get();
        assert!(tabs.set_pinned(ordinary, true));
        context.update(&tabs);
        assert!(context.revision.get() > revision);
        for id in [pinned, ordinary] {
            assert!(!context.enabled(id, "close"));
            assert!(!context.enabled(id, "close-others"));
            assert!(!context.enabled(id, "close-right"));
            assert!(context.enabled(id, "move-window"));
        }
    }

    #[test]
    fn context_effects_follow_exact_tab_order_and_closed_history() {
        let owner = Rc::new(());
        let context = Context::new(&owner);
        let mut tabs = Tabs::new("/first".into());
        let first = tabs.active_id();
        context.update(&tabs);
        for name in [
            "close",
            "close-others",
            "close-right",
            "reopen",
            "move-window",
        ] {
            assert!(!context.enabled(first, name));
        }
        assert!(context.enabled(first, "duplicate"));
        let initial = context.revision.get();
        context.update(&tabs);
        assert_eq!(context.revision.get(), initial);
        assert!(tabs.new_next_at("/second".into()));
        let second = tabs.active_id();
        assert!(tabs.new_next_at("/third".into()));
        let third = tabs.active_id();
        context.update(&tabs);
        assert!(context.revision.get() > initial);
        assert!(context.enabled(second, "close"));
        assert!(context.enabled(second, "move-window"));
        assert!(context.enabled(second, "close-others"));
        assert!(context.enabled(second, "close-right"));
        assert!(!context.enabled(third, "close-right"));
        assert!(!context.enabled(second, "reopen"));
        assert!(tabs.close(second));
        context.update(&tabs);
        assert!(!context.enabled(second, "close"));
        assert!(!context.enabled(second, "duplicate"));
        assert!(!context.enabled(second, "move-window"));
        assert!(context.enabled(first, "reopen"));
        assert!(tabs.reopen_latest());
        context.update(&tabs);
        assert_ne!(tabs.active_id(), second);
        assert!(!context.enabled(second, "close"));
        let revision = context.revision.get();
        tabs.active_mut().path = "/new-path-in-same-tab".into();
        context.update(&tabs);
        assert!(context.revision.get() > revision);
        while tabs.can_open_tabs(1) {
            assert!(tabs.new_next());
        }
        context.update(&tabs);
        assert!(!context.enabled(tabs.active_id(), "duplicate"));
    }
}
