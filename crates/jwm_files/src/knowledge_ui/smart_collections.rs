use super::{Job, TabState, View, combo, error_text, search::Query};
use gtk4::{self as gtk, prelude::*};
use jwm_content_ui::forms::{self, Action, Form};
use jwm_knowledge::store::{SmartCollection, SpaceId};
use std::{cell::Cell, rc::Rc};

pub(super) struct Pane {
    inbox: gtk::ToggleButton,
    picker: gtk::ComboBoxText,
    open: gtk::Button,
    remove: gtk::Button,
    save: gtk::Button,
    space: Cell<Option<SpaceId>>,
}

impl Pane {
    pub(super) fn new(navigation: &gtk::Box) -> Self {
        let inbox = gtk::ToggleButton::with_label("收件箱");
        inbox.set_widget_name("jwm-knowledge-inbox");
        navigation.append(&inbox);
        navigation.append(&super::section_heading("智能集合"));

        let picker = combo("jwm-knowledge-smart-collections", "智能集合");
        picker.set_hexpand(true);
        let open = icon_button("document-open-symbolic", "打开智能集合");
        open.set_widget_name("jwm-knowledge-smart-open");
        let remove = icon_button("list-remove-symbolic", "删除智能集合");
        remove.set_widget_name("jwm-knowledge-smart-remove");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        row.add_css_class("linked");
        row.append(&picker);
        row.append(&open);
        row.append(&remove);
        navigation.append(&row);
        let save = gtk::Button::with_label("保存当前查询…");
        save.set_widget_name("jwm-knowledge-smart-save");
        navigation.append(&save);

        Self {
            inbox,
            picker,
            open,
            remove,
            save,
            space: Cell::new(None),
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        self.inbox.connect_toggled(move |inbox| {
            if let Some(view) = weak.upgrade().filter(|view| !view.rebuilding.get()) {
                view.show_inbox(inbox.is_active());
            }
        });
        let weak = Rc::downgrade(view);
        self.picker.connect_changed(move |_| {
            if let Some(view) = weak.upgrade().filter(|view| !view.rebuilding.get()) {
                view.sync_controls();
            }
        });
        for (button, action) in [
            (&self.open, View::open_smart_collection as fn(&Rc<View>)),
            (&self.remove, View::remove_smart_collection),
            (&self.save, View::save_smart_collection),
        ] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak
                    .upgrade()
                    .filter(|view| view.pending.borrow().is_none())
                {
                    action(&view);
                }
            });
        }
    }

    pub(super) fn render(&self, space: Option<SpaceId>, inbox: bool, rows: &[SmartCollection]) {
        let selected = if self.space.replace(space) == space {
            self.picker.active_id()
        } else {
            None
        };
        self.inbox.set_active(inbox);
        self.picker.remove_all();
        self.picker.append_text("选择智能集合");
        for row in rows {
            self.picker.append(Some(&row.name), &row.name);
        }
        if !selected.is_some_and(|id| self.picker.set_active_id(Some(&id))) {
            self.picker.set_active(Some(0));
        }
    }

    pub(super) fn sync_controls(&self, enabled: bool) {
        self.inbox.set_sensitive(enabled);
        self.picker.set_sensitive(enabled);
        self.save.set_sensitive(enabled);
        self.open
            .set_sensitive(enabled && self.picker.active_id().is_some());
        self.remove
            .set_sensitive(enabled && self.picker.active_id().is_some());
    }
}

impl View {
    fn show_inbox(self: &Rc<Self>, inbox: bool) {
        let Some(state) = self.update(|state| {
            state.inbox = inbox;
            state.document = None;
            state.pdf_page = None;
            state.query = Query::default();
            if inbox {
                state.show_collected = true;
                state.collection = None;
                state.root = None;
            }
        }) else {
            return;
        };
        self.clear_reader();
        self.restore_collection_query(state);
    }

    fn open_smart_collection(self: &Rc<Self>) {
        let Some(saved) = self.selected_smart_collection() else {
            return;
        };
        if let Some(state) = self.update(|state| {
            state.inbox = false;
            state.query = Query::lexical(saved.query);
        }) {
            self.restore_collection_query(state);
        }
    }

    fn restore_collection_query(self: &Rc<Self>, state: TabState) {
        self.rebuilding.set(true);
        self.search.restore(&state.query);
        self.rebuilding.set(false);
        self.refresh(state);
    }

    fn selected_smart_collection(&self) -> Option<SmartCollection> {
        let selected = self.smart_collections.picker.active_id()?;
        self.catalog
            .borrow()
            .smart_collections
            .iter()
            .find(|row| row.name == selected.as_str())
            .cloned()
    }

    fn save_smart_collection(self: &Rc<Self>) {
        let Some(state) = self.current() else { return };
        let Some(space) = state.space else { return };
        let query = state.query.draft().to_owned();
        if query.is_empty() {
            self.status.set_text("先输入要保存的搜索条件。");
            return;
        }
        if let Err(error) = jwm_knowledge::text_index::search_text(&query) {
            self.status.set_text(&error_text(error));
            return;
        }
        let Some(parent) = self.reader.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let dialog = forms::dialog(
            &parent,
            "保存智能集合",
            420,
            "取消",
            "保存智能集合",
            Action::Submit,
        );
        dialog.set_widget_name("jwm-knowledge-smart-dialog");
        crate::browser_chrome::style(&dialog);
        let form = Form::in_dialog(&dialog, "document-save-symbolic", "保存智能集合", "");
        form.details(&format!("搜索条件：{query}"));
        let name = gtk::Entry::builder()
            .placeholder_text("智能集合名称")
            .max_length(96)
            .activates_default(true)
            .build();
        name.set_widget_name("jwm-knowledge-smart-name");
        crate::browser_chrome::accessible_text(&name, "智能集合名称", None);
        form.field("智能集合名称", &name);
        let save = dialog
            .widget_for_response(gtk::ResponseType::Accept)
            .unwrap();
        save.set_sensitive(false);
        name.connect_changed(move |entry| save.set_sensitive(!entry.text().trim().is_empty()));
        let weak = Rc::downgrade(self);
        forms::present_editor(
            &dialog,
            &name,
            {
                let name = name.clone();
                move || {
                    let value = name.text().trim().to_owned();
                    (!value.is_empty()).then_some(value)
                }
            },
            move |name| {
                let Some(name) = name else { return };
                let Some(view) = weak.upgrade().filter(|view| {
                    view.pending.borrow().is_none()
                        && view.current().and_then(|state| state.space) == Some(space)
                }) else {
                    return;
                };
                let query = query.clone();
                let selected = name.clone();
                view.run(
                    Job::Write,
                    None,
                    move |store, _| {
                        store
                            .create_smart_collection(space, &name, &query)
                            .map_err(error_text)?;
                        store.smart_collections(space).map_err(error_text)
                    },
                    move |view, rows| view.update_smart_collections(rows, Some(&selected)),
                );
            },
        );
    }

    fn remove_smart_collection(self: &Rc<Self>) {
        let Some(space) = self.current().and_then(|state| state.space) else {
            return;
        };
        let Some(saved) = self.selected_smart_collection() else {
            return;
        };
        self.run(
            Job::Write,
            None,
            move |store, _| {
                store
                    .remove_smart_collection(space, &saved)
                    .map_err(error_text)?;
                store.smart_collections(space).map_err(error_text)
            },
            |view, rows| view.update_smart_collections(rows, None),
        );
    }

    fn update_smart_collections(&self, rows: Vec<SmartCollection>, selected: Option<&str>) {
        let Some(state) = self.current() else { return };
        self.rebuilding.set(true);
        self.smart_collections
            .render(state.space, state.inbox, &rows);
        self.catalog.borrow_mut().smart_collections = rows;
        if let Some(name) = selected {
            self.smart_collections.picker.set_active_id(Some(name));
        }
        self.rebuilding.set(false);
        self.status.set_text(if selected.is_some() {
            "智能集合已保存。"
        } else {
            "智能集合已删除。"
        });
    }
}

fn icon_button(icon: &str, description: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(description));
    crate::browser_chrome::accessible_text(&button, description, None);
    button
}
