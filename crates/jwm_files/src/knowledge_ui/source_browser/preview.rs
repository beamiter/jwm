//! Read-only previews of authorized source files before collection.

mod canvas;
pub(in crate::knowledge_ui) mod image_tools;
mod media;
pub(in crate::knowledge_ui) mod reports;
pub(in crate::knowledge_ui) mod web;

use super::catalog::{FileCategory, SourceFile};
use crate::knowledge_ui::content_passage;
use gtk4::{self as gtk, prelude::*};
use jwm_file_core::{
    Cancellation, ImagePreview, PreviewFormat, PreviewSize, PreviewSource, decode_preview_image,
    open_indexed_preview, validate_indexed_regular,
};
use jwm_knowledge::{
    local_source,
    store::{Root, SpaceId, Store},
};
use std::{
    cell::RefCell,
    fs::File,
    path::{Path, PathBuf},
};

pub(in crate::knowledge_ui) struct Pane {
    page: gtk::Box,
    title: gtk::Label,
    detail: gtk::Label,
    stack: gtk::Stack,
    text: gtk::TextView,
    image: std::rc::Rc<image_tools::Pane>,
    media: std::rc::Rc<media::Pane>,
    media_path: RefCell<Option<PathBuf>>,
    document: std::rc::Rc<reports::Pane>,
    web: std::rc::Rc<web::Pane>,
}

pub(in crate::knowledge_ui) struct Loaded {
    title: String,
    detail: String,
    body: Body,
    interactive: Option<web::Source>,
}

impl Loaded {
    pub(super) fn comparison_text(&self) -> Option<&str> {
        match &self.body {
            Body::Text { original, .. } => Some(original),
            _ => None,
        }
    }

    pub(super) fn comparison_image(&self) -> Option<&ImagePreview> {
        match &self.body {
            Body::Image(image) => Some(image),
            _ => None,
        }
    }
}

enum Body {
    Text {
        text: String,
        original: String,
        format: reports::Format,
        passage: Option<content_passage::Preview>,
    },
    Image(ImagePreview),
    Media {
        input: File,
        path: PathBuf,
        video: bool,
        space: SpaceId,
        file: Box<SourceFile>,
        version: jwm_file_core::PreviewVersion,
    },
}

impl Pane {
    pub(in crate::knowledge_ui) fn new() -> Self {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
        page.set_widget_name("jwm-knowledge-source-preview");
        let title = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .build();
        title.set_widget_name("jwm-knowledge-source-preview-title");
        title.add_css_class("jwm-knowledge-row-title");
        page.append(&title);
        let detail = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .build();
        detail.set_widget_name("jwm-knowledge-source-preview-detail");
        detail.add_css_class("dim-label");
        page.append(&detail);
        let text = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(12)
            .right_margin(12)
            .top_margin(12)
            .bottom_margin(12)
            .build();
        text.set_widget_name("jwm-knowledge-source-preview-text");
        let image = image_tools::Pane::new();
        let stack = gtk::Stack::builder()
            .vexpand(true)
            .hexpand(true)
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        let document = std::rc::Rc::new(reports::Pane::new(&text));
        stack.add_named(document.widget(), Some("text"));
        stack.add_named(image.widget(), Some("image"));
        let media = media::Pane::new();
        stack.add_named(media.widget(), Some("media"));
        let web = web::Pane::new(&stack);
        let original = std::rc::Rc::downgrade(&document);
        web.connect_document_saved(move |text, format| {
            if let Some(document) = original.upgrade() {
                document.show(text, text, format);
            }
        });
        page.append(web.button());
        stack.add_named(web.widget(), Some("interactive"));
        page.append(&stack);
        let pane = Self {
            page,
            title,
            detail,
            stack,
            text,
            image,
            media,
            media_path: RefCell::default(),
            document,
            web,
        };
        pane.clear();
        pane
    }

    pub(in crate::knowledge_ui) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn begin_live_edit(&self) {
        self.web.begin_live_edit();
    }

    pub(in crate::knowledge_ui) fn connect_source_saved(
        &self,
        saved: impl Fn(SpaceId, PathBuf, jwm_file_core::FileIdentity) + 'static,
    ) {
        self.web.connect_source_saved(saved);
    }

    pub(in crate::knowledge_ui) fn clear(&self) {
        self.web.set_source(None);
        self.clear_media();
        self.title.set_text("来源预览");
        self.detail.set_text("");
        self.show_text("选择一个文件以预览内容。", false);
        self.image.clear();
    }

    pub(in crate::knowledge_ui) fn show_loading(&self, path: &Path) {
        self.web.set_source(None);
        self.clear_media();
        self.title
            .set_text(&jwm_file_core::display_native_name(path.as_os_str()));
        self.detail.set_text("正在读取预览…");
        self.show_text("", false);
        self.image.clear();
    }

    pub(in crate::knowledge_ui) fn show_error(&self, error: &str) {
        self.image.clear();
        self.web.set_source(None);
        self.clear_media();
        self.detail.set_text("暂时无法预览此文件");
        self.show_text(error, false);
    }

    pub(in crate::knowledge_ui) fn show(&self, loaded: Loaded) {
        self.image.clear();
        self.web.set_source(loaded.interactive);
        self.title.set_text(&loaded.title);
        self.detail.set_text(&loaded.detail);
        match loaded.body {
            Body::Text {
                text,
                original,
                format,
                passage,
            } => {
                self.document.show(&text, &original, format);
                self.stack.set_visible_child_name("text");
                if let Some(passage) = passage {
                    self.document.reveal_passage(passage);
                }
            }
            Body::Image(raster) => {
                self.text.buffer().set_text("");
                self.image.show(raster);
                self.stack.set_visible_child_name("image");
            }
            Body::Media {
                input,
                path,
                video,
                space,
                file,
                version,
            } => {
                self.media_path.replace(Some(path));
                self.stack.set_visible_child_name("media");
                self.media.show(input, video, space, *file, version);
            }
        }
    }

    pub(super) fn media_path(&self) -> Option<PathBuf> {
        self.media_path.borrow().clone()
    }

    pub(in crate::knowledge_ui) fn media_stream(&self) -> Option<gtk::MediaStream> {
        self.media.stream()
    }

    pub(super) fn pause_media(&self) {
        self.media.pause();
    }

    pub(in crate::knowledge_ui) fn text_scroll(&self) -> Option<gtk::Adjustment> {
        Some(
            self.text
                .ancestor(gtk::ScrolledWindow::static_type())?
                .downcast::<gtk::ScrolledWindow>()
                .ok()?
                .vadjustment(),
        )
    }

    pub(super) fn clear_media(&self) {
        if self.media_path.take().is_some() {
            self.media.clear();
        }
    }

    fn show_text(&self, content: &str, monospace: bool) {
        self.document.clear();
        self.text.set_monospace(monospace);
        self.text.set_wrap_mode(if monospace {
            gtk::WrapMode::None
        } else {
            gtk::WrapMode::WordChar
        });
        self.text.buffer().set_text(content);
        self.stack.set_visible_child_name("text");
        let mut start = self.text.buffer().start_iter();
        self.text.scroll_to_iter(&mut start, 0.0, false, 0.0, 0.0);
    }
}

/// Run on a worker. Reading a preview never writes Knowledge membership or versions.
pub(in crate::knowledge_ui) fn load(
    space: SpaceId,
    file: &SourceFile,
    cancel: &Cancellation,
) -> Result<Loaded, String> {
    load_with_passage(space, file, None, cancel)
}

pub(in crate::knowledge_ui) fn load_with_passage(
    space: SpaceId,
    file: &SourceFile,
    passage: Option<&content_passage::Match>,
    cancel: &Cancellation,
) -> Result<Loaded, String> {
    let store = Store::from_environment().map_err(message)?;
    let root = authorized_root(&store, space, file, cancel)?;
    let source = open_indexed_preview(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        cancel,
    )
    .map_err(message)?;
    let bytes = source.version().byte_len();
    let (body, coverage) = load_body(space, &source, file, passage, cancel)?;
    source.verify(cancel).map_err(message)?;
    validate_indexed_regular(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        cancel,
    )
    .map_err(message)?;
    if authorized_root(&store, space, file, cancel)? != root {
        return Err("来源授权已改变，请刷新来源文件。".into());
    }
    Ok(Loaded {
        title: jwm_file_core::display_native_name(
            file.relative
                .file_name()
                .unwrap_or(file.relative.as_os_str()),
        ),
        detail: format!(
            "{} · {} · {coverage}",
            jwm_file_core::display_native_name(file.relative.as_os_str()),
            byte_label(bytes)
        ),
        body,
        interactive: web::Source::from_file(space, file),
    })
}

fn authorized_root(
    store: &Store,
    space: SpaceId,
    file: &SourceFile,
    cancel: &Cancellation,
) -> Result<Root, String> {
    cancel.check().map_err(message)?;
    let root = store
        .roots(space)
        .map_err(message)?
        .into_iter()
        .find(|root| root.path == file.root)
        .ok_or_else(|| "此目录已从知识空间移除。".to_owned())?;
    let current = local_source::root_identity(&root.path).map_err(message)?;
    if root.identity != current.key_bytes()
        || current.device != file.root_identity.device
        || current.inode != file.root_identity.inode
    {
        return Err("来源目录已改变，请刷新来源文件。".into());
    }
    Ok(root)
}

pub(super) fn verify_original(space: SpaceId, file: &SourceFile) -> Result<(), String> {
    let cancel = Cancellation::default();
    let store = Store::from_environment().map_err(message)?;
    authorized_root(&store, space, file, &cancel)?;
    validate_indexed_regular(
        &file.root,
        file.root_identity,
        &file.relative,
        file.parent_identity,
        file.identity,
        &cancel,
    )
    .map_err(message)
}

fn load_body(
    space: SpaceId,
    source: &PreviewSource,
    file: &SourceFile,
    passage: Option<&content_passage::Match>,
    cancel: &Cancellation,
) -> Result<(Body, String), String> {
    let coverage = match file.category {
        FileCategory::Audio => Some("音频预览"),
        FileCategory::Video => Some("视频预览"),
        _ => None,
    };
    if let Some(coverage) = coverage {
        let input = source.clone_input().map_err(message)?;
        return Ok((
            Body::Media {
                input,
                path: file.full.clone(),
                video: file.category == FileCategory::Video,
                space,
                file: Box::new(file.clone()),
                version: source.version(),
            },
            coverage.into(),
        ));
    }
    let relative = &file.relative;
    let extension = relative
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let image_format = match extension.as_str() {
        "png" => Some(PreviewFormat::Png),
        "jpg" | "jpeg" => Some(PreviewFormat::Jpeg),
        _ => None,
    };
    if let Some(format) = image_format {
        let image_source = source.clone_input().map_err(message)?;
        let bytes = read_image(image_source, cancel)?;
        let raster =
            decode_preview_image(&bytes, format, PreviewSize::Original, cancel).map_err(message)?;
        let coverage = format!("图片 {} × {}", raster.source_width, raster.source_height);
        return Ok((Body::Image(raster.image), coverage));
    }
    if extension == "pdf" {
        let document = jwm_pdf::PdfDocument::open(source.clone_input().map_err(message)?, &|| {
            cancel.check().is_err()
        })
        .map_err(message)?;
        let page = document
            .render_page(1, 1200, &|| cancel.check().is_err())
            .map_err(message)?;
        document.verify().map_err(message)?;
        let raster = decode_preview_image(
            &page.png,
            PreviewFormat::Png,
            PreviewSize::Fit {
                width: 1200,
                height: 1200,
            },
            cancel,
        )
        .map_err(message)?;
        return Ok((
            Body::Image(raster.image),
            format!("第 1 页 / 共 {} 页", document.page_count()),
        ));
    }
    let mut input = source.clone_input().map_err(message)?;
    use std::io::Read;
    let limit = if passage.is_some() {
        content_passage::MAX_BYTES
    } else {
        jwm_file_core::TEXT_PREVIEW_LIMIT
    };
    let mut bytes = Vec::with_capacity(jwm_file_core::TEXT_PREVIEW_LIMIT + 1);
    let mut chunk = [0; 8192];
    while bytes.len() <= limit {
        cancel.check().map_err(message)?;
        let remaining = (limit + 1 - bytes.len()).min(chunk.len());
        let count = input.read(&mut chunk[..remaining]).map_err(message)?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    let passage = passage.map(|hit| hit.preview(&bytes));
    let preview = jwm_file_core::decode_preview_text(bytes).map_err(message)?;
    let coverage = if preview.truncated {
        "预览前 128 KiB"
    } else {
        "全文预览"
    }
    .to_owned();
    let original = preview.text.clone();
    let text = match extension.as_str() {
        "csv" => crate::preview_ui::format_delimited_table(&preview.text, ',')
            .map(table_without_source_hint)
            .unwrap_or(preview.text),
        "tsv" => crate::preview_ui::format_delimited_table(&preview.text, '\t')
            .map(table_without_source_hint)
            .unwrap_or(preview.text),
        "json" if !preview.truncated => serde_json::from_str::<serde_json::Value>(&preview.text)
            .ok()
            .and_then(|value| serde_json::to_string_pretty(&value).ok())
            .unwrap_or(preview.text),
        _ => preview.text,
    };
    let format = match extension.as_str() {
        "md" | "markdown" => reports::Format::Markdown,
        "html" | "htm" => reports::Format::Html,
        "txt" => reports::Format::Plain,
        _ => reports::Format::Code,
    };
    let coverage = match extension.as_str() {
        "html" | "htm" => format!("HTML 正文预览 · {coverage}"),
        "tsx" | "jsx" => format!("组件源码预览 · {coverage}"),
        _ => coverage,
    };
    Ok((
        Body::Text {
            text,
            original,
            format,
            passage,
        },
        coverage,
    ))
}

fn table_without_source_hint(table: String) -> String {
    const HINT: &str = "，点击「查看源码」查看完整文本）\n";
    match table.strip_suffix(HINT) {
        Some(prefix) => format!("{prefix}）\n"),
        None => table,
    }
}

fn read_image(mut input: std::fs::File, cancel: &Cancellation) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let limit = jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT;
    if input.metadata().map_err(message)?.len() > limit as u64 {
        return Err("图片超过预览大小上限。".into());
    }
    cancel.check().map_err(message)?;
    let mut bytes = Vec::new();
    (&mut input)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(message)?;
    cancel.check().map_err(message)?;
    if bytes.len() > limit {
        return Err("图片超过预览大小上限。".into());
    }
    Ok(bytes)
}

fn byte_label(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl Pane {
    pub(in crate::knowledge_ui) fn comparison_web(&self) -> std::rc::Rc<web::Pane> {
        self.web.clone()
    }
}

impl Pane {
    pub(in crate::knowledge_ui) fn comparison_text(&self) -> Option<String> {
        if self
            .stack
            .visible_child_name()
            .as_deref()
            .is_some_and(|name| name == "text" || name == "interactive")
        {
            self.document.comparison_text()
        } else {
            None
        }
    }
}

impl Pane {
    pub(in crate::knowledge_ui) fn comparison_texture(&self) -> Option<gtk::gdk::Texture> {
        (self.stack.visible_child_name().as_deref() == Some("image"))
            .then(|| self.image.comparison_texture())
            .flatten()
    }
}

impl Pane {
    pub(in crate::knowledge_ui) fn connect_media_replaced(&self, changed: impl Fn() + 'static) {
        self.media.connect_replaced(changed);
    }
}
