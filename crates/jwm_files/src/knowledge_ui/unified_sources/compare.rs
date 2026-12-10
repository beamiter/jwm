//! Independent comparison of exactly two explicitly selected source files.
use super::{View, model, preview, remote_sources};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::store::{SpaceId, Store};
use std::{cell::RefCell, rc::Rc};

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
        view.compare_local_files(&[first.clone(), second.clone()]);
        return;
    }
    let Some(owner) = view.reader.root().and_downcast::<gtk::ApplicationWindow>() else {
        return;
    };
    let window = gtk::Window::builder()
        .title("对比选中的资料")
        .transient_for(&owner)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(1200)
        .default_height(760)
        .build();
    window.set_widget_name("jwm-knowledge-unified-comparison");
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
    body.append(&columns);
    window.set_child(Some(&body));
    let mut locals = Vec::new();
    let mut remotes = Vec::new();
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
                                Ok(Ok(loaded)) => slot.pane.show(loaded),
                                Ok(Err(error)) => slot.pane.show_error(&error),
                                Err(_) => slot.pane.show_error("无法读取资料预览。"),
                            }
                        });
                    }
                }
                locals.push(slot);
            }
            model::Target::Sftp { root, target } => {
                let remote = remote_sources::Embedded::new(view);
                column.append(remote.widget());
                remote.set_space(Some(space));
                remote.preview_result(root, target, false);
                remotes.push(remote);
            }
        }
        if index == 0 {
            columns.set_start_child(Some(&column));
        } else {
            columns.set_end_child(Some(&column));
        }
    }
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
    window.connect_destroy(move |_| {
        for slot in &locals {
            slot.stop();
        }
        for remote in &remotes {
            remote.stop();
        }
    });
    window.present();
}
