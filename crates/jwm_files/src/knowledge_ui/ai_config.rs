//! Local-only AI model configuration, Ollama loopback discovery, and settings UI.

use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::forms::{self, Tone};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    answer::{
        LocalOllamaGenerator, OpenAiCompatGenerator, SynthesisBackend, discover_local_models,
        discover_openai_models,
    },
    semantic_index::{LocalOllama, OLLAMA_MODEL},
};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    rc::Rc,
};

const DEFAULT_PORT: u16 = 11434;
const DEFAULT_EMBED_DIMS: usize = 256;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AiProviderKind {
    #[default]
    Ollama,
    OpenAiCompat,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct KnowledgeAiConfig {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub provider: AiProviderKind,
    #[serde(default)]
    pub flexible_ollama_digest: bool,
    #[serde(default)]
    pub generation_model: Option<String>,
    #[serde(default)]
    pub generation_digest: Option<String>,
    #[serde(default)]
    pub embedding_model: Option<String>,
    #[serde(default)]
    pub embedding_digest: Option<String>,
    #[serde(default = "default_embed_dims")]
    pub embedding_dimensions: usize,
    #[serde(default)]
    pub default_synthesis: bool,
    #[serde(default)]
    pub openai_base_url: Option<String>,
    #[serde(default)]
    pub openai_model: Option<String>,
    #[serde(default)]
    pub openai_api_key: Option<String>,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_embed_dims() -> usize {
    DEFAULT_EMBED_DIMS
}

impl Default for KnowledgeAiConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            provider: AiProviderKind::Ollama,
            flexible_ollama_digest: false,
            generation_model: None,
            generation_digest: None,
            embedding_model: None,
            embedding_digest: None,
            embedding_dimensions: DEFAULT_EMBED_DIMS,
            default_synthesis: false,
            openai_base_url: None,
            openai_model: None,
            openai_api_key: None,
        }
    }
}

fn config_path() -> PathBuf {
    glib::user_config_dir()
        .join("jwm-files")
        .join("knowledge-ai.json")
}

pub(super) fn load() -> KnowledgeAiConfig {
    load_from(&config_path())
}

fn load_from(path: &Path) -> KnowledgeAiConfig {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<KnowledgeAiConfig>(&raw).ok())
        .filter(|cfg| cfg.port != 0)
        .unwrap_or_default()
}

pub(super) fn save(config: &KnowledgeAiConfig) -> Result<(), String> {
    save_to(&config_path(), config)
}

fn save_to(path: &Path, config: &KnowledgeAiConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建配置目录：{e}"))?;
    }
    let payload = serde_json::to_vec_pretty(config).map_err(|e| format!("序列化配置失败：{e}"))?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("无法写入配置文件：{e}"))?;
    file.write_all(&payload)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("写入配置文件失败：{e}"))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("保存配置文件失败：{e}")
    })
}

/// Resolve the local Ollama generator: explicit `JWM_ANSWER_OLLAMA_*` env vars
/// take precedence (preserving deterministic CLI/test overrides), otherwise use
/// the user's saved in-app configuration.
pub(super) fn effective_generator() -> Option<LocalOllamaGenerator> {
    if let (Ok(model), Ok(digest)) = (
        std::env::var("JWM_ANSWER_OLLAMA_MODEL"),
        std::env::var("JWM_ANSWER_OLLAMA_DIGEST"),
    ) {
        let port = std::env::var("JWM_ANSWER_OLLAMA_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_PORT);
        return LocalOllamaGenerator::new(port, &model, &digest);
    }
    let cfg = load();
    let model = cfg.generation_model.as_deref()?;
    if cfg.flexible_ollama_digest {
        return LocalOllamaGenerator::new_flexible(cfg.port, model);
    }
    let digest = cfg.generation_digest.as_deref()?;
    LocalOllamaGenerator::new(cfg.port, model, digest)
}

/// Resolve the active synthesis backend (defaulting to loopback Ollama, or
/// user-configured OpenAI-compatible local/custom endpoint when explicitly chosen).
pub(super) fn effective_synthesis_backend() -> Option<SynthesisBackend> {
    if std::env::var("JWM_ANSWER_OLLAMA_MODEL").is_ok() {
        return effective_generator().map(SynthesisBackend::Ollama);
    }
    let cfg = load();
    match cfg.provider {
        AiProviderKind::Ollama => effective_generator().map(SynthesisBackend::Ollama),
        AiProviderKind::OpenAiCompat => {
            let url = cfg.openai_base_url.as_deref()?;
            let model = cfg.openai_model.as_deref()?;
            OpenAiCompatGenerator::new(url, model, cfg.openai_api_key.as_deref())
                .map(SynthesisBackend::OpenAiCompat)
        }
    }
}

/// Resolve the local Ollama embedding provider from user settings (falling back
/// to the default pinned Qwen3 research embedding model).
pub(super) fn effective_embedding_provider() -> LocalOllama {
    let cfg = load();
    if let (Some(model), Some(digest)) = (cfg.embedding_model, cfg.embedding_digest)
        && let Some(provider) =
            LocalOllama::with_model(cfg.port, &model, &digest, cfg.embedding_dimensions)
    {
        return provider;
    }
    LocalOllama::new(cfg.port)
}

pub(super) fn open_dialog(parent: &gtk::Window) {
    let dialog = gtk::Window::builder()
        .title("知识库 · 本地 AI 与模型设置")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(540)
        .build();
    dialog.set_widget_name("jwm-knowledge-ai-settings");
    crate::browser_chrome::style(&dialog);

    let current = load();

    let form = forms::Form::new(
        &dialog,
        "preferences-system-symbolic",
        "本地 AI 与模型",
        "默认仅连接本机 127.0.0.1 已禁用云端的 Ollama；也可显式切换到 OpenAI 兼容端点（如 llama.cpp / vLLM / LM Studio）。",
    );
    let root = &form.root;
    let scan_revision = Rc::new(Cell::new(0u64));
    let scanning = Rc::new(Cell::new(false));

    // Provider switcher (Ollama local-first vs OpenAI-compatible)
    let provider_ollama = gtk::ToggleButton::with_label("本机 Ollama（默认）");
    provider_ollama.set_widget_name("jwm-knowledge-ai-provider-ollama");
    let provider_openai = gtk::ToggleButton::with_label("OpenAI 兼容端点");
    provider_openai.set_widget_name("jwm-knowledge-ai-provider-openai");
    let provider_group = forms::segments(&[&provider_ollama, &provider_openai]);
    if current.provider == AiProviderKind::OpenAiCompat {
        provider_openai.set_active(true);
    } else {
        provider_ollama.set_active(true);
    }
    form.field_row("推理服务协议", &provider_group, &provider_ollama);

    // Flexible digest toggle for Ollama
    let flexible_check = gtk::CheckButton::with_label(
        "允许本机 Ollama 按模型名匹配（更新量化版本后无需重新锁定摘要）",
    );
    flexible_check.set_widget_name("jwm-knowledge-ai-flexible-digest");
    flexible_check.set_active(current.flexible_ollama_digest);
    root.append(&flexible_check);

    // Optional OpenAI-compatible section
    let openai_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    openai_box.set_visible(current.provider == AiProviderKind::OpenAiCompat);
    let openai_url_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let openai_url = gtk::Entry::builder()
        .placeholder_text("http://127.0.0.1:8080/v1")
        .text(current.openai_base_url.as_deref().unwrap_or(""))
        .hexpand(true)
        .build();
    openai_url.set_widget_name("jwm-knowledge-ai-openai-url");
    let openai_scan = gtk::Button::with_label("获取模型列表");
    openai_url_row.append(&openai_url);
    openai_url_row.append(&openai_scan);
    openai_box.append(
        &gtk::Label::builder()
            .label("OpenAI 兼容 Base URL")
            .xalign(0.0)
            .build(),
    );
    openai_box.append(&openai_url_row);

    let openai_model = gtk::Entry::builder()
        .placeholder_text("模型名（如 qwen2.5:14b / llama-3.3-70b / gpt-4o-mini）")
        .text(current.openai_model.as_deref().unwrap_or(""))
        .build();
    openai_model.set_widget_name("jwm-knowledge-ai-openai-model");
    openai_box.append(
        &gtk::Label::builder()
            .label("兼容端点模型名")
            .xalign(0.0)
            .build(),
    );
    openai_box.append(&openai_model);

    let openai_key = gtk::PasswordEntry::builder()
        .placeholder_text("API Key（本地服务可留空）")
        .show_peek_icon(true)
        .build();
    openai_key.set_text(current.openai_api_key.as_deref().unwrap_or(""));
    openai_key.set_widget_name("jwm-knowledge-ai-openai-key");
    openai_box.append(
        &gtk::Label::builder()
            .label("API Key（可选）")
            .xalign(0.0)
            .build(),
    );
    openai_box.append(&openai_key);
    root.append(&openai_box);

    {
        let openai_box = openai_box.downgrade();
        provider_openai.connect_toggled(move |btn| {
            if let Some(box_ref) = openai_box.upgrade() {
                box_ref.set_visible(btn.is_active());
            }
        });
    }

    // Port & discover row
    let port_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let port_entry = gtk::Entry::builder()
        .text(current.port.to_string())
        .width_chars(7)
        // Keep an out-of-range paste visible instead of silently truncating
        // six digits to a different, valid endpoint.
        .input_purpose(gtk::InputPurpose::Digits)
        .max_length(16)
        .build();
    port_entry.set_widget_name("jwm-knowledge-ai-port");
    let scan_button = gtk::Button::with_label("扫描本地模型");
    scan_button.set_widget_name("jwm-knowledge-ai-scan");
    port_entry.set_hexpand(true);
    port_row.append(&port_entry);
    port_row.append(&scan_button);
    form.field_row("本地 Ollama 端口（1–65535）", &port_row, &port_entry);

    let status = forms::feedback();
    status.set_widget_name("jwm-knowledge-ai-status");
    forms::set_feedback(&status, Tone::Info, "扫描后可选择已安装的模型。");
    root.append(&status);

    // Generation model selector
    let gen_combo = gtk::ComboBoxText::new();
    gen_combo.set_widget_name("jwm-knowledge-ai-gen-model");
    gen_combo.append(Some(""), "未启用（仅使用确定性规则与证据核对）");
    if let (Some(model), Some(digest)) = (&current.generation_model, &current.generation_digest) {
        gen_combo.append(
            Some(&format!("{model}\n{digest}")),
            &format!("{model}（当前已保存）"),
        );
        gen_combo.set_active_id(Some(&format!("{model}\n{digest}")));
    } else {
        gen_combo.set_active_id(Some(""));
    }
    form.field("问答 / 综合生成模型", &gen_combo);

    // Embedding model selector
    let emb_combo = gtk::ComboBoxText::new();
    emb_combo.set_widget_name("jwm-knowledge-ai-emb-model");
    emb_combo.append(Some(""), &format!("默认推荐：{OLLAMA_MODEL}（256 维）"));
    if let (Some(model), Some(digest)) = (&current.embedding_model, &current.embedding_digest) {
        emb_combo.append(
            Some(&format!("{model}\n{digest}")),
            &format!("{model}（当前已保存）"),
        );
        emb_combo.set_active_id(Some(&format!("{model}\n{digest}")));
    } else {
        emb_combo.set_active_id(Some(""));
    }
    form.field("语义检索向量模型", &emb_combo);

    // Default Answer Mode switch
    let strict_btn = gtk::ToggleButton::with_label("严格原文引文");
    strict_btn.set_widget_name("jwm-knowledge-ai-mode-strict");
    let synth_btn = gtk::ToggleButton::with_label("流式综合问答");
    synth_btn.set_widget_name("jwm-knowledge-ai-mode-synthesis");
    let mode_group = forms::segments(&[&strict_btn, &synth_btn]);
    if current.default_synthesis {
        synth_btn.set_active(true);
    } else {
        strict_btn.set_active(true);
    }
    form.field_row("默认问答模式", &mode_group, &strict_btn);

    let reset = gtk::Button::with_label("恢复默认");
    let cancel_btn = gtk::Button::with_label("取消");
    let save_btn = gtk::Button::with_label("保存设置");
    save_btn.set_widget_name("jwm-knowledge-ai-save");
    save_btn.add_css_class("suggested-action");
    root.append(&forms::actions(&[&reset, &cancel_btn, &save_btn]));
    dialog.set_child(Some(root));

    let cancel = Cancellation::default();
    let abort = cancel.clone();
    dialog.connect_destroy(move |_| abort.cancel());

    {
        let revision = scan_revision.clone();
        let scanning = scanning.clone();
        let scan = scan_button.downgrade();
        let save = save_btn.downgrade();
        let status = status.downgrade();
        let gen_combo = gen_combo.downgrade();
        let emb_combo = emb_combo.downgrade();
        port_entry.connect_changed(move |entry| {
            revision.set(revision.get().wrapping_add(1));
            if let Some(combo) = gen_combo.upgrade() {
                reset_models(&combo, false);
            }
            if let Some(combo) = emb_combo.upgrade() {
                reset_models(&combo, true);
            }
            let valid = valid_port(&entry.text()).is_some();
            if valid {
                entry.remove_css_class("error");
            } else {
                entry.add_css_class("error");
            }
            if let Some(scan) = scan.upgrade() {
                scan.set_sensitive(valid && !scanning.get());
            }
            if let Some(save) = save.upgrade() {
                save.set_sensitive(valid);
            }
            if let Some(status) = status.upgrade() {
                forms::set_feedback(
                    &status,
                    if valid { Tone::Warning } else { Tone::Error },
                    if valid {
                        "端口已更改，请重新扫描以选择此端口的模型。"
                    } else {
                        "请输入有效端口号（1–65535）。"
                    },
                );
            }
        });
    }

    // Scan local Ollama models
    {
        let port_entry = port_entry.downgrade();
        let status = status.downgrade();
        let gen_combo = gen_combo.downgrade();
        let emb_combo = emb_combo.downgrade();
        let cancel = cancel.clone();
        let revision = scan_revision.clone();
        let scanning = scanning.clone();
        scan_button.connect_clicked(move |button| {
            let Some(port_entry) = port_entry.upgrade() else {
                return;
            };
            let Some(port) = valid_port(&port_entry.text()) else {
                if let Some(status) = status.upgrade() {
                    forms::set_feedback(&status, Tone::Error, "请输入有效端口号（1–65535）。");
                }
                port_entry.grab_focus();
                return;
            };
            if scanning.replace(true) {
                return;
            }
            let started_revision = revision.get();
            button.set_sensitive(false);
            if let Some(status) = status.upgrade() {
                forms::set_feedback(
                    &status,
                    Tone::Info,
                    &format!("正在连接 127.0.0.1:{port} 扫描本地模型…"),
                );
            }
            let btn = button.downgrade();
            let status = status.clone();
            let gen_combo = gen_combo.clone();
            let emb_combo = emb_combo.clone();
            let worker_cancel = cancel.clone();
            let revision = revision.clone();
            let scanning = scanning.clone();
            let port_entry = port_entry.downgrade();
            let completion_cancel = cancel.clone();
            glib::spawn_future_local(async move {
                let result =
                    gio::spawn_blocking(move || discover_local_models(port, &worker_cancel)).await;
                scanning.set(false);
                if completion_cancel.check().is_err() {
                    return;
                }
                if let Some(btn) = btn.upgrade() {
                    btn.set_sensitive(
                        port_entry
                            .upgrade()
                            .is_some_and(|entry| valid_port(&entry.text()).is_some()),
                    );
                }
                if !scan_is_current(started_revision, revision.get()) {
                    return;
                }
                let (Some(status), Some(gen_combo), Some(emb_combo)) =
                    (status.upgrade(), gen_combo.upgrade(), emb_combo.upgrade())
                else {
                    return;
                };
                match result {
                    Ok(Ok(models)) => {
                        let count = models.len();
                        let prev_gen = gen_combo.active_id().map(|s| s.to_string());
                        let prev_emb = emb_combo.active_id().map(|s| s.to_string());
                        reset_models(&gen_combo, false);
                        reset_models(&emb_combo, true);
                        for info in &models {
                            let id = format!("{}\n{}", info.model, info.digest);
                            let label =
                                format!("{} · {}", info.model, format_size(info.size_bytes));
                            gen_combo.append(Some(&id), &label);
                            emb_combo.append(Some(&id), &label);
                        }
                        if let Some(id) = prev_gen.as_deref() {
                            gen_combo.set_active_id(Some(id));
                        }
                        if let Some(id) = prev_emb.as_deref() {
                            emb_combo.set_active_id(Some(id));
                        }
                        forms::set_feedback(
                            &status,
                            Tone::Info,
                            &format!("已发现 {count} 个本机 Ollama 模型（已核验禁用云端处理）。"),
                        );
                    }
                    Ok(Err(error)) => {
                        forms::set_feedback(
                            &status,
                            Tone::Error,
                            &format!("未能连接到本地 Ollama：{error}"),
                        );
                    }
                    Err(_) => {
                        forms::set_feedback(&status, Tone::Error, "扫描本地模型失败。");
                    }
                }
            });
        });
    }

    {
        let weak_dialog = dialog.downgrade();
        cancel_btn.connect_clicked(move |_| {
            if let Some(dialog) = weak_dialog.upgrade() {
                dialog.close();
            }
        });
    }
    {
        let port_entry = port_entry.downgrade();
        let gen_combo = gen_combo.downgrade();
        let emb_combo = emb_combo.downgrade();
        let strict_btn = strict_btn.downgrade();
        let provider_ollama_reset = provider_ollama.downgrade();
        let flexible_reset = flexible_check.downgrade();
        let openai_url_reset = openai_url.downgrade();
        let openai_model_reset = openai_model.downgrade();
        let openai_key_reset = openai_key.downgrade();
        let status = status.downgrade();
        let revision = scan_revision.clone();
        reset.connect_clicked(move |_| {
            revision.set(revision.get().wrapping_add(1));
            if let Some(port) = port_entry.upgrade() {
                port.set_text(&DEFAULT_PORT.to_string());
            }
            if let Some(combo) = gen_combo.upgrade() {
                combo.set_active_id(Some(""));
            }
            if let Some(combo) = emb_combo.upgrade() {
                combo.set_active_id(Some(""));
            }
            if let Some(btn) = strict_btn.upgrade() {
                btn.set_active(true);
            }
            if let Some(btn) = provider_ollama_reset.upgrade() {
                btn.set_active(true);
            }
            if let Some(chk) = flexible_reset.upgrade() {
                chk.set_active(false);
            }
            if let Some(e) = openai_url_reset.upgrade() {
                e.set_text("");
            }
            if let Some(e) = openai_model_reset.upgrade() {
                e.set_text("");
            }
            if let Some(e) = openai_key_reset.upgrade() {
                e.set_text("");
            }
            if let Some(status) = status.upgrade() {
                forms::set_feedback(
                    &status,
                    Tone::Info,
                    "已恢复为默认设置（点击「保存设置」生效）。",
                );
            }
        });
    }
    // Scan OpenAI-compatible /v1/models
    {
        let url_entry = openai_url.downgrade();
        let key_entry = openai_key.downgrade();
        let model_entry = openai_model.downgrade();
        let status = status.downgrade();
        let cancel = cancel.clone();
        openai_scan.connect_clicked(move |button| {
            let (Some(url_entry), Some(key_entry), Some(status)) =
                (url_entry.upgrade(), key_entry.upgrade(), status.upgrade())
            else {
                return;
            };
            let url = url_entry.text().to_string();
            let key = key_entry.text().to_string();
            button.set_sensitive(false);
            forms::set_feedback(&status, Tone::Info, "正在查询兼容端点 /models…");
            let btn = button.downgrade();
            let model_entry = model_entry.clone();
            let status_weak = status.downgrade();
            let worker_cancel = cancel.clone();
            let done_cancel = cancel.clone();
            glib::spawn_future_local(async move {
                let res = gio::spawn_blocking(move || {
                    discover_openai_models(
                        &url,
                        (!key.trim().is_empty()).then_some(key.as_str()),
                        &worker_cancel,
                    )
                })
                .await;
                if done_cancel.check().is_err() {
                    return;
                }
                if let Some(btn) = btn.upgrade() {
                    btn.set_sensitive(true);
                }
                let Some(status) = status_weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(Ok(models)) => {
                        if let Some(first) = models.first()
                            && let Some(entry) = model_entry.upgrade()
                            && entry.text().trim().is_empty()
                        {
                            entry.set_text(first);
                        }
                        let preview = models
                            .iter()
                            .take(4)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("、");
                        forms::set_feedback(
                            &status,
                            Tone::Info,
                            &format!("发现 {} 个可用模型：{}", models.len(), preview),
                        );
                    }
                    Ok(Err(err)) => forms::set_feedback(
                        &status,
                        Tone::Error,
                        &format!("查询兼容端点失败：{err}"),
                    ),
                    Err(_) => forms::set_feedback(&status, Tone::Error, "查询兼容端点异常中断。"),
                }
            });
        });
    }
    {
        let weak_dialog = dialog.downgrade();
        let port_entry = port_entry.downgrade();
        let gen_combo = gen_combo.downgrade();
        let emb_combo = emb_combo.downgrade();
        let synth_btn = synth_btn.downgrade();
        let provider_openai_save = provider_openai.downgrade();
        let flexible_save = flexible_check.downgrade();
        let openai_url_save = openai_url.downgrade();
        let openai_model_save = openai_model.downgrade();
        let openai_key_save = openai_key.downgrade();
        let status = status.downgrade();
        save_btn.connect_clicked(move |_| {
            let (Some(port_entry), Some(gen_combo), Some(emb_combo), Some(synth_btn), Some(status)) = (
                port_entry.upgrade(),
                gen_combo.upgrade(),
                emb_combo.upgrade(),
                synth_btn.upgrade(),
                status.upgrade(),
            ) else {
                return;
            };
            let Some(port) = valid_port(&port_entry.text()) else {
                forms::set_feedback(&status, Tone::Error, "请输入有效端口号（1–65535）。");
                port_entry.grab_focus();
                return;
            };
            let provider = if provider_openai_save
                .upgrade()
                .is_some_and(|b| b.is_active())
            {
                AiProviderKind::OpenAiCompat
            } else {
                AiProviderKind::Ollama
            };
            let flexible_ollama_digest = flexible_save
                .upgrade()
                .is_some_and(|c| c.is_active());
            let openai_base_url = openai_url_save
                .upgrade()
                .map(|e| e.text().trim().to_owned())
                .filter(|s| !s.is_empty());
            let openai_model = openai_model_save
                .upgrade()
                .map(|e| e.text().trim().to_owned())
                .filter(|s| !s.is_empty());
            let openai_api_key = openai_key_save
                .upgrade()
                .map(|e| e.text().trim().to_owned())
                .filter(|s| !s.is_empty());
            if provider == AiProviderKind::OpenAiCompat {
                let valid = openai_base_url
                    .as_deref()
                    .and_then(|u| {
                        openai_model
                            .as_deref()
                            .and_then(|m| OpenAiCompatGenerator::new(u, m, openai_api_key.as_deref()))
                    })
                    .is_some();
                if !valid {
                    forms::set_feedback(
                        &status,
                        Tone::Error,
                        "请填写有效的 http(s):// Base URL 和模型名称。",
                    );
                    return;
                }
            }
            let (generation_model, generation_digest) =
                split_model_id(gen_combo.active_id().as_deref());
            let (embedding_model, embedding_digest) =
                split_model_id(emb_combo.active_id().as_deref());
            let next = KnowledgeAiConfig {
                port,
                provider,
                flexible_ollama_digest,
                generation_model,
                generation_digest,
                embedding_model,
                embedding_digest,
                embedding_dimensions: DEFAULT_EMBED_DIMS,
                default_synthesis: synth_btn.is_active(),
                openai_base_url,
                openai_model,
                openai_api_key,
            };
            match save(&next) {
                Ok(()) => {
                    if let Some(dialog) = weak_dialog.upgrade() {
                        dialog.close();
                    }
                }
                Err(message) => forms::set_feedback(&status, Tone::Error, &message),
            }
        });
    }

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Bubble);
    let weak_dialog = dialog.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(dialog) = weak_dialog.upgrade() {
                dialog.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);
    dialog.present();
    port_entry.grab_focus();
}

fn valid_port(text: &str) -> Option<u16> {
    let value = text.trim();
    if value.len() > 5 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u16>().ok().filter(|&port| port != 0)
}

fn scan_is_current(started: u64, current: u64) -> bool {
    started == current
}

fn reset_models(combo: &gtk::ComboBoxText, embedding: bool) {
    combo.remove_all();
    if embedding {
        combo.append(Some(""), &format!("默认推荐：{OLLAMA_MODEL}（256 维）"));
    } else {
        combo.append(Some(""), "未启用（仅使用确定性规则与证据核对）");
    }
    combo.set_active_id(Some(""));
}

fn split_model_id(id: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(id) = id.filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    match id.split_once('\n') {
        Some((model, digest)) if !model.is_empty() && digest.len() == 64 => {
            (Some(model.to_owned()), Some(digest.to_owned()))
        }
        _ => (None, None),
    }
}

fn format_size(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.0} MB", bytes as f64 / MIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod native_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_validation_and_scan_revisions_reject_stale_results() {
        assert_eq!(valid_port(" 11434 "), Some(11434));
        assert_eq!(valid_port("65535"), Some(65535));
        for invalid in ["", "0", "65536", "114340", "-1", "+42", "local", "11.4"] {
            assert_eq!(valid_port(invalid), None);
        }
        assert!(scan_is_current(4, 4));
        assert!(!scan_is_current(4, 5));
        assert!(!scan_is_current(4, 6)); // Changing away and back still invalidates.
    }

    #[test]
    fn ai_config_persists_atomically_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "jwm-kb-ai-cfg-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let path = dir.join("knowledge-ai.json");
        let cfg = KnowledgeAiConfig {
            port: 11435,
            provider: AiProviderKind::Ollama,
            flexible_ollama_digest: true,
            generation_model: Some("qwen3:8b".into()),
            generation_digest: Some("a".repeat(64)),
            embedding_model: Some(OLLAMA_MODEL.into()),
            embedding_digest: Some(jwm_knowledge::semantic_index::OLLAMA_MODEL_DIGEST.into()),
            embedding_dimensions: 256,
            default_synthesis: true,
            openai_base_url: Some("http://127.0.0.1:8080/v1".into()),
            openai_model: Some("qwen2.5:14b".into()),
            openai_api_key: None,
        };
        save_to(&path, &cfg).unwrap();
        assert_eq!(load_from(&path), cfg);
        let _ = fs::remove_dir_all(&dir);
    }
}
