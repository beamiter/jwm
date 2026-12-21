//! Explicit local answers and drafts backed by checked passages from a search.

use super::{Session, View, display_path, error_text};
use crate::device_release;
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    answer::{
        AnswerError, Citation, Claim, Generation, GenerationError, LocalOllamaGenerator,
        LocalReranker, PreparedSources, Suggestions, SynthesisOutcome, SynthesisTurn,
        VerifiedPassage,
    },
    semantic_index::{EvidenceLocator, SemanticIndex},
    store::{SpaceId, Store},
    text_index::{TextHit, TextIndex},
};
use std::{
    collections::HashSet,
    io::Read,
    ops::Range,
    rc::{Rc, Weak},
    sync::Arc,
};

const ORIGINAL_TEXT_BYTES: usize = 8 * 1024 * 1024;

pub(super) enum Request {
    Answer(Option<Box<TextHit>>),
    Suggest(Box<TextHit>),
}

enum Reply {
    Answer {
        status: &'static str,
        claims: Vec<Claim>,
        passages: Vec<VerifiedPassage>,
        supplement: Option<u32>,
    },
    Suggestions(Suggestions),
    Sources {
        status: &'static str,
        passages: Vec<VerifiedPassage>,
        supplement: Option<u32>,
        choices: Vec<TextHit>,
    },
}

struct SourceRetry {
    view: Weak<View>,
    dialog: glib::WeakRef<gtk::Window>,
    session: Arc<Session>,
    question: String,
}

pub(super) fn open(view: &Rc<View>, session: Arc<Session>, question: String, request: Request) {
    let synthesis = matches!(request, Request::Answer(_))
        && std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none()
        && super::super::ai_config::load().default_synthesis;
    open_with_mode(view, session, question, request, Vec::new(), synthesis);
}

fn open_with_mode(
    view: &Rc<View>,
    session: Arc<Session>,
    question: String,
    request: Request,
    history: Vec<SynthesisTurn>,
    synthesis_mode: bool,
) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let paths = session
        .roots
        .iter()
        .map(|root| root.path.as_path())
        .collect::<Vec<_>>();
    let hold = match device_release::hold_transfer(&paths) {
        Ok(hold) => hold,
        Err(message) => {
            view.status.set_text(message);
            return;
        }
    };
    let title = match &request {
        Request::Answer(None) if synthesis_mode => "从资料综合回答 · 流式",
        Request::Answer(Some(_)) if synthesis_mode => "仅从所选资料综合回答 · 流式",
        Request::Answer(None) => "从资料回答",
        Request::Answer(Some(_)) => "仅从所选资料回答",
        Request::Suggest(_) => "拟用标签与摘要",
    };
    let dialog = gtk::Window::builder()
        .title(title)
        .transient_for(&parent)
        .destroy_with_parent(true)
        .default_width(700)
        .default_height(520)
        .build();
    dialog.set_widget_name("jwm-knowledge-answer");
    crate::browser_chrome::style(&dialog);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let header_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let status = paragraph(if synthesis_mode {
        "正在核对来源并启动流式综合回答…"
    } else {
        "正在核对来源…"
    });
    status.set_widget_name("jwm-knowledge-answer-status");
    status.set_hexpand(true);
    let is_answer_request = matches!(request, Request::Answer(_));
    let followup_scope = match &request {
        Request::Answer(hit) => hit.clone(),
        Request::Suggest(_) => None,
    };
    let mode_switch = gtk::Button::with_label(if synthesis_mode {
        "切换严格原文"
    } else {
        "切换流式综合"
    });
    mode_switch.set_widget_name("jwm-knowledge-answer-mode-switch");
    mode_switch.set_tooltip_text(Some(
        "在「严格原文引文」与「流式综合问答（支持多轮上下文）」之间切换",
    ));
    mode_switch.set_visible(is_answer_request);
    let ai_settings = gtk::Button::with_label("AI 设置…");
    ai_settings.set_widget_name("jwm-knowledge-answer-ai-settings");
    ai_settings.set_tooltip_text(Some("配置本机 Ollama 端口、生成模型与向量模型"));
    let copy_markdown = gtk::Button::with_label("复制 Markdown");
    copy_markdown.set_widget_name("jwm-knowledge-answer-copy-md");
    copy_markdown.set_tooltip_text(Some("将带引用的回答复制为 Markdown 文本"));
    copy_markdown.set_visible(false);
    header_bar.append(&status);
    header_bar.append(&mode_switch);
    header_bar.append(&ai_settings);
    header_bar.append(&copy_markdown);
    content.append(&header_bar);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&body)
        .build();
    content.append(&scroll);
    let followup_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let followup_entry = gtk::Entry::builder()
        .placeholder_text(if synthesis_mode {
            "继续多轮追问（保留本会话上下文）…"
        } else {
            "基于当前范围继续追问…"
        })
        .hexpand(true)
        .build();
    followup_entry.set_widget_name("jwm-knowledge-answer-followup");
    let followup_submit = gtk::Button::with_label("继续追问");
    followup_submit.set_widget_name("jwm-knowledge-answer-followup-submit");
    followup_submit.set_sensitive(false);
    followup_bar.append(&followup_entry);
    followup_bar.append(&followup_submit);
    followup_bar.set_visible(is_answer_request);
    content.append(&followup_bar);
    let close = gtk::Button::with_label("取消");
    close.set_halign(gtk::Align::End);
    content.append(&close);
    dialog.set_child(Some(&content));

    let cancel = Cancellation::default();
    let abort = cancel.clone();
    dialog.connect_close_request(move |_| {
        abort.cancel();
        glib::Propagation::Proceed
    });
    let abort = cancel.clone();
    dialog.connect_destroy(move |_| abort.cancel());
    let weak_dialog = dialog.downgrade();
    close.connect_clicked(move |_| {
        if let Some(dialog) = weak_dialog.upgrade() {
            dialog.close();
        }
    });
    let weak_dialog_settings = dialog.downgrade();
    ai_settings.connect_clicked(move |_| {
        if let Some(dialog) = weak_dialog_settings.upgrade() {
            super::super::ai_config::open_dialog(&dialog);
        }
    });
    let conversation = Rc::new(std::cell::RefCell::new(history));
    let markdown_export = Rc::new(std::cell::RefCell::new(String::new()));
    let export_ref = markdown_export.clone();
    let status_copy = status.downgrade();
    copy_markdown.connect_clicked(move |button| {
        let text = export_ref.borrow().clone();
        if text.is_empty() {
            return;
        }
        button.clipboard().set_text(&text);
        if let Some(status) = status_copy.upgrade() {
            let current = status.text();
            if !current.contains("已复制") {
                status.set_text(&format!("{current}（已复制 Markdown）"));
            }
        }
    });
    {
        let view = Rc::downgrade(view);
        let dialog = dialog.downgrade();
        let session = session.clone();
        let question_switch = question.clone();
        let scope_switch = followup_scope.clone();
        let history_switch = conversation.clone();
        mode_switch.connect_clicked(move |_| {
            let Some(view) = view.upgrade() else { return };
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
            open_with_mode(
                &view,
                session.clone(),
                question_switch.clone(),
                Request::Answer(scope_switch.clone()),
                history_switch.borrow().clone(),
                !synthesis_mode,
            );
        });
    }
    let submit_weak = followup_submit.downgrade();
    followup_entry.connect_changed(move |entry| {
        if let Some(button) = submit_weak.upgrade() {
            button.set_sensitive(!entry.text().trim().is_empty());
        }
    });
    let launch_followup = {
        let view = Rc::downgrade(view);
        let dialog = dialog.downgrade();
        let session = session.clone();
        let entry = followup_entry.downgrade();
        let history_next = conversation.clone();
        move || {
            let Some(entry) = entry.upgrade() else { return };
            let next_question = entry.text().trim().to_owned();
            if next_question.is_empty() {
                return;
            }
            let Some(view) = view.upgrade() else { return };
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
            open_with_mode(
                &view,
                session.clone(),
                next_question,
                Request::Answer(followup_scope.clone()),
                history_next.borrow().clone(),
                synthesis_mode,
            );
        }
    };
    let launch_enter = launch_followup.clone();
    followup_entry.connect_activate(move |_| launch_enter());
    followup_submit.connect_clicked(move |_| launch_followup());
    dialog.present();

    let body = body.downgrade();
    let status = status.downgrade();
    let close = close.downgrade();
    let copy_button = copy_markdown.downgrade();
    let space = session.space;
    let view_weak = Rc::downgrade(view);
    let question_for_md = question.clone();

    if synthesis_mode && matches!(request, Request::Answer(_)) {
        let prior_turns = conversation.borrow().clone();
        let scope_hit = match request {
            Request::Answer(hit) => hit,
            Request::Suggest(_) => None,
        };
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::<
            StreamEvent,
        >::new()));
        let live_card = gtk::Box::new(gtk::Orientation::Vertical, 8);
        live_card.add_css_class("jwm-knowledge-answer-card");
        let live_text = paragraph("");
        live_text.set_widget_name("jwm-knowledge-answer-stream-text");
        live_card.append(&live_text);
        if let Some(body_box) = body.upgrade() {
            body_box.append(&live_card);
        }
        let live_label = live_text.downgrade();
        let conv_ref = conversation.clone();
        let streamed = Rc::new(std::cell::RefCell::new(String::new()));
        let hold_cell = Rc::new(std::cell::RefCell::new(Some(hold)));
        let drain_queue = queue.clone();
        let cancel_ui = cancel.clone();
        let source_id = glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            if cancel_ui.check().is_err() {
                hold_cell.take();
                return glib::ControlFlow::Break;
            }
            let events: Vec<StreamEvent> = {
                let mut guard = drain_queue.lock().unwrap_or_else(|e| e.into_inner());
                guard.drain(..).collect()
            };
            for event in events {
                match event {
                    StreamEvent::Status(msg) => {
                        if let Some(status) = status.upgrade() {
                            status.set_text(&msg);
                        }
                    }
                    StreamEvent::Token(tok) => {
                        let mut text = streamed.borrow_mut();
                        text.push_str(&tok);
                        if let Some(label) = live_label.upgrade() {
                            label.set_text(&text);
                        }
                    }
                    StreamEvent::Done { outcome, passages } => {
                        hold_cell.take();
                        if let Some(close) = close.upgrade() {
                            close.set_label("关闭");
                        }
                        if let Some(label) = live_label.upgrade() {
                            label.set_text(&outcome.text);
                        }
                        let mut turns = conv_ref.borrow_mut();
                        turns.push(SynthesisTurn {
                            role: "user".into(),
                            content: question_for_md.clone(),
                        });
                        turns.push(SynthesisTurn {
                            role: "assistant".into(),
                            content: outcome.text.clone(),
                        });
                        let md = format_synthesis_markdown(&question_for_md, &outcome, &passages);
                        markdown_export.replace(md);
                        if let Some(copy) = copy_button.upgrade() {
                            copy.set_visible(true);
                        }
                        if let Some(status) = status.upgrade() {
                            let badge = if outcome.unverified_citations.is_empty() {
                                format!(
                                    "流式综合回答完成 · 已核对 {} 处内联引用",
                                    outcome.cited_sources.len()
                                )
                            } else {
                                format!(
                                    "流式综合回答完成 · {} 处已核对引用（{} 处编号超界，请核对下方原文）",
                                    outcome.cited_sources.len(),
                                    outcome.unverified_citations.len()
                                )
                            };
                            status.set_text(&badge);
                        }
                        if let Some(body) = body.upgrade() {
                            let label = format!("参考来源与核对（{} 段）", passages.len());
                            let evidence = gtk::Expander::builder()
                                .label(&label)
                                .expanded(true)
                                .build();
                            evidence.set_widget_name("jwm-knowledge-answer-checked-sources");
                            let entries = gtk::Box::new(gtk::Orientation::Vertical, 10);
                            append_numbered_passages(
                                &entries, space, passages, &view_weak, &cancel_ui,
                            );
                            evidence.set_child(Some(&entries));
                            body.append(&evidence);
                        }
                        return glib::ControlFlow::Break;
                    }
                    StreamEvent::Error { message, passages } => {
                        hold_cell.take();
                        if let Some(close) = close.upgrade() {
                            close.set_label("关闭");
                        }
                        if let Some(status) = status.upgrade() {
                            status.set_text(&message);
                        }
                        if let Some(body) = body.upgrade()
                            && !passages.is_empty()
                        {
                            append_numbered_passages(
                                &body, space, passages, &view_weak, &cancel_ui,
                            );
                        }
                        return glib::ControlFlow::Break;
                    }
                }
            }
            glib::ControlFlow::Continue
        });
        let _ = source_id;
        let worker_cancel = cancel.clone();
        let worker_question = question.clone();
        let worker_session = session.clone();
        gio::spawn_blocking(move || {
            run_streaming_synthesis(
                worker_session,
                &worker_question,
                scope_hit,
                &prior_turns,
                &worker_cancel,
                &queue,
            );
        });
        return;
    }

    let retry = SourceRetry {
        view: Rc::downgrade(view),
        dialog: dialog.downgrade(),
        session: session.clone(),
        question: question.clone(),
    };
    glib::spawn_future_local(async move {
        let _hold = hold;
        let worker_cancel = cancel.clone();
        let result =
            gio::spawn_blocking(move || run(session, &question, request, &worker_cancel)).await;
        if cancel.check().is_err() {
            return;
        }
        let (Some(body), Some(status), Some(close)) =
            (body.upgrade(), status.upgrade(), close.upgrade())
        else {
            return;
        };
        close.set_label("关闭");
        match result {
            Ok(Ok(mut reply)) => {
                let md = format_reply_markdown(&question_for_md, &reply);
                if !md.is_empty() {
                    markdown_export.replace(md);
                    if let Some(copy) = copy_button.upgrade() {
                        copy.set_visible(true);
                    }
                }
                if let Reply::Sources { choices, .. } = &mut reply {
                    append_source_choices(&body, &status, std::mem::take(choices), retry, &cancel);
                }
                show(&body, &status, space, reply, &view_weak, &cancel);
            }
            Ok(Err(message)) => status.set_text(&message),
            Err(_) => status.set_text("无法完成本次来源核对。"),
        }
    });
}

fn checked_source_choices(session: &Session, sources: &PreparedSources) -> Vec<TextHit> {
    let paths: HashSet<_> = sources
        .display_passages()
        .map(|passage| {
            passage
                .location()
                .root_path()
                .join(passage.location().relative_path())
        })
        .collect();
    let mut seen = HashSet::new();
    let choices: Vec<_> = session
        .page
        .search
        .hits
        .iter()
        .filter(|hit| paths.contains(&hit.path()) && seen.insert(hit.path()))
        .cloned()
        .collect();
    if choices.len() >= 2 {
        choices
    } else {
        Vec::new()
    }
}

fn retry_session_is_current(view: &View, original: &Session) -> bool {
    view.current().is_some_and(|state| {
        state.space == Some(original.space)
            && state.query.session.is_some_and(|current| {
                !current.expired && Arc::ptr_eq(&current.page, &original.page)
            })
    })
}

fn append_source_choices(
    body: &gtk::Box,
    status: &gtk::Label,
    choices: Vec<TextHit>,
    retry: SourceRetry,
    cancel: &Cancellation,
) {
    if choices.is_empty() {
        return;
    }
    let group = gtk::Box::new(gtk::Orientation::Vertical, 6);
    group.set_widget_name("jwm-knowledge-answer-source-choices");
    let heading = paragraph("选择资料后继续回答");
    heading.add_css_class("heading");
    group.append(&heading);
    for hit in choices {
        let path = display_path(&hit.path());
        let label = gtk::Label::builder()
            .label(&path)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .build();
        let button = gtk::Button::builder().child(&label).build();
        button.set_widget_name("jwm-knowledge-answer-choose-source");
        button.set_tooltip_text(Some(&path));
        let view = retry.view.clone();
        let dialog = retry.dialog.clone();
        let session = retry.session.clone();
        let question = retry.question.clone();
        let cancel = cancel.clone();
        let weak_status = status.downgrade();
        let weak_group = group.downgrade();
        button.connect_clicked(move |_| {
            if cancel.check().is_err() {
                return;
            }
            let Some(view) = view.upgrade() else {
                return;
            };
            if !retry_session_is_current(&view, &session) {
                if let Some(status) = weak_status.upgrade() {
                    status.set_text("搜索结果已改变，请从当前资料重新提问。");
                }
                if let Some(group) = weak_group.upgrade() {
                    group.set_sensitive(false);
                }
                return;
            }
            open(
                &view,
                session.clone(),
                question.clone(),
                Request::Answer(Some(Box::new(hit.clone()))),
            );
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
        });
        group.append(&button);
    }
    body.append(&group);
}

fn run(
    session: Arc<Session>,
    question: &str,
    request: Request,
    cancel: &Cancellation,
) -> Result<Reply, String> {
    let store = Store::from_environment().map_err(error_text)?;
    let index = TextIndex::from_environment().map_err(error_text)?;
    let semantic = SemanticIndex::new(&index);
    let hits = match &request {
        Request::Answer(None) => session.page.search.hits.as_slice(),
        Request::Answer(Some(hit)) | Request::Suggest(hit) => std::slice::from_ref(hit.as_ref()),
    };
    let evidence = session
        .semantic
        .as_ref()
        .map_or(&[][..], |info| info.evidence.as_slice());
    let mut sources = PreparedSources::from_hits(
        &semantic,
        &store,
        session.space,
        question,
        hits,
        evidence,
        cancel,
    )
    .map_err(error_text)?;
    if matches!(&request, Request::Answer(_))
        && let Some(ranker) = LocalReranker::from_environment()
    {
        sources = sources
            .rerank_pdf_evidence(
                &semantic,
                &store,
                session.space,
                question,
                hits,
                &ranker,
                cancel,
            )
            .map_err(error_text)?;
    }
    let mut generator = generator();
    match &request {
        Request::Answer(scope) => {
            let result = sources.answer_with_ranked_hits(
                &semantic,
                &store,
                session.space,
                (question, hits),
                generator.as_mut(),
                cancel,
            );
            let choose_source =
                scope.is_none() && matches!(&result, Ok(Generation::InsufficientEvidence));
            let mut reply = finish(result, &sources, |claims| Reply::Answer {
                status: if claims
                    .iter()
                    .any(|claim| claim.table_calculation().is_some())
                {
                    "根据已核对的表格数值计算"
                } else if claims
                    .iter()
                    .any(|claim| claim.measurement_comparison().is_some())
                {
                    "根据已核对的同条件数值比较"
                } else if claims.iter().any(|claim| claim.table_inventory().is_some()) {
                    "根据已核对的表格分类列出条目"
                } else if claims.iter().any(|claim| claim.table_selection().is_some()) {
                    "根据已核对的表格数值比较"
                } else {
                    "从已核对资料摘取的回答"
                },
                claims,
                passages: sources.display_passages().cloned().collect(),
                supplement: sources.reserve_source_id(),
            })?;
            if choose_source && let Reply::Sources { choices, .. } = &mut reply {
                *choices = checked_source_choices(&session, &sources);
            }
            Ok(reply)
        }
        Request::Suggest(_) => finish(
            sources.suggest_metadata(
                &semantic,
                &store,
                session.space,
                generator
                    .as_mut()
                    .map(|model| model as &mut dyn jwm_knowledge::answer::LocalGenerator),
                cancel,
            ),
            &sources,
            Reply::Suggestions,
        ),
    }
}

fn generator() -> Option<LocalOllamaGenerator> {
    super::super::ai_config::effective_generator()
}

enum StreamEvent {
    Status(String),
    Token(String),
    Done {
        outcome: SynthesisOutcome,
        passages: Vec<VerifiedPassage>,
    },
    Error {
        message: String,
        passages: Vec<VerifiedPassage>,
    },
}

fn push_stream(
    queue: &std::sync::Mutex<std::collections::VecDeque<StreamEvent>>,
    event: StreamEvent,
) {
    queue
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(event);
}

fn run_streaming_synthesis(
    session: Arc<Session>,
    question: &str,
    scope: Option<Box<TextHit>>,
    history: &[SynthesisTurn],
    cancel: &Cancellation,
    queue: &std::sync::Mutex<std::collections::VecDeque<StreamEvent>>,
) {
    let store = match Store::from_environment() {
        Ok(store) => store,
        Err(error) => {
            push_stream(
                queue,
                StreamEvent::Error {
                    message: error_text(error),
                    passages: Vec::new(),
                },
            );
            return;
        }
    };
    let index = match TextIndex::from_environment() {
        Ok(index) => index,
        Err(error) => {
            push_stream(
                queue,
                StreamEvent::Error {
                    message: error_text(error),
                    passages: Vec::new(),
                },
            );
            return;
        }
    };
    let semantic = SemanticIndex::new(&index);
    let hits = match &scope {
        None => session.page.search.hits.as_slice(),
        Some(hit) => std::slice::from_ref(hit.as_ref()),
    };
    let evidence = session
        .semantic
        .as_ref()
        .map_or(&[][..], |info| info.evidence.as_slice());
    let sources = match PreparedSources::from_hits(
        &semantic,
        &store,
        session.space,
        question,
        hits,
        evidence,
        cancel,
    ) {
        Ok(sources) => sources,
        Err(error) => {
            push_stream(
                queue,
                StreamEvent::Error {
                    message: error_text(error),
                    passages: Vec::new(),
                },
            );
            return;
        }
    };
    let passages: Vec<VerifiedPassage> = sources.display_passages().cloned().collect();
    let Some(mut model) = generator() else {
        push_stream(
            queue,
            StreamEvent::Error {
                message:
                    "尚未配置本机生成模型，请点击右上角「AI 设置…」扫描并选择本地 Ollama 模型。"
                        .into(),
                passages,
            },
        );
        return;
    };
    push_stream(
        queue,
        StreamEvent::Status(format!(
            "已核对 {} 段来源，正在流式生成综合回答…",
            passages.len()
        )),
    );
    match model.stream_grounded_synthesis(question, history, &sources, cancel, |token| {
        push_stream(queue, StreamEvent::Token(token.to_owned()));
    }) {
        Ok(outcome) => {
            push_stream(queue, StreamEvent::Done { outcome, passages });
        }
        Err(error) => {
            push_stream(
                queue,
                StreamEvent::Error {
                    message: format!("本机模型流式生成失败：{error}（下方仍可核对已验证来源）"),
                    passages,
                },
            );
        }
    }
}

fn append_numbered_passages(
    body: &gtk::Box,
    space: SpaceId,
    passages: Vec<VerifiedPassage>,
    view: &Weak<View>,
    cancel: &Cancellation,
) {
    for (index, passage) in passages.into_iter().enumerate() {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        card.add_css_class("jwm-knowledge-answer-card");
        let badge = gtk::Label::new(Some(&format!("[{}]", index + 1)));
        badge.add_css_class("jwm-knowledge-citation-pill");
        badge.set_halign(gtk::Align::Start);
        card.append(&badge);
        card.append(&paragraph(passage.text()));
        append_reference(
            &card,
            space,
            Reference::Passage(passage.location().clone()),
            view,
            cancel,
        );
        body.append(&card);
    }
}

fn format_synthesis_markdown(
    question: &str,
    outcome: &SynthesisOutcome,
    passages: &[VerifiedPassage],
) -> String {
    let mut lines = Vec::new();
    let trimmed = question.trim();
    if !trimmed.is_empty() {
        lines.push(format!("## {trimmed}"));
        lines.push(String::new());
    }
    lines.push(outcome.text.trim().to_owned());
    if !passages.is_empty() {
        lines.push(String::new());
        lines.push("### 参考来源".into());
        for (index, passage) in passages.iter().enumerate() {
            let loc = passage.location();
            let full = loc.root_path().join(loc.relative_path());
            let page = loc
                .part()
                .page()
                .map_or_else(String::new, |p| format!(" (PDF 第 {p} 页)"));
            lines.push(format!("- [{}] `{}`{page}", index + 1, display_path(&full)));
        }
    }
    lines.join("\n")
}

fn finish<T>(
    result: Result<Generation<T>, AnswerError>,
    sources: &PreparedSources,
    reply: impl FnOnce(T) -> Reply,
) -> Result<Reply, String> {
    let status = match result {
        Ok(Generation::Ready(output)) => return Ok(reply(output)),
        Ok(Generation::ConflictingEvidence(claims)) => {
            return Ok(Reply::Answer {
                status: "资料中的回答可能存在分歧。请核对下方原文。",
                claims,
                passages: sources.display_passages().cloned().collect(),
                supplement: sources.reserve_source_id(),
            });
        }
        Ok(Generation::NoEvidence) => "未找到可核验的资料。",
        Ok(Generation::NoModel) => "未配置本机生成模型。可查看已核对的资料片段。",
        Ok(Generation::InsufficientEvidence) => "资料不足以支持回答。",
        Err(
            AnswerError::Model(GenerationError::Unavailable(_) | GenerationError::InvalidOutput)
            | AnswerError::InvalidAnswer,
        ) => "本机模型未返回可核对的结果。可查看资料片段。",
        Err(error) => return Err(error_text(error)),
    };
    Ok(Reply::Sources {
        status,
        passages: sources.display_passages().cloned().collect(),
        supplement: sources.reserve_source_id(),
        choices: Vec::new(),
    })
}

fn show(
    body: &gtk::Box,
    status: &gtk::Label,
    space: SpaceId,
    reply: Reply,
    view: &Weak<View>,
    cancel: &Cancellation,
) {
    match reply {
        Reply::Answer {
            status: message,
            claims,
            passages,
            supplement,
        } => {
            status.set_text(message);
            if let Some(selection) = claims.first().and_then(Claim::table_selection)
                && selection.winners == claims.len()
                && claims
                    .iter()
                    .all(|claim| claim.table_selection() == Some(selection))
            {
                use jwm_knowledge::answer::{TableExtremumKind, TableSelectionScope};
                let operation = match selection.operation {
                    TableExtremumKind::Maximum => "最高值",
                    TableExtremumKind::Minimum => "最低值",
                };
                let scope = match selection.scope {
                    TableSelectionScope::WholeColumn => "全列",
                    TableSelectionScope::NamedValues => "指定项",
                };
                let tie = if selection.winners > 1 {
                    format!(" · {} 项并列", selection.winners)
                } else {
                    String::new()
                };
                let pages = if selection.parts.is_empty() {
                    String::new()
                } else {
                    format!(" · 跨 {} 页", selection.parts.len())
                };
                let heading = paragraph(&format!(
                    "{operation} · 表 {} · {scope}比较 {} 项{pages}{tie}",
                    selection.table, selection.compared
                ));
                heading.set_widget_name("jwm-knowledge-answer-table-selection");
                body.append(&heading);
            }
            for (index, claim) in claims.into_iter().enumerate() {
                append_claim(body, space, index + 1, claim, view, cancel);
            }
            let label = format!("查看本次核对的资料（{} 段）", passages.len());
            let evidence = gtk::Expander::builder().label(&label).build();
            evidence.set_widget_name("jwm-knowledge-answer-checked-sources");
            let entries = gtk::Box::new(gtk::Orientation::Vertical, 12);
            append_passages(&entries, space, passages, supplement, view, cancel);
            evidence.set_child(Some(&entries));
            body.append(&evidence);
        }
        Reply::Suggestions(suggestions) => {
            status.set_text("已生成草稿。可从下方核对来源。");
            for (index, claim) in suggestions.summary.into_iter().enumerate() {
                append_claim(body, space, index + 1, claim, view, cancel);
            }
            for tag in suggestions.tags {
                let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
                card.add_css_class("jwm-knowledge-answer-card");
                let label = paragraph(&tag.tag);
                card.append(&label);
                append_reference(&card, space, Reference::Quote(tag.citation), view, cancel);
                body.append(&card);
            }
        }
        Reply::Sources {
            status: message,
            passages,
            supplement,
            ..
        } => {
            status.set_text(message);
            append_passages(body, space, passages, supplement, view, cancel);
        }
    }
}

fn append_passages(
    body: &gtk::Box,
    space: SpaceId,
    passages: Vec<VerifiedPassage>,
    supplement: Option<u32>,
    view: &Weak<View>,
    cancel: &Cancellation,
) {
    for (index, passage) in passages.into_iter().enumerate() {
        if supplement == Some(index as u32 + 1) {
            let label = paragraph("补充资料");
            label.add_css_class("heading");
            body.append(&label);
        }
        let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        card.add_css_class("jwm-knowledge-answer-card");
        card.append(&paragraph(passage.text()));
        append_reference(
            &card,
            space,
            Reference::Passage(passage.location().clone()),
            view,
            cancel,
        );
        body.append(&card);
    }
}

fn append_claim(
    body: &gtk::Box,
    space: SpaceId,
    ordinal: usize,
    claim: Claim,
    view: &Weak<View>,
    cancel: &Cancellation,
) {
    let value = if let Some(inventory) = claim.table_inventory() {
        let pages = if inventory.pages.len() > 1 {
            format!(" · 跨 {} 页", inventory.pages.len())
        } else {
            String::new()
        };
        let mut lines = vec![format!(
            "表 {} · {} · {} 项{pages}",
            inventory.table,
            inventory.category,
            inventory.entries.len(),
        )];
        lines.extend(inventory.entries.iter().map(|entry| {
            if inventory.show_attributes {
                format!("{} · {} · {}", entry.name, entry.kind, entry.description)
            } else {
                entry.name.clone()
            }
        }));
        lines.join("\n")
    } else if let Some(comparison) = claim.measurement_comparison() {
        use jwm_knowledge::answer::MeasurementRelation;
        let [left, right] = &comparison.operands;
        let relation = match comparison.relation {
            MeasurementRelation::LeftHigher => ">",
            MeasurementRelation::RightHigher => "<",
            MeasurementRelation::Equal => "=",
        };
        let result = match &comparison.winner {
            Some(model) => format!("\n比较结果 · {model}"),
            None if comparison.relation == MeasurementRelation::Equal => "\n数值相同".to_owned(),
            None => String::new(),
        };
        format!(
            "{} · {}\n{} {} {} {} {}{result}",
            comparison.metric,
            comparison.scope,
            left.model,
            left.value,
            relation,
            right.model,
            right.value,
        )
    } else if let Some(calculation) = claim.table_calculation() {
        use jwm_knowledge::answer::{TableCalculationUnit, TableOperation};
        let [left, right] = &calculation.operands;
        let expression = match calculation.operation {
            TableOperation::Difference => format!("|{} − {}|", left.value, right.value),
            TableOperation::Subtract => format!("{} − {}", left.value, right.value),
        };
        let unit = match calculation.unit {
            Some(TableCalculationUnit::PercentagePoints) => " 个百分点",
            None => "",
        };
        format!(
            "{expression} = {}{unit}\n表 {} · {} · {} · {}\n表 {} · {} · {} · {}",
            calculation.result,
            left.table,
            left.field.row,
            left.field.column,
            left.value,
            right.table,
            right.field.row,
            right.field.column,
            right.value,
        )
    } else if let Some(field) = claim.table_field() {
        let value = format!("{} · {} · {}", field.row, field.column, claim.text());
        if let Some(group) = &field.row_group {
            format!("{group} · {value}")
        } else {
            value
        }
    } else {
        claim
            .focused_text()
            .unwrap_or_else(|| claim.text())
            .to_owned()
    };
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    card.add_css_class("jwm-knowledge-answer-card");
    let badge_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let badge = gtk::Label::new(Some(&format!("[{ordinal}]")));
    badge.add_css_class("jwm-knowledge-citation-pill");
    badge.set_halign(gtk::Align::Start);
    badge_row.append(&badge);
    card.append(&badge_row);
    let label = paragraph(&value);
    if claim.measurement_comparison().is_some() {
        label.set_widget_name("jwm-knowledge-answer-measurement-comparison");
    }
    if claim.table_inventory().is_some() {
        label.set_widget_name("jwm-knowledge-answer-table-inventory");
    }
    card.append(&label);
    for citation in claim.citations() {
        append_reference(
            &card,
            space,
            Reference::Quote(citation.clone()),
            view,
            cancel,
        );
    }
    body.append(&card);
}

#[derive(Clone)]
enum Reference {
    Quote(Citation),
    Passage(EvidenceLocator),
}

impl Reference {
    fn location(&self) -> &EvidenceLocator {
        match self {
            Self::Quote(citation) => citation.location(),
            Self::Passage(location) => location,
        }
    }

    fn range(&self) -> Result<Range<usize>, String> {
        match self {
            Self::Quote(citation) => citation.byte_range().ok_or_else(|| "引用范围无效。".into()),
            Self::Passage(location) => Ok(location.part().byte_range()),
        }
    }

    fn read(&self, space: SpaceId, cancel: &Cancellation) -> Result<String, String> {
        let store = Store::from_environment().map_err(error_text)?;
        let index = TextIndex::from_environment().map_err(error_text)?;
        self.read_verified(&SemanticIndex::new(&index), &store, space, cancel)
    }

    fn read_verified(
        &self,
        semantic: &SemanticIndex<'_>,
        store: &Store,
        space: SpaceId,
        cancel: &Cancellation,
    ) -> Result<String, String> {
        match self {
            Self::Quote(citation) => citation
                .read(semantic, store, space, cancel)
                .map_err(error_text),
            Self::Passage(location) => semantic
                .read_located_evidence(store, space, location, cancel)
                .map_err(error_text),
        }
    }
}

fn append_reference(
    body: &gtk::Box,
    space: SpaceId,
    reference: Reference,
    view: &Weak<View>,
    cancel: &Cancellation,
) {
    let location = reference.location();
    let root_path = location.root_path().to_path_buf();
    let full_path = location.root_path().join(location.relative_path());
    let path = display_path(&full_path);
    let range = match &reference {
        Reference::Quote(citation) => citation
            .byte_range()
            .unwrap_or_else(|| location.part().byte_range()),
        Reference::Passage(_) => location.part().byte_range(),
    };
    let position = location.part().page().map_or_else(
        || format!("字节 {}–{}", range.start, range.end),
        |page| {
            let region = if location.part().table_index().is_some() {
                "表格 · ".to_owned()
            } else if let Some(column) = location.part().column_index() {
                format!("第 {column} 栏 · ")
            } else {
                String::new()
            };
            format!(
                "PDF 第 {page} 页 · {region}字节 {}–{}",
                range.start, range.end
            )
        },
    );
    let details = paragraph(&format!("{path} · {position}"));
    details.add_css_class("dim-label");
    body.append(&details);
    let verify = gtk::Button::with_label("核对引用");
    verify.set_widget_name("jwm-knowledge-answer-verify");
    verify.set_halign(gtk::Align::Start);
    body.append(&verify);
    let passage = paragraph("");
    passage.set_visible(false);
    body.append(&passage);
    let is_table = location.part().table_index().is_some();
    let open = gtk::Button::with_label(if is_table {
        "打开表格原页"
    } else {
        "打开原文位置"
    });
    open.set_widget_name(if is_table {
        "jwm-knowledge-answer-open-table"
    } else {
        "jwm-knowledge-answer-open-source"
    });
    open.set_halign(gtk::Align::Start);
    let open_in_reader = gtk::Button::with_label("在主阅读器中定位");
    open_in_reader.set_widget_name("jwm-knowledge-answer-jump-reader");
    open_in_reader.set_tooltip_text(Some("在知识库主阅读器中直接打开该来源文件"));
    let open_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    open_row.append(&open);
    open_row.append(&open_in_reader);
    body.append(&open_row);
    let original = reference.clone();
    let lifetime = cancel.clone();
    open.connect_clicked(move |button| {
        if lifetime.check().is_ok()
            && let Some(parent) = button.root().and_downcast::<gtk::Window>()
        {
            open_source(&parent, space, original.clone());
        }
    });
    let view_jump = view.clone();
    let lifetime_jump = cancel.clone();
    let jump_page = location.part().page();
    let jump_range = range.clone();
    open_in_reader.connect_clicked(move |_| {
        if lifetime_jump.check().is_ok()
            && let Some(view) = view_jump.upgrade()
        {
            view.open_local_path_at(
                Some(root_path.clone()),
                full_path.clone(),
                jump_page,
                Some(jump_range.clone()),
            );
        }
    });
    let weak_passage = passage.downgrade();
    let cancel = cancel.clone();
    verify.connect_clicked(move |button| {
        if cancel.check().is_err() {
            return;
        }
        let Some(passage) = weak_passage.upgrade() else {
            return;
        };
        let hold = match device_release::hold_transfer(&[reference.location().root_path()]) {
            Ok(hold) => hold,
            Err(message) => {
                passage.set_text(message);
                passage.set_visible(true);
                return;
            }
        };
        button.set_sensitive(false);
        passage.set_text("正在核对引用…");
        passage.set_visible(true);
        let reference = reference.clone();
        let cancel = cancel.clone();
        let passage = passage.downgrade();
        let button = button.downgrade();
        glib::spawn_future_local(async move {
            let _hold = hold;
            let worker_cancel = cancel.clone();
            let result = gio::spawn_blocking(move || reference.read(space, &worker_cancel)).await;
            if cancel.check().is_err() {
                return;
            }
            if let (Some(passage), Some(button)) = (passage.upgrade(), button.upgrade()) {
                match result {
                    Ok(Ok(text)) => passage.set_text(&text),
                    Ok(Err(error)) => passage.set_text(&error),
                    Err(_) => passage.set_text("无法核对原始资料版本。"),
                }
                button.set_sensitive(true);
            }
        });
    });
}

struct OriginalSource {
    text: String,
    range: Range<usize>,
    pdf: Option<(u32, u32, jwm_file_core::ImagePreview)>,
}

fn load_source(
    space: SpaceId,
    reference: &Reference,
    cancel: &Cancellation,
) -> Result<OriginalSource, String> {
    let store = Store::from_environment().map_err(error_text)?;
    let index = TextIndex::from_environment().map_err(error_text)?;
    let semantic = SemanticIndex::new(&index);
    let passage = reference.read_verified(&semantic, &store, space, cancel)?;
    let location = reference.location();
    let range = reference.range()?;
    let source = semantic
        .confirm_located_source(&store, space, location, cancel)
        .map_err(error_text)?;
    let (text, pdf) = if let Some(page) = location.part().page() {
        let retired = || cancel.check().is_err();
        let document =
            jwm_pdf::PdfDocument::open(source.clone_input().map_err(error_text)?, &retired)
                .map_err(error_text)?;
        if document.version() != source.version() {
            return Err("PDF 原文版本已改变。".into());
        }
        let extracted = document.extract_page(page, &retired).map_err(error_text)?;
        let text = match (
            location.part().table_index(),
            location.part().column_index(),
        ) {
            (Some(table), _) => extracted
                .tables()
                .into_iter()
                .nth(table as usize)
                .map(|table| table.text)
                .ok_or_else(|| "原页表格位置已改变。请重新搜索。".to_owned())?,
            (_, Some(column)) => extracted
                .reading_columns()
                .into_iter()
                .find(|view| view.column == column)
                .map(|view| view.text)
                .ok_or_else(|| "原页分栏位置已改变。请重新搜索。".to_owned())?,
            _ => extracted.text,
        };
        let rendered = document
            .render_page(page, 1200, &retired)
            .map_err(error_text)?;
        document.verify().map_err(error_text)?;
        let raster = jwm_file_core::decode_preview_image(
            &rendered.png,
            jwm_file_core::PreviewFormat::Png,
            jwm_file_core::PreviewSize::Original,
            cancel,
        )
        .map_err(error_text)?
        .image;
        (text, Some((page, document.page_count(), raster)))
    } else {
        if source.version().byte_len() > ORIGINAL_TEXT_BYTES as u64 {
            return Err("原文超过 8 MiB 阅读上限，可核对已验证的引用片段。".into());
        }
        let mut input = source.clone_input().map_err(error_text)?;
        let mut bytes = Vec::with_capacity(source.version().byte_len() as usize);
        let mut block = [0; 8192];
        loop {
            cancel.check().map_err(error_text)?;
            let count = input.read(&mut block).map_err(error_text)?;
            if count == 0 {
                break;
            }
            if bytes.len() + count > ORIGINAL_TEXT_BYTES {
                return Err("读取期间原文大小已改变。".into());
            }
            bytes.extend_from_slice(&block[..count]);
        }
        let text = String::from_utf8(bytes).map_err(|_| "原文不是有效的 UTF-8 文本。")?;
        if text
            .bytes()
            .any(|byte| byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t') || byte == 0x7f)
        {
            return Err("原文包含无法显示的控制字符。".into());
        }
        (text, None)
    };
    if text.get(location.part().byte_range()) != Some(passage.as_str()) {
        return Err("原文无法核对引用位置。请重新搜索。".into());
    }
    let expected = match reference {
        Reference::Quote(citation) => citation.quote(),
        Reference::Passage(_) => &passage,
    };
    if text.get(range.clone()) != Some(expected) {
        return Err("原文无法核对引用范围。请重新搜索。".into());
    }
    source.verify(cancel).map_err(error_text)?;
    // Check that the verified bytes still belong to the authorized name after
    // the read. The checked passage already matched the rendered original.
    semantic
        .confirm_located_source(&store, space, location, cancel)
        .map_err(error_text)?;
    cancel.check().map_err(error_text)?;
    Ok(OriginalSource { text, range, pdf })
}

fn open_source(parent: &gtk::Window, space: SpaceId, reference: Reference) {
    let location = reference.location();
    let column = location.part().column_index();
    let path = location.root_path().join(location.relative_path());
    let window = gtk::Window::builder()
        .title("引用原文 · 只读")
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(900)
        .default_height(720)
        .build();
    window.set_application(parent.application().as_ref());
    window.set_widget_name("jwm-knowledge-answer-source");
    crate::browser_chrome::style(&window);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let status = paragraph(&format!("正在核对原文位置…\n{}", display_path(&path)));
    status.set_widget_name("jwm-knowledge-answer-source-status");
    body.append(&status);
    let picture = gtk::Picture::builder()
        .can_shrink(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    picture.set_widget_name("jwm-knowledge-answer-source-pdf");
    picture.set_visible(false);
    let text = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .build();
    text.set_widget_name("jwm-knowledge-answer-source-text");
    let document = super::super::source_browser::preview::reports::Pane::new(&text);
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&picture)
        .end_child(document.widget())
        .resize_start_child(true)
        .shrink_start_child(true)
        .position(520)
        .vexpand(true)
        .build();
    body.append(&split);
    let close = gtk::Button::with_label("关闭");
    close.set_halign(gtk::Align::End);
    body.append(&close);
    window.set_child(Some(&body));
    let cancel = Cancellation::default();
    let abort = cancel.clone();
    window.connect_close_request(move |_| {
        abort.cancel();
        glib::Propagation::Proceed
    });
    let abort = cancel.clone();
    window.connect_destroy(move |_| abort.cancel());
    let child = window.downgrade();
    let parent_closed = parent.connect_close_request(move |_| {
        if let Some(child) = child.upgrade() {
            child.close();
        }
        glib::Propagation::Proceed
    });
    let parent = parent.downgrade();
    let handler = std::cell::RefCell::new(Some(parent_closed));
    window.connect_destroy(move |_| {
        if let (Some(parent), Some(handler)) = (parent.upgrade(), handler.borrow_mut().take()) {
            parent.disconnect(handler);
        }
    });
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    window.present();
    let hold = match device_release::hold_transfer(&[location.root_path()]) {
        Ok(hold) => hold,
        Err(message) => {
            status.set_text(message);
            return;
        }
    };
    let window = window.downgrade();
    glib::spawn_future_local(async move {
        let _hold = hold;
        let worker_cancel = cancel.clone();
        let result =
            gio::spawn_blocking(move || load_source(space, &reference, &worker_cancel)).await;
        let Some(window) = window.upgrade().filter(|_| cancel.check().is_ok()) else {
            return;
        };
        match result {
            Ok(Ok(source)) => {
                let start = source.text[..source.range.start].chars().count() as i32;
                let end = start + source.text[source.range.clone()].chars().count() as i32;
                document.show(
                    &source.text,
                    &source.text,
                    super::super::source_browser::preview::reports::Format::Code,
                );
                let mut first = text.buffer().iter_at_offset(start);
                let last = text.buffer().iter_at_offset(end);
                text.buffer().select_range(&first, &last);
                text.scroll_to_iter(&mut first, 0.12, false, 0.0, 0.0);
                if let Some((page, total, raster)) = source.pdf {
                    let texture = gtk::gdk::MemoryTexture::new(
                        raster.width as i32,
                        raster.height as i32,
                        gtk::gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(raster.rgba),
                        raster.width as usize * 4,
                    );
                    picture.set_paintable(Some(&texture));
                    picture.set_visible(true);
                    status.set_text(&format!(
                        "{}\nPDF 第 {page} 页 / 共 {total} 页{} · 已定位原文引用",
                        display_path(&path),
                        column.map_or_else(String::new, |column| format!(" · 第 {column} 栏"))
                    ));
                } else {
                    status.set_text(&format!("{}\n已定位原文引用 · 只读", display_path(&path)));
                }
                window.present();
            }
            Ok(Err(error)) => status.set_text(&error),
            Err(_) => status.set_text("无法核对引用原文。"),
        }
    });
}

fn paragraph(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .build()
}

fn format_reply_markdown(question: &str, reply: &Reply) -> String {
    let mut lines = Vec::new();
    let trimmed = question.trim();
    if !trimmed.is_empty() {
        lines.push(format!("## {trimmed}"));
        lines.push(String::new());
    }
    match reply {
        Reply::Answer { claims, .. } => {
            if claims.is_empty() {
                return String::new();
            }
            for (index, claim) in claims.iter().enumerate() {
                let text = claim.focused_text().unwrap_or_else(|| claim.text());
                lines.push(format!("### [{}] 证据结论", index + 1));
                lines.push(format!("> {}", text.replace('\n', "\n> ")));
                for citation in claim.citations() {
                    let loc = citation.location();
                    let full = loc.root_path().join(loc.relative_path());
                    let page = loc
                        .part()
                        .page()
                        .map_or_else(String::new, |p| format!(" (PDF 第 {p} 页)"));
                    lines.push(format!("- 来源：`{}`{page}", display_path(&full)));
                }
                lines.push(String::new());
            }
        }
        Reply::Suggestions(suggestions) => {
            for (index, claim) in suggestions.summary.iter().enumerate() {
                lines.push(format!("- [{}] {}", index + 1, claim.text()));
            }
            if !suggestions.tags.is_empty() {
                let tags: Vec<&str> = suggestions.tags.iter().map(|t| t.tag.as_str()).collect();
                lines.push(format!("\n标签建议：{}", tags.join(", ")));
            }
        }
        Reply::Sources { passages, .. } => {
            if passages.is_empty() {
                return String::new();
            }
            for (index, passage) in passages.iter().enumerate() {
                let loc = passage.location();
                let full = loc.root_path().join(loc.relative_path());
                lines.push(format!("### [{}] `{}`", index + 1, display_path(&full)));
                lines.push(format!("> {}", passage.text().replace('\n', "\n> ")));
                lines.push(String::new());
            }
        }
    }
    lines.join("\n").trim().to_owned()
}
