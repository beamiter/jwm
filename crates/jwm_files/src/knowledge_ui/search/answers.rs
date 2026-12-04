//! Explicit local answers and drafts backed by checked passages from a search.

use super::{Session, View, display_path, error_text};
use crate::device_release;
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    answer::{
        AnswerError, Citation, Claim, Generation, GenerationError, LocalOllamaGenerator,
        PreparedSources, Suggestions, VerifiedPassage,
    },
    semantic_index::{EvidenceLocator, SemanticIndex},
    store::{SpaceId, Store},
    text_index::{TextHit, TextIndex},
};
use std::{rc::Rc, sync::Arc};

pub(super) enum Request {
    Answer,
    Suggest(Box<TextHit>),
}

enum Reply {
    Answer(Vec<Claim>),
    Suggestions(Suggestions),
    Sources {
        status: &'static str,
        passages: Vec<VerifiedPassage>,
    },
}

pub(super) fn open(view: &Rc<View>, session: Arc<Session>, question: String, request: Request) {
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
        Request::Answer => "从资料回答",
        Request::Suggest(_) => "拟用标签与摘要",
    };
    let dialog = gtk::Window::builder()
        .title(title)
        .transient_for(&parent)
        .destroy_with_parent(true)
        .default_width(620)
        .default_height(440)
        .build();
    dialog.set_widget_name("jwm-knowledge-answer");
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let status = paragraph("正在核对来源并联系已配置的本机模型…");
    status.set_widget_name("jwm-knowledge-answer-status");
    content.append(&status);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&body)
        .build();
    content.append(&scroll);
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
    dialog.present();

    let body = body.downgrade();
    let status = status.downgrade();
    let close = close.downgrade();
    let space = session.space;
    glib::spawn_future_local(async move {
        let _hold = hold;
        let result = gio::spawn_blocking(move || run(session, &question, request, &cancel)).await;
        let (Some(body), Some(status), Some(close)) =
            (body.upgrade(), status.upgrade(), close.upgrade())
        else {
            return;
        };
        close.set_label("关闭");
        match result {
            Ok(Ok(reply)) => show(&body, &status, space, reply),
            Ok(Err(message)) => status.set_text(&message),
            Err(_) => status.set_text("无法完成本次来源核对。"),
        }
    });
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
        Request::Answer => session.page.search.hits.as_slice(),
        Request::Suggest(hit) => std::slice::from_ref(hit.as_ref()),
    };
    let evidence = session
        .semantic
        .as_ref()
        .map_or(&[][..], |info| info.evidence.as_slice());
    let sources = PreparedSources::from_hits(
        &semantic,
        &store,
        session.space,
        question,
        hits,
        evidence,
        cancel,
    )
    .map_err(error_text)?;
    let mut generator = generator();
    let model = generator
        .as_mut()
        .map(|model| model as &mut dyn jwm_knowledge::answer::LocalGenerator);
    match request {
        Request::Answer => finish(
            sources.answer(&semantic, &store, session.space, question, model, cancel),
            &sources,
            Reply::Answer,
        ),
        Request::Suggest(_) => finish(
            sources.suggest_metadata(&semantic, &store, session.space, model, cancel),
            &sources,
            Reply::Suggestions,
        ),
    }
}

fn generator() -> Option<LocalOllamaGenerator> {
    let model = std::env::var("JWM_ANSWER_OLLAMA_MODEL").ok()?;
    let digest = std::env::var("JWM_ANSWER_OLLAMA_DIGEST").ok()?;
    let port = match std::env::var_os("JWM_ANSWER_OLLAMA_PORT") {
        None => 11434,
        Some(value) => value.to_str()?.parse().ok()?,
    };
    LocalOllamaGenerator::new(port, &model, &digest)
}

fn finish<T>(
    result: Result<Generation<T>, AnswerError>,
    sources: &PreparedSources,
    reply: impl FnOnce(T) -> Reply,
) -> Result<Reply, String> {
    let status = match result {
        Ok(Generation::Ready(output)) => return Ok(reply(output)),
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
        passages: sources.passages().to_vec(),
    })
}

fn show(body: &gtk::Box, status: &gtk::Label, space: SpaceId, reply: Reply) {
    match reply {
        Reply::Answer(claims) => {
            status.set_text("从已核对资料摘取的回答");
            for claim in claims {
                append_claim(body, space, claim);
            }
        }
        Reply::Suggestions(suggestions) => {
            status.set_text("已生成草稿。可从下方核对来源。");
            for claim in suggestions.summary {
                append_claim(body, space, claim);
            }
            for tag in suggestions.tags {
                let label = paragraph(&tag.tag);
                body.append(&label);
                append_reference(body, space, Reference::Quote(tag.citation));
            }
        }
        Reply::Sources {
            status: message,
            passages,
        } => {
            status.set_text(message);
            for passage in passages {
                body.append(&paragraph(passage.text()));
                append_reference(body, space, Reference::Passage(passage.location().clone()));
            }
        }
    }
}

fn append_claim(body: &gtk::Box, space: SpaceId, claim: Claim) {
    body.append(&paragraph(claim.text()));
    for citation in claim.citations() {
        append_reference(body, space, Reference::Quote(citation.clone()));
    }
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

    fn read(&self, space: SpaceId, cancel: &Cancellation) -> Result<String, String> {
        let store = Store::from_environment().map_err(error_text)?;
        let index = TextIndex::from_environment().map_err(error_text)?;
        let semantic = SemanticIndex::new(&index);
        match self {
            Self::Quote(citation) => citation
                .read(&semantic, &store, space, cancel)
                .map_err(error_text),
            Self::Passage(location) => semantic
                .read_located_evidence(&store, space, location, cancel)
                .map_err(error_text),
        }
    }
}

fn append_reference(body: &gtk::Box, space: SpaceId, reference: Reference) {
    let location = reference.location();
    let path = display_path(&location.root_path().join(location.relative_path()));
    let range = match &reference {
        Reference::Quote(citation) => citation
            .byte_range()
            .unwrap_or_else(|| location.part().byte_range()),
        Reference::Passage(_) => location.part().byte_range(),
    };
    let position = location.part().page().map_or_else(
        || format!("字节 {}–{}", range.start, range.end),
        |page| format!("PDF 第 {page} 页 · 字节 {}–{}", range.start, range.end),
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
    let weak_passage = passage.downgrade();
    verify.connect_clicked(move |button| {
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
        let passage = passage.downgrade();
        let button = button.downgrade();
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result =
                gio::spawn_blocking(move || reference.read(space, &Cancellation::default())).await;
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

fn paragraph(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .build()
}
