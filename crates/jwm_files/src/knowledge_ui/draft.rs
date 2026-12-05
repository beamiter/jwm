use super::{Job, View, error_text, name_field};
use gtk4::{self as gtk, prelude::*};
use std::{path::Path, rc::Rc};

pub(super) struct Action {
    filename: gtk::Entry,
    create: gtk::Button,
}

impl Action {
    pub(super) fn new(column: &gtk::Box) -> Self {
        let (filename, create) = name_field(column, "笔记文件名", "新建笔记");
        filename.set_widget_name("jwm-knowledge-draft-name");
        create.set_widget_name("jwm-knowledge-create-draft");
        Self { filename, create }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let view = Rc::downgrade(view);
        self.create.connect_clicked(move |_| {
            if let Some(view) = view.upgrade() {
                view.create_draft();
            }
        });
        let create = self.create.downgrade();
        self.filename.connect_activate(move |_| {
            if let Some(create) = create.upgrade().filter(|button| button.is_sensitive()) {
                create.emit_clicked();
            }
        });
    }

    pub(super) fn sync_controls(&self, enabled: bool) {
        self.filename.set_sensitive(enabled);
        self.create.set_sensitive(enabled);
    }
}

impl View {
    fn create_draft(self: &Rc<Self>) {
        let Some(state) = self.current().filter(|_| self.pending.borrow().is_none()) else {
            return;
        };
        let Some(space) = state.space else { return };
        let root = {
            let catalog = self.catalog.borrow();
            match (state.root.as_ref(), catalog.roots.as_slice()) {
                (Some(path), roots) => roots.iter().find(|root| &root.path == path).cloned(),
                (None, [root]) => Some(root.clone()),
                _ => None,
            }
        };
        let Some(root) = root else {
            self.status.set_text("请先选择新笔记的来源目录。");
            return;
        };
        let mut filename = self.draft.filename.text().trim().to_owned();
        if filename.is_empty() {
            self.status.set_text("请输入笔记文件名。");
            return;
        }
        if !Path::new(&filename)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            filename.push_str(".md");
        }
        let Some(hold) = self.hold(&root.path) else {
            return;
        };
        self.run(
            Job::CancellableWrite,
            Some(hold),
            move |mut store, cancel| {
                store
                    .create_markdown_note(space, &root, &filename, state.collection, &cancel)
                    .map_err(error_text)
            },
            |view, document| {
                view.draft.filename.set_text("");
                view.status.set_text("已创建 Markdown 笔记。");
                if let Some(state) = view.update(|state| {
                    state.document = Some(document);
                    state.pdf_page = None;
                }) {
                    view.refresh(state);
                }
            },
        );
    }
}
