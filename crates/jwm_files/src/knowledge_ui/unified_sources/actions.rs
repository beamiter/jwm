//! Actions on the exact file currently previewed in the combined view.

use super::{Pane, model, remote_sources};
use gtk4::{self as gtk, prelude::*};
use std::rc::Rc;

pub(super) struct Actions {
    menu: gtk::MenuButton,
    copy: gtk::Button,
    locate: gtk::Button,
    separate: gtk::Button,
    system: gtk::Button,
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
        let system = super::button("用系统应用打开", "system-open");
        for action in [&copy, &locate, &separate, &system] {
            contents.append(action);
        }
        jwm_content_ui::menu::style_existing(
            &popover,
            &[
                (&copy, "edit-copy-symbolic"),
                (&locate, "find-location-symbolic"),
                (&separate, "window-new-symbolic"),
                (&system, "document-open-symbolic"),
            ],
        );
        popover.set_child(Some(&contents));
        menu.set_popover(Some(&popover));
        Self {
            menu,
            copy,
            locate,
            separate,
            system,
        }
    }

    pub(super) fn widget(&self) -> &gtk::MenuButton {
        &self.menu
    }

    pub(super) fn connect(&self, pane: &Rc<Pane>) {
        let weak = Rc::downgrade(pane);
        self.system.connect_clicked(move |_| {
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
                    super::super::source_browser::tools::system_open_file(&view, space, *file);
                }
                model::Target::Sftp { root, target } => {
                    if !pane
                        .remote_preview
                        .get()
                        .is_some_and(|preview| preview.open_selected_file(root, target))
                    {
                        pane.summary
                            .set_text("远程文件正在核对，请在预览载入后打开。");
                    }
                }
            }
        });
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
                model::Target::Local { file, .. } => view.locate_unified_local(space, *file),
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
                    crate::browser_chrome::style(&window);
                    window.set_application(parent.application().as_ref());
                    let preview = remote_sources::Embedded::new(&view);
                    window.set_child(Some(preview.widget()));
                    preview.set_space(Some(space));
                    preview.preview_result(root, target, true, None);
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
