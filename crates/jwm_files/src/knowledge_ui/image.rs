//! Image reading and exact full-frame region selection.

use super::{Job, SavedExcerpt, View, display_path, error_text, unavailable};
use gtk4::{self as gtk, gdk, glib, prelude::*};
use jwm_knowledge::{
    anchors::AnchorUnavailable,
    image_anchors::{ImageAnchor, ImageFrame, ImageRegion, ImageSelection},
    image_workspace::{
        self, ImageAnchorUnavailable, ImageCapture, ImageResolution, ImageWorkspaceError,
        OpenImage, PreviewSize, ReopenedImageExcerpt,
    },
    markdown,
    store::{ImageExcerpt, SpaceId},
};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
    sync::Arc,
};

pub(super) const SIZE: PreviewSize = PreviewSize::Fit {
    width: 1200,
    height: 1200,
};

const ZOOM_FACTORS: [f64; 6] = [1.0, 1.25, 1.5, 2.0, 3.0, 4.0];
const MAX_CANVAS_AXIS: f64 = 8192.0;

#[derive(Clone, Copy)]
struct Layout {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    frame: ImageFrame,
}

impl Layout {
    fn new(width: i32, height: i32, image: &OpenImage) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let (width, height) = (f64::from(width), f64::from(height));
        let raster = image.raster();
        let (rw, rh) = (f64::from(raster.width), f64::from(raster.height));
        let scale = (width / rw).min(height / rh);
        let (image_width, image_height) = (rw * scale, rh * scale);
        Some(Self {
            x: (width - image_width) / 2.0,
            y: (height - image_height) / 2.0,
            width: image_width,
            height: image_height,
            frame: image.frame(),
        })
    }

    fn unit(self, x: f64, y: f64) -> (f64, f64) {
        ((x - self.x) / self.width, (y - self.y) / self.height)
    }

    fn enlarged(self, step: usize) -> (i32, i32) {
        let factor = ZOOM_FACTORS[step].min(MAX_CANVAS_AXIS / self.width.max(self.height));
        (
            (self.width * factor).ceil().clamp(1.0, MAX_CANVAS_AXIS) as i32,
            (self.height * factor).ceil().clamp(1.0, MAX_CANVAS_AXIS) as i32,
        )
    }

    fn region(self, start: (f64, f64), end: (f64, f64)) -> Option<ImageRegion> {
        let (sx, sy) = self.unit(start.0, start.1);
        let (ex, ey) = self.unit(end.0, end.1);
        if sx == ex || sy == ey || !ex.is_finite() || !ey.is_finite() {
            return None;
        }
        let (width, height) = self.frame.dimensions();
        let floor =
            |value: f64, dimension| (value.clamp(0.0, 1.0) * f64::from(dimension)).floor() as u32;
        let ceil =
            |value: f64, dimension| (value.clamp(0.0, 1.0) * f64::from(dimension)).ceil() as u32;
        ImageRegion::new(
            floor(sx.min(ex), width),
            floor(sy.min(ey), height),
            ceil(sx.max(ex), width),
            ceil(sy.max(ey), height),
        )
    }
}

#[derive(Default)]
struct Display {
    opened: Option<Arc<OpenImage>>,
    selection: Option<ImageSelection>,
}

#[derive(Clone, Copy, Default)]
struct Zoom {
    step: usize,
    fit: Option<Layout>,
}

#[derive(Clone, Copy)]
enum ZoomAction {
    In,
    Out,
    Fit,
}

pub(super) struct Pane {
    picture: gtk::Picture,
    overlay: gtk::DrawingArea,
    canvas: gtk::Overlay,
    scroll: gtk::ScrolledWindow,
    whole: gtk::Button,
    copy_image: gtk::Button,
    reload: gtk::Button,
    zoom_in: gtk::Button,
    zoom_out: gtk::Button,
    zoom_fit: gtk::Button,
    zoom: Cell<Zoom>,
    display: Rc<RefCell<Display>>,
    start: Cell<Option<(f64, f64)>>,
}

impl Pane {
    pub(super) fn new(stack: &gtk::Stack) -> Self {
        let picture = gtk::Picture::builder()
            .can_shrink(true)
            .hexpand(true)
            .vexpand(true)
            .build();
        picture.set_widget_name("jwm-knowledge-image-picture");
        picture.set_alternative_text(Some("原图"));
        let overlay = gtk::DrawingArea::new();
        overlay.set_widget_name("jwm-knowledge-image-overlay");
        overlay.set_tooltip_text(Some("拖拽选择图片区域"));
        let display = Rc::new(RefCell::new(Display::default()));
        overlay.set_draw_func({
            let display = display.clone();
            move |_, cairo, width, height| {
                let display = display.borrow();
                if let Some((layout, selection)) = display
                    .opened
                    .as_ref()
                    .and_then(|image| Layout::new(width, height, image))
                    .zip(display.selection)
                {
                    let (fw, fh) = layout.frame.dimensions();
                    let (left, top, right, bottom) = match selection {
                        ImageSelection::Whole => (0, 0, fw, fh),
                        ImageSelection::Region(region) => region.bounds(),
                    };
                    let x = layout.width / f64::from(fw);
                    let y = layout.height / f64::from(fh);
                    cairo.rectangle(
                        layout.x + f64::from(left) * x,
                        layout.y + f64::from(top) * y,
                        f64::from(right - left) * x,
                        f64::from(bottom - top) * y,
                    );
                    cairo.set_source_rgba(0.17, 0.53, 0.9, 0.2);
                    let _ = cairo.fill_preserve();
                    cairo.set_source_rgb(0.19, 0.65, 1.0);
                    cairo.set_line_width(2.0);
                    let _ = cairo.stroke();
                }
            }
        });
        let canvas = gtk::Overlay::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.set_child(Some(&picture));
        canvas.add_overlay(&overlay);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&canvas)
            .build();
        scroll.set_widget_name("jwm-knowledge-image-scroll");
        let whole = gtk::Button::with_label("选择整图");
        whole.set_widget_name("jwm-knowledge-image-whole");
        let copy_image = gtk::Button::with_label("复制图片");
        copy_image.set_widget_name("jwm-knowledge-image-copy");
        copy_image.set_tooltip_text(Some("将当前已验证的图片复制到系统剪贴板"));
        let reload = gtk::Button::with_label("重新读取图片");
        reload.set_widget_name("jwm-knowledge-image-reload");
        let zoom_out = zoom_button(
            "zoom-out-symbolic",
            "jwm-knowledge-image-zoom-out",
            "缩小图片",
        );
        let zoom_fit = zoom_button(
            "zoom-fit-best-symbolic",
            "jwm-knowledge-image-zoom-fit",
            "图片适应窗口",
        );
        let zoom_in = zoom_button(
            "zoom-in-symbolic",
            "jwm-knowledge-image-zoom-in",
            "放大图片",
        );
        let zoom_tools = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        zoom_tools.add_css_class("linked");
        zoom_tools.append(&zoom_out);
        zoom_tools.append(&zoom_fit);
        zoom_tools.append(&zoom_in);
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        tools.append(&whole);
        tools.append(&copy_image);
        tools.append(&reload);
        tools.append(&zoom_tools);
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        page.set_widget_name("jwm-knowledge-image");
        page.append(&tools);
        page.append(&scroll);
        stack.add_named(&page, Some("image"));
        Self {
            picture,
            overlay,
            canvas,
            scroll,
            whole,
            copy_image,
            reload,
            zoom_in,
            zoom_out,
            zoom_fit,
            zoom: Cell::new(Zoom::default()),
            display,
            start: Cell::new(None),
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        self.whole.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade().filter(|view| view.image.can_select(view)) {
                view.image.select(Some(ImageSelection::Whole));
                view.sync_controls();
            }
        });
        let weak = Rc::downgrade(view);
        self.copy_image.connect_clicked(move |btn| {
            if let Some(view) = weak.upgrade()
                && let Some(paintable) = view.image.picture.paintable()
                && let Ok(texture) = paintable.downcast::<gdk::Texture>()
            {
                btn.clipboard().set_texture(&texture);
                view.status.set_text("已将当前图片复制到剪贴板。");
            }
        });
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let weak = Rc::downgrade(view);
        wheel.connect_scroll(move |controller, _, dy| {
            let state = controller.current_event_state();
            if !state.contains(gdk::ModifierType::CONTROL_MASK) {
                return glib::Propagation::Proceed;
            }
            if let Some(view) = weak.upgrade().filter(|view| view.image.can_select(view)) {
                view.image.change_zoom(if dy < 0.0 {
                    ZoomAction::In
                } else {
                    ZoomAction::Out
                });
                view.sync_controls();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.scroll.add_controller(wheel);
        let weak = Rc::downgrade(view);
        self.reload.connect_clicked(move |_| {
            if let Some(view) = weak
                .upgrade()
                .filter(|view| view.pending.borrow().is_none())
                && let Some(state) = view.current().filter(|_| view.is_image())
            {
                view.open_document(state.document, state.query.submitted);
            }
        });
        for (button, action) in [
            (&self.zoom_in, ZoomAction::In),
            (&self.zoom_out, ZoomAction::Out),
            (&self.zoom_fit, ZoomAction::Fit),
        ] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade().filter(|view| view.image.can_select(view)) {
                    view.image.change_zoom(action);
                    view.sync_controls();
                }
            });
        }
        let drag = gtk::GestureDrag::new();
        drag.set_button(gdk::BUTTON_PRIMARY);
        let weak = Rc::downgrade(view);
        drag.connect_drag_begin(move |_, x, y| {
            if let Some(view) = weak.upgrade().filter(|view| view.image.can_select(view))
                && let Some(layout) = view.image.layout()
            {
                view.image.start.set(None);
                let (ux, uy) = layout.unit(x, y);
                if (0.0..1.0).contains(&ux) && (0.0..1.0).contains(&uy) {
                    view.image.start.set(Some((x, y)));
                    view.image.select(None);
                    view.sync_controls();
                }
            }
        });
        let weak = Rc::downgrade(view);
        drag.connect_drag_update(move |_, x, y| {
            if let Some(view) = weak.upgrade() {
                view.update_image_drag(x, y);
            }
        });
        let weak = Rc::downgrade(view);
        drag.connect_drag_end(move |_, x, y| {
            if let Some(view) = weak.upgrade() {
                view.update_image_drag(x, y);
                view.image.start.set(None);
            }
        });
        self.overlay.add_controller(drag);
    }

    fn can_select(&self, view: &View) -> bool {
        view.is_image()
            && view.current().is_some()
            && view.pending.borrow().is_none()
            && self.display.borrow().opened.is_some()
    }

    fn layout(&self) -> Option<Layout> {
        let display = self.display.borrow();
        Layout::new(
            self.overlay.width(),
            self.overlay.height(),
            display.opened.as_ref()?,
        )
    }

    fn select(&self, selection: Option<ImageSelection>) {
        self.display.borrow_mut().selection = selection;
        self.overlay.queue_draw();
    }

    pub(super) fn has_selection(&self) -> bool {
        self.display.borrow().selection.is_some()
    }

    pub(super) fn displays_document(&self, id: &str) -> bool {
        self.display
            .borrow()
            .opened
            .as_ref()
            .is_some_and(|image| image.document_id() == id)
    }

    pub(super) fn sync_controls(&self, ready: bool) {
        let image_ready = ready && self.display.borrow().opened.is_some();
        self.whole.set_sensitive(image_ready);
        self.copy_image.set_sensitive(image_ready);
        self.reload.set_sensitive(ready);
        let zoom = self.zoom.get();
        let can_enlarge = image_ready
            && zoom.step + 1 < ZOOM_FACTORS.len()
            && zoom
                .fit
                .or_else(|| self.layout())
                .is_none_or(|fit| fit.enlarged(zoom.step) != fit.enlarged(zoom.step + 1));
        self.zoom_in.set_sensitive(can_enlarge);
        self.zoom_out.set_sensitive(image_ready && zoom.step > 0);
        self.zoom_fit.set_sensitive(image_ready && zoom.step > 0);
    }

    fn change_zoom(&self, action: ZoomAction) {
        let current = self.zoom.get();
        let step = match action {
            ZoomAction::In => (current.step + 1).min(ZOOM_FACTORS.len() - 1),
            ZoomAction::Out => current.step.saturating_sub(1),
            ZoomAction::Fit => 0,
        };
        if step == current.step {
            return;
        }
        self.start.set(None);
        if step == 0 {
            self.reset_zoom();
        } else if let Some(fit) = current.fit.or_else(|| self.layout()) {
            let dimensions = fit.enlarged(step);
            if dimensions == fit.enlarged(current.step) {
                return;
            }
            self.zoom.set(Zoom {
                step,
                fit: Some(fit),
            });
            self.canvas.set_size_request(dimensions.0, dimensions.1);
            self.scroll
                .set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        }
        self.overlay.queue_draw();
    }

    fn reset_zoom(&self) {
        if self.zoom.replace(Zoom::default()).step > 0 {
            self.canvas.set_size_request(-1, -1);
            self.scroll
                .set_policy(gtk::PolicyType::Never, gtk::PolicyType::Never);
            self.scroll.hadjustment().set_value(0.0);
            self.scroll.vadjustment().set_value(0.0);
        }
    }

    pub(super) fn clear(&self) {
        self.start.set(None);
        self.reset_zoom();
        self.display.replace(Display::default());
        self.picture.set_paintable(None::<&gdk::Paintable>);
        self.overlay.queue_draw();
    }

    fn show(&self, source: OpenImage, selection: Option<ImageSelection>) {
        let raster = source.raster();
        let texture = gdk::MemoryTexture::new(
            raster.width as i32,
            raster.height as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(raster.rgba.clone()),
            raster.width as usize * 4,
        );
        self.start.set(None);
        self.display.replace(Display {
            opened: Some(Arc::new(source)),
            selection,
        });
        self.picture.set_paintable(Some(&texture));
        self.overlay.queue_draw();
    }
}

fn zoom_button(icon: &str, name: &str, caption: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_widget_name(name);
    button.set_tooltip_text(Some(caption));
    crate::browser_chrome::accessible_text(&button, caption, None);
    button
}

impl View {
    fn update_image_drag(&self, x: f64, y: f64) {
        if self.image.can_select(self)
            && let Some((sx, sy)) = self.image.start.get()
            && let Some(layout) = self.image.layout()
        {
            self.image.select(
                layout
                    .region((sx, sy), (sx + x, sy + y))
                    .map(ImageSelection::Region),
            );
            self.sync_controls();
        }
    }

    pub(super) fn open_image_document(
        self: &Rc<Self>,
        space: SpaceId,
        document: String,
        path: &Path,
        restore_search: bool,
    ) {
        self.reader_stack.set_visible_child_name("image");
        self.title.set_text(&display_path(path));
        let Some(hold) = self.hold(path) else {
            self.sync_controls();
            return;
        };
        self.status.set_text("正在核对图片来源…");
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                let excerpts = store.image_excerpts(space, &document).map_err(error_text)?;
                let opened =
                    image_workspace::open_image(&mut store, space, &document, SIZE, &cancel)
                        .map_err(error);
                Ok((excerpts, opened))
            },
            move |view, (excerpts, opened)| {
                view.show_image_excerpts(excerpts);
                match opened {
                    Ok(opened) => {
                        view.image.show(opened, None);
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

    pub(super) fn capture_image(self: &Rc<Self>, space: SpaceId) {
        let display = self.image.display.borrow();
        let Some((source, selection)) = display.opened.clone().zip(display.selection) else {
            return;
        };
        drop(display);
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
                image_workspace::capture_selection(
                    &mut store,
                    space,
                    &source,
                    ImageCapture {
                        request_id: &request_id,
                        selection,
                        comment: &comment,
                    },
                )
                .map_err(error)?;
                store
                    .image_excerpts(space, source.document_id())
                    .map_err(error_text)
            },
            move |view, excerpts| {
                if view.comment.text().as_str() == original_comment {
                    view.comment.set_text("");
                }
                view.show_image_excerpts(excerpts);
                view.status.set_text("图片摘录已保存。");
            },
        );
    }

    fn show_image_excerpts(&self, excerpts: Vec<ImageExcerpt>) {
        self.show_saved_excerpts(excerpts.into_iter().map(SavedExcerpt::Image).collect());
    }

    pub(super) fn reopen_image(self: &Rc<Self>, excerpt: ImageExcerpt) {
        let Some((space, document)) = self
            .current()
            .and_then(|state| state.space.zip(state.document))
        else {
            return;
        };
        let Some(hold) = self.hold_document(&document) else {
            return;
        };
        self.status.set_text("正在核对图片摘录来源…");
        self.run(
            Job::Read,
            Some(hold),
            move |store, cancel| {
                Ok(image_workspace::reopen_excerpt(
                    &store, space, &excerpt, SIZE, &cancel,
                ))
            },
            |view, result| match result {
                Ok(reopened) => view.display_reopened_image(reopened),
                Err(failure) => {
                    view.image.clear();
                    view.status.set_text(&error(failure));
                }
            },
        );
    }

    pub(super) fn display_reopened_image(&self, reopened: ReopenedImageExcerpt) {
        self.reader_stack.set_visible_child_name("image");
        self.image.clear();
        self.comment.set_text("");
        let status = match reopened.resolution {
            ImageResolution::Exact(selection) => {
                let Some(source) = reopened.source else {
                    self.status.set_text("无法读取图片原图。");
                    return;
                };
                self.title.set_text(&display_path(source.path()));
                self.image.show(source, Some(selection));
                "已定位图片摘录原文。"
            }
            ImageResolution::VersionChanged => "图片版本已变化。请重新读取图片后再选择区域。",
            ImageResolution::Unavailable(ImageAnchorUnavailable::Source(reason)) => {
                unavailable(AnchorUnavailable::Source(reason))
            }
            ImageResolution::Unavailable(
                ImageAnchorUnavailable::InvalidAnchor | ImageAnchorUnavailable::FrameMismatch,
            ) => "无法核对原图的区域坐标。",
        };
        self.status.set_text(status);
    }
}

pub(super) fn error(failure: ImageWorkspaceError) -> String {
    match failure {
        ImageWorkspaceError::Unavailable(reason) => {
            unavailable(AnchorUnavailable::Source(reason)).into()
        }
        ImageWorkspaceError::InvalidSelection => "请在图片内选择区域。".into(),
        failure => error_text(failure),
    }
}

pub(super) fn describe(anchor: ImageAnchor) -> String {
    let (width, height) = anchor.frame().dimensions();
    match anchor.selection() {
        ImageSelection::Whole => format!("整图（{width} × {height} 像素）"),
        ImageSelection::Region(region) => {
            let (left, top, right, bottom) = region.bounds();
            format!(
                "图片区域（{left}, {top}）至（{right}, {bottom}），原图 {width} × {height} 像素"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_uses_full_frame_pixels_across_letterbox_and_reversed_edges() {
        let layout = Layout {
            x: 30.0,
            y: 10.0,
            width: 64.0,
            height: 128.0,
            frame: ImageFrame::new(32, 64).unwrap(),
        };
        assert_eq!(
            layout.region((70.2, 70.0), (40.4, 20.0)).unwrap().bounds(),
            (5, 5, 21, 30)
        );
        assert_eq!(
            layout
                .region((70.0, 70.0), (200.0, 200.0))
                .unwrap()
                .bounds(),
            (20, 30, 32, 64)
        );
        assert!(layout.region((70.0, 70.0), (70.0, 110.0)).is_none());
    }

    #[test]
    fn enlarged_canvas_keeps_aspect_ratio_at_the_dimension_limit() {
        let fitted = Layout {
            x: 0.0,
            y: 0.0,
            width: 2048.0,
            height: 4096.0,
            frame: ImageFrame::new(32, 64).unwrap(),
        };
        assert_eq!(fitted.enlarged(1), (2560, 5120));
        assert_eq!(fitted.enlarged(ZOOM_FACTORS.len() - 1), (4096, 8192));
    }
}
