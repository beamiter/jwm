//! Docked NotebookLM-style persistent multi-turn AI research workbench panel.

use super::{View, ai_config, error_text};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::forms;
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    answer::{
        ResearchPreset, SynthesisOutcome, SynthesisPassage, SynthesisTurn,
        contextualize_followup_query, prepare_document_synthesis_passages,
        prepare_synthesis_passages,
    },
    semantic_index::{HybridRequest, SemanticIndex},
    store::{AiCitationRecord, AiMessage, AiScopeKind, AiThread, AiThreadId, SpaceId, Store},
    text_index::TextIndex,
    text_workspace,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

enum StreamChunk {
    Status(String),
    Sources(Vec<AiCitationRecord>),
    Token(String),
    Done(Result<SynthesisOutcome, String>),
}

pub(super) struct Pane {
    revealer: gtk::Revealer,
    thread_combo: gtk::ComboBoxText,
    new_thread_btn: gtk::Button,
    delete_thread_btn: gtk::Button,
    scope_doc: gtk::ToggleButton,
    scope_collection: gtk::ToggleButton,
    messages_box: gtk::Box,
    messages_scroll: gtk::ScrolledWindow,
    status_label: gtk::Label,
    input: gtk::Entry,
    send_btn: gtk::Button,
    stop_btn: gtk::Button,
    view: RefCell<Weak<View>>,
    space: Cell<Option<SpaceId>>,
    active_thread: Cell<Option<AiThreadId>>,
    threads: RefCell<Vec<AiThread>>,
    history: RefCell<Vec<SynthesisTurn>>,
    rebuilding_threads: Cell<bool>,
    running: RefCell<Option<Cancellation>>,
}

impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 8);
        container.set_width_request(360);
        container.set_vexpand(true);
        container.add_css_class("jwm-knowledge-ai-panel");
        container.set_widget_name("jwm-knowledge-ai-panel");

        // Header bar
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let icon = gtk::Image::from_icon_name("system-search-symbolic");
        let title = gtk::Label::builder()
            .label("AI 研究工作台")
            .xalign(0.0)
            .hexpand(true)
            .build();
        title.add_css_class("jwm-section-title");
        let settings_btn = gtk::Button::from_icon_name("preferences-system-symbolic");
        settings_btn.set_tooltip_text(Some("配置本地 Ollama 或 OpenAI 兼容端点"));
        settings_btn.set_action_name(Some("win.knowledge-ai-settings"));
        settings_btn.add_css_class("jwm-knowledge-nav-icon-btn");
        crate::browser_chrome::accessible_text(&settings_btn, "AI 设置", None);
        let close_btn = gtk::Button::from_icon_name("window-close-symbolic");
        close_btn.set_tooltip_text(Some("收起 AI 研究面板（Alt+A）"));
        close_btn.add_css_class("jwm-knowledge-nav-icon-btn");
        crate::browser_chrome::accessible_text(&close_btn, "收起 AI 研究面板", None);
        header.append(&icon);
        header.append(&title);
        header.append(&settings_btn);
        header.append(&close_btn);
        container.append(&header);

        // Persisted thread selector bar
        let thread_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let thread_combo = gtk::ComboBoxText::new();
        thread_combo.set_hexpand(true);
        thread_combo.set_widget_name("jwm-knowledge-ai-threads");
        crate::browser_chrome::accessible_text(&thread_combo, "研究会话列表", None);
        let new_thread_btn = gtk::Button::from_icon_name("list-add-symbolic");
        new_thread_btn.set_tooltip_text(Some("新建研究会话"));
        new_thread_btn.set_widget_name("jwm-knowledge-ai-thread-new");
        crate::browser_chrome::accessible_text(&new_thread_btn, "新建研究会话", None);
        let delete_thread_btn = gtk::Button::from_icon_name("user-trash-symbolic");
        delete_thread_btn.set_tooltip_text(Some("删除当前会话"));
        delete_thread_btn.set_widget_name("jwm-knowledge-ai-thread-delete");
        crate::browser_chrome::accessible_text(&delete_thread_btn, "删除当前会话", None);
        thread_row.append(&thread_combo);
        thread_row.append(&new_thread_btn);
        thread_row.append(&delete_thread_btn);
        container.append(&thread_row);

        // NotebookLM-style scope selector
        let scope_doc = gtk::ToggleButton::with_label("当前文档");
        scope_doc.set_widget_name("jwm-knowledge-ai-scope-doc");
        scope_doc.set_tooltip_text(Some("直接基于当前打开的文档进行多轮问答"));
        let scope_collection = gtk::ToggleButton::with_label("当前集合");
        scope_collection.set_widget_name("jwm-knowledge-ai-scope-collection");
        scope_collection.set_tooltip_text(Some("直接基于当前所选集合中的资料进行问答"));
        let scope_space = gtk::ToggleButton::with_label("当前空间");
        scope_space.set_widget_name("jwm-knowledge-ai-scope-space");
        scope_space.set_tooltip_text(Some("跨整个知识空间混合检索最多 16 段证据进行综合"));
        scope_space.set_active(true);
        let scope_bar = forms::segments(&[&scope_doc, &scope_collection, &scope_space]);
        container.append(&scope_bar);

        // One-click research presets
        let presets_flow = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .max_children_per_line(5)
            .row_spacing(4)
            .column_spacing(4)
            .build();
        let mut preset_buttons = Vec::new();
        for preset in ResearchPreset::ALL {
            let btn = gtk::Button::with_label(preset.label());
            btn.add_css_class("jwm-knowledge-preset-chip");
            btn.set_tooltip_text(Some(preset.default_question()));
            presets_flow.insert(&btn, -1);
            preset_buttons.push((preset, btn));
        }
        container.append(&presets_flow);

        // Multi-turn transcript area
        let messages_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        messages_box.set_margin_top(4);
        messages_box.set_margin_bottom(8);
        messages_box.set_margin_end(4);
        let messages_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&messages_box)
            .build();
        container.append(&messages_scroll);

        let status_label = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .label("选择范围并提问，或点击上方研究预设。所有会话自动保存在本地 SQLite。")
            .build();
        status_label.set_widget_name("jwm-knowledge-ai-panel-status");
        status_label.add_css_class("dim-label");
        container.append(&status_label);

        // Composer row
        let composer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let input = gtk::Entry::builder()
            .placeholder_text("针对资料提问或继续追问…")
            .hexpand(true)
            .max_length(512)
            .build();
        input.set_widget_name("jwm-knowledge-ai-input");
        let send_btn = gtk::Button::with_label("发送");
        send_btn.set_widget_name("jwm-knowledge-ai-send");
        send_btn.add_css_class("suggested-action");
        let stop_btn = gtk::Button::with_label("停止");
        stop_btn.set_widget_name("jwm-knowledge-ai-stop");
        stop_btn.add_css_class("destructive-action");
        stop_btn.set_visible(false);
        composer.append(&input);
        composer.append(&send_btn);
        composer.append(&stop_btn);
        container.append(&composer);

        let revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideLeft)
            .transition_duration(180)
            .reveal_child(false)
            .visible(false)
            .child(&container)
            .build();
        revealer.connect_child_revealed_notify(|r| {
            if !r.reveals_child() && !r.is_child_revealed() {
                r.set_visible(false);
            }
        });

        let pane = Rc::new(Self {
            revealer,
            thread_combo,
            new_thread_btn,
            delete_thread_btn,
            scope_doc,
            scope_collection,
            messages_box,
            messages_scroll,
            status_label,
            input,
            send_btn,
            stop_btn,
            view: RefCell::new(Weak::new()),
            space: Cell::new(None),
            active_thread: Cell::new(None),
            threads: RefCell::default(),
            history: RefCell::default(),
            rebuilding_threads: Cell::new(false),
            running: RefCell::default(),
        });
        pane.connect(close_btn, preset_buttons);
        pane
    }

    pub(super) fn bind_view(&self, view: Weak<View>) {
        self.view.replace(view);
    }

    pub(super) fn widget(&self) -> &gtk::Revealer {
        &self.revealer
    }

    pub(super) fn close_if_open(&self) -> bool {
        if self.revealer.reveals_child() {
            self.revealer.set_reveal_child(false);
            if !self.revealer.is_child_revealed() {
                self.revealer.set_visible(false);
            }
            true
        } else {
            false
        }
    }

    pub(super) fn toggle(self: &Rc<Self>) {
        let next = !self.revealer.reveals_child();
        if next {
            self.revealer.set_visible(true);
            self.revealer.set_reveal_child(true);
            self.reload_threads();
            self.input.grab_focus();
        } else {
            self.close_if_open();
        }
    }

    pub(super) fn set_space(self: &Rc<Self>, space: Option<SpaceId>) {
        if self.space.get() == space {
            return;
        }
        self.cancel_active();
        self.space.set(space);
        self.active_thread.set(None);
        self.history.borrow_mut().clear();
        clear_box(&self.messages_box);
        if self.revealer.reveals_child() {
            self.reload_threads();
        }
    }

    fn connect(
        self: &Rc<Self>,
        close_btn: gtk::Button,
        preset_buttons: Vec<(ResearchPreset, gtk::Button)>,
    ) {
        {
            let weak = Rc::downgrade(self);
            close_btn.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.close_if_open();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.new_thread_btn.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.start_new_thread();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.delete_thread_btn.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.delete_active_thread();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.thread_combo.connect_changed(move |combo| {
                if let Some(pane) = weak.upgrade()
                    && !pane.rebuilding_threads.get()
                {
                    let tid = combo
                        .active_id()
                        .and_then(|id| id.parse::<i64>().ok())
                        .map(AiThreadId);
                    pane.select_thread(tid);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.send_btn.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    let q = pane.input.text().trim().to_owned();
                    if !q.is_empty() {
                        pane.input.set_text("");
                        pane.submit_question(q, None);
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.input.connect_activate(move |entry| {
                if let Some(pane) = weak.upgrade() {
                    let q = entry.text().trim().to_owned();
                    if !q.is_empty() {
                        entry.set_text("");
                        pane.submit_question(q, None);
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.stop_btn.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.cancel_active();
                    pane.status_label.set_text("已停止生成。");
                }
            });
        }
        for (preset, btn) in preset_buttons {
            let weak = Rc::downgrade(self);
            btn.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    let custom = pane.input.text().trim().to_owned();
                    pane.input.set_text("");
                    let q = if custom.is_empty() {
                        preset.default_question().to_owned()
                    } else {
                        custom
                    };
                    pane.submit_question(q, Some(preset));
                }
            });
        }
    }

    fn current_scope(&self) -> AiScopeKind {
        if self.scope_doc.is_active() {
            AiScopeKind::Document
        } else if self.scope_collection.is_active() {
            AiScopeKind::Collection
        } else {
            AiScopeKind::Space
        }
    }

    fn cancel_active(&self) {
        if let Some(cancel) = self.running.take() {
            cancel.cancel();
        }
        self.send_btn.set_sensitive(true);
        self.stop_btn.set_visible(false);
    }

    fn start_new_thread(&self) {
        self.cancel_active();
        self.active_thread.set(None);
        self.history.borrow_mut().clear();
        clear_box(&self.messages_box);
        self.rebuilding_threads.set(true);
        self.thread_combo.set_active_id(Some(""));
        self.rebuilding_threads.set(false);
        self.status_label
            .set_text("新会话已就绪，输入问题或点击预设即可开始研究。");
        self.input.grab_focus();
    }

    fn reload_threads(self: &Rc<Self>) {
        let Some(space) = self.space.get() else {
            self.rebuilding_threads.set(true);
            self.thread_combo.remove_all();
            self.thread_combo.append(Some(""), "请先选择知识空间");
            self.thread_combo.set_active_id(Some(""));
            self.rebuilding_threads.set(false);
            return;
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let loaded = gio::spawn_blocking(move || {
                let store = Store::from_environment().map_err(error_text)?;
                store.ai_threads(space).map_err(error_text)
            })
            .await;
            let Some(pane) = weak.upgrade().filter(|p| p.space.get() == Some(space)) else {
                return;
            };
            if let Ok(Ok(threads)) = loaded {
                let current_id = pane.active_thread.get();
                pane.rebuilding_threads.set(true);
                pane.thread_combo.remove_all();
                pane.thread_combo.append(Some(""), "＋ 新研究会话");
                for t in &threads {
                    pane.thread_combo
                        .append(Some(&t.id.0.to_string()), &t.title);
                }
                let target = current_id
                    .filter(|id| threads.iter().any(|t| t.id == *id))
                    .or_else(|| threads.first().map(|t| t.id));
                if let Some(tid) = target {
                    pane.thread_combo.set_active_id(Some(&tid.0.to_string()));
                } else {
                    pane.thread_combo.set_active_id(Some(""));
                }
                pane.rebuilding_threads.set(false);
                pane.threads.replace(threads);
                if target != current_id {
                    pane.select_thread(target);
                }
            }
        });
    }

    fn select_thread(self: &Rc<Self>, thread_id: Option<AiThreadId>) {
        self.cancel_active();
        self.active_thread.set(thread_id);
        self.history.borrow_mut().clear();
        clear_box(&self.messages_box);
        let (Some(space), Some(tid)) = (self.space.get(), thread_id) else {
            self.status_label
                .set_text("新会话已就绪，输入问题或点击预设即可开始研究。");
            return;
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let loaded = gio::spawn_blocking(move || {
                let store = Store::from_environment().map_err(error_text)?;
                store.ai_messages(space, tid).map_err(error_text)
            })
            .await;
            let Some(pane) = weak
                .upgrade()
                .filter(|p| p.space.get() == Some(space) && p.active_thread.get() == Some(tid))
            else {
                return;
            };
            match loaded {
                Ok(Ok(messages)) => {
                    pane.render_persisted_messages(&messages);
                    pane.status_label
                        .set_text(&format!("已加载 {} 条历史消息。", messages.len()));
                }
                Ok(Err(msg)) => pane.status_label.set_text(&msg),
                Err(_) => pane.status_label.set_text("读取历史会话失败。"),
            }
        });
    }

    fn delete_active_thread(self: &Rc<Self>) {
        let (Some(space), Some(tid)) = (self.space.get(), self.active_thread.get()) else {
            self.start_new_thread();
            return;
        };
        self.cancel_active();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _ = gio::spawn_blocking(move || {
                let store = Store::from_environment().ok()?;
                store.delete_ai_thread(space, tid).ok()
            })
            .await;
            if let Some(pane) = weak.upgrade().filter(|p| p.space.get() == Some(space)) {
                pane.active_thread.set(None);
                pane.history.borrow_mut().clear();
                clear_box(&pane.messages_box);
                pane.reload_threads();
                pane.status_label.set_text("已删除会话。");
            }
        });
    }

    fn render_persisted_messages(self: &Rc<Self>, messages: &[AiMessage]) {
        clear_box(&self.messages_box);
        let mut hist = self.history.borrow_mut();
        hist.clear();
        for msg in messages {
            hist.push(SynthesisTurn {
                role: msg.role.clone(),
                content: msg.content.clone(),
            });
            if msg.role == "user" {
                self.append_user_bubble(&msg.content);
            } else {
                let (label, footer) = self.append_assistant_bubble(&msg.content);
                let _ = label;
                self.populate_assistant_footer(&footer, &msg.content, &msg.citations);
            }
        }
        drop(hist);
        self.scroll_to_bottom();
    }

    fn append_user_bubble(&self, text: &str) {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
        card.add_css_class("jwm-knowledge-ai-msg-user");
        let label = gtk::Label::builder()
            .label(text)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .xalign(0.0)
            .build();
        card.append(&label);
        self.messages_box.append(&card);
    }

    fn append_assistant_bubble(&self, initial_text: &str) -> (gtk::Label, gtk::Box) {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        card.add_css_class("jwm-knowledge-ai-msg-assistant");
        let label = gtk::Label::builder()
            .label(initial_text)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .xalign(0.0)
            .build();
        let footer = gtk::Box::new(gtk::Orientation::Vertical, 6);
        card.append(&label);
        card.append(&footer);
        self.messages_box.append(&card);
        (label, footer)
    }

    fn populate_assistant_footer(
        self: &Rc<Self>,
        footer: &gtk::Box,
        answer_text: &str,
        citations: &[AiCitationRecord],
    ) {
        clear_box(footer);
        if !citations.is_empty() {
            let chips = gtk::FlowBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .row_spacing(4)
                .column_spacing(4)
                .build();
            for cite in citations {
                let name = cite
                    .relative
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| cite.relative.to_string_lossy().into_owned());
                let badge = match cite.page {
                    Some(p) => format!("[{}] {} p.{}", cite.id, name, p),
                    None => format!("[{}] {}", cite.id, name),
                };
                let btn = gtk::Button::with_label(&badge);
                btn.add_css_class("jwm-knowledge-citation-chip");
                btn.set_tooltip_text(Some(&cite.snippet));
                let view_weak = self.view.borrow().clone();
                let root = cite.root.clone();
                let full_path = cite.root.join(&cite.relative);
                let page = cite.page;
                let range = (cite.end > cite.start).then_some(cite.start..cite.end);
                btn.connect_clicked(move |_| {
                    if let Some(view) = view_weak.upgrade() {
                        view.open_local_path_at(
                            Some(root.clone()),
                            full_path.clone(),
                            page,
                            range.clone(),
                        );
                    }
                });
                chips.insert(&btn, -1);
            }
            footer.append(&chips);
        }

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let copy_btn = gtk::Button::with_label("复制 Markdown");
        copy_btn.add_css_class("jwm-knowledge-preset-chip");
        let md_payload = format_answer_markdown(answer_text, citations);
        {
            let text_copy = md_payload.clone();
            let status_weak = self.status_label.downgrade();
            copy_btn.connect_clicked(move |btn| {
                btn.clipboard().set_text(&text_copy);
                if let Some(status) = status_weak.upgrade() {
                    status.set_text("已复制回答与来源引用到剪贴板。");
                }
            });
        }
        let save_note_btn = gtk::Button::with_label("存为新笔记");
        save_note_btn.add_css_class("jwm-knowledge-preset-chip");
        save_note_btn.set_tooltip_text(Some("将此回答保存为当前知识空间的新 Markdown 笔记"));
        {
            let view_weak = self.view.borrow().clone();
            let space = self.space.get();
            let note_body = md_payload;
            let status_weak = self.status_label.downgrade();
            save_note_btn.connect_clicked(move |_| {
                let Some(space) = space else { return };
                let body = note_body.clone();
                let view_weak = view_weak.clone();
                let status_weak = status_weak.clone();
                glib::spawn_future_local(async move {
                    let saved =
                        gio::spawn_blocking(move || save_answer_as_note(space, &body)).await;
                    match saved {
                        Ok(Ok((root_path, full_path))) => {
                            if let Some(status) = status_weak.upgrade() {
                                status.set_text("已将 AI 研究结论保存为新笔记并打开。");
                            }
                            if let Some(view) = view_weak.upgrade() {
                                view.refresh_after_note_created(root_path, full_path);
                            }
                        }
                        Ok(Err(err)) => {
                            if let Some(status) = status_weak.upgrade() {
                                status.set_text(&err);
                            }
                        }
                        Err(_) => {
                            if let Some(status) = status_weak.upgrade() {
                                status.set_text("保存新笔记失败。");
                            }
                        }
                    }
                });
            });
        }
        actions.append(&copy_btn);
        actions.append(&save_note_btn);
        footer.append(&actions);
    }

    fn scroll_to_bottom(&self) {
        let scroll = self.messages_scroll.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(scroll) = scroll.upgrade() {
                let adj = scroll.vadjustment();
                adj.set_value((adj.upper() - adj.page_size()).max(0.0));
            }
        });
    }

    fn submit_question(self: &Rc<Self>, question: String, preset: Option<ResearchPreset>) {
        let Some(space) = self.space.get() else {
            self.status_label.set_text("请先选择知识空间后再提问。");
            return;
        };
        let Some(mut backend) = ai_config::effective_synthesis_backend() else {
            self.status_label.set_text(
                "尚未配置生成模型。请点击右上角齿轮图标选择本机 Ollama 或 OpenAI 兼容端点。",
            );
            return;
        };
        self.cancel_active();
        let cancel = Cancellation::default();
        self.running.replace(Some(cancel.clone()));
        self.send_btn.set_sensitive(false);
        self.stop_btn.set_visible(true);

        let scope = self.current_scope();
        let (doc_path, collection_id) = self
            .view
            .borrow()
            .upgrade()
            .map(|v| v.active_ai_scope_targets())
            .unwrap_or((None, None));

        self.append_user_bubble(&question);
        let (live_label, live_footer) = self.append_assistant_bubble("正在检索与核对证据…");
        self.scroll_to_bottom();
        self.status_label.set_text("正在准备多源证据…");

        let prior_history = self.history.borrow().clone();
        let existing_thread = self.active_thread.get();
        let queue: Arc<Mutex<VecDeque<StreamChunk>>> = Arc::new(Mutex::new(VecDeque::new()));
        let worker_queue = queue.clone();
        let worker_cancel = cancel.clone();
        let worker_question = question.clone();

        std::thread::spawn(move || {
            let push = |ev: StreamChunk| {
                if let Ok(mut q) = worker_queue.lock() {
                    q.push_back(ev);
                }
            };
            let outcome = (|| -> Result<(Vec<AiCitationRecord>, SynthesisOutcome), String> {
                let store = Store::from_environment().map_err(error_text)?;
                let passages: Vec<SynthesisPassage> = match scope {
                    AiScopeKind::Document => {
                        let Some(path) = doc_path else {
                            return Err(
                                "当前未打开任何本地文档，请先打开文档或切换至「当前空间」。".into(),
                            );
                        };
                        push(StreamChunk::Status("正在读取当前文档分块…".into()));
                        prepare_document_synthesis_passages(
                            &store,
                            space,
                            &[path],
                            &worker_question,
                            &worker_cancel,
                        )
                        .map_err(error_text)?
                    }
                    AiScopeKind::Collection => {
                        let docs = store.documents(space, collection_id).map_err(error_text)?;
                        let paths: Vec<PathBuf> = docs.into_iter().map(|d| d.path).collect();
                        if paths.is_empty() {
                            return Err("当前集合为空，请先收藏资料或切换至「当前空间」。".into());
                        }
                        push(StreamChunk::Status(format!(
                            "正在从集合（{} 份资料）提取相关段落…",
                            paths.len()
                        )));
                        prepare_document_synthesis_passages(
                            &store,
                            space,
                            &paths,
                            &worker_question,
                            &worker_cancel,
                        )
                        .map_err(error_text)?
                    }
                    AiScopeKind::Space | AiScopeKind::Search => {
                        let retrieval_query =
                            contextualize_followup_query(&worker_question, &prior_history);
                        push(StreamChunk::Status("正在执行混合检索与证据核验…".into()));
                        let index = TextIndex::from_environment().map_err(error_text)?;
                        let semantic = SemanticIndex::new(&index);
                        let roots = store.roots(space).map_err(error_text)?;
                        let mut provider = ai_config::effective_embedding_provider();
                        let search = semantic
                            .search(
                                &store,
                                space,
                                HybridRequest {
                                    query: &retrieval_query,
                                    roots: &roots,
                                    limit: 24,
                                    provider: Some(&mut provider),
                                },
                                &worker_cancel,
                            )
                            .map_err(error_text)?;
                        let mut found = prepare_synthesis_passages(
                            &semantic,
                            &store,
                            space,
                            &retrieval_query,
                            &search.page.search.hits,
                            &search.evidence,
                            &worker_cancel,
                        )
                        .map_err(error_text)?;
                        if found.is_empty() {
                            // Fallback to collected documents in space if lexical index not built yet
                            let docs = store.documents(space, None).map_err(error_text)?;
                            let paths: Vec<PathBuf> = docs.into_iter().map(|d| d.path).collect();
                            found = prepare_document_synthesis_passages(
                                &store,
                                space,
                                &paths,
                                &retrieval_query,
                                &worker_cancel,
                            )
                            .map_err(error_text)?;
                        }
                        found
                    }
                };

                if passages.is_empty() {
                    return Err(
                        "未找到可供回答的已授权文本/PDF 段落。请先建立来源索引或打开一份资料。"
                            .into(),
                    );
                }
                let citations: Vec<AiCitationRecord> = passages
                    .iter()
                    .map(SynthesisPassage::to_citation_record)
                    .collect();
                push(StreamChunk::Sources(citations.clone()));
                push(StreamChunk::Status(format!(
                    "已核验 {} 段来源证据，正在流式生成…",
                    passages.len()
                )));
                let result = backend
                    .stream_synthesis(
                        &worker_question,
                        &prior_history,
                        &passages,
                        preset,
                        &worker_cancel,
                        |token| {
                            push(StreamChunk::Token(token.to_owned()));
                        },
                    )
                    .map_err(error_text)?;
                Ok((citations, result))
            })();

            match outcome {
                Ok((_, synthesis)) => push(StreamChunk::Done(Ok(synthesis))),
                Err(err) => push(StreamChunk::Done(Err(err))),
            }
        });

        let accumulated = Rc::new(RefCell::new(String::new()));
        let captured_citations = Rc::new(RefCell::new(Vec::<AiCitationRecord>::new()));
        let pane_weak = Rc::downgrade(self);
        let label_weak = live_label.downgrade();
        let footer_weak = live_footer.downgrade();
        let poll_cancel = cancel.clone();
        glib::timeout_add_local(Duration::from_millis(30), move || {
            let Some(pane) = pane_weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let drained: Vec<StreamChunk> = queue
                .lock()
                .map(|mut q| q.drain(..).collect())
                .unwrap_or_default();
            let mut finished = false;
            for ev in drained {
                match ev {
                    StreamChunk::Status(msg) => pane.status_label.set_text(&msg),
                    StreamChunk::Sources(cites) => {
                        captured_citations.replace(cites);
                    }
                    StreamChunk::Token(tok) => {
                        let mut acc = accumulated.borrow_mut();
                        acc.push_str(&tok);
                        if let Some(lbl) = label_weak.upgrade() {
                            lbl.set_text(&acc);
                        }
                        pane.scroll_to_bottom();
                    }
                    StreamChunk::Done(res) => {
                        finished = true;
                        pane.running.take();
                        pane.send_btn.set_sensitive(true);
                        pane.stop_btn.set_visible(false);
                        match res {
                            Ok(outcome) => {
                                if let Some(lbl) = label_weak.upgrade() {
                                    lbl.set_text(&outcome.text);
                                }
                                let all_cites = captured_citations.borrow().clone();
                                let display_cites: Vec<AiCitationRecord> =
                                    if outcome.cited_sources.is_empty() {
                                        all_cites
                                    } else {
                                        all_cites
                                            .into_iter()
                                            .filter(|c| outcome.cited_sources.contains(&c.id))
                                            .collect()
                                    };
                                if let Some(footer) = footer_weak.upgrade() {
                                    pane.populate_assistant_footer(
                                        &footer,
                                        &outcome.text,
                                        &display_cites,
                                    );
                                }
                                {
                                    let mut hist = pane.history.borrow_mut();
                                    hist.push(SynthesisTurn {
                                        role: "user".into(),
                                        content: question.clone(),
                                    });
                                    hist.push(SynthesisTurn {
                                        role: "assistant".into(),
                                        content: outcome.text.clone(),
                                    });
                                }
                                let summary = if outcome.unverified_citations.is_empty() {
                                    format!(
                                        "生成完成 · 引用 {} 条可核验来源（点击下方编号即可跳读原文）",
                                        display_cites.len()
                                    )
                                } else {
                                    format!(
                                        "生成完成 · 引用 {} 条来源（检测到 {} 个越界编号）",
                                        display_cites.len(),
                                        outcome.unverified_citations.len()
                                    )
                                };
                                pane.status_label.set_text(&summary);
                                pane.persist_turn(
                                    space,
                                    existing_thread,
                                    scope,
                                    question.clone(),
                                    outcome.text,
                                    display_cites,
                                );
                            }
                            Err(err) => {
                                if let Some(lbl) = label_weak.upgrade() {
                                    lbl.set_text(&format!("生成未完成：{err}"));
                                }
                                pane.status_label.set_text(&err);
                            }
                        }
                        pane.scroll_to_bottom();
                    }
                }
            }
            if finished || poll_cancel.check().is_err() {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    fn persist_turn(
        self: &Rc<Self>,
        space: SpaceId,
        existing_thread: Option<AiThreadId>,
        scope: AiScopeKind,
        user_msg: String,
        assistant_msg: String,
        citations: Vec<AiCitationRecord>,
    ) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let res = gio::spawn_blocking(move || -> Result<AiThreadId, String> {
                let store = Store::from_environment().map_err(error_text)?;
                let tid = match existing_thread {
                    Some(id) => id,
                    None => store
                        .create_ai_thread(space, &user_msg, scope, "")
                        .map_err(error_text)?,
                };
                store
                    .append_ai_message(space, tid, "user", &user_msg, &[])
                    .map_err(error_text)?;
                store
                    .append_ai_message(space, tid, "assistant", &assistant_msg, &citations)
                    .map_err(error_text)?;
                Ok(tid)
            })
            .await;
            if let Ok(Ok(tid)) = res
                && let Some(pane) = weak.upgrade().filter(|p| p.space.get() == Some(space))
                && pane.active_thread.get().is_none()
            {
                pane.active_thread.set(Some(tid));
                pane.reload_threads();
            }
        });
    }
}

fn clear_box(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn format_answer_markdown(answer: &str, citations: &[AiCitationRecord]) -> String {
    let mut out = String::new();
    out.push_str("# AI 研究笔记\n\n");
    out.push_str(answer.trim());
    if !citations.is_empty() {
        out.push_str("\n\n## 参考来源\n\n");
        for cite in citations {
            let page = cite.page.map(|p| format!(" (p.{p})")).unwrap_or_default();
            out.push_str(&format!(
                "- [{}] `{}`{}: {}\n",
                cite.id,
                cite.relative.display(),
                page,
                cite.snippet
            ));
        }
    }
    out.push('\n');
    out
}

fn save_answer_as_note(space: SpaceId, markdown_body: &str) -> Result<(PathBuf, PathBuf), String> {
    let mut store = Store::from_environment().map_err(error_text)?;
    let roots = store.roots(space).map_err(error_text)?;
    let root = roots
        .first()
        .cloned()
        .ok_or_else(|| "当前空间尚未添加本地来源目录，无法保存为新笔记。".to_owned())?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let filename = format!("ai-research-{stamp}.md");
    let full_path = root.path.join(&filename);
    std::fs::write(&full_path, markdown_body).map_err(|e| format!("写入笔记文件失败：{e}"))?;
    let cancel = Cancellation::default();
    let _ = text_workspace::register_text(
        &mut store,
        space,
        &root.path,
        std::path::Path::new(&filename),
        &cancel,
    );
    Ok((root.path, full_path))
}
