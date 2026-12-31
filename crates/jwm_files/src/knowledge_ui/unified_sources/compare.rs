//! Independent comparison of exactly two explicitly selected source files.
use super::{View, model, preview, remote_sources};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::store::{SpaceId, Store};
use std::{cell::RefCell, rc::Rc};
mod controls;

struct LocalSlot {
    pane: preview::Pane,
    cancel: RefCell<Option<Cancellation>>,
}

impl LocalSlot {
    fn stop(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.pane.clear();
    }
}

pub(super) fn present(view: &Rc<View>, space: SpaceId, files: Vec<model::Target>) {
    if files.len() != 2
        || files[0].key() == files[1].key()
        || view.current().and_then(|state| state.space) != Some(space)
    {
        return;
    }
    if let [
        model::Target::Local { file: first, .. },
        model::Target::Local { file: second, .. },
    ] = files.as_slice()
    {
        view.compare_local_files(&[first.as_ref().clone(), second.as_ref().clone()]);
        return;
    }
    let Some(owner) = view.reader.root().and_downcast::<gtk::ApplicationWindow>() else {
        return;
    };
    let window = gtk::Window::builder()
        .title("对比选中的资料")
        .modal(true)
        .default_width(1200)
        .default_height(760)
        .build();
    jwm_content_ui::forms::bind_transient_window(&window, &owner);
    window.set_widget_name("jwm-knowledge-unified-comparison");
    crate::browser_chrome::style(&window);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let label = gtk::Label::new(Some("并排预览 · 两份资料独立加载"));
    label.set_hexpand(true);
    label.set_xalign(0.0);
    heading.append(&label);
    let close = gtk::Button::with_label("关闭对比");
    heading.append(&close);
    body.append(&heading);
    let columns = gtk::Paned::new(gtk::Orientation::Horizontal);
    columns.set_wide_handle(true);
    columns.set_hexpand(true);
    columns.set_vexpand(true);
    columns.set_position(600);
    let stage = gtk::Overlay::new();
    stage.set_hexpand(true);
    stage.set_vexpand(true);
    stage.set_child(Some(&columns));
    body.append(&stage);
    window.set_child(Some(&body));
    let mut locals = Vec::new();
    let mut remotes = Vec::new();
    let mut sides = Vec::new();
    for (index, target) in files.into_iter().enumerate() {
        let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
        column.set_widget_name(if index == 0 {
            "jwm-knowledge-comparison-left"
        } else {
            "jwm-knowledge-comparison-right"
        });
        let location = gtk::Label::new(Some(&target.key()));
        location.set_selectable(true);
        location.set_wrap(true);
        location.set_xalign(0.0);
        column.append(&location);
        match target {
            model::Target::Local { root, file } => {
                let slot = Rc::new(LocalSlot {
                    pane: preview::Pane::new(),
                    cancel: RefCell::default(),
                });
                let weak = Rc::downgrade(view);
                slot.pane
                    .connect_source_saved(move |space, path, identity| {
                        if let Some(view) = weak.upgrade() {
                            view.comparison_source_saved(space, &path, identity);
                        }
                    });
                column.append(slot.pane.widget());
                slot.pane.show_loading(&file.full);
                match crate::device_release::hold_transfer(&[&file.full]) {
                    Err(error) => slot.pane.show_error(error),
                    Ok(hold) => {
                        let cancel = Cancellation::default();
                        slot.cancel.replace(Some(cancel.clone()));
                        let weak = Rc::downgrade(&slot);
                        glib::spawn_future_local(async move {
                            let _hold = hold;
                            let result = gio::spawn_blocking(move || {
                                let store = Store::from_environment().map_err(|e| e.to_string())?;
                                if file.root != root.path
                                    || !store
                                        .roots(space)
                                        .map_err(|e| e.to_string())?
                                        .contains(&root)
                                {
                                    return Err("资料来源授权已变更，请重新选择。".to_string());
                                }
                                preview::load(space, &file, &cancel)
                            })
                            .await;
                            let Some(slot) =
                                weak.upgrade().filter(|slot| slot.cancel.borrow().is_some())
                            else {
                                return;
                            };
                            slot.cancel.take();
                            match result {
                                Ok(Ok(loaded)) => {
                                    slot.pane.show(loaded);
                                }
                                Ok(Err(error)) => slot.pane.show_error(&error),
                                Err(_) => slot.pane.show_error("无法读取资料预览。"),
                            }
                        });
                    }
                }
                sides.push(Side::Local(slot.clone()));
                locals.push(slot);
            }
            model::Target::Sftp { root, target } => {
                let remote = remote_sources::Embedded::new(view);
                column.append(remote.widget());
                remote.set_space(Some(space));
                remote.preview_result(root, target, false, None);
                sides.push(Side::Remote(remote.clone()));
                remotes.push(remote);
            }
        }
        if index == 0 {
            columns.set_start_child(Some(&column));
        } else {
            columns.set_end_child(Some(&column));
        }
    }
    let controls = controls::Controls::new(sides.try_into().ok().unwrap(), &columns);
    body.insert_child_after(controls.widget(), Some(&heading));
    let difference = controls.difference_widget();
    difference.set_widget_name("jwm-knowledge-mixed-difference-stage");
    difference.set_halign(gtk::Align::Fill);
    difference.set_valign(gtk::Align::Fill);
    // Cover the live previews without unmapping their verified snapshots. Real
    // page unmaps still stop remote loaders and clear the image inspector.
    let css = gtk::CssProvider::new();
    css.load_from_data(
        "#jwm-knowledge-mixed-difference-stage { background-color: @theme_bg_color; }",
    );
    difference
        .style_context()
        .add_provider(&css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    stage.add_overlay(difference);
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let keys = gtk::EventControllerKey::new();
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(keys);
    window.connect_unrealize(move |_| {
        controls.close();
        for slot in &locals {
            slot.stop();
        }
        for remote in &remotes {
            remote.stop();
        }
    });
    window.present();
}

#[derive(Clone)]
enum Side {
    Local(Rc<LocalSlot>),
    Remote(Rc<remote_sources::Embedded>),
}
impl Side {
    fn stream(&self) -> Option<gtk::MediaStream> {
        match self {
            Self::Local(slot) => slot.pane.media_stream(),
            Self::Remote(remote) => remote.comparison_media(),
        }
    }
    fn text(&self) -> Option<String> {
        match self {
            Self::Local(slot) => slot.pane.comparison_text(),
            Self::Remote(remote) => remote.comparison_text(),
        }
    }
    fn adjustment(&self) -> Option<gtk::Adjustment> {
        match self {
            Self::Local(slot) => slot.pane.text_scroll(),
            Self::Remote(remote) => remote.comparison_scroll(),
        }
    }
    fn texture(&self) -> Option<gtk::gdk::Texture> {
        match self {
            Self::Local(slot) => slot.pane.comparison_texture(),
            Self::Remote(remote) => remote.comparison_texture(),
        }
    }
    fn web(&self) -> Option<Rc<crate::knowledge_ui::source_browser::preview::web::Pane>> {
        match self {
            Self::Local(slot) => Some(slot.pane.comparison_web()),
            Self::Remote(remote) => remote.comparison_web(),
        }
    }
}

#[cfg(test)]
mod tests;
