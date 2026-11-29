use super::{Browser, Shared, row_model::FileRowModel, tabs::TabId};
use futures_channel::oneshot;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileEntry, FileIdentity, FileKind, ImagePreview, PreviewError,
    TextPreview,
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
    thread,
};

#[derive(Clone)]
struct Target {
    parent: Arc<DirectoryHandle>,
    path: PathBuf,
    name: OsString,
    identity: FileIdentity,
}

struct PreviewCursor {
    tab: TabId,
    position: usize,
    target: Target,
}

impl PreviewCursor {
    fn at(browser: &Browser, position: usize) -> Option<Self> {
        let entry = browser.entries.get(position)?;
        if entry.kind != FileKind::Regular {
            return None;
        }
        Some(Self {
            tab: browser.tabs.active_id(),
            position,
            target: Target {
                parent: browser.parent.as_ref()?.clone(),
                path: browser.path().clone(),
                name: entry.name.clone(),
                identity: entry.identity?,
            },
        })
    }

    fn step(&self, browser: &Browser, forward: bool) -> Option<Self> {
        if browser.tabs.active_id() != self.tab
            || browser.path() != &self.target.path
            || browser.parent.as_ref()?.identity() != self.target.parent.identity()
        {
            return None;
        }
        let current = |entry: &FileEntry| {
            entry.kind == FileKind::Regular
                && entry.name == self.target.name
                && entry.identity == Some(self.target.identity)
        };
        let position = if browser.entries.get(self.position).is_some_and(current) {
            self.position
        } else {
            browser.entries.iter().position(current)?
        };
        let valid = |entry: &FileEntry| entry.kind == FileKind::Regular && entry.identity.is_some();
        let next = if forward {
            position + 1 + browser.entries[position + 1..].iter().position(valid)?
        } else {
            browser.entries[..position].iter().rposition(valid)?
        };
        Self::at(browser, next)
    }
}

fn committed(selection: &gtk::SingleSelection, browser: &Browser) -> bool {
    browser.pending.is_none()
        && selection
            .model()
            .and_downcast::<FileRowModel>()
            .is_some_and(|model| model.represents(&browser.entries))
}

struct Request {
    id: u64,
    target: Target,
}

enum PreviewPayload {
    Text(PreviewBody),
    Image(ImagePreview, &'static str),
}

struct PreviewBody {
    source: TextPreview,
    rendered: Option<String>,
    markdown: bool,
}

impl PreviewBody {
    fn from_text(source: TextPreview, name: &Path) -> Self {
        let markdown = name.extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
        });
        let rendered = markdown
            .then(|| jwm_markdown::pango_markup(&source.text, jwm_file_core::TEXT_PREVIEW_LIMIT))
            .flatten()
            .filter(|markup| gtk::pango::parse_markup(markup, '\0').is_ok());
        Self {
            source,
            rendered,
            markdown,
        }
    }

    fn label(&self, raw: bool) -> &'static str {
        match (
            self.markdown,
            self.rendered.is_some(),
            raw,
            self.source.truncated,
        ) {
            (_, _, _, true) => "大文件，仅显示开头（最多 128 KiB）。",
            (true, true, false, false) => "Markdown 预览",
            (true, true, true, false) => "Markdown 源码",
            (true, false, _, false) => "无法渲染 Markdown，显示源码。",
            (false, _, _, false) => "纯文本预览",
        }
    }
}

#[derive(Default)]
struct Generation {
    latest: Cell<u64>,
    requested: Cell<Option<u64>>,
}

impl Generation {
    fn next(&self) -> u64 {
        let next = self
            .latest
            .get()
            .checked_add(1)
            .expect("preview generation exhausted");
        self.latest.set(next);
        self.requested.set(Some(next));
        next
    }

    fn accepts(&self, id: u64) -> bool {
        self.requested.get() == Some(id)
    }

    fn clear(&self) {
        self.requested.set(None);
    }
}

#[derive(Clone)]
struct View {
    window: glib::WeakRef<gtk::Window>,
    heading: glib::WeakRef<gtk::Label>,
    previous: glib::WeakRef<gtk::Button>,
    next: glib::WeakRef<gtk::Button>,
    notice: glib::WeakRef<gtk::Label>,
    text: glib::WeakRef<gtk::TextView>,
    text_scroll: glib::WeakRef<gtk::ScrolledWindow>,
    image: ImageView,
    source_toggle: glib::WeakRef<gtk::ToggleButton>,
    body: Rc<RefCell<Option<PreviewBody>>>,
}

#[derive(Clone)]
struct ImageView {
    stack: glib::WeakRef<gtk::Stack>,
    fit: glib::WeakRef<gtk::Picture>,
    original: glib::WeakRef<gtk::Picture>,
    scroll: glib::WeakRef<gtk::ScrolledWindow>,
    size_button: glib::WeakRef<gtk::ToggleButton>,
}

impl ImageView {
    fn clear(&self) {
        if let Some(button) = self.size_button.upgrade() {
            button.set_visible(false);
            button.set_active(false);
        }
        if let Some(stack) = self.stack.upgrade() {
            stack.set_visible(false);
            stack.set_visible_child_name("fit");
        }
        if let Some(scroll) = self.scroll.upgrade() {
            for axis in [scroll.hadjustment(), scroll.vadjustment()] {
                axis.set_value(axis.lower());
            }
        }
        if let Some(original) = self.original.upgrade() {
            original.set_size_request(-1, -1);
        }
        for picture in [&self.fit, &self.original]
            .into_iter()
            .filter_map(glib::WeakRef::upgrade)
        {
            picture.set_paintable(None::<&gtk::gdk::Paintable>);
            picture.set_alternative_text(None);
        }
    }

    fn show(&self, texture: &gtk::gdk::MemoryTexture, description: &str) {
        if let Some(original) = self.original.upgrade() {
            // Set the viewport minimum from decoded dimensions, not the fit request.
            original.set_size_request(texture.width(), texture.height());
        }
        for picture in [&self.fit, &self.original]
            .into_iter()
            .filter_map(glib::WeakRef::upgrade)
        {
            picture.set_paintable(Some(texture));
            picture.set_alternative_text(Some(description));
        }
        if let Some(stack) = self.stack.upgrade() {
            stack.set_visible(true);
        }
        if let Some(button) = self.size_button.upgrade() {
            button.set_visible(true);
        }
    }
}

impl View {
    fn paint_body(&self, show_source: bool) {
        let body = self.body.borrow();
        let (Some(body), Some(notice), Some(text)) =
            (body.as_ref(), self.notice.upgrade(), self.text.upgrade())
        else {
            return;
        };
        let markup = body.rendered.as_deref().filter(|_| !show_source);
        let buffer = text.buffer();
        text.set_monospace(markup.is_none());
        notice.set_text(body.label(show_source));
        if let Some(markup) = markup {
            buffer.set_text("");
            buffer.insert_markup(&mut buffer.start_iter(), markup);
        } else {
            buffer.set_text(&body.source.text);
        }
    }
}

#[derive(Default)]
struct PreviewState {
    generation: Generation,
    browser: Weak<RefCell<Browser>>,
    owner: glib::WeakRef<gtk::ApplicationWindow>,
    selection: glib::WeakRef<gtk::SingleSelection>,
    primary_views: glib::WeakRef<gtk::Stack>,
    cursor: RefCell<Option<PreviewCursor>>,
    current: RefCell<Option<View>>,
    running: RefCell<Option<Cancellation>>,
    pending: RefCell<Option<Request>>,
}

impl PreviewState {
    fn cancel_window(&self, window: &gtk::Window) {
        let same = self
            .current
            .borrow()
            .as_ref()
            .and_then(|view| view.window.upgrade())
            .as_ref()
            == Some(window);
        if same {
            self.reset();
        }
    }

    fn reset(&self) {
        self.current.take();
        self.cursor.take();
        self.generation.clear();
        self.pending.take();
        if let Some(cancel) = self.running.borrow().as_ref() {
            cancel.cancel();
        }
    }

    fn step(self: &Rc<Self>, forward: bool) -> Option<()> {
        let (state, parent, selection) = (
            self.browser.upgrade()?,
            self.owner.upgrade()?,
            self.selection.upgrade()?,
        );
        let cursor = {
            let browser = state.borrow();
            if !committed(&selection, &browser) {
                return None;
            }
            self.cursor.borrow().as_ref()?.step(&browser, forward)?
        };
        let row = u32::try_from(cursor.position).ok()?;
        selection.set_selected(row);
        if selection.selected() == row && committed(&selection, &state.borrow()) {
            self.scroll_primary_to(&selection, row);
        }
        self.show(&parent, cursor);
        Some(())
    }

    fn scroll_primary_to(&self, selection: &gtk::SingleSelection, row: u32) {
        let Some(view) = self
            .primary_views
            .upgrade()
            .and_then(|stack| stack.visible_child().and_downcast::<gtk::ScrolledWindow>())
            .and_then(|scroll| scroll.child())
            .filter(|view| view.is_mapped())
        else {
            return;
        };
        let model = view
            .downcast_ref::<gtk::ListView>()
            .and_then(gtk::ListView::model)
            .or_else(|| {
                view.downcast_ref::<gtk::GridView>()
                    .and_then(gtk::GridView::model)
            });
        if model.as_ref() == Some(selection.upcast_ref::<gtk::SelectionModel>()) {
            // Do not move GTK focus to a row behind the still-open popup.
            let _ = view.activate_action("list.scroll-to-item", Some(&row.to_variant()));
        }
    }

    fn show(self: &Rc<Self>, parent: &gtk::ApplicationWindow, cursor: PreviewCursor) {
        let target = cursor.target.clone();
        let neighbors = self.browser.upgrade().map(|state| {
            let browser = state.borrow();
            (
                cursor.step(&browser, false).is_some(),
                cursor.step(&browser, true).is_some(),
            )
        });
        self.cursor.replace(Some(cursor));
        let view = self.current.borrow().clone();
        let (view, window) = match view.and_then(|view| {
            let window = view.window.upgrade()?;
            window.is_visible().then_some((view, window))
        }) {
            Some(current) => current,
            None => self.build_view(parent),
        };
        let (has_previous, has_next) = neighbors.unwrap_or_default();
        if let Some(previous) = view.previous.upgrade() {
            previous.set_sensitive(has_previous);
        }
        if let Some(next) = view.next.upgrade() {
            next.set_sensitive(has_next);
        }
        let id = self.generation.next();
        if let Some(cancel) = self.running.borrow().as_ref() {
            cancel.cancel();
        }
        let source = target
            .path
            .join(&target.name)
            .to_string_lossy()
            .escape_debug()
            .to_string();
        if let Some(heading) = view.heading.upgrade() {
            heading.set_text(&source);
            heading.set_tooltip_text(Some(&format!(
                "{source}\nCtrl+Page Up / Ctrl+Page Down：上一个 / 下一个文件"
            )));
        }
        view.body.take();
        if let Some(toggle) = view.source_toggle.upgrade() {
            toggle.set_visible(false);
            toggle.set_active(false);
        }
        if let Some(notice) = view.notice.upgrade() {
            notice.set_text("正在读取预览…");
        }
        view.image.clear();
        if let Some(scroll) = view.text_scroll.upgrade() {
            scroll.set_visible(true);
        }
        if let Some(text) = view.text.upgrade() {
            text.buffer().set_text("");
        }
        self.pending.replace(Some(Request { id, target }));
        window.present();
        self.start_pending();
    }

    fn start_pending(self: &Rc<Self>) {
        if self.running.borrow().is_some() {
            return;
        }
        let Some(Request { id, target }) = self.pending.take() else {
            return;
        };
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let (send, receive) = oneshot::channel();
        if let Err(error) = thread::Builder::new()
            .name("jwm-files-preview".into())
            .spawn(move || {
                let path = Path::new(&target.name);
                let ext = path.extension();
                let result = if ext.is_some_and(|ext| ext.eq_ignore_ascii_case("png")) {
                    target
                        .parent
                        .read_png_preview(
                            &target.path,
                            &target.name,
                            target.identity,
                            &worker_cancel,
                        )
                        .map(|image| PreviewPayload::Image(image, "PNG"))
                } else if ext.is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")
                }) {
                    target
                        .parent
                        .read_jpeg_preview(
                            &target.path,
                            &target.name,
                            target.identity,
                            &worker_cancel,
                        )
                        .map(|image| PreviewPayload::Image(image, "JPEG"))
                } else {
                    target
                        .parent
                        .read_text_preview(
                            &target.path,
                            &target.name,
                            target.identity,
                            &worker_cancel,
                        )
                        .map(|source| PreviewPayload::Text(PreviewBody::from_text(source, path)))
                };
                let _ = send.send(result);
            })
        {
            self.finish(id, Err(PreviewError::Io(error)));
            return;
        }
        self.running.replace(Some(cancel));
        let state = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = receive.await.unwrap_or_else(|_| {
                Err(PreviewError::Io(std::io::Error::other(
                    "preview worker exited",
                )))
            });
            state.running.take();
            state.finish(id, result);
            state.start_pending();
        });
    }

    fn finish(&self, id: u64, result: Result<PreviewPayload, PreviewError>) {
        // Completion may belong to a closed window or to an earlier selection.
        // It can release the worker slot but must not touch the current view.
        if !self.generation.accepts(id) {
            return;
        }
        let Some(view) = self.current.borrow().clone() else {
            return;
        };
        let Some(notice) = view.notice.upgrade() else {
            return;
        };
        match result {
            Ok(PreviewPayload::Text(result)) => {
                if let Some(toggle) = view.source_toggle.upgrade() {
                    toggle.set_visible(result.rendered.is_some());
                }
                view.body.replace(Some(result));
                view.paint_body(false);
            }
            Ok(PreviewPayload::Image(image, format_name)) => {
                if let Some(scroll) = view.text_scroll.upgrade() {
                    let description =
                        format!("{format_name} 图片 · {} × {}", image.width, image.height);
                    let texture = gtk::gdk::MemoryTexture::new(
                        image.width as i32,
                        image.height as i32,
                        gtk::gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(image.rgba),
                        image.width as usize * 4,
                    );
                    notice.set_text(&description);
                    scroll.set_visible(false);
                    view.image.show(&texture, &description);
                }
            }
            Err(PreviewError::NotStaticPng) => notice.set_text("不是有效的静态 PNG，无法预览。"),
            Err(PreviewError::NotJpeg) => notice.set_text("不是受支持的 JPEG，无法预览。"),
            Err(PreviewError::ImageLimit) => notice.set_text("图片超过快速预览的大小限制。"),
            Err(PreviewError::NotText | PreviewError::NotRegular) => {
                notice.set_text("此文件不支持纯文本预览。");
            }
            Err(error) => notice.set_text(&format!("无法预览：{error}")),
        }
    }

    fn build_view(self: &Rc<Self>, parent: &gtk::ApplicationWindow) -> (View, gtk::Window) {
        let window = gtk::Window::builder()
            .title("JWM Files · Preview")
            .transient_for(parent)
            .destroy_with_parent(true)
            .default_width(680)
            .default_height(440)
            .build();
        window.set_application(parent.application().as_ref());
        let layout = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let heading = gtk::Label::new(None);
        heading.set_xalign(0.0);
        heading.set_selectable(true);
        heading.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        heading.set_margin_start(12);
        heading.set_margin_end(12);
        heading.set_margin_top(8);
        layout.append(&heading);
        let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        navigation.set_margin_start(12);
        navigation.set_margin_end(12);
        let previous = gtk::Button::with_label("上一个文件");
        previous.set_widget_name("jwm-files-preview-previous");
        previous.set_tooltip_text(Some("Ctrl+Page Up"));
        let next = gtk::Button::with_label("下一个文件");
        next.set_widget_name("jwm-files-preview-next");
        next.set_tooltip_text(Some("Ctrl+Page Down"));
        for (button, forward) in [(&previous, false), (&next, true)] {
            let preview = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(preview) = preview.upgrade() {
                    let _ = preview.step(forward);
                }
            });
            navigation.append(button);
        }
        layout.append(&navigation);
        let notice = gtk::Label::new(None);
        notice.set_xalign(0.0);
        notice.set_margin_start(12);
        notice.set_wrap(true);
        layout.append(&notice);
        let source_toggle = gtk::ToggleButton::with_label("查看源码");
        source_toggle.set_halign(gtk::Align::Start);
        source_toggle.set_margin_start(12);
        source_toggle.set_visible(false);
        layout.append(&source_toggle);
        let image_size = gtk::ToggleButton::with_label("原始尺寸（100%）");
        image_size.set_tooltip_text(Some("按图像原始大小显示（GTK 逻辑像素）"));
        image_size.set_halign(gtk::Align::Start);
        image_size.set_margin_start(12);
        image_size.set_visible(false);
        layout.append(&image_size);
        let text = gtk::TextView::builder()
            .monospace(true)
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(12)
            .right_margin(12)
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .child(&text)
            .build();
        layout.append(&scroll);
        let image_fit = gtk::Picture::builder()
            .can_shrink(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let image_original = gtk::Picture::builder()
            .can_shrink(false)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let image_scroll = gtk::ScrolledWindow::builder()
            .propagate_natural_width(false)
            .propagate_natural_height(false)
            .child(&image_original)
            .build();
        let image_stack = gtk::Stack::builder()
            .hexpand(true)
            .vexpand(true)
            .hhomogeneous(false)
            .vhomogeneous(false)
            .visible(false)
            .build();
        image_stack.add_named(&image_fit, Some("fit"));
        image_stack.add_named(&image_scroll, Some("original"));
        image_stack.set_visible_child_name("fit");
        image_size.connect_toggled({
            let stack = image_stack.downgrade();
            move |button| {
                if let Some(stack) = stack.upgrade() {
                    stack.set_visible_child_name(if button.is_active() {
                        "original"
                    } else {
                        "fit"
                    });
                }
            }
        });
        layout.append(&image_stack);
        window.set_child(Some(&layout));
        window.connect_destroy({
            let state = self.clone();
            move |window| state.cancel_window(window)
        });
        window.connect_close_request({
            let state = self.clone();
            move |window| {
                state.cancel_window(window);
                glib::Propagation::Proceed
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = window.downgrade();
        let choices = [
            source_toggle.upcast_ref::<gtk::Widget>().downgrade(),
            image_size.upcast_ref::<gtk::Widget>().downgrade(),
            previous.upcast_ref::<gtk::Widget>().downgrade(),
            next.upcast_ref::<gtk::Widget>().downgrade(),
        ];
        let preview = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if matches!(key, gtk::gdk::Key::Page_Up | gtk::gdk::Key::Page_Down)
                && modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::ALT_MASK
                        | gtk::gdk::ModifierType::SHIFT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK,
                )
            {
                if let Some(preview) = preview.upgrade() {
                    let _ = preview.step(key == gtk::gdk::Key::Page_Down);
                }
                return glib::Propagation::Stop;
            }
            let focused_control = choices
                .iter()
                .filter_map(glib::WeakRef::upgrade)
                .any(|button| button.is_mapped() && button.has_focus());
            // Let GTK activate the focused control instead of closing the preview.
            let dismiss =
                key == gtk::gdk::Key::Escape || (key == gtk::gdk::Key::space && !focused_control);
            if dismiss
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK,
                )
                && let Some(window) = weak.upgrade()
            {
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);
        let view = View {
            window: window.downgrade(),
            heading: heading.downgrade(),
            previous: previous.downgrade(),
            next: next.downgrade(),
            notice: notice.downgrade(),
            text: text.downgrade(),
            text_scroll: scroll.downgrade(),
            image: ImageView {
                stack: image_stack.downgrade(),
                fit: image_fit.downgrade(),
                original: image_original.downgrade(),
                scroll: image_scroll.downgrade(),
                size_button: image_size.downgrade(),
            },
            source_toggle: source_toggle.downgrade(),
            body: Rc::default(),
        };
        source_toggle.connect_toggled({
            let view = view.clone();
            move |button| view.paint_body(button.is_active())
        });
        self.current.replace(Some(view.clone()));
        (view, window)
    }
}

pub(super) fn install(
    parent: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::SingleSelection,
    primary_views: &gtk::Stack,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("quick-preview", None);
    let weak_parent = parent.downgrade();
    let (state, selection, status) = (state.clone(), selection.clone(), status.clone());
    let preview = Rc::new(PreviewState {
        browser: Rc::downgrade(&state),
        owner: parent.downgrade(),
        selection: selection.downgrade(),
        primary_views: primary_views.downgrade(),
        ..PreviewState::default()
    });
    parent.connect_destroy({
        let preview = preview.clone();
        move |_| preview.reset()
    });
    action.connect_activate(move |_, _| {
        let Some(parent) = weak_parent.upgrade() else {
            return;
        };
        let cursor = {
            let browser = state.borrow();
            if !committed(&selection, &browser) {
                return;
            }
            PreviewCursor::at(&browser, selection.selected() as usize)
        };
        let Some(cursor) = cursor else {
            status.set_text("请选择一个可预览的普通文件。");
            return;
        };
        preview.show(&parent, cursor);
    });
    parent.add_action(&action);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_preview_formats_only_markdown_and_keeps_raw_source() {
        let raw = "# 标题\n\n**粗体** [link](https://invalid.example)";
        let source = || TextPreview {
            text: raw.to_owned(),
            truncated: false,
        };
        let markdown = PreviewBody::from_text(source(), Path::new("README.MD"));
        let markup = markdown.rendered.as_deref().unwrap();
        assert!(markup.contains("<b>粗体</b>"));
        assert!(!markup.contains("https://"));
        assert_eq!(markdown.source.text, raw);
        assert_eq!(markdown.label(false), "Markdown 预览");
        assert_eq!(markdown.label(true), "Markdown 源码");
        let tsx = PreviewBody::from_text(source(), Path::new("example.tsx"));
        assert!(tsx.rendered.is_none());
        assert_eq!(tsx.source.text, raw);
    }

    #[test]
    fn preview_generation_rejects_superseded_and_closed_requests() {
        let generation = Generation::default();
        let old = generation.next();
        assert!(generation.accepts(old));
        let latest = generation.next();
        assert!(!generation.accepts(old));
        assert!(generation.accepts(latest));
        generation.clear();
        assert!(!generation.accepts(latest));
        let reopened = generation.next();
        assert!(!generation.accepts(latest));
        assert!(generation.accepts(reopened));
    }
}
