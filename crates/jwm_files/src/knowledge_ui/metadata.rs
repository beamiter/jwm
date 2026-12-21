//! Edit the durable reading record without changing the source file.

use super::{
    Job, View, display_path, error_text,
    organize::{self, DocumentTarget},
};
use gtk4::{self as gtk, glib, prelude::*};
use jwm_content_ui::forms;
use jwm_knowledge::store::{ReadingState, Store, StoreError};
use std::{path::PathBuf, rc::Rc};

struct DocumentMetadata {
    target: DocumentTarget,
    path: PathBuf,
    identity: Vec<u8>,
    reading: ReadingState,
    tags: Option<Vec<String>>,
    in_collection: bool,
}

enum Edit {
    Reading(ReadingState),
    Tags(Vec<String>),
}

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::from_icon_name("document-properties-symbolic");
    button.set_widget_name("jwm-knowledge-document-metadata");
    button.set_tooltip_text(Some("阅读状态和标签"));
    crate::browser_chrome::accessible_text(&button, "阅读状态和标签", None);
    button.set_sensitive(false);
    button
}

pub(super) fn connect(view: &Rc<View>) {
    let weak = Rc::downgrade(view);
    view.metadata.connect_clicked(move |_| {
        let Some(view) = weak
            .upgrade()
            .filter(|view| view.pending.borrow().is_none())
        else {
            return;
        };
        let Some(target) = DocumentTarget::current(&view) else {
            return;
        };
        view.run(
            Job::Read,
            None,
            move |store, _| read(&store, target).map_err(error_text),
            |view, data| {
                if data.target.is_current(view) {
                    present(view, Rc::new(data));
                }
            },
        );
    });
}

fn read(store: &Store, target: DocumentTarget) -> Result<DocumentMetadata, StoreError> {
    let space = target.space;
    let document = &target.document;
    let (path, identity) = store
        .document_binding(space, document)?
        .ok_or(StoreError::Invalid("Document is not in this space"))?;
    let reading = store
        .document_reading_state(space, document)?
        .ok_or(StoreError::Invalid("Document is not in this space"))?;
    let authored = path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
    });
    let tags = (!authored)
        .then(|| store.document_tags(space, document))
        .transpose()?;
    let in_collection = target
        .collection
        .map(|collection| store.is_collection_member(space, collection, document))
        .transpose()?
        .unwrap_or(false);
    Ok(DocumentMetadata {
        target,
        path,
        identity,
        reading,
        tags,
        in_collection,
    })
}

fn present(view: &Rc<View>, data: Rc<DocumentMetadata>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let dialog = gtk::Window::builder()
        .title("阅读状态和标签")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(440)
        .build();
    dialog.set_widget_name("jwm-knowledge-metadata-dialog");
    crate::browser_chrome::style(&dialog);
    let form = forms::Form::new(
        &dialog,
        "document-properties-symbolic",
        "阅读状态和标签",
        &display_path(&data.path),
    );
    let body = &form.root;
    let status = forms::feedback();
    status.set_widget_name("jwm-knowledge-metadata-status");

    let reading_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let states = gtk::ComboBoxText::new();
    states.set_widget_name("jwm-knowledge-metadata-reading-state");
    states.set_hexpand(true);
    crate::browser_chrome::accessible_text(&states, "阅读状态", None);
    let options = [
        (ReadingState::Inbox, "未读"),
        (ReadingState::Reading, "正在阅读"),
        (ReadingState::Organized, "已整理"),
    ];
    for (index, (state, label)) in options.iter().enumerate() {
        states.append_text(label);
        if *state == data.reading {
            states.set_active(Some(index as u32));
        }
    }
    let save_reading = gtk::Button::with_label("保存阅读状态");
    save_reading.set_widget_name("jwm-knowledge-metadata-save-reading");
    reading_row.append(&states);
    reading_row.append(&save_reading);
    form.field_row("阅读进度", &reading_row, &states);
    let weak = Rc::downgrade(view);
    let reading_data = data.clone();
    let reading_status = status.clone();
    save_reading.connect_clicked(move |_| {
        let Some((state, _)) = states
            .active()
            .and_then(|index| options.get(index as usize))
        else {
            return;
        };
        if let Some(view) = weak.upgrade() {
            save(&view, &reading_data, &reading_status, Edit::Reading(*state));
        }
    });

    if let Some(tags) = &data.tags {
        let tags_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let entry = gtk::Entry::new();
        entry.set_widget_name("jwm-knowledge-metadata-tags");
        entry.set_hexpand(true);
        entry.set_placeholder_text(Some("标签用逗号分隔"));
        crate::browser_chrome::accessible_text(&entry, "资料标签", None);
        entry.set_text(&tags.join(", "));
        let save_tags = gtk::Button::with_label("保存标签");
        save_tags.set_widget_name("jwm-knowledge-metadata-save-tags");
        tags_row.append(&entry);
        tags_row.append(&save_tags);
        form.field_row("标签", &tags_row, &entry);
        let weak = Rc::downgrade(view);
        let status = status.clone();
        let tags_data = data.clone();
        save_tags.connect_clicked(move |_| {
            let tags = entry
                .text()
                .split(',')
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .map(str::to_owned)
                .collect();
            if let Some(view) = weak.upgrade() {
                save(&view, &tags_data, &status, Edit::Tags(tags));
            }
        });
    } else {
        let hint = gtk::Label::builder()
            .label("Markdown 标签支持在正文中通过 YAML `tags:`、行内 `#tag` 或 Notes 编辑。")
            .xalign(0.0)
            .wrap(true)
            .build();
        hint.add_css_class("dim-label");
        body.append(&hint);
    }
    body.append(&status);
    organize::document_actions(
        view,
        &dialog,
        body,
        &data.target,
        data.in_collection,
        display_path(&data.path),
    );
    let close = gtk::Button::with_label("关闭");
    close.set_widget_name("jwm-knowledge-metadata-close");
    let weak = dialog.downgrade();
    close.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });
    body.append(&forms::actions(&[&close]));
    let keys = gtk::EventControllerKey::new();
    let weak_d = dialog.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape
            && let Some(d) = weak_d.upgrade()
        {
            d.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(keys);
    dialog.set_child(Some(body));
    dialog.present();
}

fn save(view: &Rc<View>, data: &DocumentMetadata, status: &gtk::Label, edit: Edit) {
    if !data.target.is_current(view) || view.pending.borrow().is_some() {
        return;
    }
    let space = data.target.space;
    let document = data.target.document.clone();
    let route = data.path.clone();
    let identity = data.identity.clone();
    let status = status.downgrade();
    view.run(
        Job::Write,
        None,
        move |mut store, _| {
            Ok(match edit {
                Edit::Reading(state) => store
                    .set_reading_state(space, &document, state)
                    .map(|()| "已保存阅读状态。"),
                Edit::Tags(tags) => store
                    .set_document_tags(space, &document, &route, &identity, &tags)
                    .map(|_| "已保存标签。"),
            })
        },
        move |view, result| match result {
            Ok(message) => {
                if let Some(status) = status.upgrade() {
                    status.set_text(message);
                }
                if let Some(state) = view.update(|state| state.query.clear_saved_metadata_search())
                {
                    view.refresh(state);
                }
            }
            Err(error) => {
                if let Some(status) = status.upgrade() {
                    status.set_text(&error_text(error));
                }
            }
        },
    );
}
