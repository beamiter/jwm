//! The tab's knowledge view and user-initiated collection and reading actions.

use crate::{Browser, Shared, TabId, device_release, tabs::Tabs};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::results::current_row_index;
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

mod ai_config;
mod ai_panel;
mod asset_marks;
mod auto_attach;
mod backlinks;
mod batch_sources;
mod code;
mod content_passage;
mod draft;
mod excerpt_clipboard;
mod federated_sources;
mod graph;
mod history;
mod history_search;
mod image;
mod incoming_anchor;
mod layout;
mod media;
mod media_compat;
mod media_review;
mod media_stream;
#[cfg(test)]
mod media_tests;
mod metadata;
mod notes;
mod organize;
mod pdf;
mod recent_sources;
mod remote_sources;
mod search;
mod session;
mod smart_collections;
mod source_browser;
mod source_views;
mod text_reader;
mod unified_sources;
mod web_links;
mod workspace_manage;

const QUOTE_TAG: &str = "jwm-knowledge-quote";

#[derive(Clone, Default)]
pub(super) struct TabState {
    pub(super) active: bool,
    space: Option<SpaceId>,
    collection: Option<CollectionId>,
    inbox: bool,
    show_collected: bool,
    source_preferences: source_browser::Preferences,
    location: unified_sources::Location,
    ssh_folder: Option<PathBuf>,
    unified_preferences: unified_sources::Preferences,
    root: Option<PathBuf>,
    document: Option<String>,
    pdf_page: Option<u32>,
    incoming_excerpt: Option<String>,
    intake: Option<Intake>,
    query: search::Query,
    synced_location: Option<auto_attach::SyncedLocation>,
}

impl TabState {
    fn shows_source_files(&self) -> bool {
        !self.show_collected && !self.query.submitted
    }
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
    remote_roots: Vec<String>,
    documents: Vec<Document>,
    unindexed_roots: Vec<PathBuf>,
    unavailable_roots: Vec<PathBuf>,
}

enum Job {
    Read,
    Search,
    PdfFind,
    Write,
    CancellableWrite,
}

enum Pending {
    Read(Cancellation),
    Search(Cancellation),
    PdfFind(Cancellation),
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
    remove_root: gtk::Button,
    space_name: gtk::Entry,
    create_space: gtk::Button,
    collection_name: gtk::Entry,
    create_collection: gtk::Button,
    setup_hint: gtk::Label,
    use_current_folder: gtk::Button,
    pick_folder: gtk::Button,
    batch_sources: gtk::Button,
    intake_card: gtk::Box,
    intake: gtk::Label,
    add: gtk::Button,
    add_index: gtk::Button,
    cancel_intake: gtk::Button,
    draft: draft::Action,
    documents: gtk::ListBox,
    empty_docs_label: gtk::Label,
    empty_docs_browse: gtk::Button,
    source_browser: source_browser::Pane,
    unified_sources: Rc<unified_sources::Pane>,
    layout: Rc<layout::Layout>,
    ai_panel: Rc<ai_panel::Pane>,
    search: search::Pane,
    smart_collections: smart_collections::Pane,
    source_views: gtk::Button,
    recent_sources: gtk::Button,
    history: gtk::Button,
    remote_sources: gtk::Button,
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
    reading_stats: gtk::Label,
    excerpts_toggle: gtk::ToggleButton,
    excerpts_revealer: gtk::Revealer,
    excerpts_count_badge: gtk::Label,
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
    session_writer: RefCell<session::SessionWriter>,
    catalog: RefCell<Catalog>,
    open: RefCell<Option<Arc<OpenText>>>,
    pending_jump_range: RefCell<Option<std::ops::Range<usize>>>,
    saved_excerpts: RefCell<Vec<SavedExcerpt>>,
    folder_chooser: RefCell<Option<gtk::FileChooserNative>>,
}

impl View {
    pub(super) fn install(
        window: &gtk::ApplicationWindow,
        modes: &gtk::Stack,
        browser: &Shared,
        files: FileWidgets<'_>,
    ) -> Rc<Self> {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel.set_widget_name("jwm-files-knowledge");
        panel.add_css_class("jwm-knowledge");
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        toolbar.add_css_class("jwm-knowledge-toolbar");
        let back_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        back_box.append(&gtk::Image::from_icon_name("go-previous-symbolic"));
        back_box.append(&gtk::Label::new(Some("文件")));
        let back = gtk::Button::builder().child(&back_box).build();
        back.set_action_name(Some("win.files-mode"));
        back.set_tooltip_text(Some("返回文件视图（Alt+K）"));
        toolbar.append(&back);
        let kb_title = heading("知识库");
        kb_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        kb_title.add_css_class("jwm-knowledge-title");
        toolbar.append(&kb_title);
        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("刷新知识库（F5）"));
        refresh.set_action_name(Some("win.knowledge-refresh"));
        toolbar.append(&refresh);

        // Centered floating Quick-Switcher Omnibox trigger (Ctrl+K / Ctrl+P)
        let omnibox_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let omnibox_icon = gtk::Image::from_icon_name("system-search-symbolic");
        omnibox_icon.add_css_class("dim-label");
        let omnibox_label = gtk::Label::builder()
            .label("快速跳转资料、图谱或命令…")
            .xalign(0.0)
            .hexpand(true)
            .width_chars(0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        omnibox_label.add_css_class("dim-label");
        let omnibox_key = gtk::Label::new(Some("Ctrl+K"));
        omnibox_key.add_css_class("jwm-keycap");
        omnibox_box.append(&omnibox_icon);
        omnibox_box.append(&omnibox_label);
        omnibox_box.append(&omnibox_key);
        let omnibox = gtk::Button::builder()
            .child(&omnibox_box)
            .hexpand(true)
            .tooltip_text("打开命令面板并模糊快跳当前空间资料（Ctrl+K / Ctrl+P）")
            .build();
        omnibox.set_widget_name("jwm-knowledge-omnibox-trigger");
        omnibox.add_css_class("jwm-knowledge-omnibox");
        omnibox.set_action_name(Some("win.command-palette"));
        toolbar.append(&omnibox);

        let tools_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        tools_group.add_css_class("jwm-knowledge-toolbar-group");
        let ai_panel_button = gtk::Button::with_label("AI 研究");
        ai_panel_button.set_widget_name("jwm-knowledge-ai-panel-open");
        ai_panel_button.set_tooltip_text(Some(
            "打开或收起右侧停靠式 AI 研究工作台（多轮持久化会话与可点击引用，Alt+A）",
        ));
        crate::browser_chrome::accessible_text(&ai_panel_button, "AI 研究工作台", None);
        ai_panel_button.set_action_name(Some("win.knowledge-ai-panel"));
        let graph_button = gtk::Button::from_icon_name("emblem-shared-symbolic");
        graph_button.set_widget_name("jwm-knowledge-graph-open");
        graph_button.set_tooltip_text(Some(
            "打开空间知识图谱（显式引用、[[标题双链]]与标签关系，Alt+G）",
        ));
        crate::browser_chrome::accessible_text(&graph_button, "知识图谱", None);
        graph_button.set_action_name(Some("win.knowledge-graph"));
        let ai_button = gtk::Button::from_icon_name("preferences-system-symbolic");
        ai_button.set_widget_name("jwm-knowledge-ai-settings-open");
        ai_button.set_tooltip_text(Some("配置本机 Ollama 或 OpenAI 兼容模型与语义向量模型"));
        crate::browser_chrome::accessible_text(&ai_button, "AI 模型设置", None);
        ai_button.set_action_name(Some("win.knowledge-ai-settings"));
        let web_links = web_links::button();
        let history = history::button();
        tools_group.append(&ai_panel_button);
        tools_group.append(&graph_button);
        tools_group.append(&ai_button);
        tools_group.append(&history);
        tools_group.append(&web_links);
        toolbar.append(&tools_group);
        let view_menu = build_knowledge_view_menu();
        toolbar.append(&view_menu);
        panel.append(&toolbar);

        let navigation = gtk::Box::new(gtk::Orientation::Vertical, 10);
        navigation.add_css_class("jwm-knowledge-nav");

        // Card 1: Workspace (Spaces & Collections with progressive disclosure)
        let workspace_card = nav_card();
        let spaces = combo("jwm-knowledge-spaces", "知识空间");
        let (space_header, space_add_toggle) =
            section_header_with_toggle("空间", "list-add-symbolic", "新建知识空间");
        space_add_toggle.set_widget_name("jwm-knowledge-space-add-toggle");
        workspace_card.append(&space_header);
        workspace_card.append(&spaces);
        let space_form_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let (space_name, create_space) = name_field(&space_form_box, "新空间名称", "新建空间");
        space_name.set_widget_name("jwm-knowledge-space-name");
        create_space.set_widget_name("jwm-knowledge-create-space");
        let space_revealer = reveal_drawer(&space_form_box, false);
        bind_revealer(&space_add_toggle, &space_revealer);
        workspace_card.append(&space_revealer);
        let setup_hint = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .build();
        setup_hint.set_widget_name("jwm-knowledge-setup-hint");
        setup_hint.add_css_class("jwm-knowledge-setup-hint");
        workspace_card.append(&setup_hint);

        let collections = combo("jwm-knowledge-collections", "集合");
        let (coll_header, coll_add_toggle) =
            section_header_with_toggle("集合", "list-add-symbolic", "新建集合");
        coll_add_toggle.set_widget_name("jwm-knowledge-collection-add-toggle");
        workspace_card.append(&coll_header);
        workspace_card.append(&collections);
        let coll_form_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let (collection_name, create_collection) =
            name_field(&coll_form_box, "新集合名称", "新建集合");
        collection_name.set_widget_name("jwm-knowledge-collection-name");
        create_collection.set_widget_name("jwm-knowledge-create-collection");
        let coll_revealer = reveal_drawer(&coll_form_box, false);
        bind_revealer(&coll_add_toggle, &coll_revealer);
        workspace_card.append(&coll_revealer);
        navigation.append(&workspace_card);

        // Card 2: Sources & Index
        let sources_card = nav_card();
        let roots = combo("jwm-knowledge-roots", "来源目录");
        for cell in roots.cells() {
            if let Ok(text) = cell.downcast::<gtk::CellRendererText>() {
                text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                text.set_max_width_chars(18);
            }
        }
        roots.connect_changed(|roots| {
            roots.set_tooltip_text(roots.active_text().as_deref());
        });
        let locations = combo("jwm-knowledge-locations", "资料位置");
        locations.set_hexpand(true);
        sources_card.append(&section_heading("资料位置"));
        sources_card.append(&locations);
        roots.set_hexpand(true);
        let remove_root = gtk::Button::from_icon_name("list-remove-symbolic");
        remove_root.set_widget_name("jwm-knowledge-remove-root");
        remove_root.set_tooltip_text(Some("从当前空间移除所选来源目录（不删除原文件）"));
        crate::browser_chrome::accessible_text(&remove_root, "移除所选来源目录", None);
        remove_root.set_sensitive(false);
        let roots_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        roots_row.add_css_class("linked");
        roots_row.append(&roots);
        roots_row.append(&remove_root);
        let (roots_header, sources_add_toggle) =
            section_header_with_toggle("来源目录", "folder-new-symbolic", "添加本地或批量来源目录");
        sources_add_toggle.set_widget_name("jwm-knowledge-sources-add-toggle");
        sources_card.append(&roots_header);
        sources_card.append(&roots_row);

        let add_sources_box = gtk::Box::new(gtk::Orientation::Vertical, 5);
        let pick_folder = gtk::Button::with_label("选择本地目录…");
        pick_folder.set_widget_name("jwm-knowledge-pick-folder");
        pick_folder.set_tooltip_text(Some("浏览并选择本地文件夹作为当前空间的来源目录"));
        add_sources_box.append(&pick_folder);
        let batch_sources = batch_sources::button();
        add_sources_box.append(&batch_sources);
        let use_current_folder = gtk::Button::with_label("选择当前目录作为来源…");
        use_current_folder.set_widget_name("jwm-knowledge-use-current-folder");
        add_sources_box.append(&use_current_folder);
        let sources_add_revealer = reveal_drawer(&add_sources_box, false);
        bind_revealer(&sources_add_toggle, &sources_add_revealer);
        sources_card.append(&sources_add_revealer);

        let intake_card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        intake_card.set_widget_name("jwm-knowledge-intake-card");
        intake_card.add_css_class("jwm-knowledge-intake-card");
        intake_card.set_visible(false);
        let intake = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .build();
        intake_card.append(&intake);
        let add_index = gtk::Button::with_label("加入空间并建立索引");
        add_index.set_widget_name("jwm-knowledge-add-index");
        add_index.add_css_class("suggested-action");
        add_index.set_tooltip_text(Some(
            "将此目录加入空间并扫描其中支持的文件，建立可搜索的正文索引",
        ));
        intake_card.append(&add_index);
        let intake_secondary = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let add = gtk::Button::with_label("添加来源");
        add.set_widget_name("jwm-knowledge-add");
        add.set_hexpand(true);
        let cancel_intake = gtk::Button::with_label("取消");
        cancel_intake.set_widget_name("jwm-knowledge-cancel-intake");
        intake_secondary.append(&add);
        intake_secondary.append(&cancel_intake);
        intake_card.append(&intake_secondary);
        sources_card.append(&intake_card);
        navigation.append(&sources_card);

        // Card 3: Quick Draft Creation (collapsible)
        let draft_card = nav_card();
        let (draft_header, draft_toggle) = section_header_with_toggle(
            "新建笔记 / Canvas",
            "document-new-symbolic",
            "展开或收起快速新建笔记面板",
        );
        draft_toggle.set_widget_name("jwm-knowledge-draft-toggle");
        draft_card.append(&draft_header);
        let draft_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let draft = draft::Action::new(&draft_box);
        let draft_revealer = reveal_drawer(&draft_box, false);
        bind_revealer(&draft_toggle, &draft_revealer);
        draft_card.append(&draft_revealer);
        navigation.append(&draft_card);

        let documents = gtk::ListBox::new();
        documents.set_widget_name("jwm-knowledge-documents");
        documents.add_css_class("jwm-knowledge-list");
        install_documents_context_menu(&documents);
        documents.set_activate_on_single_click(false);
        let empty_docs = gtk::Box::new(gtk::Orientation::Vertical, 10);
        empty_docs.add_css_class("jwm-knowledge-empty");
        empty_docs.add_css_class("jwm-knowledge-empty-card");
        empty_docs.set_valign(gtk::Align::Center);
        let empty_icon = gtk::Image::from_icon_name("accessories-dictionary-symbolic");
        empty_icon.set_pixel_size(42);
        empty_icon.add_css_class("dim-label");
        let empty_docs_label = gtk::Label::builder()
            .label("尚无已收藏资料。\n可从来源目录挑选文档，或使用上方搜索栏快速检索。")
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .build();
        empty_docs_label.add_css_class("dim-label");
        let empty_docs_browse = gtk::Button::with_label("浏览来源目录文件");
        empty_docs_browse.set_widget_name("jwm-knowledge-empty-browse");
        empty_docs_browse.add_css_class("suggested-action");
        empty_docs_browse.set_halign(gtk::Align::Center);
        empty_docs_browse.set_visible(false);
        empty_docs.append(&empty_icon);
        empty_docs.append(&empty_docs_label);
        empty_docs.append(&empty_docs_browse);
        documents.set_placeholder(Some(&empty_docs));

        let source_browser = source_browser::Pane::new();
        let document_column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        document_column.add_css_class("jwm-knowledge-doc-column");
        document_column.append(&section_heading("资料"));
        let search = search::Pane::new(
            &document_column,
            &sources_card,
            &documents,
            source_browser.widget(),
        );
        // Card 4: Views, Inbox & Remote
        let views_card = nav_card();
        let smart_collections = smart_collections::Pane::new(&views_card);
        let source_views = gtk::Button::with_label("资料智能视图…");
        source_views.set_widget_name("jwm-knowledge-source-views");
        source_views.set_sensitive(false);
        views_card.append(&source_views);
        let recent_sources = recent_sources::button();
        recent_sources.set_sensitive(false);
        views_card.append(&recent_sources);
        let remote_sources = remote_sources::button();
        views_card.append(&remote_sources);
        navigation.append(&views_card);

        let reader = gtk::TextView::builder()
            .editable(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .pixels_above_lines(2)
            .pixels_below_lines(2)
            .left_margin(16)
            .right_margin(16)
            .top_margin(12)
            .bottom_margin(12)
            .build();
        reader.set_widget_name("jwm-knowledge-reader");
        reader.add_css_class("jwm-knowledge-reader-surface");
        add_quote_tag(&reader.buffer());
        let title = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        title.add_css_class("heading");
        let reading_stats = gtk::Label::builder().visible(false).build();
        reading_stats.set_widget_name("jwm-knowledge-reading-stats");
        reading_stats.add_css_class("jwm-knowledge-reading-stats");
        let reader_column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        reader_column.add_css_class("jwm-knowledge-reader-column");
        let reader_toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        reader_toolbar.add_css_class("jwm-knowledge-reader-header");
        reader_toolbar.append(&title);
        reader_toolbar.append(&reading_stats);
        let reader_actions_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        reader_actions_group.add_css_class("jwm-knowledge-toolbar-group");
        let backlinks = backlinks::Pane::new(&reader_actions_group);
        let metadata = metadata::button();
        reader_actions_group.append(&metadata);
        reader_toolbar.append(&reader_actions_group);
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

        // Smart Collapsible Excerpts & Annotations Drawer
        let drawer_label_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let drawer_icon = gtk::Image::from_icon_name("bookmark-new-symbolic");
        let drawer_title = gtk::Label::builder()
            .label("摘录与批注")
            .xalign(0.0)
            .hexpand(true)
            .build();
        drawer_title.add_css_class("jwm-section-title");
        let excerpts_count_badge = gtk::Label::new(Some("0"));
        excerpts_count_badge.add_css_class("jwm-knowledge-badge");
        drawer_label_box.append(&drawer_icon);
        drawer_label_box.append(&drawer_title);
        drawer_label_box.append(&excerpts_count_badge);
        let excerpts_toggle = gtk::ToggleButton::builder()
            .child(&drawer_label_box)
            .tooltip_text("展开或收起当前资料的摘录与批注抽屉（有摘录或选中文本时自动展开）")
            .build();
        excerpts_toggle.set_widget_name("jwm-knowledge-excerpts-toggle");
        excerpts_toggle.add_css_class("jwm-knowledge-drawer-header");
        reader_column.append(&excerpts_toggle);

        let drawer_body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let (comment, capture) = name_field(&drawer_body, "摘录评论（可选）", "保存选区摘录");
        capture.set_widget_name("jwm-knowledge-capture");
        let excerpts = gtk::ListBox::new();
        excerpts.set_widget_name("jwm-knowledge-excerpts");
        excerpts.add_css_class("jwm-knowledge-list");
        excerpts.set_activate_on_single_click(false);
        let excerpt_scroll = gtk::ScrolledWindow::builder()
            .min_content_height(82)
            .child(&excerpts)
            .build();
        drawer_body.append(&excerpt_scroll);
        let excerpt_clipboard = excerpt_clipboard::Actions::new(&drawer_body);
        let excerpts_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(160)
            .reveal_child(false)
            .child(&drawer_body)
            .build();
        bind_revealer(&excerpts_toggle, &excerpts_revealer);
        reader_column.append(&excerpts_revealer);
        backlinks.mount(&reader_column);

        let source_pages = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        let layout = layout::Layout::new(
            &toolbar,
            scroll(&navigation),
            document_column,
            source_browser.mount_reader(&reader_column),
            &source_pages,
        );
        let unified_sources = unified_sources::Pane::new(window, locations, &source_pages);
        let ai_panel = ai_panel::Pane::new();
        let workspace_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        workspace_row.set_hexpand(true);
        workspace_row.set_vexpand(true);
        workspace_row.append(layout.widget());
        workspace_row.append(ai_panel.widget());
        panel.append(&workspace_row);
        let status = gtk::Label::builder().wrap(true).xalign(0.0).build();
        status.set_widget_name("jwm-knowledge-status");
        status.add_css_class("jwm-knowledge-status-bar");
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
            remove_root,
            space_name,
            create_space,
            collection_name,
            create_collection,
            setup_hint,
            use_current_folder,
            pick_folder,
            batch_sources,
            intake_card,
            intake,
            add,
            add_index,
            cancel_intake,
            draft,
            documents,
            empty_docs_label,
            empty_docs_browse,
            source_browser,
            unified_sources,
            layout,
            ai_panel: ai_panel.clone(),
            search,
            smart_collections,
            source_views,
            recent_sources,
            history,
            remote_sources,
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
            reading_stats,
            excerpts_toggle,
            excerpts_revealer,
            excerpts_count_badge,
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
            session_writer: RefCell::default(),
            catalog: RefCell::default(),
            open: RefCell::default(),
            pending_jump_range: RefCell::default(),
            saved_excerpts: RefCell::default(),
            folder_chooser: RefCell::default(),
        });
        view.ai_panel.bind_view(Rc::downgrade(&view));
        view.connect(window, &panel, files.selection);
        view.draft.connect(&view);
        view.search.connect(&view);
        view.source_browser.connect(&view);
        view.unified_sources.connect(&view);
        view.smart_collections.connect(&view);
        recent_sources::connect(&view, &view.recent_sources);
        history::connect(&view, &view.history);
        batch_sources::connect(&view, &view.batch_sources);
        remote_sources::connect(&view, &view.remote_sources);
        let weak = Rc::downgrade(&view);
        view.source_views.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_source_views();
            }
        });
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

    fn connect(
        self: &Rc<Self>,
        window: &gtk::ApplicationWindow,
        panel: &gtk::Box,
        selection: &gtk::MultiSelection,
    ) {
        let view = Rc::downgrade(self);
        // A retained GtkWindow can outlive its native surface. Retire the
        // current page before queued completions can publish into it.
        window.connect_unrealize(move |_| {
            if let Some(view) = view.upgrade() {
                view.requested.set(None);
                view.displayed.set(None);
                view.stop_page();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
            let Some(view) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == gtk::gdk::Key::Escape
                && (view.ai_panel.close_if_open() || view.layout.exit_zen_mode())
            {
                return glib::Propagation::Stop;
            }
            if key == gtk::gdk::Key::F9 && modifiers.is_empty() {
                view.layout.toggle_nav_sidebar();
                return glib::Propagation::Stop;
            }
            if modifiers == gtk::gdk::ModifierType::CONTROL_MASK {
                match key {
                    gtk::gdk::Key::f | gtk::gdk::Key::F => {
                        if !view
                            .unified_sources
                            .focus_query(view.layout.sources_page().as_deref())
                        {
                            view.search.focus_query();
                        }
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::p | gtk::gdk::Key::P => {
                        if let Some(root) = view.reader.root() {
                            let _ = root.activate_action("win.command-palette", None);
                        }
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            }
            if modifiers == gtk::gdk::ModifierType::ALT_MASK {
                match key {
                    gtk::gdk::Key::z | gtk::gdk::Key::Z => {
                        view.layout.toggle_zen_mode();
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::m | gtk::gdk::Key::M => {
                        view.set_browse_mode(!view.search.is_browse_active());
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::a | gtk::gdk::Key::A => {
                        view.ai_panel.toggle();
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::d | gtk::gdk::Key::D => {
                        view.open_or_create_daily_note();
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::t | gtk::gdk::Key::T => {
                        workspace_manage::open_tag_browser(&view);
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::g | gtk::gdk::Key::G => {
                        graph::open(&view);
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::bracketleft => {
                        view.step_knowledge_document(false);
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::bracketright => {
                        view.step_knowledge_document(true);
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            }
            if modifiers
                == (gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK)
                && matches!(key, gtk::gdk::Key::e | gtk::gdk::Key::E)
            {
                if view.capture.is_sensitive() {
                    view.capture.emit_clicked();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        panel.add_controller(keys);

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
        {
            let toggle = gio::SimpleAction::new("toggle-knowledge", None);
            let view = Rc::downgrade(self);
            toggle.connect_activate(move |_, _| {
                if let Some(view) = view.upgrade()
                    && let Some(browser) = view.browser.upgrade()
                {
                    let active = browser.borrow().in_knowledge();
                    view.show(!active, None);
                }
            });
            window.add_action(&toggle);
        }
        self.register_workspace_actions(window);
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
            if let Some(intake) = view.intake_from_files("knowledge-add-root", &selection, true) {
                view.stage_intake(intake);
                return;
            }
            let fallback_path = view.browser.upgrade().and_then(|browser| {
                let browser = browser.borrow();
                (browser.tabs.active().remote.is_none()
                    && browser.tabs.active().knowledge.active
                    && !browser.dialog_open
                    && !device_release::is_preparing(browser.path()))
                .then(|| browser.path().clone())
            });
            let Some(path) = fallback_path else {
                view.status
                    .set_text("当前目录不可用。请返回文件视图，打开一个本地目录后重试。");
                return;
            };
            view.stage_local_folder(path);
        });
        let weak = Rc::downgrade(self);
        self.pick_folder.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.pick_local_folder();
            }
        });
        let weak = Rc::downgrade(self);
        self.cancel_intake.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(state) = view.update(|state| state.intake = None)
            {
                view.render_intake(&state);
                view.sync_controls();
            }
        });
        let weak = Rc::downgrade(self);
        self.remove_root.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.remove_selected_root();
            }
        });
        let weak = Rc::downgrade(self);
        self.empty_docs_browse.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.set_browse_mode(true);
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
                view.unified_sources.refresh();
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
        for (entry, callback) in [
            (&self.space_name, Self::create_space as fn(&Rc<Self>)),
            (&self.collection_name, Self::create_collection),
            (&self.comment, Self::capture_selection),
        ] {
            let view = Rc::downgrade(self);
            entry.connect_activate(move |_| {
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
        self.documents.connect_row_selected(move |list, row| {
            if let Some(view) = view.upgrade().filter(|view| !view.rebuilding.get()) {
                let document = if let Some(row) = row {
                    let Some(index) = current_row_index(list, row) else {
                        return;
                    };
                    view.catalog
                        .borrow()
                        .documents
                        .get(index as usize)
                        .map(|doc| doc.id.clone())
                } else {
                    None
                };
                view.open_document(document, false);
                if row.is_some() {
                    view.layout.show_reader(true);
                }
            }
        });
        let view = Rc::downgrade(self);
        self.documents.connect_row_activated(move |list, row| {
            if current_row_index(list, row).is_some()
                && let Some(view) = view.upgrade()
            {
                view.layout.show_reader(true);
            }
        });
        let view = Rc::downgrade(self);
        self.excerpts.connect_row_activated(move |list, row| {
            if let Some(view) = view.upgrade()
                && let Some(index) = current_row_index(list, row)
            {
                let excerpt = view.saved_excerpts.borrow().get(index as usize).cloned();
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
        self.reader
            .buffer()
            .connect_has_selection_notify(move |buf| {
                if let Some(view) = view.upgrade() {
                    if buf.has_selection() {
                        view.excerpts_toggle.set_active(true);
                        view.excerpts_revealer.set_reveal_child(true);
                    }
                    view.sync_controls();
                }
            });
    }

    fn stop_page(&self) {
        self.backlinks.cancel();
        self.source_browser.cancel();
        self.unified_sources.stop();
        self.cancel_index_jobs();
        self.stop_live_index();
        self.search.cancel_semantic_build();
        self.cancel();
    }

    pub(super) fn sync(self: &Rc<Self>, tabs: &Tabs) {
        let shown = tabs.active().knowledge.active.then(|| tabs.active_id());
        if self.requested.replace(shown) == shown {
            return;
        }
        if shown.is_some() {
            self.set_files_chrome_visible(false);
        }
        self.stop_page();
        let view = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(view) = view.upgrade().filter(|view| view.requested.get() == shown) else {
                return;
            };
            let Some(browser) = view.browser.upgrade() else {
                return;
            };
            let (state, local, current, target) = {
                let browser = browser.borrow();
                let tab = browser.tabs.active();
                (
                    tab.knowledge.clone(),
                    tab.remote.is_none(),
                    tab.knowledge.active.then(|| browser.tabs.active_id()),
                    auto_attach::CurrentTarget::from_tab(
                        &tab.path,
                        tab.remote.as_ref().map(|remote| remote.location()),
                    ),
                )
            };
            if current == shown {
                view.show_page(state, local, shown, target);
            }
        });
    }

    fn set_files_chrome_visible(&self, visible: bool) {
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
            widget.set_visible(visible);
        }
    }

    fn apply_mode_visibility(&self, knowledge: bool) {
        self.set_files_chrome_visible(!knowledge);
        if let Some(modes) = self.modes.upgrade() {
            modes.set_visible_child_name(if knowledge { "knowledge" } else { "files" });
        }
    }

    fn show_page(
        self: &Rc<Self>,
        state: TabState,
        local: bool,
        shown: Option<TabId>,
        target: auto_attach::CurrentTarget,
    ) {
        self.displayed.set(shown);
        self.layout.show_sources_page("local");
        self.layout.show_reader(false);
        self.rebuilding.set(true);
        self.clear_reader();
        self.status.set_text("");
        self.source_browser.clear();
        self.source_browser.restore(&state.source_preferences);
        self.search
            .set_browse_active(!state.show_collected, state.query.submitted);
        self.search.restore(&state.query);
        let semantic_scope = if local && shown.is_some() {
            state.space
        } else {
            None
        };
        self.search
            .sync_semantic_scope(&state.query, semantic_scope);
        self.apply_mode_visibility(shown.is_some());
        self.rebuilding.set(false);
        if shown.is_some() {
            self.catalog.replace(Catalog::default());
            self.render_catalog(&state);
            if let Some(id) = state.incoming_excerpt {
                self.update(|tab| tab.incoming_excerpt = None);
                self.open_incoming_excerpt(id);
            } else if state.intake.is_none()
                && state.synced_location.as_ref() != Some(&target.synced_location())
            {
                self.open_current_location(state, target);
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

    fn open_current_location(self: &Rc<Self>, state: TabState, target: auto_attach::CurrentTarget) {
        let hold = match &target {
            auto_attach::CurrentTarget::Local(path) => {
                if device_release::is_preparing(path) {
                    self.status.set_text(device_release::PREPARING);
                    self.refresh(state);
                    return;
                }
                match self.hold(path) {
                    Some(hold) => Some(hold),
                    None => {
                        self.refresh(state);
                        return;
                    }
                }
            }
            auto_attach::CurrentTarget::Sftp { .. } => None,
            auto_attach::CurrentTarget::Docker => {
                self.update(|tab| tab.synced_location = Some(auto_attach::SyncedLocation::Docker));
                self.status
                    .set_text("知识库暂不支持直接加入 Docker 容器目录。");
                self.refresh(state);
                return;
            }
        };
        // Restore both fields before dispatch. Resetting either GtkEntry
        // on completion discards edits or selections made during attachment.
        let Some(state) = self.update(|state| {
            state.source_preferences.reset_location();
            state.query = search::Query::default();
        }) else {
            return;
        };
        self.source_browser.restore(&state.source_preferences);
        self.layout
            .set_document(state.document.is_some() || self.source_browser.showing_preview());
        self.rebuilding.set(true);
        self.search.restore(&state.query);
        clear_rows(&self.documents);
        self.documents.set_sensitive(false);
        self.collections.set_sensitive(false);
        self.roots.set_sensitive(false);
        self.rebuilding.set(false);
        let space = state.space;
        let collection = state.collection;
        let inbox = state.inbox;
        self.run(
            Job::Write,
            hold,
            move |mut store, _| match target {
                auto_attach::CurrentTarget::Local(path) => {
                    auto_attach::attach_and_read_local(&mut store, space, collection, inbox, &path)
                }
                auto_attach::CurrentTarget::Sftp { server, path, uri } => {
                    auto_attach::attach_and_read_sftp(
                        &mut store, space, collection, inbox, &server, &path, &uri,
                    )
                }
                auto_attach::CurrentTarget::Docker => unreachable!(),
            },
            move |view, outcome| {
                let status = outcome.status_message();
                let attached_new = outcome.attached_new;
                let auto_attach::AutoAttachOutcome {
                    space,
                    collection,
                    root,
                    folder,
                    location,
                    ssh_folder,
                    catalog,
                    jobs,
                    synced,
                    ..
                } = outcome;
                view.catalog.replace(catalog);
                let Some(state) = view.update(|state| {
                    state.space = Some(space);
                    state.collection = collection;
                    state.root = root;
                    state.location = location;
                    state.ssh_folder = ssh_folder;
                    state.synced_location = Some(synced);
                    state.show_collected = false;
                    state.document = None;
                    state.pdf_page = None;
                    state.source_preferences.focus_folder(folder);
                }) else {
                    return;
                };
                view.clear_reader();
                if attached_new {
                    view.search.reset_index_attempt();
                    view.unified_sources.invalidate();
                }
                if let Some(message) = status {
                    view.status.set_text(&message);
                }
                view.render_catalog(&state);
                view.resume_index_jobs(Some(space), jobs);
            },
        );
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
            let tab = browser.tabs.active_mut();
            tab.knowledge.active = active;
            if active
                && intake.is_none()
                && tab.knowledge.space.is_none()
                && let Some(saved) = session::load()
            {
                self.text_reader.restore_prose_scale(saved.prose_scale);
                if saved.space_id.is_some()
                    && saved.show_collected
                    && saved.document_id.is_some()
                    && tab.remote.is_none()
                {
                    // Resume the explicit collected reader through the catalog.
                    // Initial Files auto-attach would clear the restored selection;
                    // a later navigation still has a different target.
                    tab.knowledge.synced_location =
                        Some(auto_attach::SyncedLocation::Local(tab.path.clone()));
                }
                tab.knowledge.space = saved.space_id.map(SpaceId::from_raw);
                tab.knowledge.collection = saved.collection_id.map(CollectionId::from_raw);
                tab.knowledge.show_collected = saved.show_collected;
                tab.knowledge.document = saved.document_id;
                tab.knowledge.pdf_page = saved.pdf_page;
            }
            if let Some(intake) = intake {
                // Explicit intake already determines the active source.
                // Returning to this tab must restore its reader, not run a
                // second auto-attach for the same browser location.
                let target = auto_attach::CurrentTarget::from_tab(
                    &tab.path,
                    tab.remote.as_ref().map(|remote| remote.location()),
                );
                tab.knowledge.synced_location = Some(target.synced_location());
                tab.knowledge.intake = Some(intake);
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

    fn take_pending(&self) -> Option<Pending> {
        let pending = self.pending.take();
        if matches!(pending, Some(Pending::Search(_))) {
            self.search.set_busy(false);
        }
        pending
    }

    fn cancel(&self) {
        let pending = self.take_pending();
        let pdf_find = matches!(pending, Some(Pending::PdfFind(_)));
        if let Some(
            Pending::Read(cancel)
            | Pending::Search(cancel)
            | Pending::PdfFind(cancel)
            | Pending::CancellableWrite(cancel),
        ) = pending
        {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if pdf_find {
            self.pdf.set_finding(false);
        }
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
        let searching = matches!(job, Job::Search);
        self.pending.replace(Some(match job {
            Job::Read => Pending::Read(cancel.clone()),
            Job::Search => Pending::Search(cancel.clone()),
            Job::PdfFind => Pending::PdfFind(cancel.clone()),
            Job::Write => Pending::Write,
            Job::CancellableWrite => Pending::CancellableWrite(cancel.clone()),
        }));
        if searching {
            self.search.set_busy(true);
        }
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
            view.take_pending();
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
        let selected_root = self.roots.active().is_some_and(|position| position > 0);
        self.create_space.set_sensitive(idle);
        self.pick_folder.set_sensitive(idle && space);
        self.batch_sources.set_sensitive(idle && space);
        self.use_current_folder.set_sensitive(idle && space);
        self.remove_root
            .set_sensitive(idle && space && selected_root);
        self.create_collection.set_sensitive(idle && space);
        self.smart_collections.sync_controls(idle && space);
        self.source_views.set_sensitive(idle && space);
        self.recent_sources.set_sensitive(idle && space);
        self.history.set_sensitive(
            space && {
                let catalog = self.catalog.borrow();
                !catalog.roots.is_empty() || !catalog.remote_roots.is_empty()
            },
        );
        self.web_links.set_sensitive(idle && space);
        self.add.set_sensitive(idle && space);
        self.add_index
            .set_sensitive(idle && space && self.search.index_idle());
        self.cancel_intake.set_sensitive(idle);
        self.draft.sync_controls(
            idle && space && (selected_root || self.catalog.borrow().roots.len() == 1),
        );
        self.metadata
            .set_sensitive(idle && self.documents.selected_row().is_some());
        let show_pdf = self.is_pdf();
        let show_image = self.is_image();
        let show_media = self.is_media();
        let finding = matches!(*self.pending.borrow(), Some(Pending::PdfFind(_)));
        self.pdf
            .sync_controls(idle && show_pdf, finding && show_pdf);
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
        self.layout
            .set_document(state.document.is_some() || self.source_browser.showing_preview());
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
                    if let unified_sources::Location::Sftp(uri) = &state.location
                        && !view.catalog.borrow().remote_roots.contains(uri)
                    {
                        state.location = unified_sources::Location::Local;
                    }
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
                if state.location != unified_sources::Location::Local {
                    return;
                }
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
            let row = document_row(doc);
            self.documents.append(&row);
            if state.document.as_deref() == Some(doc.id.as_str()) {
                self.documents.select_row(Some(&row));
            }
        }
        let doc_count = catalog.documents.len();
        let has_spaces = !catalog.spaces.is_empty();
        let has_roots = !catalog.roots.is_empty();
        drop(catalog);
        self.search.update_counts(doc_count);
        self.search
            .set_browse_active(!state.show_collected, state.query.submitted);
        self.empty_docs_label.set_text(if !has_spaces {
            "请先在左侧新建一个知识空间。"
        } else if !has_roots {
            "当前空间尚无来源目录。请在左侧「选择本地目录…」或「选择当前目录」添加来源。"
        } else if state.inbox {
            "收件箱中暂无未读资料。"
        } else {
            "尚无已收藏资料。可点击下方按钮直接浏览来源目录中的文件，或在上方搜索正文。"
        });
        self.empty_docs_browse
            .set_visible(has_spaces && has_roots && !state.inbox);
        self.render_setup_hint();
        self.render_intake(state);
        self.collections.set_sensitive(state.space.is_some());
        self.roots.set_sensitive(state.space.is_some());
        self.documents.set_sensitive(state.space.is_some());
        self.layout
            .set_document(state.document.is_some() || self.source_browser.showing_preview());
        self.rebuilding.set(false);
        self.unified_sources.render_locations(self, state);
        self.set_backlink_scope(state);
        self.ai_panel.set_space(state.space);
        self.persist_knowledge_session(state);
        {
            let titles: Vec<String> = self
                .catalog
                .borrow()
                .documents
                .iter()
                .filter_map(|doc| {
                    doc.path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(str::to_owned)
                })
                .collect();
            self.text_reader.set_wikilink_candidates(titles);
        }
        self.sync_live_index(state);
        self.search.sync_semantic_scope(&state.query, state.space);
        self.sync_controls();
        if state.shows_source_files() && state.location == unified_sources::Location::Local {
            self.refresh_source_browser();
        }
        if !has_spaces
            && self
                .spaces
                .root()
                .and_downcast::<gtk::Window>()
                .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
                .is_some_and(|focus| focus.is_ancestor(&self.spaces))
        {
            self.space_name.grab_focus();
        }
    }

    fn remote_sources_changed(self: &Rc<Self>, space: SpaceId) {
        let Some(state) = self.current().filter(|state| state.space == Some(space)) else {
            return;
        };
        self.unified_sources.invalidate();
        self.refresh(state);
    }

    fn render_setup_hint(&self) {
        let catalog = self.catalog.borrow();
        let hint = if catalog.spaces.is_empty() {
            "先输入名称并新建知识空间。之后可选择来源目录，更新索引，再搜索正文或浏览来源文件。"
        } else if catalog.roots.is_empty() {
            "此空间还没有来源。选择本地目录或当前目录，确认加入空间并建立索引后即可搜索正文或浏览文件。"
        } else if !catalog.unavailable_roots.is_empty() {
            "部分来源或索引暂不可用。已收藏资料仍可阅读，可更新来源索引后重试搜索。"
        } else if !catalog.unindexed_roots.is_empty() {
            "此空间有尚未索引的来源。点击更新来源索引后，可搜索正文并收藏阅读。"
        } else if catalog.documents.is_empty() {
            "来源已就绪。可搜索正文，或切换到「来源文件」直接浏览并阅读。"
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
        self.intake_card.set_visible(state.intake.is_some());
        self.intake.set_text(&label);
        self.intake.set_visible(state.intake.is_some());
        self.add.set_label(action);
        self.add.set_visible(state.intake.is_some());
        self.add_index
            .set_visible(matches!(state.intake, Some(Intake::Root(_, _))));
        self.cancel_intake.set_visible(state.intake.is_some());
    }

    fn stage_intake(self: &Rc<Self>, intake: Intake) {
        if let Some(state) = self.update(|state| state.intake = Some(intake)) {
            self.status.set_text("");
            self.render_intake(&state);
            self.sync_controls();
            if self.add_index.is_visible() && self.add_index.is_sensitive() {
                self.add_index.grab_focus();
            } else {
                self.add.grab_focus();
            }
        }
    }

    fn stage_local_folder(self: &Rc<Self>, path: PathBuf) {
        if device_release::is_preparing(&path) {
            self.status.set_text(device_release::PREPARING);
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let local = jwm_knowledge::local_source::root_identity(&path)
                    .map_err(|error| error.to_string())?;
                let bytes = local.key_bytes();
                let identity = FileIdentity {
                    device: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
                    inode: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
                };
                Ok::<_, String>((path, identity))
            })
            .await;
            let Some(view) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(Ok((path, identity))) => view.stage_intake(Intake::Root(path, identity)),
                Ok(Err(_)) | Err(_) => view
                    .status
                    .set_text("所选目录不可读或包含符号链接，请选择一个本地目录。"),
            }
        });
    }

    fn pick_local_folder(self: &Rc<Self>) {
        if self.pending.borrow().is_some()
            || self.folder_chooser.borrow().is_some()
            || self.current().and_then(|s| s.space).is_none()
        {
            return;
        }
        let Some(parent) = self.reader.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let chooser = gtk::FileChooserNative::builder()
            .transient_for(&parent)
            .modal(true)
            .title("选择知识库来源目录")
            .action(gtk::FileChooserAction::SelectFolder)
            .accept_label("选择此目录")
            .build();
        if let Some(browser) = self.browser.upgrade() {
            let browser = browser.borrow();
            if browser.tabs.active().remote.is_none() {
                let _ = chooser.set_current_folder(Some(&gio::File::for_path(browser.path())));
            }
        }
        let weak = Rc::downgrade(self);
        chooser.connect_response(move |chooser, response| {
            if let Some(view) = weak.upgrade() {
                view.folder_chooser.take();
                if response == gtk::ResponseType::Accept {
                    if let Some(path) = chooser.file().and_then(|file| file.path()) {
                        view.stage_local_folder(path);
                    } else {
                        view.status.set_text("请选择一个本地目录。");
                    }
                }
            }
            chooser.destroy();
        });
        self.folder_chooser.replace(Some(chooser.clone()));
        chooser.show();
    }

    fn remove_selected_root(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current() else {
            return;
        };
        let (Some(space), Some(root_path)) = (state.space, state.root) else {
            return;
        };
        let Some(parent) = self.reader.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let space_name = self
            .catalog
            .borrow()
            .spaces
            .iter()
            .find(|(id, _)| *id == space)
            .map(|(_, name)| name.clone())
            .unwrap_or_default();
        let root_display = display_path(&root_path);
        let weak = Rc::downgrade(self);
        organize::confirm_remove_root(&parent, &space_name, &root_display, move || {
            let Some(view) = weak
                .upgrade()
                .filter(|view| view.pending.borrow().is_none())
            else {
                return;
            };
            if view.current().and_then(|s| s.space) != Some(space) {
                return;
            }
            let path = root_path.clone();
            view.run(
                Job::Write,
                None,
                move |store, _| store.revoke_root(space, &path).map_err(error_text),
                move |view, ()| {
                    view.status
                        .set_text("已从当前知识空间移除来源目录，原文件已保留。");
                    if let Some(state) = view.update(|state| {
                        state.root = None;
                        state.query.clear_session();
                    }) {
                        view.search.clear_index_status();
                        view.refresh(state);
                    }
                },
            );
        });
    }

    fn set_browse_mode(self: &Rc<Self>, browse: bool) {
        let Some(state) = self.update(|state| {
            state.location = unified_sources::Location::Local;
            state.show_collected = !browse;
            if state.query.submitted {
                state.query.submitted = false;
                state.query.clear_session();
            }
        }) else {
            return;
        };
        self.unified_sources.render_locations(self, &state);
        self.rebuilding.set(true);
        self.search.set_browse_active(browse, state.query.submitted);
        self.search.prepare(&state.query);
        self.rebuilding.set(false);
        if browse {
            self.refresh_source_browser();
        } else {
            self.leave_source_preview(&state);
        }
        self.sync_controls();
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
                    state.location = unified_sources::Location::Local;
                    state.unified_preferences = unified_sources::Preferences::default();
                }
                1 => {
                    state.collection = position
                        .and_then(|position| position.checked_sub(1))
                        .and_then(|position| catalog.collections.get(position).map(|(id, _)| *id));
                    state.show_collected = true;
                    state.location = unified_sources::Location::Local;
                }
                _ => {
                    state.root = position
                        .and_then(|position| position.checked_sub(1))
                        .and_then(|position| {
                            catalog.roots.get(position).map(|root| root.path.clone())
                        });
                    state.location = unified_sources::Location::Local;
                }
            }
            state.document = None;
            state.pdf_page = None;
        }) else {
            return;
        };
        if field != 1 {
            // A different space or root must retire its old rows and
            // actions before the asynchronous catalog read starts.
            self.source_browser.set_space(view.space);
            self.source_browser.clear();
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
        if self.current().is_none() || self.pending.borrow().is_some() {
            return;
        }
        if name.is_empty() {
            self.status.set_text("请输入知识空间名称。");
            self.space_name.grab_focus();
            return;
        }
        self.run(
            Job::Write,
            None,
            move |store, _| store.create_space(&name).map_err(error_text),
            |view, space| {
                view.space_name.set_text("");
                view.status.set_text("已新建知识空间。");
                if let Some(state) = view.update(|state| {
                    state.space = Some(space);
                    state.location = unified_sources::Location::Local;
                    state.unified_preferences = unified_sources::Preferences::default();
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
        if self.pending.borrow().is_some() {
            return;
        }
        if name.is_empty() {
            self.status.set_text("请输入集合名称。");
            self.collection_name.grab_focus();
            return;
        }
        self.run(
            Job::Write,
            None,
            move |store, _| store.create_collection(space, &name).map_err(error_text),
            |view, collection| {
                view.collection_name.set_text("");
                view.status.set_text("已新建集合。");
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
        self.source_browser.show_reader();
        self.layout.reset_reader_scroll();
        self.backlinks.clear();
        self.open.take();
        self.reading_stats.set_visible(false);
        self.reading_stats.set_text("");
        self.excerpts_count_badge.set_text("0");
        self.excerpts_toggle.set_active(false);
        self.excerpts_revealer.set_reveal_child(false);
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
        if self.text_reader.has_unsaved_edits() {
            self.status
                .set_text("提示：上一个文档存在未保存的编辑改动（已切换文档）。");
        }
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
                        let pending = view.pending_jump_range.take();
                        let opened_id = open.document_id().to_owned();
                        view.display_document(open);
                        // Opening from the catalog does not redraw it. Save
                        // only the successfully resolved current document.
                        if let Some(state) = view
                            .current()
                            .filter(|state| state.document.as_deref() == Some(opened_id.as_str()))
                        {
                            view.persist_knowledge_session(&state);
                        }
                        if let Some(range) = pending
                            && let Some(source) = view.open.borrow().clone()
                        {
                            view.highlight_byte_range(
                                source.text(),
                                range,
                                "已定位到引用原文位置。",
                            );
                        } else {
                            view.status.set_text("");
                        }
                    }
                    Err(message) => {
                        view.pending_jump_range.take();
                        view.status.set_text(&message);
                    }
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
        let stats = format_reading_stats(source.text());
        self.reading_stats.set_text(&stats);
        self.reading_stats.set_visible(!stats.is_empty());
        self.reader.buffer().set_text(source.text());
        self.open.replace(Some(source.clone()));
        self.capture
            .set_label(if code_workspace::supports_code(source.path()) {
                "保存代码行"
            } else {
                "保存选区摘录"
            });
        self.text_reader
            .show(self.current().and_then(|state| state.space), source);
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
        let count = excerpts.len();
        self.excerpts_count_badge.set_text(&count.to_string());
        if count > 0 {
            self.excerpts_toggle.set_active(true);
            self.excerpts_revealer.set_reveal_child(true);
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

    pub(super) fn quick_open_documents(&self, limit: usize) -> Vec<(String, PathBuf)> {
        self.catalog
            .borrow()
            .documents
            .iter()
            .take(limit)
            .map(|doc| (doc.id.clone(), doc.path.clone()))
            .collect()
    }

    pub(super) fn run_tag_search(self: &Rc<Self>, tag: &str) {
        let query = if tag.contains(char::is_whitespace) {
            format!("tag:\"{tag}\"")
        } else {
            format!("tag:{tag}")
        };
        self.set_browse_mode(false);
        self.search.set_query_text(&query);
        self.submit_search();
    }

    fn persist_knowledge_session(&self, state: &TabState) {
        if state.space.is_none() {
            return;
        }
        let snap = session::KnowledgeSession::from_state(
            state.space,
            state.collection,
            state.show_collected,
            state.document.clone(),
            state.pdf_page,
            self.text_reader.prose_scale(),
        );
        self.session_writer.borrow_mut().save(snap);
    }

    pub(super) fn active_ai_scope_targets(&self) -> (Option<PathBuf>, Option<CollectionId>) {
        let Some(state) = self.current() else {
            return (None, None);
        };
        let doc_path = state
            .document
            .as_deref()
            .and_then(|id| self.document_path(id))
            .or_else(|| self.open.borrow().as_ref().map(|o| o.path().to_path_buf()));
        (doc_path, state.collection)
    }

    pub(super) fn refresh_after_note_created(self: &Rc<Self>, root: PathBuf, full_path: PathBuf) {
        if let Some(state) = self.current() {
            self.refresh(state);
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(view) = weak.upgrade() {
                view.open_local_path_at(Some(root), full_path, None, None);
            }
        });
    }

    pub(super) fn open_local_path_in_reader(
        self: &Rc<Self>,
        root_hint: Option<PathBuf>,
        path: PathBuf,
    ) {
        self.open_local_path_at(root_hint, path, None, None);
    }

    pub(super) fn open_local_path_at(
        self: &Rc<Self>,
        root_hint: Option<PathBuf>,
        path: PathBuf,
        pdf_page: Option<u32>,
        byte_range: Option<std::ops::Range<usize>>,
    ) {
        let collected = self
            .catalog
            .borrow()
            .documents
            .iter()
            .find(|doc| doc.path == path)
            .map(|doc| doc.id.clone());
        if let Some(document_id) = collected {
            self.set_browse_mode(false);
            self.pending_jump_range.replace(byte_range);
            if let Some(page) = pdf_page {
                self.update(|state| {
                    state.document = Some(document_id.clone());
                    state.pdf_page = Some(page.max(1));
                });
            }
            self.open_document(Some(document_id), false);
            return;
        }
        self.pending_jump_range.take();
        let root = root_hint.or_else(|| {
            self.catalog
                .borrow()
                .roots
                .iter()
                .filter(|grant| path.starts_with(&grant.path))
                .max_by_key(|grant| grant.path.as_os_str().len())
                .map(|grant| grant.path.clone())
        });
        let Some(root) = root else {
            self.status.set_text("该文件不在当前知识空间的来源目录中。");
            return;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            self.status
                .set_text("无法读取该引用文件，可能已被移动或删除。");
            return;
        };
        use std::os::unix::fs::MetadataExt;
        let identity = jwm_file_core::FileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        };
        self.reveal_source_path(root, path, identity);
    }

    fn step_knowledge_document(self: &Rc<Self>, forward: bool) {
        if self.search.is_browse_active() {
            self.step_source_preview(forward);
            return;
        }
        let docs: Vec<String> = self
            .catalog
            .borrow()
            .documents
            .iter()
            .map(|doc| doc.id.clone())
            .collect();
        if docs.is_empty() {
            return;
        }
        let current = self.current().and_then(|state| state.document);
        let next_index = match current.and_then(|id| docs.iter().position(|d| d == &id)) {
            Some(index) if forward => (index + 1).min(docs.len() - 1),
            Some(index) => index.saturating_sub(1),
            None => 0,
        };
        self.open_document(Some(docs[next_index].clone()), false);
    }

    fn register_workspace_actions(self: &Rc<Self>, window: &gtk::ApplicationWindow) {
        let bind = |name: &str, f: fn(&Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(view) = weak.upgrade() {
                    if let Some(browser) = view.browser.upgrade()
                        && !browser.borrow().in_knowledge()
                    {
                        view.show(true, None);
                    }
                    f(&view);
                }
            });
            window.add_action(&action);
        };
        bind("knowledge-zen", |view| view.layout.toggle_zen_mode());
        bind("knowledge-sidebar", |view| view.layout.toggle_nav_sidebar());
        bind("knowledge-focus-search", |view| {
            if !view
                .unified_sources
                .focus_query(view.layout.sources_page().as_deref())
            {
                view.search.focus_query();
            }
        });
        bind("knowledge-toggle-browse", |view| {
            view.set_browse_mode(!view.search.is_browse_active())
        });
        bind("knowledge-prev-doc", |view| {
            view.step_knowledge_document(false)
        });
        bind("knowledge-next-doc", |view| {
            view.step_knowledge_document(true)
        });
        bind("knowledge-capture-excerpt", |view| {
            if view.capture.is_sensitive() {
                view.capture.emit_clicked();
            }
        });
        bind("knowledge-ask-ai", |view| view.search.trigger_answer());
        bind("knowledge-rebuild-index", Self::rebuild_search_index);
        bind("knowledge-history", |view| {
            if view.history.is_sensitive() {
                view.history.emit_clicked();
            }
        });
        bind("knowledge-ai-panel", |view| view.ai_panel.toggle());
        bind("knowledge-daily-note", |view| {
            view.open_or_create_daily_note();
        });
        bind("knowledge-tag-browser", workspace_manage::open_tag_browser);
        bind(
            "knowledge-unlinked-mentions",
            workspace_manage::open_unlinked_mentions,
        );
        bind(
            "knowledge-rename-space",
            workspace_manage::rename_current_space,
        );
        bind(
            "knowledge-delete-space",
            workspace_manage::delete_current_space,
        );
        bind(
            "knowledge-rename-collection",
            workspace_manage::rename_current_collection,
        );
        bind(
            "knowledge-delete-collection",
            workspace_manage::delete_current_collection,
        );
        bind("knowledge-graph", graph::open);
        bind("knowledge-ai-settings", |view| {
            if let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() {
                ai_config::open_dialog(&parent);
            }
        });
        let open_doc = gio::SimpleAction::new("knowledge-open-doc", Some(glib::VariantTy::STRING));
        let weak = Rc::downgrade(self);
        open_doc.connect_activate(move |_, param| {
            let Some(doc_id) = param.and_then(glib::Variant::str) else {
                return;
            };
            if let Some(view) = weak.upgrade() {
                if let Some(browser) = view.browser.upgrade()
                    && !browser.borrow().in_knowledge()
                {
                    view.show(true, None);
                }
                view.set_browse_mode(false);
                view.open_document(Some(doc_id.to_owned()), false);
            }
        });
        window.add_action(&open_doc);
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
        self.highlight_byte_range(text, range, status);
    }

    fn highlight_byte_range(&self, text: &str, range: std::ops::Range<usize>, status: &str) {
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

// Before confirmation the chooser follows its owner. Once accepted, finish
// generating and writing the report even if the last Files window closes.
fn present_export<F: std::future::Future<Output = ()> + 'static>(
    chooser: &gtk::FileChooserNative,
    write: impl FnOnce(gio::File) -> F + 'static,
) {
    // Fullscreen and comparison previews can own the chooser without
    // themselves being registered GtkApplication windows.
    let app = std::iter::successors(chooser.transient_for(), gtk::Window::transient_for)
        .find_map(|parent| parent.application())
        .map(|app| app.downgrade());
    jwm_content_ui::forms::present_file_chooser(chooser, move |destination| {
        let Some(destination) = destination else {
            return;
        };
        let hold = app.and_then(|app| app.upgrade()).map(|app| app.hold());
        glib::spawn_future_local(async move {
            let _hold = hold;
            write(destination).await;
        });
    });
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
    catalog.remote_roots = store.remote_sources(space).map_err(error_text)?;
    for (_, profile) in store.ssh_profiles(space).map_err(error_text)? {
        crate::profile_route::remember_label(&profile);
    }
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
    let highlight = gtk::gdk::RGBA::new(0.95, 0.72, 0.10, 0.26);
    let quote_tag = gtk::TextTag::builder()
        .name(QUOTE_TAG)
        .background_rgba(&highlight)
        .underline(gtk::pango::Underline::Single)
        .weight(700)
        .build();
    buffer.tag_table().add(&quote_tag);
}

fn install_documents_context_menu(documents: &gtk::ListBox) {
    let menu = gio::Menu::new();
    let doc_section = gio::Menu::new();
    doc_section.append(
        Some("查看未链接提及…"),
        Some("win.knowledge-unlinked-mentions"),
    );
    doc_section.append(
        Some("打开空间标签浏览器（Alt+T）"),
        Some("win.knowledge-tag-browser"),
    );
    doc_section.append(Some("打开知识图谱（Alt+G）"), Some("win.knowledge-graph"));
    doc_section.append(
        Some("在 AI 研究工作台中提问（Alt+A）"),
        Some("win.knowledge-ai-panel"),
    );
    menu.append_section(None, &doc_section);

    let popover = jwm_content_ui::menu::from_model(Some(&menu));
    popover.set_parent(documents);
    popover.set_has_arrow(false);

    let click = gtk::GestureClick::builder().button(3).build();
    let list_weak = documents.downgrade();
    let pop_weak = popover.downgrade();
    click.connect_pressed(move |_, _, x, y| {
        let (Some(list), Some(pop)) = (list_weak.upgrade(), pop_weak.upgrade()) else {
            return;
        };
        if let Some(row) = list.row_at_y(y as i32) {
            list.select_row(Some(&row));
        }
        pop.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        pop.popup();
    });
    documents.add_controller(click);
    let pop_cleanup = popover.downgrade();
    documents.connect_destroy(move |_| {
        if let Some(pop) = pop_cleanup.upgrade() {
            pop.unparent();
        }
    });
}

fn build_knowledge_view_menu() -> gtk::MenuButton {
    let container = gtk::Box::new(gtk::Orientation::Vertical, 6);
    container.set_margin_top(6);
    container.set_margin_bottom(6);
    container.set_margin_start(6);
    container.set_margin_end(6);

    crate::browser_chrome::append_appearance_controls(&container, "jwm-knowledge");

    let menu = gio::Menu::new();
    let custom = gio::MenuItem::new(None, None);
    custom.set_attribute_value("custom", Some(&"kb-appearance".to_variant()));
    menu.append_item(&custom);

    let layout_section = gio::Menu::new();
    layout_section.append(Some("专注阅读模式（Alt+Z）"), Some("win.knowledge-zen"));
    layout_section.append(
        Some("显示 / 隐藏左侧导航栏（F9）"),
        Some("win.knowledge-sidebar"),
    );
    layout_section.append(
        Some("切换已收藏 / 来源文件（Alt+M）"),
        Some("win.knowledge-toggle-browse"),
    );
    menu.append_section(None, &layout_section);

    let tools_section = gio::Menu::new();
    tools_section.append(
        Some("AI 研究工作台（Alt+A）"),
        Some("win.knowledge-ai-panel"),
    );
    tools_section.append(
        Some("今日笔记 Daily Note（Alt+D）"),
        Some("win.knowledge-daily-note"),
    );
    tools_section.append(
        Some("空间标签浏览器（Alt+T）"),
        Some("win.knowledge-tag-browser"),
    );
    tools_section.append(Some("未链接提及…"), Some("win.knowledge-unlinked-mentions"));
    tools_section.append(Some("知识图谱（Alt+G）"), Some("win.knowledge-graph"));
    tools_section.append(
        Some("本地 AI 与 Ollama 模型设置…"),
        Some("win.knowledge-ai-settings"),
    );
    tools_section.append(
        Some("命令面板 / 快速跳转（Ctrl+K）"),
        Some("win.command-palette"),
    );
    tools_section.append(Some("快捷键一览（F1）"), Some("win.show-shortcuts"));
    menu.append_section(None, &tools_section);

    let manage_section = gio::Menu::new();
    manage_section.append(Some("重命名当前空间…"), Some("win.knowledge-rename-space"));
    manage_section.append(Some("删除当前空间…"), Some("win.knowledge-delete-space"));
    manage_section.append(
        Some("重命名当前集合…"),
        Some("win.knowledge-rename-collection"),
    );
    manage_section.append(
        Some("删除当前集合…"),
        Some("win.knowledge-delete-collection"),
    );
    menu.append_section(Some("空间与集合管理"), &manage_section);

    let popover = jwm_content_ui::menu::from_model(Some(&menu));
    assert!(popover.add_child(&container, "kb-appearance"));
    let button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("知识库视图、外观主题与密度")
        .popover(&popover)
        .build();
    button.set_widget_name("jwm-knowledge-view-menu");
    crate::browser_chrome::accessible_text(&button, "知识库视图与外观菜单", None);
    button
}

fn heading(caption: &str) -> gtk::Label {
    let text = gtk::Label::new(Some(caption));
    text.add_css_class("heading");
    text.set_xalign(0.0);
    text
}

fn section_heading(caption: &str) -> gtk::Label {
    let text = gtk::Label::new(Some(caption));
    text.add_css_class("jwm-section-title");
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
        .width_chars(6)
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

fn document_row(doc: &Document) -> gtk::ListBoxRow {
    let full = display_path(&doc.path);
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 9);
    outer.set_margin_top(6);
    outer.set_margin_bottom(6);
    outer.set_margin_start(8);
    outer.set_margin_end(8);

    let (icon_name, icon_class) = doc_icon_and_class(&doc.path);
    let icon = gtk::Image::from_icon_name(icon_name);
    icon.set_pixel_size(16);
    icon.add_css_class("jwm-knowledge-file-icon");
    if let Some(cls) = icon_class {
        icon.add_css_class(cls);
    }
    icon.set_valign(gtk::Align::Center);
    outer.append(&icon);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
    body.set_hexpand(true);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let name = doc
        .path
        .file_name()
        .map(jwm_file_core::display_native_name)
        .unwrap_or_else(|| full.clone());
    let title = gtk::Label::builder()
        .label(&name)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    title.add_css_class("jwm-knowledge-row-title");
    top.append(&title);

    let (state_label, state_class) = match doc.state {
        ReadingState::Inbox => ("未读", "jwm-knowledge-state-inbox"),
        ReadingState::Reading => ("阅读中", "jwm-knowledge-state-reading"),
        ReadingState::Organized => ("已整理", "jwm-knowledge-state-organized"),
    };
    let state_badge = gtk::Label::new(Some(state_label));
    state_badge.add_css_class("jwm-knowledge-badge");
    state_badge.add_css_class(state_class);
    top.append(&state_badge);
    body.append(&top);

    let meta = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let kind = doc
        .path
        .file_name()
        .map(source_browser::file_kind_badge)
        .unwrap_or("文档");
    let kind_badge = gtk::Label::new(Some(kind));
    kind_badge.add_css_class("jwm-knowledge-badge");
    meta.append(&kind_badge);
    if let Some(parent) = doc.path.parent() {
        let route = gtk::Label::builder()
            .label(display_path(parent))
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        route.add_css_class("dim-label");
        route.add_css_class("jwm-knowledge-row-path");
        meta.append(&route);
    }
    body.append(&meta);
    outer.append(&body);

    gtk::ListBoxRow::builder()
        .child(&outer)
        .tooltip_text(&full)
        .build()
}

fn nav_card() -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    card.add_css_class("jwm-knowledge-nav-card");
    card
}

fn section_header_with_toggle(
    caption: &str,
    icon_name: &str,
    tooltip: &str,
) -> (gtk::Box, gtk::ToggleButton) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let label = section_heading(caption);
    label.set_hexpand(true);
    let toggle = gtk::ToggleButton::builder()
        .icon_name(icon_name)
        .tooltip_text(tooltip)
        .build();
    toggle.add_css_class("jwm-knowledge-nav-icon-btn");
    crate::browser_chrome::accessible_text(&toggle, tooltip, None);
    row.append(&label);
    row.append(&toggle);
    (row, toggle)
}

fn reveal_drawer(child: &impl IsA<gtk::Widget>, open: bool) -> gtk::Revealer {
    gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .transition_duration(160)
        .reveal_child(open)
        .child(child)
        .build()
}

fn bind_revealer(toggle: &gtk::ToggleButton, revealer: &gtk::Revealer) {
    let rev = revealer.downgrade();
    toggle.connect_toggled(move |btn| {
        if let Some(rev) = rev.upgrade() {
            rev.set_reveal_child(btn.is_active());
        }
    });
}

fn doc_icon_and_class(path: &Path) -> (&'static str, Option<&'static str>) {
    let ext = path
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("md" | "markdown") => (
            "text-x-generic-symbolic",
            Some("jwm-knowledge-file-icon-md"),
        ),
        Some("pdf") => (
            "x-office-document-symbolic",
            Some("jwm-knowledge-file-icon-pdf"),
        ),
        Some(
            "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "c" | "cc" | "cpp" | "h" | "go" | "java"
            | "sh" | "json" | "toml" | "yaml" | "yml",
        ) => (
            "text-x-script-symbolic",
            Some("jwm-knowledge-file-icon-code"),
        ),
        Some("png" | "jpg" | "jpeg" | "webp" | "svg" | "gif") => (
            "image-x-generic-symbolic",
            Some("jwm-knowledge-file-icon-image"),
        ),
        Some("mp4" | "mkv" | "webm" | "mov" | "mp3" | "wav" | "flac" | "ogg") => (
            "video-x-generic-symbolic",
            Some("jwm-knowledge-file-icon-media"),
        ),
        _ => ("text-x-generic-symbolic", None),
    }
}

fn format_reading_stats(text: &str) -> String {
    let mut cjk = 0usize;
    let mut latin_words = 0usize;
    let mut in_latin = false;
    for ch in text.chars() {
        if ('\u{4E00}'..='\u{9FFF}').contains(&ch)
            || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            || ('\u{3040}'..='\u{30FF}').contains(&ch)
        {
            cjk += 1;
            in_latin = false;
        } else if ch.is_alphanumeric() {
            if !in_latin {
                latin_words += 1;
                in_latin = true;
            }
        } else {
            in_latin = false;
        }
    }
    let total = cjk + latin_words;
    if total == 0 {
        return String::new();
    }
    // ~380 CJK chars/min or ~220 English words/min
    let minutes = ((cjk as f64 / 380.0) + (latin_words as f64 / 220.0))
        .ceil()
        .max(1.0) as usize;
    format!("{total} 字词 · 约 {minutes} 分钟")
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
