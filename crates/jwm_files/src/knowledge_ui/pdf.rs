//! Read-only PDF page rendering with page-local text and versioned excerpts.

use super::{
    Job, QUOTE_TAG, SavedExcerpt, View, add_quote_tag, display_path, error_text, selected_range,
    unavailable,
};
use gtk4::{self as gtk, gdk, gdk_pixbuf, glib, prelude::*};
use jwm_knowledge::{
    anchors::{AnchorUnavailable, SourceUnavailable},
    markdown,
    pdf_anchors::{PdfAnchorUnavailable, PdfRect, PdfResolution},
    pdf_workspace::{self, OpenPdfPage, PdfSelection, PdfWorkspaceError},
    store::{PdfExcerpt, SpaceId},
};
use std::{
    cell::{Cell, RefCell},
    ops::Range,
    path::Path,
    rc::Rc,
    sync::Arc,
};

pub(super) const RENDER_DIMENSION: u32 = 1200;
const PDF_ZOOM_MIN: f64 = 1.0;
const PDF_ZOOM_MAX: f64 = 2.5;
const PDF_ZOOM_STEP: f64 = 0.25;

pub(super) struct Pane {
    previous: gtk::Button,
    next: gtk::Button,
    jump: gtk::Entry,
    zoom_out: gtk::Button,
    zoom_reset: gtk::Button,
    zoom_in: gtk::Button,
    reload: gtk::Button,
    page_label: gtk::Label,
    image_box: gtk::Overlay,
    picture: gtk::Picture,
    overlay: gtk::DrawingArea,
    highlight_boxes: Rc<RefCell<Option<Highlight>>>,
    saved_page_boxes: Rc<RefCell<Vec<PdfRect>>>,
    zoom: Cell<f64>,
    rendered_dimension: Cell<u32>,
    text: gtk::TextView,
    no_text: gtk::Label,
    find: gtk::Entry,
    find_prev: gtk::Button,
    find_next: gtk::Button,
    find_from: Cell<usize>,
    shown: Rc<RefCell<Option<Arc<OpenPdfPage>>>>,
    panel: gtk::Box,
}

struct Highlight {
    points: (f64, f64),
    pixels: (f64, f64),
    boxes: Vec<PdfRect>,
}

impl Pane {
    pub(super) fn new(stack: &gtk::Stack) -> Self {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
        panel.set_widget_name("jwm-knowledge-pdf");
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        toolbar.add_css_class("jwm-knowledge-pdf-toolbar");
        let previous = gtk::Button::with_label("上一页");
        previous.set_widget_name("jwm-knowledge-pdf-previous");
        let next = gtk::Button::with_label("下一页");
        next.set_widget_name("jwm-knowledge-pdf-next");
        let page_label = gtk::Label::new(None);
        page_label.set_widget_name("jwm-knowledge-pdf-page");
        page_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        page_label.set_max_width_chars(36);
        let jump = gtk::Entry::builder()
            .placeholder_text("跳页")
            .width_chars(4)
            .max_width_chars(6)
            .tooltip_text("输入页码后按 Enter 跳转")
            .build();
        jump.set_widget_name("jwm-knowledge-pdf-jump");
        crate::browser_chrome::accessible_text(&jump, "跳转到 PDF 页码", None);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let zoom_out = gtk::Button::from_icon_name("zoom-out-symbolic");
        zoom_out.set_widget_name("jwm-knowledge-pdf-zoom-out");
        zoom_out.set_tooltip_text(Some("缩小页面"));
        crate::browser_chrome::accessible_text(&zoom_out, "缩小 PDF 页面", None);
        let zoom_reset = gtk::Button::with_label("适应");
        zoom_reset.set_widget_name("jwm-knowledge-pdf-zoom-reset");
        zoom_reset.set_tooltip_text(Some("重置页面缩放到适应窗口"));
        let zoom_in = gtk::Button::from_icon_name("zoom-in-symbolic");
        zoom_in.set_widget_name("jwm-knowledge-pdf-zoom-in");
        zoom_in.set_tooltip_text(Some("放大页面"));
        crate::browser_chrome::accessible_text(&zoom_in, "放大 PDF 页面", None);
        let zoom_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        zoom_group.add_css_class("jwm-knowledge-toolbar-group");
        zoom_group.append(&zoom_out);
        zoom_group.append(&zoom_reset);
        zoom_group.append(&zoom_in);
        let reload = gtk::Button::from_icon_name("view-refresh-symbolic");
        reload.set_widget_name("jwm-knowledge-pdf-reload");
        reload.set_tooltip_text(Some("重新打开 PDF 当前页"));
        crate::browser_chrome::accessible_text(&reload, "重新打开 PDF 当前页", None);
        toolbar.append(&previous);
        toolbar.append(&page_label);
        toolbar.append(&next);
        toolbar.append(&jump);
        toolbar.append(&spacer);
        toolbar.append(&zoom_group);
        toolbar.append(&reload);
        panel.append(&toolbar);

        let picture = gtk::Picture::builder().can_shrink(true).build();
        picture.set_widget_name("jwm-knowledge-pdf-picture");
        picture.set_alternative_text(Some("PDF 页面"));
        let overlay = gtk::DrawingArea::builder().can_target(false).build();
        overlay.set_widget_name("jwm-knowledge-pdf-highlight");
        let highlight_boxes = Rc::new(RefCell::new(None::<Highlight>));
        let saved_page_boxes = Rc::new(RefCell::new(Vec::<PdfRect>::new()));
        let shown_for_draw: Rc<RefCell<Option<Arc<OpenPdfPage>>>> = Rc::new(RefCell::new(None));
        overlay.set_draw_func({
            let boxes = highlight_boxes.clone();
            let saved = saved_page_boxes.clone();
            let shown_ref = shown_for_draw.clone();
            move |_, cairo, width, height| {
                let saved_rects = saved.borrow();
                if !saved_rects.is_empty()
                    && let Some(page) = shown_ref.borrow().as_ref()
                {
                    let passive = Highlight {
                        points: page.size().points(),
                        pixels: (
                            f64::from(page.rendered().width),
                            f64::from(page.rendered().height),
                        ),
                        boxes: saved_rects.clone(),
                    };
                    passive.draw_with_rgba(cairo, width, height, (0.95, 0.72, 0.10, 0.22));
                }
                if let Some(highlight) = boxes.borrow().as_ref() {
                    highlight.draw(cairo, width, height);
                }
            }
        });
        let image_box = gtk::Overlay::builder()
            .child(&picture)
            .vexpand(true)
            .hexpand(true)
            .build();
        image_box.add_overlay(&overlay);
        let image = gtk::ScrolledWindow::builder()
            .child(&image_box)
            .vexpand(true)
            .build();

        let extracted = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let find = gtk::Entry::builder()
            .placeholder_text("整本 PDF 查找（不区分大小写，Ctrl+F）")
            .hexpand(true)
            .width_chars(10)
            .build();
        find.set_widget_name("jwm-knowledge-pdf-find");
        let find_prev = gtk::Button::from_icon_name("go-up-symbolic");
        find_prev.set_widget_name("jwm-knowledge-pdf-find-prev");
        find_prev.set_tooltip_text(Some("上一处匹配（支持跨页）"));
        crate::browser_chrome::accessible_text(&find_prev, "上一处 PDF 匹配", None);
        let find_next = gtk::Button::with_label("查找下一处");
        find_next.set_widget_name("jwm-knowledge-pdf-find-next");
        find_next.set_tooltip_text(Some("下一处匹配（本页无更多匹配时自动跨页查找）"));
        let find_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        find_bar.add_css_class("linked");
        find_bar.append(&find);
        find_bar.append(&find_prev);
        find_bar.append(&find_next);
        extracted.append(&find_bar);
        let no_text = gtk::Label::new(Some("此页没有可选文本。"));
        no_text.set_widget_name("jwm-knowledge-pdf-no-text");
        no_text.set_xalign(0.0);
        no_text.set_visible(false);
        extracted.append(&no_text);
        let text = gtk::TextView::builder()
            .editable(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(10)
            .right_margin(10)
            .top_margin(6)
            .bottom_margin(6)
            .build();
        text.set_widget_name("jwm-knowledge-pdf-text");
        text.add_css_class("jwm-knowledge-reader-surface");
        crate::browser_chrome::accessible_text(&text, "PDF 当前页可选择文本", None);
        add_quote_tag(&text.buffer());
        let text_scroll = gtk::ScrolledWindow::builder()
            .child(&text)
            .vexpand(true)
            .min_content_height(82)
            .build();
        extracted.append(&text_scroll);
        let body = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&image)
            .end_child(&extracted)
            .resize_end_child(false)
            .position(240)
            .vexpand(true)
            .build();
        panel.append(&body);
        stack.add_named(&panel, Some("pdf"));
        Self {
            previous,
            next,
            jump,
            zoom_out,
            zoom_reset,
            zoom_in,
            reload,
            page_label,
            image_box,
            picture,
            overlay,
            highlight_boxes,
            saved_page_boxes,
            zoom: Cell::new(PDF_ZOOM_MIN),
            rendered_dimension: Cell::new(RENDER_DIMENSION),
            text,
            no_text,
            find,
            find_prev,
            find_next,
            find_from: Cell::new(0),
            shown: shown_for_draw,
            panel,
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        for (button, advance) in [(&self.previous, false), (&self.next, true)] {
            let view = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = view.upgrade() {
                    view.turn_pdf_page(advance);
                }
            });
        }
        let weak = Rc::downgrade(view);
        self.jump.connect_activate(move |entry| {
            let Some(view) = weak.upgrade() else { return };
            let raw = entry.text();
            let trimmed = raw.trim();
            if let Ok(target) = trimmed.parse::<u32>() {
                view.jump_pdf_page(target);
            } else if !trimmed.is_empty() {
                view.status.set_text("请输入有效的 PDF 页码数字。");
            }
        });
        let weak = Rc::downgrade(view);
        self.zoom_out.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.pdf.adjust_zoom(-PDF_ZOOM_STEP);
            }
        });
        let weak = Rc::downgrade(view);
        self.zoom_reset.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.pdf.set_zoom(PDF_ZOOM_MIN);
            }
        });
        let weak = Rc::downgrade(view);
        self.zoom_in.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.pdf.adjust_zoom(PDF_ZOOM_STEP);
                view.maybe_rerender_pdf_for_zoom();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(view);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(view) = weak.upgrade().filter(|v| v.is_pdf()) else {
                return glib::Propagation::Proceed;
            };
            if modifiers.contains(gdk::ModifierType::CONTROL_MASK)
                && matches!(key, gdk::Key::f | gdk::Key::F)
            {
                view.pdf.find.grab_focus();
                return glib::Propagation::Stop;
            }
            if modifiers.is_empty() {
                if key == gdk::Key::Page_Down {
                    view.turn_pdf_page(true);
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Page_Up {
                    view.turn_pdf_page(false);
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        self.panel.add_controller(keys);
        let weak = Rc::downgrade(view);
        self.reload.connect_clicked(move |_| {
            if let Some(view) = weak
                .upgrade()
                .filter(|view| view.is_pdf() && view.pending.borrow().is_none())
                && let Some(state) = view.current()
            {
                view.open_document(state.document, state.query.submitted);
            }
        });
        let weak = Rc::downgrade(view);
        self.text.buffer().connect_has_selection_notify(move |_| {
            if let Some(view) = weak.upgrade() {
                view.sync_controls();
            }
        });
        let weak = Rc::downgrade(view);
        self.find.connect_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.pdf.find_from.set(0);
                view.sync_controls();
            }
        });
        let weak = Rc::downgrade(view);
        self.find.connect_activate(move |_| {
            if let Some(view) = weak.upgrade() {
                view.find_in_pdf(false);
            }
        });
        let weak = Rc::downgrade(view);
        self.find_prev.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.find_in_pdf(true);
            }
        });
        let weak = Rc::downgrade(view);
        self.find_next.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.find_in_pdf(false);
            }
        });
    }

    pub(super) fn sync_controls(&self, ready: bool) {
        let shown = self.shown.borrow();
        self.previous
            .set_sensitive(ready && shown.as_ref().is_some_and(|page| page.page_number() > 1));
        self.next.set_sensitive(
            ready
                && shown
                    .as_ref()
                    .is_some_and(|page| page.page_number() < page.document().page_count()),
        );
        let multi_page = ready
            && shown
                .as_ref()
                .is_some_and(|page| page.document().page_count() > 1);
        self.jump.set_sensitive(multi_page);
        let has_page = ready && shown.is_some();
        let zoom = self.zoom.get();
        self.zoom_out
            .set_sensitive(has_page && zoom > PDF_ZOOM_MIN + f64::EPSILON);
        self.zoom_reset
            .set_sensitive(has_page && zoom > PDF_ZOOM_MIN + f64::EPSILON);
        self.zoom_in
            .set_sensitive(has_page && zoom < PDF_ZOOM_MAX - f64::EPSILON);
        self.reload.set_sensitive(ready);
        let has_text = ready
            && shown
                .as_ref()
                .is_some_and(|page| !page.text().trim().is_empty());
        let has_query = has_text && !self.find.text().trim().is_empty();
        self.find.set_sensitive(has_text);
        self.find_prev.set_sensitive(has_query);
        self.find_next.set_sensitive(has_query);
    }

    pub(super) fn has_selection(&self) -> bool {
        self.shown.borrow().is_some() && self.text.buffer().has_selection()
    }

    pub(super) fn displays_document(&self, id: &str) -> bool {
        self.shown
            .borrow()
            .as_ref()
            .is_some_and(|page| page.document().document_id() == id)
    }

    pub(super) fn clear(&self) {
        self.clear_page();
        self.find.set_text("");
        self.jump.set_text("");
        self.set_zoom(PDF_ZOOM_MIN);
    }

    fn adjust_zoom(&self, delta: f64) {
        let next = (self.zoom.get() + delta).clamp(PDF_ZOOM_MIN, PDF_ZOOM_MAX);
        self.set_zoom(next);
    }

    fn set_zoom(&self, zoom: f64) {
        let zoom = zoom.clamp(PDF_ZOOM_MIN, PDF_ZOOM_MAX);
        self.zoom.set(zoom);
        if zoom <= PDF_ZOOM_MIN + f64::EPSILON {
            self.zoom_reset.set_label("适应");
        } else {
            self.zoom_reset
                .set_label(&format!("{}%", (zoom * 100.0).round() as i32));
        }
        self.apply_zoom_size();
        let has_page = self.shown.borrow().is_some();
        self.zoom_out
            .set_sensitive(has_page && zoom > PDF_ZOOM_MIN + f64::EPSILON);
        self.zoom_reset
            .set_sensitive(has_page && zoom > PDF_ZOOM_MIN + f64::EPSILON);
        self.zoom_in
            .set_sensitive(has_page && zoom < PDF_ZOOM_MAX - f64::EPSILON);
    }

    fn apply_zoom_size(&self) {
        let zoom = self.zoom.get();
        if zoom <= PDF_ZOOM_MIN + f64::EPSILON {
            self.image_box.set_size_request(-1, -1);
            return;
        }
        if let Some(page) = self.shown.borrow().as_ref() {
            let rendered = page.rendered();
            let width = ((f64::from(rendered.width) * 0.65 * zoom).round() as i32).max(240);
            let height = ((f64::from(rendered.height) * 0.65 * zoom).round() as i32).max(240);
            self.image_box.set_size_request(width, height);
        }
    }

    fn clear_page(&self) {
        self.shown.take();
        self.picture.set_paintable(Option::<&gdk::Paintable>::None);
        self.text.buffer().set_text("");
        self.page_label.set_text("");
        self.page_label.set_tooltip_text(None);
        self.no_text.set_visible(false);
        self.find_from.set(0);
        self.highlight_boxes.take();
        self.saved_page_boxes.borrow_mut().clear();
        self.overlay.queue_draw();
    }

    fn display(&self, page: OpenPdfPage) -> Result<(), String> {
        let rendered = page.rendered();
        let loader = gdk_pixbuf::PixbufLoader::with_type("png").map_err(error_text)?;
        loader.write(&rendered.png).map_err(error_text)?;
        loader.close().map_err(error_text)?;
        let bitmap = loader.pixbuf().ok_or("无法显示 PDF 页面。")?;
        if u32::try_from(bitmap.width()).ok() != Some(rendered.width)
            || u32::try_from(bitmap.height()).ok() != Some(rendered.height)
        {
            return Err("PDF 页面图像尺寸不一致。".into());
        }
        self.clear_page();
        self.picture
            .set_paintable(Some(&gdk::Texture::for_pixbuf(&bitmap)));
        self.text.buffer().set_text(page.text());
        self.no_text.set_visible(page.text().trim().is_empty());
        let count = page.document().page_count();
        let number = page.page_number();
        let position = match page.display_label() {
            Some(label) => format!("{number} / {count} · 页标 {label}"),
            None => format!("{number} / {count}"),
        };
        self.page_label.set_text(&position);
        self.page_label
            .set_tooltip_text(page.display_label().map(|_| position.as_str()));
        self.jump.set_text("");
        self.shown.replace(Some(Arc::new(page)));
        self.apply_zoom_size();
        Ok(())
    }

    fn highlight(&self, page: &OpenPdfPage, range: Range<usize>, boxes: Vec<PdfRect>) {
        let text = page.text();
        let (Some(before), Some(selection)) = (text.get(..range.start), text.get(range)) else {
            return;
        };
        let start = before.chars().count() as i32;
        let end = start + selection.chars().count() as i32;
        let buffer = self.text.buffer();
        buffer.remove_tag_by_name(QUOTE_TAG, &buffer.start_iter(), &buffer.end_iter());
        let mut start = buffer.iter_at_offset(start);
        let end = buffer.iter_at_offset(end);
        buffer.apply_tag_by_name(QUOTE_TAG, &start, &end);
        self.text.scroll_to_iter(&mut start, 0.1, false, 0.0, 0.0);
        self.highlight_boxes.replace(Some(Highlight {
            points: page.size().points(),
            pixels: (
                f64::from(page.rendered().width),
                f64::from(page.rendered().height),
            ),
            boxes,
        }));
        self.overlay.queue_draw();
    }
}

impl Highlight {
    fn draw(&self, cairo: &gtk::cairo::Context, width: i32, height: i32) {
        self.draw_with_rgba(cairo, width, height, (0.95, 0.72, 0.10, 0.40));
    }

    fn draw_with_rgba(
        &self,
        cairo: &gtk::cairo::Context,
        width: i32,
        height: i32,
        rgba: (f64, f64, f64, f64),
    ) {
        let (width, height) = (f64::from(width), f64::from(height));
        let scale = (width / self.pixels.0).min(height / self.pixels.1);
        let fit = (self.pixels.0 * scale, self.pixels.1 * scale);
        let origin = ((width - fit.0) / 2.0, (height - fit.1) / 2.0);
        let x_scale = fit.0 / self.points.0;
        let y_scale = fit.1 / self.points.1;
        cairo.set_source_rgba(rgba.0, rgba.1, rgba.2, rgba.3);
        for bounds in &self.boxes {
            let (left, top, right, bottom) = bounds.points();
            cairo.rectangle(
                origin.0 + left * x_scale,
                origin.1 + top * y_scale,
                (right - left) * x_scale,
                (bottom - top) * y_scale,
            );
        }
        let _ = cairo.fill();
    }
}

impl View {
    pub(super) fn open_pdf_document(
        self: &Rc<Self>,
        space: SpaceId,
        document: String,
        path: &Path,
        page: u32,
        restore_search: bool,
    ) {
        self.reader_stack.set_visible_child_name("pdf");
        self.title.set_text(&display_path(path));
        let Some(hold) = self.hold(path) else {
            self.sync_controls();
            return;
        };
        self.status.set_text("正在核对 PDF 来源并读取页面…");
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                let excerpts = store.pdf_excerpts(space, &document).map_err(error_text)?;
                let opened = pdf_workspace::open_pdf(&mut store, space, &document, &cancel)
                    .and_then(|opened| {
                        pdf_workspace::read_page(
                            &mut store,
                            &opened,
                            page.min(opened.page_count()),
                            RENDER_DIMENSION,
                            &cancel,
                        )
                    });
                Ok((excerpts, opened))
            },
            move |view, (excerpts, opened)| {
                view.show_pdf_excerpts(excerpts);
                match opened {
                    Ok(page) => view.display_pdf_page(page),
                    Err(failure) => view.status.set_text(&error(failure)),
                }
                if restore_search
                    && let Some(state) = view.current().filter(|state| state.query.submitted)
                {
                    view.search_documents(state);
                }
            },
        );
    }

    fn turn_pdf_page(self: &Rc<Self>, advance: bool) {
        let Some(page) = self.pdf.shown.borrow().clone() else {
            return;
        };
        let requested = if advance {
            page.page_number().saturating_add(1)
        } else {
            page.page_number().saturating_sub(1)
        };
        self.jump_pdf_page(requested);
    }

    fn jump_pdf_page(self: &Rc<Self>, requested: u32) {
        if self.pending.borrow().is_some() || !self.is_pdf() || self.current().is_none() {
            return;
        }
        let Some(page) = self.pdf.shown.borrow().clone() else {
            return;
        };
        let opened = page.document().clone();
        if requested == 0 || requested > opened.page_count() {
            self.status.set_text(&format!(
                "页码超出范围（有效范围 1–{}）。",
                opened.page_count()
            ));
            return;
        }
        if requested == page.page_number() {
            return;
        }
        let Some(hold) = self.hold(opened.path()) else {
            return;
        };
        self.status.set_text("正在读取 PDF 页面…");
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                Ok(pdf_workspace::read_page(
                    &mut store,
                    &opened,
                    requested,
                    RENDER_DIMENSION,
                    &cancel,
                ))
            },
            |view, result| match result {
                Ok(page) => {
                    view.comment.set_text("");
                    view.display_pdf_page(page);
                }
                Err(failure) => {
                    view.pdf.clear_page();
                    view.comment.set_text("");
                    view.status.set_text(&error(failure));
                }
            },
        );
    }

    pub(super) fn display_pdf_page(&self, page: OpenPdfPage) {
        self.layout.reset_reader_scroll();
        let number = page.page_number();
        let title = display_path(page.document().path());
        match self.pdf.display(page) {
            Ok(()) => {
                self.reader_stack.set_visible_child_name("pdf");
                self.title.set_text(&title);
                if let Some(state) =
                    self.update(|state| state.pdf_page = Some(number))
                        .filter(|state| {
                            state.show_collected
                                && state
                                    .document
                                    .as_deref()
                                    .is_some_and(|id| self.pdf.displays_document(id))
                        })
                {
                    self.persist_knowledge_session(&state);
                }
                self.sync_pdf_saved_highlights();
                self.status.set_text("");
            }
            Err(failure) => {
                self.pdf.clear_page();
                self.status.set_text(&failure);
            }
        }
    }

    fn sync_pdf_saved_highlights(&self) {
        let Some(page) = self.pdf.shown.borrow().clone() else {
            self.pdf.saved_page_boxes.borrow_mut().clear();
            return;
        };
        let target_index = page.page_number().saturating_sub(1);
        let mut rects = Vec::new();
        for item in self.saved_excerpts.borrow().iter() {
            if let SavedExcerpt::Pdf(excerpt) = item
                && excerpt.anchor.page_index() == target_index
            {
                rects.extend_from_slice(excerpt.anchor.rectangles());
            }
        }
        self.pdf.saved_page_boxes.replace(rects);
        self.pdf.overlay.queue_draw();
    }

    pub(super) fn capture_pdf(self: &Rc<Self>, space: SpaceId) {
        let Some(page) = self.pdf.shown.borrow().clone() else {
            return;
        };
        let Some(range) = selected_range(&self.pdf.text.buffer(), page.text()) else {
            return;
        };
        let Ok(request_id) = markdown::new_id() else {
            self.status.set_text("无法生成摘录编号。");
            return;
        };
        let comment = self.comment.text().to_string();
        let original_comment = comment.clone();
        self.run(
            Job::Write,
            None,
            move |mut store, _| {
                pdf_workspace::capture_selection(
                    &mut store,
                    space,
                    &page,
                    PdfSelection {
                        request_id: &request_id,
                        range,
                        comment: &comment,
                    },
                )
                .map_err(error)?;
                store
                    .pdf_excerpts(space, page.document().document_id())
                    .map_err(error_text)
            },
            move |view, excerpts| {
                if view.comment.text().as_str() == original_comment {
                    view.comment.set_text("");
                }
                view.show_pdf_excerpts(excerpts);
                view.status.set_text("摘录已保存。");
            },
        );
    }

    pub(super) fn show_pdf_excerpts(&self, excerpts: Vec<PdfExcerpt>) {
        self.show_saved_excerpts(excerpts.into_iter().map(SavedExcerpt::Pdf).collect());
        self.sync_pdf_saved_highlights();
    }

    pub(super) fn reopen_pdf(self: &Rc<Self>, excerpt: PdfExcerpt) {
        let Some(state) = self.current() else { return };
        let (Some(space), Some(document)) = (state.space, state.document) else {
            return;
        };
        let Some(hold) = self.hold_document(&document) else {
            return;
        };
        self.status.set_text("正在核对 PDF 摘录来源…");
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                Ok(pdf_workspace::reopen_excerpt(
                    &mut store,
                    space,
                    &excerpt,
                    RENDER_DIMENSION,
                    &cancel,
                ))
            },
            |view, result| view.display_reopened_pdf(result),
        );
    }

    pub(super) fn display_reopened_pdf(
        &self,
        result: Result<pdf_workspace::ReopenedPdfExcerpt, PdfWorkspaceError>,
    ) {
        self.pdf.clear_page();
        self.comment.set_text("");
        let reopened = match result {
            Ok(reopened) => reopened,
            Err(failure) => {
                self.status.set_text(&error(failure));
                return;
            }
        };
        let updated = matches!(&reopened.resolution, PdfResolution::Updated(_));
        match reopened.resolution {
            PdfResolution::Exact(location) | PdfResolution::Updated(location) => {
                let Some(page) = reopened.page else {
                    self.status.set_text("无法显示定位到的 PDF 页面。");
                    return;
                };
                self.display_pdf_page(page);
                if let Some(page) = self.pdf.shown.borrow().clone()
                    && let Some(range) = location.range.as_range()
                {
                    self.pdf.highlight(&page, range, location.rectangles);
                    self.status.set_text(if updated {
                        "PDF 已更新，已重新定位摘录。"
                    } else {
                        "已定位 PDF 摘录原文。"
                    });
                }
            }
            PdfResolution::Ambiguous {
                candidates,
                has_more,
            } => {
                let mut pages = candidates
                    .iter()
                    .map(|location| location.page_index + 1)
                    .collect::<Vec<_>>();
                pages.sort_unstable();
                pages.dedup();
                let list = pages
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join("、");
                let more = if has_more { "等" } else { "" };
                self.status
                    .set_text(&format!("第 {list} {more}页有多个可能位置，请核对原文。"));
            }
            PdfResolution::Unavailable(reason) => self.status.set_text(pdf_unavailable(reason)),
        }
    }

    fn maybe_rerender_pdf_for_zoom(self: &Rc<Self>) {
        if self.pending.borrow().is_some() || !self.is_pdf() {
            return;
        }
        let target_dim = ((f64::from(RENDER_DIMENSION) * self.pdf.zoom.get()).round() as u32)
            .clamp(RENDER_DIMENSION, jwm_pdf::MAX_RENDER_DIMENSION);
        if target_dim <= self.pdf.rendered_dimension.get() + 120 {
            return;
        }
        let Some(page) = self.pdf.shown.borrow().clone() else {
            return;
        };
        let opened = page.document().clone();
        let page_no = page.page_number();
        let Some(hold) = self.hold(opened.path()) else {
            return;
        };
        self.pdf.rendered_dimension.set(target_dim);
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                Ok(pdf_workspace::read_page(
                    &mut store, &opened, page_no, target_dim, &cancel,
                ))
            },
            |view, result| {
                if let Ok(page) = result {
                    view.display_pdf_page(page);
                }
            },
        );
    }

    fn find_in_pdf(self: &Rc<Self>, backwards: bool) {
        if self.pending.borrow().is_some() || !self.is_pdf() || self.current().is_none() {
            return;
        }
        let query = self.pdf.find.text();
        let query = query.trim().to_owned();
        let Some(page) = self
            .pdf
            .shown
            .borrow()
            .clone()
            .filter(|_| !query.is_empty())
        else {
            return;
        };
        let text = page.text();
        let matches = find_all_case_insensitive(text, &query);
        if !matches.is_empty() {
            let cursor = self.pdf.find_from.get();
            let chosen = if backwards {
                matches
                    .iter()
                    .rposition(|r| r.end < cursor)
                    .map(|idx| (idx, matches[idx].clone()))
            } else {
                matches
                    .iter()
                    .position(|r| r.start >= cursor)
                    .map(|idx| (idx, matches[idx].clone()))
            };
            if let Some((idx, range)) = chosen {
                self.pdf
                    .find_from
                    .set(if backwards { range.start } else { range.end });
                let boxes = page
                    .words()
                    .iter()
                    .filter(|word| word.range.start < range.end && word.range.end > range.start)
                    .map(|word| word.bounds)
                    .collect();
                self.pdf.highlight(&page, range, boxes);
                if matches.len() == 1 {
                    self.status.set_text("已定位本页匹配文本。");
                } else {
                    self.status.set_text(&format!(
                        "已定位本页匹配文本（{}/{}）。",
                        idx + 1,
                        matches.len()
                    ));
                }
                return;
            }
        }
        // Cross-page whole-PDF search when no further match on current page
        let opened = page.document().clone();
        let total_pages = opened.page_count();
        let current_page = page.page_number();
        if total_pages <= 1 {
            if let Some(first) = matches.first() {
                self.pdf.find_from.set(first.end);
                let boxes = page
                    .words()
                    .iter()
                    .filter(|word| word.range.start < first.end && word.range.end > first.start)
                    .map(|word| word.bounds)
                    .collect();
                self.pdf.highlight(&page, first.clone(), boxes);
                self.status
                    .set_text(&format!("已回到本页第 1/{} 处匹配。", matches.len()));
            } else {
                self.status.set_text("整本 PDF 未找到所查文本。");
            }
            return;
        }
        let Some(hold) = self.hold(opened.path()) else {
            return;
        };
        let render_dim = self.pdf.rendered_dimension.get().max(RENDER_DIMENSION);
        let needle = query.clone();
        self.status.set_text("正在整本 PDF 中跨页查找…");
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                let order: Vec<u32> = if backwards {
                    (1..current_page)
                        .rev()
                        .chain((current_page + 1..=total_pages).rev())
                        .collect()
                } else {
                    (current_page + 1..=total_pages)
                        .chain(1..current_page)
                        .collect()
                };
                let is_cancelled = || cancel.check().is_err();
                let Ok(file) = std::fs::File::open(opened.path()) else {
                    return Ok(None);
                };
                let Ok(pdf_doc) = jwm_pdf::PdfDocument::open(file, &is_cancelled) else {
                    return Ok(None);
                };
                for target_page in order {
                    if cancel.check().is_err() {
                        return Ok(None);
                    }
                    let Ok(extracted) = pdf_doc.extract_page(target_page, &is_cancelled) else {
                        continue;
                    };
                    let hits = find_all_case_insensitive(&extracted.text, &needle);
                    if let Some(chosen) = if backwards { hits.last() } else { hits.first() } {
                        let loaded = pdf_workspace::read_page(
                            &mut store,
                            &opened,
                            target_page,
                            render_dim,
                            &cancel,
                        )
                        .map_err(error)?;
                        return Ok(Some((loaded, chosen.clone(), hits.len())));
                    }
                }
                Ok(None)
            },
            move |view, found| {
                if let Some((loaded, range, count)) = found {
                    let page_no = loaded.page_number();
                    view.display_pdf_page(loaded);
                    view.pdf
                        .find_from
                        .set(if backwards { range.start } else { range.end });
                    view.highlight_pdf_evidence(range);
                    view.status.set_text(&format!(
                        "已跳转至第 {page_no} 页（该页共 {count} 处匹配）。"
                    ));
                } else {
                    view.status.set_text("整本 PDF 未找到所查文本。");
                }
            },
        );
    }

    pub(super) fn highlight_pdf_evidence(&self, range: Range<usize>) -> bool {
        let Some(page) = self.pdf.shown.borrow().clone() else {
            return false;
        };
        if page.text().get(range.clone()).is_none_or(str::is_empty) {
            return false;
        }
        let boxes = page
            .words()
            .iter()
            .filter(|word| word.range.start < range.end && word.range.end > range.start)
            .map(|word| word.bounds)
            .collect();
        self.pdf.highlight(&page, range, boxes);
        true
    }
}

pub(super) fn supports(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

fn find_all_case_insensitive(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    if needle.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    let needle_chars: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_chars.is_empty() {
        return Vec::new();
    }
    let hay_indexed: Vec<(usize, char)> = haystack
        .char_indices()
        .flat_map(|(byte_idx, ch)| ch.to_lowercase().map(move |lower| (byte_idx, lower)))
        .collect();
    if hay_indexed.len() < needle_chars.len() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut i = 0usize;
    let limit = hay_indexed.len() - needle_chars.len();
    while i <= limit {
        let matched = needle_chars
            .iter()
            .enumerate()
            .all(|(j, &want)| hay_indexed[i + j].1 == want);
        if matched {
            let start = hay_indexed[i].0;
            let last_byte = hay_indexed[i + needle_chars.len() - 1].0;
            let end = haystack[last_byte..]
                .chars()
                .next()
                .map_or(haystack.len(), |ch| last_byte + ch.len_utf8());
            matches.push(start..end);
            i += needle_chars.len();
        } else {
            i += 1;
        }
    }
    matches
}

pub(super) fn error(failure: PdfWorkspaceError) -> String {
    match failure {
        PdfWorkspaceError::Unavailable(SourceUnavailable::Unverified) => {
            "PDF 版本或来源授权已变化，请重新打开核对。".into()
        }
        PdfWorkspaceError::Unavailable(reason) => {
            unavailable(AnchorUnavailable::Source(reason)).into()
        }
        failure => error_text(failure),
    }
}

fn pdf_unavailable(reason: PdfAnchorUnavailable) -> &'static str {
    match reason {
        PdfAnchorUnavailable::Source(reason) => unavailable(AnchorUnavailable::Source(reason)),
        PdfAnchorUnavailable::PartialPageCoverage => "只核对了部分页面，无法确认唯一的摘录位置。",
        PdfAnchorUnavailable::QuoteNotFound => "当前 PDF 版本中未找到摘录原文。",
        _ => "无法核对原 PDF 页码或摘录位置。",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_paints_the_cropped_rotated_page_at_its_fitted_origin() {
        let mut surface =
            gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, 90, 100).unwrap();
        let stride = surface.stride() as usize;
        let cairo = gtk::cairo::Context::new(&surface).unwrap();
        Highlight {
            points: (180.0, 260.0),
            pixels: (250.0, 360.0),
            boxes: vec![PdfRect::from_points(0.0, 0.0, 45.0, 65.0).unwrap()],
        }
        .draw(&cairo, 90, 100);
        drop(cairo);
        let pixels = surface.data().unwrap();
        let alpha = |x: usize, y: usize| {
            let start = y * stride + x * 4;
            u32::from_ne_bytes(pixels[start..start + 4].try_into().unwrap()) >> 24
        };
        assert!(alpha(20, 15) > 0);
        assert_eq!(alpha(5, 15), 0);
        assert_eq!(alpha(35, 15), 0);
        assert_eq!(alpha(20, 40), 0);
    }
}
