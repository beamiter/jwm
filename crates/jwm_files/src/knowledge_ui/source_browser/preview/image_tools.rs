//! Inspect an already verified raster without changing its original pixels.

use gtk4::{self as gtk, cairo, gdk, glib, prelude::*};
use jwm_file_core::ImagePreview;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const MAX_CANVAS: f64 = 32_768.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Background {
    #[default]
    Checker,
    Light,
    Dark,
}

struct Raster {
    surface: cairo::ImageSurface,
    texture: gdk::Texture,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy)]
struct Geometry {
    x: f64,
    y: f64,
    scale: f64,
    width: f64,
    height: f64,
}

impl Geometry {
    fn new(width: i32, height: i32, raster: &Raster, rotation: u8, zoom: Option<f64>) -> Self {
        let (rw, rh) = oriented_size(raster.width, raster.height, rotation);
        let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
        let scale = zoom
            .unwrap_or_else(|| (w / f64::from(rw)).min(h / f64::from(rh)))
            .clamp(0.001, (MAX_CANVAS / f64::from(rw.max(rh))).min(4.0));
        let (width, height) = (f64::from(rw) * scale, f64::from(rh) * scale);
        Self {
            x: (w - width) / 2.0,
            y: (h - height) / 2.0,
            scale,
            width,
            height,
        }
    }
}

pub(in crate::knowledge_ui) struct Pane {
    page: gtk::Box,
    canvas: gtk::DrawingArea,
    scroll: gtk::ScrolledWindow,
    zoom: gtk::ComboBoxText,
    rotate: gtk::Button,
    grid: gtk::CheckButton,
    background: gtk::ComboBoxText,
    copy: gtk::Button,
    status: gtk::Label,
    raster: RefCell<Option<Raster>>,
    rotation: Cell<u8>,
    zoom_factor: Cell<Option<f64>>,
    rebuilding: Cell<bool>,
    pan_start: Cell<Option<(f64, f64)>>,
}

impl Pane {
    pub(in crate::knowledge_ui) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        page.set_widget_name("jwm-knowledge-image-inspector");
        page.set_vexpand(true);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let zoom_out = icon("zoom-out-symbolic", "缩小图片");
        let zoom_in = icon("zoom-in-symbolic", "放大图片");
        let zoom = gtk::ComboBoxText::new();
        zoom.set_widget_name("jwm-knowledge-image-zoom");
        crate::browser_chrome::accessible_text(&zoom, "图片缩放", None);
        zoom.append(Some("fit"), "适应窗口");
        for value in [50, 100, 150, 200] {
            zoom.append(Some(&value.to_string()), &format!("{value}%"));
        }
        zoom.set_active_id(Some("fit"));
        let rotate = icon("object-rotate-right-symbolic", "顺时针旋转图片 90°");
        rotate.set_widget_name("jwm-knowledge-image-rotate");
        let copy = icon("edit-copy-symbolic", "复制原始图片");
        copy.set_widget_name("jwm-knowledge-image-copy");
        toolbar.append(&zoom_out);
        toolbar.append(&zoom);
        toolbar.append(&zoom_in);
        toolbar.append(&rotate);
        toolbar.append(&copy);
        page.append(&toolbar);
        let options = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let background = gtk::ComboBoxText::new();
        background.set_widget_name("jwm-knowledge-image-background");
        crate::browser_chrome::accessible_text(&background, "图片底色", None);
        for (id, label) in [
            ("checker", "棋盘格"),
            ("light", "浅色底"),
            ("dark", "深色底"),
        ] {
            background.append(Some(id), label);
        }
        background.set_active_id(Some("checker"));
        let grid = gtk::CheckButton::with_label("像素网格");
        grid.set_widget_name("jwm-knowledge-image-grid");
        grid.set_tooltip_text(Some("放大至 200% 或更高时显示逐像素网格"));
        options.append(&background);
        options.append(&grid);
        page.append(&options);
        let canvas = gtk::DrawingArea::builder()
            .hexpand(true)
            .vexpand(true)
            .focusable(true)
            .build();
        canvas.set_widget_name("jwm-knowledge-source-preview-image");
        crate::browser_chrome::accessible_text(
            &canvas,
            "来源图片预览",
            Some("拖动平移，Ctrl+滚轮缩放"),
        );
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .hexpand(true)
            .vexpand(true)
            .child(&canvas)
            .build();
        page.append(&scroll);
        let status = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .build();
        status.set_widget_name("jwm-knowledge-image-inspector-status");
        status.add_css_class("dim-label");
        page.append(&status);
        let pane = Rc::new(Self {
            page,
            canvas,
            scroll,
            zoom,
            rotate,
            grid,
            background,
            copy,
            status,
            raster: RefCell::default(),
            rotation: Cell::default(),
            zoom_factor: Cell::new(None),
            rebuilding: Cell::default(),
            pan_start: Cell::new(None),
        });
        pane.bind(&zoom_out, &zoom_in);
        pane.clear();
        pane
    }

    pub(in crate::knowledge_ui) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(in crate::knowledge_ui) fn clear(&self) {
        self.raster.take();
        self.pan_start.set(None);
        self.rotation.set(0);
        self.zoom_factor.set(None);
        self.rebuilding.set(true);
        self.zoom.set_active_id(Some("fit"));
        self.grid.set_active(false);
        self.rebuilding.set(false);
        self.canvas.set_content_width(1);
        self.canvas.set_content_height(1);
        self.page.set_sensitive(false);
        self.status.set_text("");
        self.canvas.queue_draw();
    }

    pub(in crate::knowledge_ui) fn show(&self, image: ImagePreview) {
        self.clear();
        let surface = match surface(&image) {
            Ok(surface) => surface,
            Err(error) => {
                self.status.set_text(&format!("无法显示图片。{error}"));
                return;
            }
        };
        let texture = gdk::MemoryTexture::new(
            image.width as i32,
            image.height as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(image.rgba),
            image.width as usize * 4,
        );
        self.raster.replace(Some(Raster {
            surface,
            texture: texture.upcast(),
            width: image.width,
            height: image.height,
        }));
        self.page.set_sensitive(true);
        self.update_layout();
    }

    fn bind(self: &Rc<Self>, zoom_out: &gtk::Button, zoom_in: &gtk::Button) {
        let weak = Rc::downgrade(self);
        self.canvas.set_draw_func(move |_, cr, width, height| {
            let Some(pane) = weak.upgrade() else { return };
            let background = pane.background();
            if let Some(raster) = pane.raster.borrow().as_ref() {
                draw(
                    cr,
                    width,
                    height,
                    raster,
                    pane.rotation.get(),
                    pane.zoom_factor.get(),
                    background,
                    pane.grid.is_active(),
                );
            } else {
                fill_background(cr, width, height, background);
            }
        });
        let weak = Rc::downgrade(self);
        self.zoom.connect_changed(move |choice| {
            let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) else {
                return;
            };
            let Some(id) = choice.active_id() else { return };
            pane.zoom_factor
                .set(id.parse::<f64>().ok().map(|value| value / 100.0));
            pane.update_layout();
        });
        for (button, direction) in [(zoom_out, -0.25), (zoom_in, 0.25)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.zoom_step(direction);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.rotate.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.rotation.set((pane.rotation.get() + 1) % 4);
                pane.update_layout();
            }
        });
        for widget in [
            self.grid.upcast_ref::<gtk::Widget>(),
            self.background.upcast_ref(),
        ] {
            let weak = Rc::downgrade(self);
            widget.connect_notify_local(
                Some(if widget.is::<gtk::CheckButton>() {
                    "active"
                } else {
                    "active-id"
                }),
                move |_, _| {
                    if let Some(pane) = weak.upgrade() {
                        pane.canvas.queue_draw();
                    }
                },
            );
        }
        let weak = Rc::downgrade(self);
        self.copy.connect_clicked(move |button| {
            if let Some(pane) = weak.upgrade()
                && let Some(raster) = pane.raster.borrow().as_ref()
            {
                button.clipboard().set_texture(&raster.texture);
                pane.status.set_text("已复制原始尺寸图片。");
            }
        });
        for adjustment in [self.scroll.hadjustment(), self.scroll.vadjustment()] {
            let weak = Rc::downgrade(self);
            adjustment.connect_page_size_notify(move |_| {
                if let Some(pane) = weak.upgrade()
                    && pane.zoom_factor.get().is_none()
                {
                    pane.canvas.queue_draw();
                }
            });
        }
        let drag = gtk::GestureDrag::new();
        drag.set_button(1);
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin(move |_, _, _| {
            if let Some(pane) = weak.upgrade() {
                pane.pan_start.set(Some((
                    pane.scroll.hadjustment().value(),
                    pane.scroll.vadjustment().value(),
                )));
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |_, x, y| {
            if let Some(pane) = weak.upgrade()
                && let Some((sx, sy)) = pane.pan_start.get()
            {
                pane.scroll.hadjustment().set_value(sx - x);
                pane.scroll.vadjustment().set_value(sy - y);
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |_, _, _| {
            if let Some(pane) = weak.upgrade() {
                pane.pan_start.set(None);
            }
        });
        self.canvas.add_controller(drag);
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let weak = Rc::downgrade(self);
        wheel.connect_scroll(move |controller, _, y| {
            if controller
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK)
            {
                if let Some(pane) = weak.upgrade() {
                    pane.zoom_step(if y > 0.0 { -0.25 } else { 0.25 });
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.canvas.add_controller(wheel);
    }

    fn background(&self) -> Background {
        match self.background.active_id().as_deref() {
            Some("light") => Background::Light,
            Some("dark") => Background::Dark,
            _ => Background::Checker,
        }
    }

    fn zoom_step(&self, step: f64) {
        let raster = self.raster.borrow();
        let Some(raster) = raster.as_ref() else {
            return;
        };
        let current = self.zoom_factor.get().unwrap_or_else(|| {
            Geometry::new(
                self.canvas.width(),
                self.canvas.height(),
                raster,
                self.rotation.get(),
                None,
            )
            .scale
        });
        let factor = (current + step).clamp(0.25, 4.0);
        self.zoom_factor.set(Some(factor));
        let id = (factor * 100.0).round().to_string();
        self.rebuilding.set(true);
        if !self.zoom.set_active_id(Some(&id)) {
            self.zoom.remove_all();
            self.zoom.append(Some("fit"), "适应窗口");
            for value in [50, 100, 150, 200] {
                self.zoom
                    .append(Some(&value.to_string()), &format!("{value}%"));
            }
            self.zoom.append(Some(&id), &format!("{id}%"));
            self.zoom.set_active_id(Some(&id));
        }
        self.rebuilding.set(false);
        self.update_layout();
    }

    fn update_layout(&self) {
        let raster = self.raster.borrow();
        let Some(raster) = raster.as_ref() else {
            return;
        };
        let (width, height) = oriented_size(raster.width, raster.height, self.rotation.get());
        let (cw, ch) = self.zoom_factor.get().map_or((1, 1), |scale| {
            let scale = scale.min(MAX_CANVAS / f64::from(width.max(height)));
            (
                (f64::from(width) * scale).ceil() as i32,
                (f64::from(height) * scale).ceil() as i32,
            )
        });
        self.canvas.set_content_width(cw);
        self.canvas.set_content_height(ch);
        self.scroll.hadjustment().set_value(0.0);
        self.scroll.vadjustment().set_value(0.0);
        let scale = self.zoom_factor.get().map_or_else(
            || "适应窗口".to_owned(),
            |scale| format!("{:.0}%", scale * 100.0),
        );
        self.status.set_text(&format!(
            "{} × {} 像素 · {scale} · {}°",
            raster.width,
            raster.height,
            u16::from(self.rotation.get()) * 90
        ));
        self.canvas.queue_draw();
    }
}

fn icon(name: &str, label: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(name);
    button.set_tooltip_text(Some(label));
    crate::browser_chrome::accessible_text(&button, label, None);
    button
}

fn oriented_size(width: u32, height: u32, rotation: u8) -> (u32, u32) {
    if rotation.is_multiple_of(2) {
        (width, height)
    } else {
        (height, width)
    }
}

fn surface(image: &ImagePreview) -> Result<cairo::ImageSurface, cairo::Error> {
    let mut pixels = Vec::with_capacity(image.rgba.len());
    for rgba in image.rgba.as_chunks::<4>().0 {
        let alpha = u32::from(rgba[3]);
        let channel = |value| ((u32::from(value) * alpha + 127) / 255) as u8;
        let pixel = u32::from_be_bytes([
            rgba[3],
            channel(rgba[0]),
            channel(rgba[1]),
            channel(rgba[2]),
        ]);
        pixels.extend_from_slice(&pixel.to_ne_bytes());
    }
    cairo::ImageSurface::create_for_data(
        pixels,
        cairo::Format::ARgb32,
        image.width as i32,
        image.height as i32,
        image.width as i32 * 4,
    )
}

fn fill_background(cr: &cairo::Context, width: i32, height: i32, background: Background) {
    let base = match background {
        Background::Checker => 0.92,
        Background::Light => 1.0,
        Background::Dark => 0.10,
    };
    cr.set_source_rgb(base, base, base);
    let _ = cr.paint();
    if background == Background::Checker {
        cr.set_source_rgb(0.78, 0.78, 0.78);
        let step = 12;
        let (x0, y0, x1, y1) =
            cr.clip_extents()
                .unwrap_or((0.0, 0.0, f64::from(width), f64::from(height)));
        let start_x = (x0.max(0.0) as i32 / step as i32) * step as i32;
        let start_y = (y0.max(0.0) as i32 / step as i32) * step as i32;
        for y in (start_y..(y1.ceil() as i32).min(height).max(0)).step_by(step) {
            for x in (start_x..(x1.ceil() as i32).min(width).max(0)).step_by(step) {
                if ((x / step as i32) + (y / step as i32)) % 2 == 0 {
                    cr.rectangle(f64::from(x), f64::from(y), step as f64, step as f64);
                }
            }
        }
        let _ = cr.fill();
    }
}

fn draw(
    cr: &cairo::Context,
    width: i32,
    height: i32,
    raster: &Raster,
    rotation: u8,
    zoom: Option<f64>,
    background: Background,
    grid: bool,
) {
    fill_background(cr, width, height, background);
    let layout = Geometry::new(width, height, raster, rotation, zoom);
    let _ = cr.save();
    cr.rectangle(layout.x, layout.y, layout.width, layout.height);
    cr.clip();
    cr.translate(layout.x, layout.y);
    cr.scale(layout.scale, layout.scale);
    match rotation % 4 {
        1 => {
            cr.translate(f64::from(raster.height), 0.0);
            cr.rotate(std::f64::consts::FRAC_PI_2);
        }
        2 => {
            cr.translate(f64::from(raster.width), f64::from(raster.height));
            cr.rotate(std::f64::consts::PI);
        }
        3 => {
            cr.translate(0.0, f64::from(raster.width));
            cr.rotate(-std::f64::consts::FRAC_PI_2);
        }
        _ => {}
    }
    let _ = cr.set_source_surface(&raster.surface, 0.0, 0.0);
    cr.source().set_filter(if layout.scale >= 1.0 {
        cairo::Filter::Nearest
    } else {
        cairo::Filter::Good
    });
    let _ = cr.paint();
    if grid && layout.scale >= 2.0 {
        cr.set_source_rgba(0.1, 0.4, 0.9, 0.6);
        cr.set_line_width(1.0 / layout.scale);
        if let Ok((x0, y0, x1, y1)) = cr.clip_extents() {
            for x in (x0.floor().max(0.0) as u32)..=(x1.ceil().min(f64::from(raster.width)) as u32)
            {
                cr.move_to(f64::from(x), 0.0);
                cr.line_to(f64::from(x), f64::from(raster.height));
            }
            for y in (y0.floor().max(0.0) as u32)..=(y1.ceil().min(f64::from(raster.height)) as u32)
            {
                cr.move_to(0.0, f64::from(y));
                cr.line_to(f64::from(raster.width), f64::from(y));
            }
            let _ = cr.stroke();
        }
    }
    let _ = cr.restore();
}

impl Pane {
    pub(in crate::knowledge_ui) fn comparison_texture(&self) -> Option<gdk::Texture> {
        self.raster
            .borrow()
            .as_ref()
            .map(|raster| raster.texture.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn fixture(width: u32, height: u32) -> ImagePreview {
        let mut rgba = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let rgb = match (x < width / 2, y < height / 2) {
                    (true, true) => [255, 0, 0],
                    (false, true) => [0, 255, 0],
                    (true, false) => [0, 0, 255],
                    (false, false) => [255, 255, 0],
                };
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        ImagePreview {
            width,
            height,
            rgba,
        }
    }

    fn wait(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "image inspector native state did not settle"
            );
            for _ in 0..16 {
                if !glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn read_pixel(surface: &mut cairo::ImageSurface, x: usize, y: usize) -> [u8; 4] {
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        let pixel = u32::from_ne_bytes(
            data[y * stride + x * 4..y * stride + x * 4 + 4]
                .try_into()
                .unwrap(),
        );
        pixel.to_be_bytes()
    }

    #[test]
    fn cairo_surface_retains_alpha_and_orientation_geometry_is_bounded() {
        let image = ImagePreview {
            width: 1,
            height: 1,
            rgba: vec![200, 100, 50, 128],
        };
        let mut image_surface = surface(&image).unwrap();
        assert_eq!(read_pixel(&mut image_surface, 0, 0), [128, 100, 50, 25]);
        assert_eq!(oriented_size(640, 360, 1), (360, 640));
        assert_eq!(oriented_size(640, 360, 3), (360, 640));
    }

    #[test]
    #[ignore = "requires an isolated native GTK display"]
    fn native_image_controls_rotate_pixels_zoom_scroll_and_copy_original() {
        gtk::init().unwrap();
        let pane = Pane::new();
        let window = gtk::Window::builder()
            .child(pane.widget())
            .default_width(420)
            .default_height(420)
            .build();
        window.present();
        pane.show(fixture(640, 360));
        wait(|| pane.canvas.is_mapped() && pane.canvas.width() > 0 && pane.canvas.height() > 0);
        pane.zoom.set_active_id(Some("200"));
        wait(|| {
            pane.canvas.width() >= 1280
                && pane.scroll.hadjustment().upper() > pane.scroll.hadjustment().page_size()
        });
        assert_eq!(pane.canvas.content_width(), 1280);
        pane.rotate.emit_clicked();
        wait(|| pane.canvas.content_width() == 720 && pane.canvas.content_height() == 1280);
        pane.grid.set_active(true);
        pane.background.set_active_id(Some("dark"));
        assert_eq!(pane.background(), Background::Dark);
        pane.grid.set_active(false);
        {
            let raster = pane.raster.borrow();
            let raster = raster.as_ref().unwrap();
            let mut output = cairo::ImageSurface::create(cairo::Format::ARgb32, 360, 640).unwrap();
            {
                let context = cairo::Context::new(&output).unwrap();
                draw(
                    &context,
                    360,
                    640,
                    raster,
                    1,
                    Some(1.0),
                    Background::Dark,
                    false,
                );
            }
            assert_eq!(read_pixel(&mut output, 90, 160), [255, 0, 0, 255]);
            assert_eq!(read_pixel(&mut output, 270, 160), [255, 255, 0, 0]);
            assert_eq!(read_pixel(&mut output, 90, 480), [255, 255, 255, 0]);
            assert_eq!(read_pixel(&mut output, 270, 480), [255, 0, 255, 0]);
        }
        let image = gtk::WidgetPaintable::new(Some(&pane.canvas));
        let rendered = RefCell::new(None);
        wait(|| {
            let snapshot = gtk::Snapshot::new();
            image.snapshot(
                &snapshot,
                f64::from(pane.canvas.width()),
                f64::from(pane.canvas.height()),
            );
            rendered.replace(snapshot.to_node());
            rendered.borrow().is_some()
        });
        let node = rendered.take().unwrap();
        let renderer = window.renderer().unwrap();
        let pixels = renderer.render_texture(
            &node,
            Some(&gtk::graphene::Rect::new(0.0, 0.0, 120.0, 120.0)),
        );
        assert_eq!((pixels.width(), pixels.height()), (120, 120));
        pane.copy.emit_clicked();
        let texture = glib::MainContext::default()
            .block_on(pane.copy.clipboard().read_texture_future())
            .unwrap()
            .unwrap();
        assert_eq!((texture.width(), texture.height()), (640, 360));
        pane.zoom.set_active_id(Some("fit"));
        wait(|| pane.canvas.content_width() == 1 && pane.canvas.content_height() == 1);
        pane.clear();
        assert!(pane.raster.borrow().is_none());
        window.close();
    }
}
