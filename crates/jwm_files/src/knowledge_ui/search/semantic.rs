//! Opt-in controls and worker lifetime for a space's local embedding index.

use super::{View, error_text};
use crate::device_release;
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    semantic_index::{EmbeddingError, LocalOllama, SemanticError, SemanticIndex},
    store::{Root, SpaceId, Store},
    text_index::{TextIndex, TextIndexError},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

pub(super) fn provider() -> LocalOllama {
    if let Some(configured) = std::env::var_os("JWM_KNOWLEDGE_OLLAMA_PORT") {
        let port = configured
            .to_str()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        return LocalOllama::new(port);
    }
    super::super::ai_config::effective_embedding_provider()
}

struct Build {
    cancel: Cancellation,
    stopping: bool,
}

pub(super) struct Controls {
    panel: gtk::Box,
    toggle: gtk::CheckButton,
    build: gtk::Button,
    status: gtk::Label,
    syncing: Rc<Cell<bool>>,
    mode: Cell<bool>,
    scope: Cell<Option<SpaceId>>,
    active: RefCell<Option<Build>>,
    epoch: Cell<u64>,
}

impl Controls {
    pub(super) fn new() -> Self {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let toggle = gtk::CheckButton::with_label("本地语义搜索");
        toggle.set_widget_name("jwm-knowledge-semantic-toggle");
        toggle.set_tooltip_text(Some("使用已安装的本地 Ollama 嵌入模型搜索当前知识空间"));
        panel.append(&toggle);
        let build = gtk::Button::with_label("构建语义索引");
        build.set_widget_name("jwm-knowledge-semantic-build");
        build.set_tooltip_text(Some("为当前空间中已建立来源索引的文本和 PDF 构建语义索引"));
        build.set_visible(false);
        panel.append(&build);
        let status = gtk::Label::builder()
            .single_line_mode(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .build();
        status.set_widget_name("jwm-knowledge-semantic-status");
        status.set_visible(false);
        panel.append(&status);
        Self {
            panel,
            toggle,
            build,
            status,
            syncing: Rc::default(),
            mode: Cell::default(),
            scope: Cell::default(),
            active: RefCell::default(),
            epoch: Cell::default(),
        }
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.panel
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        let syncing = self.syncing.clone();
        self.toggle.connect_toggled(move |toggle| {
            if !syncing.get()
                && let Some(view) = weak.upgrade().filter(|view| !view.rebuilding.get())
            {
                view.set_semantic_search(toggle.is_active());
            }
        });
        let weak = Rc::downgrade(view);
        self.build.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                build_or_cancel(&view);
            }
        });
    }

    pub(super) fn sync(&self, active: bool, scope: Option<SpaceId>) {
        let changed_scope = self.scope.replace(scope) != scope;
        let was_active = self.mode.replace(active);
        if changed_scope || was_active && !active {
            self.cancel();
        }
        self.syncing.set(true);
        self.toggle.set_active(active);
        self.syncing.set(false);
        self.toggle.set_sensitive(scope.is_some());
        self.build.set_visible(active && scope.is_some());
        self.sync_build_button();
    }

    pub(super) fn cancel(&self) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.set_status("");
        self.sync_build_button();
    }

    fn sync_build_button(&self) {
        let active = self.active.borrow();
        self.build.set_label(if active.is_some() {
            "取消构建"
        } else {
            "构建语义索引"
        });
        self.build.set_sensitive(
            self.scope.get().is_some()
                && self.toggle.is_active()
                && active.as_ref().is_none_or(|build| !build.stopping),
        );
    }

    fn set_status(&self, message: &str) {
        self.status.set_text(message);
        self.status
            .set_tooltip_text((!message.is_empty()).then_some(message));
        self.status.set_visible(!message.is_empty());
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        if let Some(active) = self.active.get_mut().take() {
            active.cancel.cancel();
        }
    }
}

fn build_or_cancel(view: &Rc<View>) {
    let controls = &view.search.semantic;
    if let Some(active) = controls.active.borrow_mut().as_mut() {
        active.cancel.cancel();
        active.stopping = true;
        controls.set_status("正在取消语义索引构建…");
        controls.build.set_sensitive(false);
        return;
    }
    let Some(space) = view.current().and_then(|state| state.space) else {
        return;
    };
    if !controls.toggle.is_active() || controls.scope.get() != Some(space) {
        return;
    }
    let roots = view.catalog.borrow().roots.clone();
    if roots.is_empty() {
        controls.set_status("请先添加来源目录并建立来源索引。");
        return;
    }
    let paths = roots
        .iter()
        .map(|root| root.path.as_path())
        .collect::<Vec<_>>();
    let hold = match device_release::hold_transfer(&paths) {
        Ok(hold) => hold,
        Err(message) => {
            controls.set_status(message);
            return;
        }
    };
    let tab = view.displayed.get();
    let epoch = controls.epoch.get().wrapping_add(1);
    controls.epoch.set(epoch);
    let cancel = Cancellation::default();
    controls.active.replace(Some(Build {
        cancel: cancel.clone(),
        stopping: false,
    }));
    controls.set_status("正在为此空间构建本地语义索引…");
    controls.sync_build_button();

    let weak = Rc::downgrade(view);
    let expected = roots.clone();
    glib::spawn_future_local(async move {
        let _hold = hold;
        let result = gio::spawn_blocking(move || {
            let store = Store::from_environment().map_err(error_text)?;
            let index = TextIndex::from_environment().map_err(error_text)?;
            SemanticIndex::new(&index)
                .rebuild(&store, space, &roots, &mut provider(), &cancel)
                .map_err(build_error)
        })
        .await;
        let Some(view) = weak.upgrade() else { return };
        let controls = &view.search.semantic;
        if controls.epoch.get() != epoch {
            return;
        }
        let stopped = controls.active.take().is_some_and(|active| active.stopping);
        controls.sync_build_button();
        if !current_scope(&view, space, &expected) || view.displayed.get() != tab {
            controls.set_status("");
            return;
        }
        match result {
            Ok(Ok(coverage)) => {
                let suffix = if coverage.partial {
                    "，覆盖范围有限"
                } else {
                    ""
                };
                controls.set_status(&format!(
                    "已用 {} 为 {} 份资料建立语义索引{suffix}。",
                    coverage.model, coverage.embedded_documents
                ));
                view.semantic_index_ready(space, &expected);
            }
            Ok(Err(_)) if stopped => controls.set_status("已取消语义索引构建。"),
            Ok(Err(message)) => controls.set_status(&message),
            Err(_) => controls.set_status("语义索引构建失败。"),
        }
    });
}

fn current_scope(view: &View, space: SpaceId, roots: &[Root]) -> bool {
    view.current().and_then(|state| state.space) == Some(space)
        && view.search.semantic.toggle.is_active()
        && view.catalog.borrow().roots == roots
}

fn build_error(error: SemanticError) -> String {
    match error {
        SemanticError::Index(TextIndexError::NotIndexed) => {
            "请先更新至少一个来源目录的索引。".into()
        }
        SemanticError::Index(TextIndexError::RootNotAuthorized | TextIndexError::CursorExpired) => {
            "来源索引或授权已变化，请重新构建语义索引。".into()
        }
        SemanticError::Model(EmbeddingError::Unavailable(_)) => {
            "本地模型不可用。需要关闭云功能的 Ollama 和已安装的 qwen3-embedding:0.6b。".into()
        }
        error => error_text(error),
    }
}
