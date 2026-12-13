//! Refresh the operations menu when its popup is opened.
use crate::Shared;
use gtk4::{self as gtk, gio, prelude::*};
use std::rc::Rc;

const UNAVAILABLE: &str = "win.recent-closed-unavailable";
fn placeholder(menu: &gio::Menu, text: &str) {
    // An unresolved action gives GtkPopoverMenu an inert, visible item.
    menu.append(Some(text), Some(UNAVAILABLE));
}

pub(super) fn append(menu: &gio::Menu) -> gio::Menu {
    let recent = gio::Menu::new();
    placeholder(&recent, "暂无关闭的标签页");
    menu.append_submenu(Some("最近关闭的标签页"), &recent);
    recent
}

// GTK 4.14 uses a presentation label as the target of labelled-by.
// Give that label its text role so AT-SPI can read the menu item's name.
// The gtk-rs role accessors require the optional v4_10 feature.
fn expose_menu_labels(widget: &gtk::Widget) {
    use gtk::AccessibleRole::{Label, MenuItem, MenuItemCheckbox, MenuItemRadio, Presentation};
    let mut child = widget.first_child();
    while let Some(node) = child {
        child = node.next_sibling();
        if node.is::<gtk::Label>()
            && node.property::<gtk::AccessibleRole>("accessible-role") == Presentation
            && matches!(
                widget.property::<gtk::AccessibleRole>("accessible-role"),
                MenuItem | MenuItemCheckbox | MenuItemRadio
            )
        {
            node.set_property("accessible-role", Label);
        } else {
            expose_menu_labels(&node);
        }
    }
}

pub(super) fn install(button: &gtk::MenuButton, recent: &gio::Menu, state: &Shared) {
    button.set_widget_name("jwm-files-operations-button");
    let Some(popup) = button.popover() else {
        return;
    };
    popup.set_widget_name("jwm-files-operations-menu");
    popup.connect_show({
        let (recent, state) = (recent.downgrade(), Rc::downgrade(state));
        move |_| {
            let Some(recent) = recent.upgrade() else {
                return;
            };
            recent.remove_all();
            let Some(state) = state.upgrade() else {
                placeholder(&recent, "暂无关闭的标签页");
                return;
            };
            let (closed, available) = {
                let browser = state.borrow();
                (
                    crate::tab_strip::describe_tabs(
                        browser
                            .tabs
                            .closed_tabs()
                            .map(|(id, path)| (id, path, browser.tabs.closed_remote(id))),
                    ),
                    browser.tabs.can_open_tabs(1),
                )
            };
            if closed.is_empty() {
                placeholder(&recent, "暂无关闭的标签页");
                return;
            }
            if !available {
                placeholder(&recent, "标签页已满，关闭标签页后可恢复");
                return;
            }
            for crate::tab_strip::TabLabel { id, title, .. } in closed {
                let item = gio::MenuItem::new(Some(&title), None);
                item.set_action_and_target_value(
                    Some("win.reopen-closed-tab"),
                    Some(&id.action_parameter().to_variant()),
                );
                recent.append_item(&item);
            }
        }
    });
    popup.connect_show(|popup| expose_menu_labels(popup.upcast_ref()));
}
