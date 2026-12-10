//! Actions on the exact file currently previewed in the combined view.

use super::{Pane, model, remote_sources};
use gtk4::{self as gtk, prelude::*};
use std::rc::Rc;

pub(super) struct Actions {
    menu: gtk::MenuButton,
    copy: gtk::Button,
    locate: gtk::Button,
    separate: gtk::Button,
}

impl Actions {
    pub(super) fn new() -> Self {
        let menu = gtk::MenuButton::new();
        menu.set_label("更多");
        menu.set_widget_name("jwm-knowledge-unified-more");
        let popover = gtk::Popover::new();
        let contents = gtk::Box::new(gtk::Orientation::Vertical, 3);
        let copy = super::button("复制位置", "copy-location");
        let locate = super::button("在来源中定位", "locate-source");
        let separate = super::button("新窗口预览", "separate-preview");
        for action in [&copy, &locate, &separate] {
            contents.append(action);
        }
        popover.set_child(Some(&contents));
        menu.set_popover(Some(&popover));
        Self {
            menu,
            copy,
            locate,
            separate,
        }
    }

    pub(super) fn widget(&self) -> &gtk::MenuButton {
        &self.menu
    }

    pub(super) fn connect(&self, pane: &Rc<Pane>) {
        let weak = Rc::downgrade(pane);
        self.copy.connect_clicked(move |button| {
            if let Some(pane) = weak.upgrade()
                && let Some(target) = selected_target(&pane)
            {
                pane.actions.menu.popdown();
                button.clipboard().set_text(&target.key());
            }
        });
        let weak = Rc::downgrade(pane);
        self.locate.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else { return };
            pane.actions.menu.popdown();
            let (Some(space), Some(target), Some(view)) = (
                pane.space(),
                selected_target(&pane),
                pane.view.borrow().upgrade(),
            ) else {
                return;
            };
            pane.exit_fullscreen();
            match target {
                model::Target::Local { file, .. } => view.locate_unified_local(space, file),
                model::Target::Sftp { root, target } => pane.reveal_remote(&view, root, target),
            }
        });
        let weak = Rc::downgrade(pane);
        self.separate.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else { return };
            pane.actions.menu.popdown();
            let (Some(space), Some(target), Some(view)) = (
                pane.space(),
                selected_target(&pane),
                pane.view.borrow().upgrade(),
            ) else {
                return;
            };
            match target {
                model::Target::Local { file, .. } => {
                    view.reveal_source_path(file.root, file.full, file.identity);
                }
                model::Target::Sftp { root, target } => {
                    let Some(parent) = pane.parent.upgrade() else {
                        return;
                    };
                    let window = gtk::Window::builder()
                        .title("SSH 资料预览")
                        .transient_for(&parent)
                        .destroy_with_parent(true)
                        .default_width(960)
                        .default_height(680)
                        .build();
                    window.set_widget_name("jwm-knowledge-unified-separate-preview");
                    window.set_application(parent.application().as_ref());
                    let preview = remote_sources::Embedded::new(&view);
                    window.set_child(Some(preview.widget()));
                    preview.set_space(Some(space));
                    preview.preview_result(root, target, true);
                    window.connect_destroy(move |_| preview.stop());
                    let keys = gtk::EventControllerKey::new();
                    let weak = window.downgrade();
                    keys.connect_key_pressed(move |_, key, _, _| {
                        if key == gtk::gdk::Key::Escape
                            && let Some(window) = weak.upgrade()
                        {
                            window.close();
                            return gtk::glib::Propagation::Stop;
                        }
                        gtk::glib::Propagation::Proceed
                    });
                    window.add_controller(keys);
                    window.present();
                }
            }
        });
    }
}

fn selected_target(pane: &Pane) -> Option<model::Target> {
    let index = pane.preview_index()?;
    pane.hits.borrow().get(index).map(|hit| hit.target.clone())
}
