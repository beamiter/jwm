//! Folder actions and keyboard routing for the primary view's context menus.
use crate::{
    Browser, Shared, context_scope::Scope, drop_copy_ui::FolderRowTargets, primary_list,
    row_context, row_model::FileRowModel,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

fn create_menu(
    view: &gtk::Widget,
    views: &glib::WeakRef<gtk::Stack>,
    state: &Weak<RefCell<Browser>>,
    model: &FileRowModel,
    scope: &Rc<Cell<Option<Scope>>>,
) -> gtk::PopoverMenu {
    let menu = gio::Menu::new();
    let actions = gio::SimpleActionGroup::new();
    let popup = jwm_content_ui::menu::from_model(None::<&gio::Menu>);
    popup.set_widget_name("jwm-files-folder-menu");
    popup.set_parent(view);
    let create_section = gio::Menu::new();
    let select_section = gio::Menu::new();
    let tools_section = gio::Menu::new();
    let entries: &[(&str, &str, &gio::Menu)] = &[
        ("paste-file", "粘贴", &create_section),
        ("new-folder", "新建文件夹", &create_section),
        ("new-file", "新建文件…", &create_section),
        ("new-symlink", "新建符号链接…", &create_section),
        ("select-all", "全选（Ctrl+A）", &select_section),
        ("invert-selection", "反选（Ctrl+I）", &select_section),
        (
            "select-by-pattern",
            "按通配符选择…（Ctrl+M）",
            &select_section,
        ),
        ("show-hidden", "切换隐藏项（Ctrl+H）", &select_section),
        ("folder-terminal", "在此处打开终端", &tools_section),
        ("knowledge-add-root", "加入知识空间…", &tools_section),
        ("refresh", "刷新", &tools_section),
    ];
    for &(name, label, section) in entries {
        section.append(Some(label), Some(&format!("folder.{name}")));
        let action = gio::SimpleAction::new(name, None);
        let (popup, view, views, state, model, scope) = (
            popup.downgrade(),
            view.downgrade(),
            views.clone(),
            state.clone(),
            model.downgrade(),
            scope.clone(),
        );
        action.connect_activate(move |_, _| {
            let Some(expected) = scope.take() else { return };
            if let Some(popup) = popup.upgrade() {
                popup.popdown();
            }
            let (Some(view), Some(state), Some(model)) =
                (view.upgrade(), state.upgrade(), model.upgrade())
            else {
                return;
            };
            if !view.is_mapped() {
                return;
            }
            crate::focus_current_view(&views);
            let current = Scope::observe(&state.borrow(), &model);
            if current.is_some_and(|current| expected.matches(&current)) {
                let _ = view.activate_action(&format!("win.{name}"), None);
            }
        });
        actions.add_action(&action);
    }
    menu.append_section(None, &create_section);
    menu.append_section(None, &select_section);
    menu.append_section(None, &tools_section);
    popup.insert_action_group("folder", Some(&actions));
    popup.set_menu_model(Some(&menu));
    popup.connect_closed({
        let scope = Rc::downgrade(scope);
        move |popup| {
            let (popup, scope) = (popup.downgrade(), scope.clone());
            // GTK can close the menu during its button activation signal.
            glib::idle_add_local_once(move || {
                if let (Some(popup), Some(scope)) = (popup.upgrade(), scope.upgrade())
                    && !popup.is_visible()
                {
                    scope.take();
                }
            });
        }
    });
    popup
}

fn folder_opener(
    view: &gtk::Widget,
    views: &gtk::Stack,
    state: &Shared,
    model: &FileRowModel,
    rows: Rc<FolderRowTargets>,
) -> impl Fn(gdk::Rectangle, Option<&gtk::GestureClick>) + Clone + 'static {
    let popup = Rc::new(RefCell::new(None::<gtk::PopoverMenu>));
    let scope = Rc::new(Cell::new(None));
    let dismiss = {
        let (popup, scope) = (Rc::downgrade(&popup), scope.clone());
        move || {
            scope.take();
            if let Some(popup) = popup.upgrade().and_then(|popup| popup.borrow().clone()) {
                popup.popdown();
            }
        }
    };
    view.connect_unmap({
        let dismiss = dismiss.clone();
        move |_| dismiss()
    });
    model.connect_items_changed(move |_, _, _, _| dismiss());
    view.connect_destroy({
        let (popup, scope) = (popup.clone(), scope.clone());
        move |_| {
            scope.take();
            if let Some(popup) = popup.take() {
                popup.unparent();
            }
        }
    });
    let open = {
        let (view, views, state, model) = (
            view.downgrade(),
            views.downgrade(),
            Rc::downgrade(state),
            model.downgrade(),
        );
        move |point: gdk::Rectangle, gesture: Option<&gtk::GestureClick>| {
            let (Some(view), Some(browser), Some(model)) =
                (view.upgrade(), state.upgrade(), model.upgrade())
            else {
                return;
            };
            let Some(folder) = Scope::observe(&browser.borrow(), &model) else {
                return;
            };
            if let Some(gesture) = gesture {
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
            if popup.borrow().as_ref().is_some_and(WidgetExt::is_visible) {
                return;
            }
            crate::focus_current_view(&views);
            let popup = popup
                .borrow_mut()
                .get_or_insert_with(|| create_menu(&view, &views, &state, &model, &scope))
                .clone();
            scope.set(Some(folder));
            popup.set_pointing_to(Some(&point));
            popup.popup();
        }
    };
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_SECONDARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed({
        let (view, open) = (view.downgrade(), open.clone());
        move |gesture, _, x, y| {
            let Some(view) = view.upgrade() else { return };
            let Some(hit) = view.pick(x, y, gtk::PickFlags::DEFAULT) else {
                return;
            };
            // Compact icon tiles leave canvas inside GTK's uniform cells.
            // Match file dragging and marquee selection at the registered
            // content boundary, while keeping the list's full-row menus.
            // Popovers parented to the view own their own pointer events.
            if hit.is::<gtk::Popover>() || hit.ancestor(gtk::Popover::static_type()).is_some() {
                return;
            }
            let background = if view.is::<gtk::GridView>() {
                rows.row_ancestor(&view, &hit).is_none()
            } else {
                hit == view
            };
            if background {
                open(gdk::Rectangle::new(x as i32, y as i32, 1, 1), Some(gesture));
            }
        }
    });
    view.add_controller(click);
    open
}

pub(super) fn install(
    views: &gtk::Stack,
    empty_panel: &gtk::Box,
    primary: [(&gtk::Widget, &Rc<FolderRowTargets>); 2],
    state: &Shared,
    model: &FileRowModel,
    selection: &gtk::MultiSelection,
) {
    let menus = primary.map(|(view, targets)| {
        (
            view.downgrade(),
            folder_opener(view, views, state, model, targets.clone()),
            row_context::keyboard_opener(view, state, model, selection),
        )
    });
    // The centered empty-state controls overlay the list or grid. A secondary
    // click there still addresses the same folder as the surrounding canvas.
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_SECONDARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed({
        let menus = menus.clone();
        move |gesture, _, x, y| {
            let Some(panel) = gesture.widget() else {
                return;
            };
            for (view, folder, _) in &menus {
                if let Some(view) = view.upgrade().filter(|view| view.is_mapped())
                    && let Some(point) =
                        panel.compute_point(&view, &gtk::graphene::Point::new(x as f32, y as f32))
                {
                    folder(
                        gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1),
                        Some(gesture),
                    );
                    break;
                }
            }
        }
    });
    empty_panel.add_controller(click);
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (stack, selection) = (views.downgrade(), selection.downgrade());
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
        if !((key == gdk::Key::Menu && modifiers.is_empty())
            || (key == gdk::Key::F10 && modifiers == gdk::ModifierType::SHIFT_MASK))
        {
            return glib::Propagation::Proceed;
        }
        let (Some(stack), Some(selection)) = (stack.upgrade(), selection.upgrade()) else {
            return glib::Propagation::Proceed;
        };
        let Some(view) = primary_list::focused_view(&stack) else {
            return glib::Propagation::Proceed;
        };
        let Some((_, folder, rows)) = menus
            .iter()
            .find(|(primary, ..)| primary.upgrade().as_ref() == Some(&view))
        else {
            return glib::Propagation::Proceed;
        };
        // Anchor inside the viewport even if the selected rows are virtualized.
        let origin = gtk::graphene::Point::new(8.0, 8.0);
        let point = view
            .parent()
            .and_then(|viewport| viewport.compute_point(&view, &origin))
            .unwrap_or(origin);
        let anchor = gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1);
        if selection.selection().is_empty() {
            folder(anchor, None);
        } else {
            rows(anchor);
        }
        glib::Propagation::Stop
    });
    views.add_controller(keys);
}
