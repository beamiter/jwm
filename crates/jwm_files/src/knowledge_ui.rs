//! The tab's knowledge view and user-initiated collection and reading actions.

use crate::{Browser, Shared, TabId, device_release, tabs::Tabs};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, FileIdentity, FileKind};
use jwm_knowledge::{
    anchors::{AnchorResolution, AnchorUnavailable, SourceUnavailable, TextRange},
    code_anchors::CodeLineRange,
    code_workspace::{self, CodeSelection},
    image_workspace, markdown, media_workspace, pdf_workspace,
    store::{
        CollectionId, Document, Excerpt, ReadingState, Root, SavedExcerpt, SmartCollection,
        SpaceId, Store,
    },
    text_workspace::{self, CaptureSelection, OpenText},
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
};

mod backlinks;
mod code;
mod draft;
mod excerpt_clipboard;
mod image;
mod incoming_anchor;
mod layout;
mod media;
#[cfg(test)]
mod media_tests;
mod metadata;
mod notes;
mod organize;
mod pdf;
mod search;
mod smart_collections;
mod text_reader;
mod web_links;

const QUOTE_TAG: &str = "jwm-knowledge-quote";

#[derive(Clone, Default)]
pub(super) struct TabState {
    pub(super) active: bool,
    space: Option<SpaceId>,
    collection: Option<CollectionId>,
    inbox: bool,
    root: Option<PathBuf>,
    document: Option<String>,
    pdf_page: Option<u32>,
    incoming_excerpt: Option<String>,
    intake: Option<Intake>,
    query: search::Query,
}

#[derive(Clone)]
enum Intake {
    Root(PathBuf, FileIdentity),
    File(PathBuf, FileIdentity),
}

impl Intake {
    fn path(&self) -> &std::path::Path {
        match self {
            Self::Root(path, _) | Self::File(path, _) => path,
        }
    }
}

#[derive(Default)]
struct Catalog {
    spaces: Vec<(SpaceId, String)>,
    collections: Vec<(CollectionId, String)>,
    smart_collections: Vec<SmartCollection>,
    roots: Vec<Root>,
    documents: Vec<Document>,
    unindexed_roots: Vec<PathBuf>,
    unavailable_roots: Vec<PathBuf>,
}

enum Job {
    Read,
    Search,
    Write,
    CancellableWrite,
}

enum Pending {
    Read(Cancellation),
    Search(Cancellation),
    Write,
    CancellableWrite(Cancellation),
}

pub(super) struct FileWidgets<'a> {
    pub(super) header: &'a gtk::Box,
    pub(super) finder: &'a gtk::Revealer,
    pub(super) status: &'a gtk::Box,
    pub(super) views: &'a gtk::Stack,
    pub(super) selection: &'a gtk::MultiSelection,
}

pub(super) struct View {
    browser: Weak<RefCell<Browser>>,
    modes: glib::WeakRef<gtk::Stack>,
    header: glib::WeakRef<gtk::Box>,
    finder: glib::WeakRef<gtk::Revealer>,
    directory_status: glib::WeakRef<gtk::Box>,
    files: glib::WeakRef<gtk::Stack>,
    spaces: gtk::ComboBoxText,
    collections: gtk::ComboBoxText,
    roots: gtk::ComboBoxText,
    space_name: gtk::Entry,
    create_space: gtk::Button,
    collection_name: gtk::Entry,
    create_collection: gtk::Button,
    setup_hint: gtk::Label,
    use_current_folder: gtk::Button,
    intake: gtk::Label,
    add: gtk::Button,
    add_index: gtk::Button,
    draft: draft::Action,
    documents: gtk::ListBox,
    layout: Rc<layout::Layout>,
    search: search::Pane,
    smart_collections: smart_collections::Pane,
    web_links: gtk::Button,
    reader_stack: gtk::Stack,
    reader: gtk::TextView,
    text_reader: Rc<text_reader::Pane>,
    pdf: pdf::Pane,
    image: image::Pane,
    media: media::Pane,
    editors: notes::Editors,
    metadata: gtk::Button,
    backlinks: backlinks::Pane,
    title: gtk::Label,
    comment: gtk::Entry,
    capture: gtk::Button,
    excerpts: gtk::ListBox,
    excerpt_clipboard: excerpt_clipboard::Actions,
    status: gtk::Label,
    requested: Cell<Option<TabId>>,
    displayed: Cell<Option<TabId>>,
    epoch: Cell<u64>,
    pending: RefCell<Option<Pending>>,
    rebuilding: Cell<bool>,
    catalog: RefCell<Catalog>,
    open: RefCell<Option<Arc<OpenText>>>,
    saved_excerpts: RefCell<Vec<SavedExcerpt>>,
}

impl View {
    pub(super) fn install(
        window: &gtk::ApplicationWindow,
        modes: &gtk::Stack,
        browser: &Shared,
        files: FileWidgets<'_>,
    ) -> Rc<Self> {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 8);
        panel.set_widget_name("jwm-files-knowledge");
        panel.set_margin_top(8);
        panel.set_margin_bottom(8);
        panel.set_margin_start(10);
        panel.set_margin_end(10);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let back = gtk::Button::with_label("文件");
        back.set_action_name(Some("win.files-mode"));
        toolbar.append(&back);
        toolbar.append(&heading("知识库"));
        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("刷新知识库（F5）"));
        refresh.set_action_name(Some("win.knowledge-refresh"));
        toolbar.append(&refresh);
        let web_links = web_links::button();
        toolbar.append(&web_links);
        panel.append(&toolbar);

        let navigation = gtk::Box::new(gtk::Orientation::Vertical, 8);
        navigation.set_margin_end(8);
        let spaces = combo("jwm-knowledge-spaces", "知识空间");
        navigation.append(&heading("空间"));
        navigation.append(&spaces);
        let (space_name, create_space) = name_field(&navigation, "新空间名称", "新建空间");
        space_name.set_widget_name("jwm-knowledge-space-name");
        create_space.set_widget_name("jwm-knowledge-create-space");
        let setup_hint = gtk::Label::builder()
            .wrap(true)
            .max_width_chars(32)
            .xalign(0.0)
            .build();
        setup_hint.set_widget_name("jwm-knowledge-setup-hint");
        setup_hint.add_css_class("dim-label");
        navigation.append(&setup_hint);
        let collections = combo("jwm-knowledge-collections", "集合");
        navigation.append(&heading("集合"));
        navigation.append(&collections);
        let (collection_name, create_collection) =
            name_field(&navigation, "新集合名称", "新建集合");
        let roots = combo("jwm-knowledge-roots", "来源目录");
        navigation.append(&heading("来源目录"));
        navigation.append(&roots);
        let use_current_folder = gtk::Button::with_label("选择当前目录作为来源…");
        use_current_folder.set_widget_name("jwm-knowledge-use-current-folder");
        navigation.append(&use_current_folder);
        let intake = gtk::Label::builder().wrap(true).xalign(0.0).build();
        navigation.append(&intake);
        let add = gtk::Button::with_label("添加来源");
        add.set_widget_name("jwm-knowledge-add");
        navigation.append(&add);
        let add_index = gtk::Button::with_label("加入空间并建立索引");
        add_index.set_widget_name("jwm-knowledge-add-index");
        add_index.set_tooltip_text(Some(
            "将此目录加入空间并扫描其中支持的文件，建立可搜索的正文索引",
        ));
        navigation.append(&add_index);
        let draft = draft::Action::new(&navigation);

        let documents = gtk::ListBox::new();
        documents.set_widget_name("jwm-knowledge-documents");
        documents.set_activate_on_single_click(false);
        let document_column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        document_column.set_margin_start(8);
        document_column.set_margin_end(8);
        document_column.append(&heading("资料"));
        let search = search::Pane::new(&document_column, &navigation, &documents);
        let smart_collections = smart_collections::Pane::new(&navigation);

        let reader = gtk::TextView::builder()
            .editable(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(6)
            .right_margin(6)
            .build();
        reader.set_widget_name("jwm-knowledge-reader");
        add_quote_tag(&reader.buffer());
        let title = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        title.add_css_class("heading");
        let reader_column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        reader_column.set_margin_start(8);
        let reader_toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        reader_toolbar.append(&title);
        let backlinks = backlinks::Pane::new(&reader_toolbar);
        let metadata = metadata::button();
        reader_toolbar.append(&metadata);
        reader_column.append(&reader_toolbar);
        let editors = notes::Editors::new(&reader_column);
        let reader_stack = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .vexpand(true)
            .build();
        let text_reader = text_reader::Pane::new(&reader_stack, &reader);
        let pdf = pdf::Pane::new(&reader_stack);
        let image = image::Pane::new(&reader_stack);
        let media = media::Pane::new(&reader_stack);
        reader_column.append(&reader_stack);
        let (comment, capture) = name_field(&reader_column, "摘录评论（可选）", "保存选区摘录");
        capture.set_widget_name("jwm-knowledge-capture");
        reader_column.append(&heading("摘录"));
        let excerpts = gtk::ListBox::new();
        excerpts.set_widget_name("jwm-knowledge-excerpts");
        excerpts.set_activate_on_single_click(false);
        let excerpt_scroll = gtk::ScrolledWindow::builder()
            .min_content_height(82)
            .child(&excerpts)
            .build();
        reader_column.append(&excerpt_scroll);
        let excerpt_clipboard = excerpt_clipboard::Actions::new(&reader_column);
        backlinks.mount(&reader_column);

        let layout = layout::Layout::new(
            &toolbar,
            scroll(&navigation),
            document_column,
            reader_column,
        );
        panel.append(layout.widget());
        let status = gtk::Label::builder().wrap(true).xalign(0.0).build();
        status.set_widget_name("jwm-knowledge-status");
        panel.append(&status);
        modes.add_named(&panel, Some("knowledge"));
        let view = Rc::new(Self {
            browser: Rc::downgrade(browser),
            modes: modes.downgrade(),
            header: files.header.downgrade(),
            finder: files.finder.downgrade(),
            directory_status: files.status.downgrade(),
            files: files.views.downgrade(),
            spaces,
            collections,
            roots,
            space_name,
            create_space,
            collection_name,
            create_collection,
            setup_hint,
            use_current_folder,
            intake,
            add,
            add_index,
            draft,
            documents,
            layout,
            search,
            smart_collections,
            web_links,
            reader_stack,
            reader,
            text_reader,
            pdf,
            image,
            media,
            editors,
            metadata,
            backlinks,
            title,
            comment,
            capture,
            excerpts,
            excerpt_clipboard,
            status,
            requested: Cell::new(None),
            displayed: Cell::new(None),
            epoch: Cell::new(0),
            pending: RefCell::new(None),
            rebuilding: Cell::new(false),
            catalog: RefCell::default(),
            open: RefCell::default(),
            saved_excerpts: RefCell::default(),
        });
        view.connect(window, files.selection);
        view.draft.connect(&view);
        view.search.connect(&view);
        view.smart_collections.connect(&view);
        web_links::connect(&view);
        view.pdf.connect(&view);
        view.image.connect(&view);
        view.media.connect(&view);
        view.editors.connect(&view);
        metadata::connect(&view);
        view.backlinks.connect(&view);
        view.excerpt_clipboard.connect(&view);
        view
    }

    fn connect(self: &Rc<Self>, window: &gtk::ApplicationWindow, selection: &gtk::MultiSelection) {
        let view = Rc::downgrade(self);
        window.connect_destroy(move |_| {
            if let Some(view) = view.upgrade() {
                view.stop_live_index();
                view.search.cancel_semantic_build();
            }
        });
        for (name, mode) in [("knowledge", true), ("files-mode", false)] {
            let action = gio::SimpleAction::new(name, None);
            let view = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(view) = view.upgrade() {
                    view.show(mode, None);
                }
            });
            window.add_action(&action);
        }
        for name in [
            "knowledge-add-root",
            "knowledge-add-folder",
            "knowledge-add-file",
        ] {
            let action = gio::SimpleAction::new(name, None);
            let (view, selection) = (Rc::downgrade(self), selection.downgrade());
            action.connect_activate(move |_, _| {
                if let (Some(view), Some(selection)) = (view.upgrade(), selection.upgrade())
                    && let Some(source) = view.intake_from_files(name, &selection, false)
                {
                    view.show(true, Some(source));
                }
            });
            window.add_action(&action);
        }
        let (weak, selection) = (Rc::downgrade(self), selection.downgrade());
        self.use_current_folder.connect_clicked(move |_| {
            let (Some(view), Some(selection)) = (weak.upgrade(), selection.upgrade()) else {
                return;
            };
            if view.pending.borrow().is_some() {
                return;
            }
            let Some(intake) = view.intake_from_files("knowledge-add-root", &selection, true)
            else {
                view.status
                    .set_text("当前目录不可用。请返回文件视图，打开一个本地目录后重试。");
                return;
            };
            if let Some(state) = view.update(|state| state.intake = Some(intake)) {
                view.status.set_text("");
                view.render_intake(&state);
                view.sync_controls();
                view.add.grab_focus();
            }
        });
        let refresh = gio::SimpleAction::new("knowledge-refresh", None);
        let weak = Rc::downgrade(self);
        refresh.connect_activate(move |_, _| {
            if let Some(view) = weak
                .upgrade()
                .filter(|view| view.pending.borrow().is_none())
                && let Some(state) = view.current()
            {
                view.status.set_text("");
                view.refresh(state);
            }
        });
        window.add_action(&refresh);
        for (control, field) in [(&self.spaces, 0), (&self.collections, 1), (&self.roots, 2)] {
            let view = Rc::downgrade(self);
            control.connect_changed(move |combo| {
                if let Some(view) = view.upgrade().filter(|view| !view.rebuilding.get()) {
                    view.filter(field, combo.active().map(|position| position as usize));
                }
            });
        }
        for (button, callback) in [
            (&self.create_space, Self::create_space as fn(&Rc<Self>)),
            (&self.create_collection, Self::create_collection),
            (&self.add, Self::collect),
            (&self.capture, Self::capture_selection),
        ] {
            let view = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(view) = view.upgrade() {
                    callback(&view);
                }
            });
        }
        let view = Rc::downgrade(self);
        self.add_index.connect_clicked(move |_| {
            if let Some(view) = view.upgrade() {
                view.collect_source(true);
            }
        });
        let view = Rc::downgrade(self);
        self.documents.connect_row_selected(move |_, row| {
            if let Some(view) = view.upgrade().filter(|view| !view.rebuilding.get()) {
                let document = row.and_then(|row| {
                    view.catalog
                        .borrow()
                        .documents
                        .get(row.index() as usize)
                        .map(|doc| doc.id.clone())
                });
                view.open_document(document, false);
                if row.is_some() {
                    view.layout.show_reader(true);
                }
            }
        });
        let view = Rc::downgrade(self);
        self.documents.connect_row_activated(move |_, _| {
            if let Some(view) = view.upgrade() {
                view.layout.show_reader(true);
            }
        });
        let view = Rc::downgrade(self);
        self.excerpts.connect_row_activated(move |_, row| {
            if let Some(view) = view.upgrade() {
                let excerpt = view
                    .saved_excerpts
                    .borrow()
                    .get(row.index() as usize)
                    .cloned();
                match excerpt {
                    Some(SavedExcerpt::Text(excerpt)) => view.reopen(excerpt),
                    Some(SavedExcerpt::Pdf(excerpt)) => view.reopen_pdf(excerpt),
                    Some(SavedExcerpt::Image(excerpt)) => view.reopen_image(excerpt),
                    Some(SavedExcerpt::Media(excerpt)) => view.reopen_media(excerpt),
                    None => {}
                }
            }
        });
        let view = Rc::downgrade(self);
        self.reader.buffer().connect_has_selection_notify(move |_| {
            if let Some(view) = view.upgrade() {
                view.sync_controls();
            }
        });
    }

    pub(super) fn sync(self: &Rc<Self>, tabs: &Tabs) {
        let shown = tabs.active().knowledge.active.then(|| tabs.active_id());
        if self.requested.replace(shown) == shown {
            return;
        }
        // Remove the Files-only width request before GTK can allocate the
        // newly requested window size. Rendering the Knowledge tab stays
        // deferred until the browser state is safe to read again.
        if shown.is_some()
            && let Some(header) = self.header.upgrade()
        {
            header.set_visible(false);
        }
        self.backlinks.cancel();
        self.cancel_index_jobs();
        self.stop_live_index();
        self.search.cancel_semantic_build();
        self.cancel();
        let view = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(view) = view.upgrade().filter(|view| view.requested.get() == shown) else {
                return;
            };
            let Some(browser) = view.browser.upgrade() else {
                return;
            };
            let (state, local, current) = {
                let browser = browser.borrow();
                let tab = browser.tabs.active();
                (
                    tab.knowledge.clone(),
                    tab.remote.is_none(),
                    tab.knowledge.active.then(|| browser.tabs.active_id()),
                )
            };
            if current == shown {
                view.show_page(state, local, shown);
            }
        });
    }

    fn show_page(self: &Rc<Self>, state: TabState, local: bool, shown: Option<TabId>) {
        self.displayed.set(shown);
        self.layout.show_reader(false);
        self.rebuilding.set(true);
        self.clear_reader();
        self.status.set_text("");
        self.search.restore(&state.query);
        let semantic_scope = if local && shown.is_some() {
            state.space
        } else {
            None
        };
        self.search
            .sync_semantic_scope(&state.query, semantic_scope);
        for widget in [
            self.header
                .upgrade()
                .map(|widget| widget.upcast::<gtk::Widget>()),
            self.finder
                .upgrade()
                .map(|widget| widget.upcast::<gtk::Widget>()),
            self.directory_status
                .upgrade()
                .map(|widget| widget.upcast::<gtk::Widget>()),
        ]
        .into_iter()
        .flatten()
        {
            widget.set_visible(shown.is_none());
        }
        if let Some(modes) = self.modes.upgrade() {
            modes.set_visible_child_name(if shown.is_some() {
                "knowledge"
            } else {
                "files"
            });
        }
        self.rebuilding.set(false);
        if shown.is_some() {
            self.catalog.replace(Catalog::default());
            self.render_catalog(&state);
            if let Some(id) = state.incoming_excerpt {
                self.update(|tab| tab.incoming_excerpt = None);
                self.open_incoming_excerpt(id);
            } else {
                self.refresh(state);
            }
            self.spaces.grab_focus();
        } else if local {
            crate::focus_current_view(&self.files);
        } else if let Some(browser) = self.browser.upgrade() {
            let remote = browser.borrow().remote_view.clone();
            remote.focus();
        }
    }

    fn show(self: &Rc<Self>, active: bool, intake: Option<Intake>) {
        let Some(browser) = self.browser.upgrade() else {
            return;
        };
        {
            let mut browser = browser.borrow_mut();
            if browser.dialog_open {
                return;
            }
            if active && let Some(request) = browser.activation.take() {
                request.cancel.cancel();
            }
            let tab = &mut browser.tabs.active_mut().knowledge;
            tab.active = active;
            if let Some(intake) = intake {
                tab.intake = Some(intake);
            }
        }
        self.sync(&browser.borrow().tabs);
    }

    fn intake_from_files(
        &self,
        action: &str,
        selection: &gtk::MultiSelection,
        from_knowledge: bool,
    ) -> Option<Intake> {
        let browser = self.browser.upgrade()?;
        let browser = browser.borrow();
        let parent = browser.parent.as_ref()?;
        if browser.tabs.active().remote.is_some()
            || browser.tabs.active().knowledge.active != from_knowledge
            || (from_knowledge && action != "knowledge-add-root")
            || browser.pending.is_some()
            || browser.dialog_open
            || device_release::is_preparing(browser.path())
        {
            return None;
        }
        if action == "knowledge-add-root" {
            return Some(Intake::Root(browser.path().clone(), parent.identity()));
        }
        let selected = selection.selection();
        if selected.size() != 1
            || !selection
                .model()
                .and_downcast::<crate::row_model::FileRowModel>()
                .is_some_and(|model| model.represents(&browser.entries))
        {
            return None;
        }
        let entry = browser.entries.get(selected.minimum() as usize)?;
        let path = browser.path().join(&entry.name);
        let identity = entry.identity?;
        match (action, entry.kind) {
            ("knowledge-add-folder", FileKind::Directory) => Some(Intake::Root(path, identity)),
            ("knowledge-add-file", FileKind::Regular) if supports_source(path.as_os_str()) => {
                Some(Intake::File(path, identity))
            }
            _ => None,
        }
    }

    fn current(&self) -> Option<TabState> {
        let browser = self.browser.upgrade()?;
        let browser = browser.borrow();
        let current = Some(browser.tabs.active_id());
        (self.displayed.get() == current
            && self.requested.get() == current
            && browser.in_knowledge())
        .then(|| browser.tabs.active().knowledge.clone())
    }

    fn update(&self, change: impl FnOnce(&mut TabState)) -> Option<TabState> {
        let browser = self.browser.upgrade()?;
        let mut browser = browser.borrow_mut();
        let current = Some(browser.tabs.active_id());
        if self.displayed.get() != current
            || self.requested.get() != current
            || !browser.in_knowledge()
        {
            return None;
        }
        let state = &mut browser.tabs.active_mut().knowledge;
        change(state);
        Some(state.clone())
    }

    fn cancel(&self) {
        if let Some(
            Pending::Read(cancel) | Pending::Search(cancel) | Pending::CancellableWrite(cancel),
        ) = self.pending.take()
        {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    fn run<T: Send + 'static>(
        self: &Rc<Self>,
        job: Job,
        hold: Option<device_release::TransferGuard>,
        work: impl FnOnce(Store, Cancellation) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        self.cancel();
        let epoch = self.epoch.get();
        let cancel = Cancellation::default();
        self.pending.replace(Some(match job {
            Job::Read => Pending::Read(cancel.clone()),
            Job::Search => Pending::Search(cancel.clone()),
            Job::Write => Pending::Write,
            Job::CancellableWrite => Pending::CancellableWrite(cancel.clone()),
        }));
        self.sync_controls();
        let view = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result = gio::spawn_blocking(move || {
                let store = Store::from_environment().map_err(error_text)?;
                cancel.check().map_err(error_text)?;
                work(store, cancel)
            })
            .await;
            let Some(view) = view.upgrade().filter(|view| view.epoch.get() == epoch) else {
                return;
            };
            view.pending.take();
            match result {
                Ok(Ok(value)) => done(&view, value),
                Ok(Err(message)) => view.status.set_text(&message),
                Err(_) => view.status.set_text("知识库操作失败。"),
            }
            view.publish_live_index_changes();
            view.sync_controls();
        });
    }

    fn sync_controls(&self) {
        let idle = self.pending.borrow().is_none();
        let space = self.spaces.active().is_some();
        self.create_space.set_sensitive(idle);
        self.use_current_folder.set_sensitive(idle && space);
        self.create_collection.set_sensitive(idle && space);
        self.smart_collections.sync_controls(idle && space);
        self.web_links.set_sensitive(idle && space);
        self.add.set_sensitive(idle && space);
        self.add_index
            .set_sensitive(idle && space && self.search.index_idle());
        self.draft.sync_controls(
            idle && space
                && (self.roots.active().is_some_and(|index| index > 0)
                    || self.catalog.borrow().roots.len() == 1),
        );
        self.metadata
            .set_sensitive(idle && self.documents.selected_row().is_some());
        let show_pdf = self.is_pdf();
        let show_image = self.is_image();
        let show_media = self.is_media();
        self.pdf.sync_controls(idle && show_pdf);
        self.image.sync_controls(idle && show_image);
        self.media.sync_controls(idle && show_media);
        let show_text = !show_pdf && !show_image && !show_media;
        let editable = show_text
            && self
                .open
                .borrow()
                .as_ref()
                .is_some_and(|open| text_workspace::supports_text(open.path()));
        let readable_code = show_text && self.text_reader.is_code();
        self.editors
            .sync_controls(editable || readable_code, editable, idle);
        self.excerpt_clipboard.sync_controls(self, idle);
        let has_selection = if show_pdf {
            self.pdf.has_selection()
        } else if show_image {
            self.image.has_selection()
        } else if show_media {
            self.media.selected().is_some()
        } else {
            self.reader.buffer().has_selection() && self.open.borrow().is_some()
        };
        self.capture.set_sensitive(idle && has_selection);
        self.search.sync_controls(
            idle && space,
            self.roots.is_sensitive() && !self.catalog.borrow().roots.is_empty(),
            self.roots.active().is_some_and(|position| position > 0),
        );
    }

    fn refresh(self: &Rc<Self>, state: TabState) {
        self.layout.set_document(state.document.is_some());
        self.search.prepare(&state.query);
        self.rebuilding.set(true);
        clear_rows(&self.documents);
        self.documents.set_sensitive(false);
        self.collections.set_sensitive(false);
        self.roots.set_sensitive(false);
        self.rebuilding.set(false);
        let space = state.space;
        let collection = state.collection;
        let inbox = state.inbox;
        let root = state.root.clone();
        self.run(
            Job::Read,
            None,
            move |store, _| {
                let spaces = store.spaces().map_err(error_text)?;
                let space = space
                    .filter(|space| spaces.iter().any(|(id, _)| id == space))
                    .or_else(|| spaces.first().map(|(id, _)| *id));
                let (collection, root, mut catalog) =
                    read_catalog(&store, spaces, space, collection, root)?;
                if inbox {
                    catalog
                        .documents
                        .retain(|doc| doc.state == ReadingState::Inbox);
                }
                let jobs = space
                    .map(|space| store.pending_index_refreshes(space))
                    .transpose()
                    .map_err(error_text)?
                    .unwrap_or_default();
                Ok((space, collection, root, catalog, jobs))
            },
            move |view, (space, collection, root, catalog, jobs)| {
                view.catalog.replace(catalog);
                let mut unselected = false;
                let Some(state) = view.update(|state| {
                    state.space = space;
                    state.collection = collection;
                    state.root = root;
                    if state.document.as_ref().is_some_and(|id| {
                        !view
                            .catalog
                            .borrow()
                            .documents
                            .iter()
                            .any(|doc| &doc.id == id)
                    }) {
                        state.document = None;
                        state.pdf_page = None;
                        unselected = inbox;
                    }
                }) else {
                    return;
                };
                if unselected {
                    view.clear_reader();
                }
                view.render_catalog(&state);
                view.resume_index_jobs(space, jobs);
                let stale = state.document.as_ref().is_some_and(|id| {
                    view.open
                        .borrow()
                        .as_ref()
                        .is_none_or(|open| open.document_id() != id)
                        && !view.pdf.displays_document(id)
                        && !view.image.displays_document(id)
                        && !view.media.displays_document(id)
                });
                if stale {
                    view.open_document(state.document, state.query.submitted);
                } else if state.query.submitted {
                    view.search_documents(state);
                }
            },
        );
    }

    fn render_catalog(self: &Rc<Self>, state: &TabState) {
        self.rebuilding.set(true);
        let catalog = self.catalog.borrow();
        self.spaces.remove_all();
        for (_, name) in &catalog.spaces {
            self.spaces.append_text(name);
        }
        self.spaces.set_active(
            catalog
                .spaces
                .iter()
                .position(|(id, _)| Some(*id) == state.space)
                .map(|index| index as u32),
        );
        self.collections.remove_all();
        self.collections.append_text("全部资料");
        for (_, name) in &catalog.collections {
            self.collections.append_text(name);
        }
        self.collections.set_active(Some(
            catalog
                .collections
                .iter()
                .position(|(id, _)| Some(*id) == state.collection)
                .map_or(0, |index| index as u32 + 1),
        ));
        self.smart_collections
            .render(state.space, state.inbox, &catalog.smart_collections);
        self.roots.remove_all();
        self.roots.append_text("全部来源");
        for root in &catalog.roots {
            self.roots.append_text(&display_path(&root.path));
        }
        self.roots.set_active(Some(
            catalog
                .roots
                .iter()
                .position(|root| Some(&root.path) == state.root.as_ref())
                .map_or(0, |index| index as u32 + 1),
        ));
        clear_rows(&self.documents);
        for doc in &catalog.documents {
            let row = list_row(&display_path(&doc.path));
            self.documents.append(&row);
            if state.document.as_deref() == Some(doc.id.as_str()) {
                self.documents.select_row(Some(&row));
            }
        }
        drop(catalog);
        self.render_setup_hint();
        self.render_intake(state);
        self.collections.set_sensitive(state.space.is_some());
        self.roots.set_sensitive(state.space.is_some());
        self.documents.set_sensitive(state.space.is_some());
        self.layout.set_document(state.document.is_some());
        self.rebuilding.set(false);
        self.set_backlink_scope(state);
        self.sync_live_index(state);
        self.search.sync_semantic_scope(&state.query, state.space);
        self.sync_controls();
    }

    fn render_setup_hint(&self) {
        let catalog = self.catalog.borrow();
        let hint = if catalog.spaces.is_empty() {
            "先输入名称并新建知识空间。之后可选择来源目录，更新索引，再搜索正文。"
        } else if catalog.roots.is_empty() {
            "此空间还没有来源。选择当前目录，确认加入空间并建立索引后即可搜索正文。"
        } else if !catalog.unavailable_roots.is_empty() {
            "部分来源或索引暂不可用。已收藏资料仍可阅读，可更新来源索引后重试搜索。"
        } else if !catalog.unindexed_roots.is_empty() {
            "此空间有尚未索引的来源。点击更新来源索引后，可搜索正文并收藏阅读。"
        } else if catalog.documents.is_empty() {
            "来源已就绪。搜索正文，选择结果后点击收藏并阅读。"
        } else {
            ""
        };
        self.setup_hint.set_text(hint);
        self.setup_hint.set_visible(!hint.is_empty());
    }

    fn render_intake(&self, state: &TabState) {
        let (label, action) = match &state.intake {
            Some(intake @ Intake::Root(_, _)) => (display_path(intake.path()), "加入空间"),
            Some(intake @ Intake::File(_, _)) => (display_path(intake.path()), "收藏文件"),
            None => (String::new(), "添加来源"),
        };
        self.intake.set_text(&label);
        self.intake.set_visible(state.intake.is_some());
        self.add.set_label(action);
        self.add.set_visible(state.intake.is_some());
        self.add_index
            .set_visible(matches!(state.intake, Some(Intake::Root(_, _))));
    }

    fn filter(self: &Rc<Self>, field: u8, position: Option<usize>) {
        let Some(view) = self.update(|state| {
            let catalog = self.catalog.borrow();
            match field {
                0 => {
                    state.space = position
                        .and_then(|position| catalog.spaces.get(position).map(|(id, _)| *id));
                    state.collection = None;
                    state.root = None;
                }
                1 => {
                    state.collection = position
                        .and_then(|position| position.checked_sub(1))
                        .and_then(|position| catalog.collections.get(position).map(|(id, _)| *id))
                }
                _ => {
                    state.root = position
                        .and_then(|position| position.checked_sub(1))
                        .and_then(|position| {
                            catalog.roots.get(position).map(|root| root.path.clone())
                        })
                }
            }
            state.document = None;
            state.pdf_page = None;
        }) else {
            return;
        };
        if field != 1 {
            self.search.clear_index_status();
        }
        if field == 0 {
            self.stop_live_index();
        }
        self.clear_reader();
        self.refresh(view);
    }

    fn create_space(self: &Rc<Self>) {
        let name = self.space_name.text().trim().to_owned();
        if name.is_empty() || self.current().is_none() || self.pending.borrow().is_some() {
            return;
        }
        self.run(
            Job::Write,
            None,
            move |store, _| store.create_space(&name).map_err(error_text),
            |view, space| {
                view.space_name.set_text("");
                if let Some(state) = view.update(|state| {
                    state.space = Some(space);
                    state.collection = None;
                    state.root = None;
                    state.document = None;
                    state.pdf_page = None;
                }) {
                    view.search.clear_index_status();
                    view.clear_reader();
                    view.refresh(state);
                }
            },
        );
    }

    fn create_collection(self: &Rc<Self>) {
        let name = self.collection_name.text().trim().to_owned();
        let Some(space) = self.current().and_then(|state| state.space) else {
            return;
        };
        if name.is_empty() || self.pending.borrow().is_some() {
            return;
        }
        self.run(
            Job::Write,
            None,
            move |store, _| store.create_collection(space, &name).map_err(error_text),
            |view, collection| {
                view.collection_name.set_text("");
                if let Some(state) = view.update(|state| {
                    state.collection = Some(collection);
                    state.document = None;
                    state.pdf_page = None;
                }) {
                    view.clear_reader();
                    view.refresh(state);
                }
            },
        );
    }

    fn collect(self: &Rc<Self>) {
        self.collect_source(false);
    }

    fn collect_source(self: &Rc<Self>, index_source: bool) {
        if self.pending.borrow().is_some() || (index_source && !self.search.index_idle()) {
            return;
        }
        let Some(state) = self.current() else { return };
        let (Some(space), Some(intake)) = (state.space, state.intake) else {
            return;
        };
        let Some(hold) = self.hold(intake.path()) else {
            return;
        };
        let collection = state.collection;
        let root_path = match &intake {
            Intake::Root(path, _) => Some(path.clone()),
            Intake::File(_, _) => None,
        };
        self.run(
            Job::Write,
            Some(hold),
            move |mut store, cancel| match intake {
                Intake::Root(path, identity) => {
                    text_workspace::attach_expected_root(&mut store, space, &path, identity)
                        .map_err(error_text)?;
                    if index_source {
                        let root = store
                            .roots(space)
                            .map_err(error_text)?
                            .into_iter()
                            .find(|root| root.path == path)
                            .ok_or("来源目录已离开此空间。")?;
                        store
                            .request_index_refresh(space, &root)
                            .map_err(error_text)?;
                    }
                    Ok(None)
                }
                Intake::File(path, identity) => {
                    let root = store
                        .roots(space)
                        .map_err(error_text)?
                        .into_iter()
                        .filter(|root| path.starts_with(&root.path))
                        .max_by_key(|root| root.path.components().count())
                        .ok_or("请先将该文件所在目录加入这个知识空间。")?;
                    let relative = path.strip_prefix(&root.path).map_err(error_text)?;
                    if pdf::supports(relative) {
                        let open = pdf_workspace::register_expected_pdf(
                            &mut store, space, &root.path, relative, identity, collection, &cancel,
                        )
                        .map_err(pdf::error)?;
                        Ok(Some(open.document_id().to_owned()))
                    } else if image_workspace::supports_image(relative) {
                        let open = image_workspace::register_expected_image(
                            &mut store,
                            space,
                            &root.path,
                            relative,
                            identity,
                            image_workspace::CollectImage {
                                collection,
                                size: image::SIZE,
                            },
                            &cancel,
                        )
                        .map_err(image::error)?;
                        Ok(Some(open.document_id().to_owned()))
                    } else if media_workspace::supports_media(relative) {
                        let open = media_workspace::register_expected_media(
                            &mut store, space, &root.path, relative, identity, collection, &cancel,
                        )
                        .map_err(media::error)?;
                        Ok(Some(open.document_id().to_owned()))
                    } else if code_workspace::supports_code(relative) {
                        let open = code_workspace::register_expected_code(
                            &mut store, space, &root.path, relative, identity, collection, &cancel,
                        )
                        .map_err(error_text)?;
                        Ok(Some(open.document_id().to_owned()))
                    } else {
                        let open = text_workspace::register_expected_text(
                            &mut store, space, &root.path, relative, identity, collection, &cancel,
                        )
                        .map_err(error_text)?;
                        Ok(Some(open.document_id().to_owned()))
                    }
                }
            },
            move |view, document| {
                view.status.set_text(if document.is_some() {
                    "已收藏文件。"
                } else if index_source {
                    "已加入来源目录，正在建立索引。"
                } else {
                    "已加入来源目录。点击更新来源索引以搜索正文。"
                });
                if let Some(state) = view.update(|state| {
                    state.intake = None;
                    if root_path.is_some() {
                        state.root = root_path;
                    }
                    if document.is_some() {
                        state.root = None;
                        state.document = document;
                        state.pdf_page = None;
                    }
                }) {
                    view.search.reset_index_attempt();
                    view.refresh(state);
                }
            },
        );
    }

    fn clear_reader(&self) {
        self.layout.reset_reader_scroll();
        self.backlinks.clear();
        self.open.take();
        self.text_reader.clear();
        self.editors.sync_controls(false, false, false);
        self.pdf.clear();
        self.image.clear();
        self.media.clear();
        self.reader_stack.set_visible_child_name("text");
        self.comment.set_text("");
        self.reader.buffer().set_text("");
        self.title.set_text("选择资料以阅读原文");
        self.capture.set_label("保存选区摘录");
        self.capture.set_sensitive(false);
        self.show_excerpts(Vec::new());
    }

    fn open_document(self: &Rc<Self>, document: Option<String>, restore_search: bool) {
        let Some(state) = self.update(|state| {
            if state.document != document {
                state.pdf_page = None;
            }
            state.document = document.clone();
        }) else {
            return;
        };
        self.cancel();
        self.clear_reader();
        self.layout.set_document(state.document.is_some());
        let (Some(space), Some(document)) = (state.space, document) else {
            return;
        };
        let Some(path) = self.document_path(&document) else {
            return;
        };
        self.set_backlink_scope(&state);
        if pdf::supports(&path) {
            self.open_pdf_document(
                space,
                document,
                &path,
                state.pdf_page.unwrap_or(1),
                restore_search,
            );
            return;
        }
        if image_workspace::supports_image(&path) {
            self.open_image_document(space, document, &path, restore_search);
            return;
        }
        if media_workspace::supports_media(&path) {
            self.open_media_document(space, document, &path, restore_search);
            return;
        }
        let Some(hold) = self.hold_document(&document) else {
            return;
        };
        self.status.set_text("正在核对来源…");
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                let excerpts = store.excerpts(space, &document).map_err(error_text)?;
                let open = text_workspace::open_text(&mut store, space, &document, &cancel)
                    .map_err(error_text);
                Ok((excerpts, open))
            },
            move |view, (excerpts, open)| {
                view.show_excerpts(excerpts);
                match open {
                    Ok(open) => {
                        view.display_document(open);
                        view.status.set_text("");
                    }
                    Err(message) => view.status.set_text(&message),
                }
                if restore_search
                    && let Some(state) = view.current().filter(|state| state.query.submitted)
                {
                    view.search_documents(state);
                }
            },
        );
    }

    fn display_document(&self, open: OpenText) {
        self.show_text_source(Arc::new(open));
    }

    fn show_text_source(&self, source: Arc<OpenText>) {
        self.reader_stack.set_visible_child_name("text");
        self.title.set_text(&display_path(source.path()));
        self.reader.buffer().set_text(source.text());
        self.open.replace(Some(source.clone()));
        self.capture
            .set_label(if code_workspace::supports_code(source.path()) {
                "保存代码行"
            } else {
                "保存选区摘录"
            });
        self.text_reader.show(source);
    }

    fn show_excerpts(&self, excerpts: Vec<Excerpt>) {
        self.show_saved_excerpts(excerpts.into_iter().map(SavedExcerpt::Text).collect());
    }

    fn show_saved_excerpts(&self, excerpts: Vec<SavedExcerpt>) {
        clear_rows(&self.excerpts);
        for excerpt in &excerpts {
            if let SavedExcerpt::Text(excerpt) = excerpt
                && let Some(anchor) = excerpt.anchor.code()
            {
                let position = code::location(anchor);
                let quote = excerpt.anchor.quote().lines().next().unwrap_or_default();
                let caption = [position.as_str(), &excerpt.comment, quote]
                    .into_iter()
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                self.excerpts.append(&list_row(&caption));
                continue;
            }
            let (quote, comment, page) = match excerpt {
                SavedExcerpt::Text(excerpt) => (excerpt.anchor.quote(), &excerpt.comment, None),
                SavedExcerpt::Pdf(excerpt) => (
                    excerpt.anchor.quote(),
                    &excerpt.comment,
                    Some((
                        u64::from(excerpt.anchor.page_index()) + 1,
                        excerpt.anchor.display_label(),
                    )),
                ),
                SavedExcerpt::Image(excerpt) => {
                    let position = image::describe(excerpt.anchor);
                    let caption = if excerpt.comment.is_empty() {
                        position
                    } else {
                        format!("{} · {position}", excerpt.comment)
                    };
                    self.excerpts.append(&list_row(&caption));
                    continue;
                }
                SavedExcerpt::Media(excerpt) => {
                    let position = media::describe(excerpt.anchor);
                    let caption = if excerpt.comment.is_empty() {
                        position
                    } else {
                        format!("{} · {position}", excerpt.comment)
                    };
                    self.excerpts.append(&list_row(&caption));
                    continue;
                }
            };
            let quote = quote.lines().next().unwrap_or_default();
            let caption = if comment.is_empty() {
                quote.to_owned()
            } else {
                format!("{comment} · {quote}")
            };
            let caption = match page {
                Some((page, Some(label))) => format!("第 {page} 页（页标 {label}） · {caption}"),
                Some((page, None)) => format!("第 {page} 页 · {caption}"),
                None => caption,
            };
            self.excerpts.append(&list_row(&caption));
        }
        self.saved_excerpts.replace(excerpts);
        self.excerpt_clipboard
            .sync_controls(self, self.pending.borrow().is_none());
    }

    fn capture_selection(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(space) = self.current().and_then(|state| state.space) else {
            return;
        };
        if self.is_pdf() {
            self.capture_pdf(space);
            return;
        }
        if self.is_image() {
            self.capture_image(space);
            return;
        }
        if self.is_media() {
            self.capture_media(space);
            return;
        }
        let Some(open) = self.open.borrow().clone() else {
            return;
        };
        let Some(range) = selected_range(&self.reader.buffer(), open.text()) else {
            return;
        };
        let code_lines = if code_workspace::supports_code(open.path()) {
            let Some(lines) = CodeLineRange::covering(open.text(), range.clone()) else {
                return;
            };
            Some(lines)
        } else {
            None
        };
        let hold = if code_lines.is_some() {
            let Some(hold) = self.hold(open.path()) else {
                return;
            };
            Some(hold)
        } else {
            None
        };
        let Ok(request_id) = markdown::new_id() else {
            self.status.set_text("无法生成摘录编号。");
            return;
        };
        let comment = self.comment.text().to_string();
        let original_comment = comment.clone();
        self.run(
            Job::Write,
            hold,
            move |mut store, cancel| {
                if let Some(lines) = code_lines {
                    code_workspace::capture_lines(
                        &mut store,
                        space,
                        &open,
                        CodeSelection {
                            request_id: &request_id,
                            lines,
                            comment: &comment,
                        },
                        &cancel,
                    )
                } else {
                    text_workspace::capture_selection(
                        &mut store,
                        space,
                        &open,
                        CaptureSelection {
                            request_id: &request_id,
                            range,
                            comment: &comment,
                            markdown_hint: None,
                        },
                    )
                }
                .map_err(error_text)?;
                store
                    .excerpts(space, open.document_id())
                    .map_err(error_text)
            },
            move |view, excerpts| {
                if view.comment.text().as_str() == original_comment {
                    view.comment.set_text("");
                }
                view.show_excerpts(excerpts);
                view.status.set_text("摘录已保存。");
            },
        );
    }

    fn reopen(self: &Rc<Self>, excerpt: Excerpt) {
        let Some(state) = self.current() else { return };
        let (Some(space), Some(document)) = (state.space, state.document) else {
            return;
        };
        let Some(hold) = self.hold_document(&document) else {
            return;
        };
        if excerpt.anchor.code().is_some() {
            self.run(
                Job::Read,
                Some(hold),
                move |mut store, cancel| {
                    code_workspace::reopen_excerpt(&mut store, space, &excerpt, &cancel)
                        .map_err(error_text)
                },
                |view, reopened| view.display_reopened_code(reopened),
            );
            return;
        }
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                text_workspace::reopen_excerpt(&mut store, space, &excerpt, &cancel)
                    .map_err(error_text)
            },
            |view, reopened| view.display_reopened_text(reopened),
        );
    }

    fn display_reopened_text(&self, reopened: text_workspace::ReopenedExcerpt) {
        self.open.take();
        self.capture.set_sensitive(false);
        if let Some(source) = reopened.source {
            let source = Arc::new(source);
            self.show_text_source(source.clone());
            match reopened.resolution {
                AnchorResolution::Exact(range) => {
                    self.highlight(source.text(), range, "已定位摘录原文。")
                }
                AnchorResolution::Updated(range) => {
                    self.highlight(source.text(), range, "来源已更新，已重新定位摘录。")
                }
                AnchorResolution::Ambiguous { .. } => {
                    self.status.set_text("找到多个可能位置，请核对原文。")
                }
                AnchorResolution::Unavailable(reason) => self.status.set_text(unavailable(reason)),
            }
        } else {
            self.text_reader.clear();
            self.reader.buffer().set_text("");
            if let AnchorResolution::Unavailable(reason) = reopened.resolution {
                self.status.set_text(unavailable(reason));
            }
        }
    }

    fn hold(&self, path: &Path) -> Option<device_release::TransferGuard> {
        match device_release::hold_transfer(&[path]) {
            Ok(held) => Some(held),
            Err(message) => {
                self.status.set_text(message);
                None
            }
        }
    }

    fn hold_document(&self, document: &str) -> Option<device_release::TransferGuard> {
        self.hold(&self.document_path(document)?)
    }

    fn document_path(&self, document: &str) -> Option<PathBuf> {
        self.catalog
            .borrow()
            .documents
            .iter()
            .find(|candidate| candidate.id == document)
            .map(|candidate| candidate.path.clone())
    }

    fn is_pdf(&self) -> bool {
        self.reader_stack.visible_child_name().as_deref() == Some("pdf")
    }

    fn is_image(&self) -> bool {
        self.reader_stack.visible_child_name().as_deref() == Some("image")
    }

    fn is_media(&self) -> bool {
        self.reader_stack.visible_child_name().as_deref() == Some("media")
    }

    fn highlight(&self, text: &str, range: TextRange, status: &str) {
        let Some(range) = range.as_range() else {
            return;
        };
        let (Some(before), Some(selection)) = (text.get(..range.start), text.get(range)) else {
            return;
        };
        let start = before.chars().count() as i32;
        let end = start + selection.chars().count() as i32;
        let buffer = self.reader.buffer();
        let mut start = buffer.iter_at_offset(start);
        let end = buffer.iter_at_offset(end);
        buffer.apply_tag_by_name(QUOTE_TAG, &start, &end);
        buffer.select_range(&start, &end);
        self.reader.scroll_to_iter(&mut start, 0.1, false, 0.0, 0.0);
        self.status.set_text(status);
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) fn supports_source(name: &OsStr) -> bool {
    let path = Path::new(name);
    text_workspace::supports_text(path)
        || code_workspace::supports_code(path)
        || text_workspace::supports_log(path)
        || pdf::supports(path)
        || image_workspace::supports_image(path)
        || media_workspace::supports_media(path)
}

fn error_text(error: impl std::fmt::Display) -> String {
    format!("知识库操作失败：{error}")
}

fn display_path(path: &std::path::Path) -> String {
    crate::trash_ui::display_path(path.as_os_str())
}

fn read_catalog(
    store: &Store,
    spaces: Vec<(SpaceId, String)>,
    space: Option<SpaceId>,
    collection: Option<CollectionId>,
    root: Option<PathBuf>,
) -> Result<(Option<CollectionId>, Option<PathBuf>, Catalog), String> {
    let mut catalog = Catalog {
        spaces,
        ..Catalog::default()
    };
    let Some(space) = space else {
        return Ok((None, None, catalog));
    };
    catalog.collections = store.collections(space).map_err(error_text)?;
    catalog.smart_collections = store.smart_collections(space).map_err(error_text)?;
    catalog.roots = store.roots(space).map_err(error_text)?;
    if !catalog.roots.is_empty() {
        match jwm_knowledge::text_index::TextIndex::from_environment() {
            Ok(index) => {
                for root in &catalog.roots {
                    match index.index_revision(store, space, root) {
                        Ok(None) => {
                            if jwm_knowledge::local_source::root_identity(&root.path).is_ok_and(
                                |identity| identity.key_bytes().as_slice() == root.identity,
                            ) {
                                catalog.unindexed_roots.push(root.path.clone());
                            } else {
                                catalog.unavailable_roots.push(root.path.clone());
                            }
                        }
                        Ok(Some(_)) => {}
                        Err(_) => catalog.unavailable_roots.push(root.path.clone()),
                    }
                }
            }
            Err(_) => catalog
                .unavailable_roots
                .extend(catalog.roots.iter().map(|root| root.path.clone())),
        }
    }
    let collection =
        collection.filter(|collection| catalog.collections.iter().any(|(id, _)| id == collection));
    let root = root.filter(|path| catalog.roots.iter().any(|root| &root.path == path));
    catalog.documents = store.documents(space, collection).map_err(error_text)?;
    if let Some(root) = &root {
        catalog.documents.retain(|doc| doc.path.starts_with(root));
    }
    Ok((collection, root, catalog))
}

fn unavailable(reason: AnchorUnavailable) -> &'static str {
    match reason {
        AnchorUnavailable::Source(SourceUnavailable::Missing) => "来源文件已失效。",
        AnchorUnavailable::Source(SourceUnavailable::Offline) => "来源目录暂不可用。",
        AnchorUnavailable::Source(SourceUnavailable::Replaced) => "来源已被替换。",
        AnchorUnavailable::Source(SourceUnavailable::IdentityConflict) => {
            "来源的 Notes 文档身份冲突。"
        }
        AnchorUnavailable::Source(SourceUnavailable::Unverified) => "无法核对原文身份。",
        AnchorUnavailable::QuoteNotFound => "当前版本中未找到摘录原文。",
        AnchorUnavailable::MarkdownBlockUnavailable => "原 Markdown 块暂无法定位。",
        AnchorUnavailable::CapturedRangeMismatch | AnchorUnavailable::InvalidAnchor => {
            "无法定位摘录。"
        }
    }
}

fn byte_offset(text: &str, characters: i32) -> Option<usize> {
    let characters = usize::try_from(characters).ok()?;
    text.char_indices()
        .map(|(offset, _)| offset)
        .chain([text.len()])
        .nth(characters)
}

fn selected_range(buffer: &gtk::TextBuffer, text: &str) -> Option<std::ops::Range<usize>> {
    let (start, end) = buffer.selection_bounds()?;
    Some(byte_offset(text, start.offset())?..byte_offset(text, end.offset())?)
}

fn add_quote_tag(buffer: &gtk::TextBuffer) {
    let quote_tag = gtk::TextTag::builder()
        .name(QUOTE_TAG)
        .underline(gtk::pango::Underline::Single)
        .weight(700)
        .build();
    buffer.tag_table().add(&quote_tag);
}

fn heading(caption: &str) -> gtk::Label {
    let text = gtk::Label::new(Some(caption));
    text.add_css_class("heading");
    text.set_xalign(0.0);
    text
}

fn combo(name: &str, caption: &str) -> gtk::ComboBoxText {
    let combo = gtk::ComboBoxText::new();
    combo.set_widget_name(name);
    crate::browser_chrome::accessible_text(&combo, caption, None);
    combo
}

fn name_field(parent: &gtk::Box, placeholder: &str, label: &str) -> (gtk::Entry, gtk::Button) {
    let group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    group.add_css_class("linked");
    let field = gtk::Entry::builder()
        .placeholder_text(placeholder)
        .width_chars(10)
        .hexpand(true)
        .build();
    let action = gtk::Button::with_label(label);
    group.append(&field);
    group.append(&action);
    parent.append(&group);
    (field, action)
}

fn scroll(content: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .child(content)
        .vexpand(true)
        .hexpand(true)
        .build()
}

fn clear_rows(rows: &gtk::ListBox) {
    while let Some(row) = rows.row_at_index(0) {
        rows.remove(&row);
    }
}

fn list_row(text: &str) -> gtk::ListBoxRow {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .margin_top(5)
        .margin_bottom(5)
        .margin_start(6)
        .margin_end(6)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    gtk::ListBoxRow::builder()
        .child(&label)
        .tooltip_text(text)
        .build()
}

#[cfg(test)]
mod tests;
