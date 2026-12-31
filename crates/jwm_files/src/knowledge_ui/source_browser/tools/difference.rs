//! Compare the same verified raster or document snapshots used in split preview.

use super::{SourceFile, preview};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, ImagePreview};
use jwm_knowledge::store::SpaceId;
use std::{
    cell::{Cell, RefCell},
    fmt::Write as _,
    rc::Rc,
    sync::Arc,
};

const MAX_LINES: usize = 400;
const MAX_COMPARE_PIXELS: u64 = 8 * 1024 * 1024;

pub(in crate::knowledge_ui) struct Pane {
    stack: gtk::Stack,
    text_tools: gtk::Box,
    text: gtk::TextView,
    changes_only: gtk::CheckButton,
    next_change: gtk::Button,
    copy: gtk::Button,
    image: gtk::Picture,
    mode: gtk::ComboBoxText,
    amount: gtk::Scale,
    caption: gtk::Label,
    scale_info: gtk::Label,
    values: [gtk::Adjustment; 3],
    lines: RefCell<Option<LineChanges>>,
    hunks: RefCell<Vec<i32>>,
    next: Cell<usize>,
    images: RefCell<Option<Arc<ImagePair>>>,
    image_working: Cell<bool>,
    image_revision: Cell<u64>,
    epoch: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
}

enum Comparison {
    Lines(LineChanges),
    Images(ImagePair),
}

#[derive(Clone, Copy)]
enum ImageMode {
    Difference,
    Wipe,
    Blend,
}

impl ImageMode {
    fn from_id(id: &str) -> Self {
        match id {
            "wipe" => Self::Wipe,
            "blend" => Self::Blend,
            _ => Self::Difference,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Difference => "差异增益",
            Self::Wipe => "分界位置",
            Self::Blend => "右图透明度",
        }
    }

    fn digits(self) -> i32 {
        match self {
            Self::Difference => 1,
            Self::Wipe | Self::Blend => 0,
        }
    }
}

impl Pane {
    pub(in crate::knowledge_ui) fn new() -> Rc<Self> {
        let stack = gtk::Stack::builder()
            .vexpand(true)
            .vhomogeneous(false)
            .build();
        let text = gtk::TextView::builder()
            .editable(false)
            .monospace(true)
            .left_margin(12)
            .right_margin(12)
            .top_margin(12)
            .bottom_margin(12)
            .build();
        text.set_widget_name("jwm-knowledge-text-diff");
        let table = text.buffer().tag_table();
        for (name, color) in [("added", "#26804b"), ("removed", "#bc3838")] {
            let tag = gtk::TextTag::builder().name(name).foreground(color).build();
            table.add(&tag);
        }
        let changes_only = gtk::CheckButton::with_label("仅显示变动");
        changes_only.set_widget_name("jwm-knowledge-diff-only");
        let next_change = gtk::Button::with_label("下一处变动");
        next_change.set_widget_name("jwm-knowledge-diff-next");
        let copy = gtk::Button::with_label("复制差异");
        copy.set_widget_name("jwm-knowledge-diff-copy");
        let text_tools = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        text_tools.append(&changes_only);
        text_tools.append(&next_change);
        text_tools.append(&copy);
        let text_page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        text_page.append(&text_tools);
        text_page.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&text)
                .build(),
        );
        stack.add_named(&text_page, Some("text"));

        let image = gtk::Picture::builder()
            .can_shrink(true)
            .vexpand(true)
            .hexpand(true)
            .alternative_text("图像对比预览")
            .build();
        image.set_widget_name("jwm-knowledge-image-comparison");
        let mode = gtk::ComboBoxText::new();
        mode.set_widget_name("jwm-knowledge-image-comparison-mode");
        crate::browser_chrome::accessible_text(&mode, "图像对比方式", None);
        mode.append(Some("difference"), "像素差异");
        mode.append(Some("wipe"), "卷帘");
        mode.append(Some("blend"), "透明叠影");
        mode.set_active_id(Some("difference"));
        let values = [
            gtk::Adjustment::new(1.0, 1.0, 5.0, 0.1, 0.5, 0.0),
            gtk::Adjustment::new(50.0, 0.0, 100.0, 1.0, 10.0, 0.0),
            gtk::Adjustment::new(50.0, 0.0, 100.0, 1.0, 10.0, 0.0),
        ];
        let amount = gtk::Scale::new(gtk::Orientation::Horizontal, Some(&values[0]));
        amount.set_widget_name("jwm-knowledge-image-comparison-amount");
        amount.set_hexpand(true);
        amount.set_draw_value(true);
        amount.set_digits(1);
        let caption = gtk::Label::new(Some(ImageMode::Difference.label()));
        crate::browser_chrome::accessible_text(&amount, ImageMode::Difference.label(), None);
        let settings = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        settings.append(&mode);
        settings.append(&caption);
        settings.append(&amount);
        let image_page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        image_page.append(&settings);
        let scale_info = gtk::Label::builder()
            .label("图像尺寸差异较大，比较画布已等比缩小。")
            .xalign(0.0)
            .visible(false)
            .build();
        scale_info.add_css_class("dim-label");
        image_page.append(&scale_info);
        image_page.append(&image);
        stack.add_named(&image_page, Some("image"));
        let pane = Rc::new(Self {
            stack,
            text_tools,
            text,
            changes_only,
            next_change,
            copy,
            image,
            mode,
            amount,
            caption,
            scale_info,
            values,
            lines: RefCell::default(),
            hunks: RefCell::default(),
            next: Cell::default(),
            images: RefCell::default(),
            image_working: Cell::default(),
            image_revision: Cell::default(),
            epoch: Cell::default(),
            cancel: RefCell::default(),
        });
        pane.bind();
        pane
    }

    fn bind(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.mode.connect_changed(move |mode| {
            if let (Some(pane), Some(id)) = (weak.upgrade(), mode.active_id()) {
                let mode = ImageMode::from_id(&id);
                pane.amount.set_adjustment(&pane.values[mode as usize]);
                pane.amount.set_digits(mode.digits());
                pane.caption.set_text(mode.label());
                crate::browser_chrome::accessible_text(&pane.amount, mode.label(), None);
                pane.request_image();
            }
        });
        let weak = Rc::downgrade(self);
        self.amount.connect_value_changed(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.request_image();
            }
        });
        let weak = Rc::downgrade(self);
        self.changes_only.connect_toggled(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.render_lines();
            }
        });
        let weak = Rc::downgrade(self);
        self.next_change.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else { return };
            let hunks = pane.hunks.borrow();
            let Some(&line) = hunks.get(pane.next.get()) else {
                return;
            };
            let buffer = pane.text.buffer();
            let Some(mut start) = buffer.iter_at_line(line) else {
                return;
            };
            let mut end = start;
            end.forward_to_line_end();
            buffer.select_range(&start, &end);
            pane.text.scroll_to_iter(&mut start, 0.05, true, 0.0, 0.25);
            pane.next_change.set_label(&format!(
                "下一处变动（{}/{}）",
                pane.next.get() + 1,
                hunks.len()
            ));
            pane.next.set((pane.next.get() + 1) % hunks.len());
        });
        let weak = Rc::downgrade(self);
        self.copy.connect_clicked(move |button| {
            if let Some(pane) = weak.upgrade()
                && let Some(lines) = pane.lines.borrow().as_ref()
            {
                button.clipboard().set_text(&lines.unified());
            }
        });
    }

    pub(in crate::knowledge_ui) fn widget(&self) -> &gtk::Stack {
        &self.stack
    }

    pub(in crate::knowledge_ui) fn cancel(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.images.take();
        self.image_revision
            .set(self.image_revision.get().wrapping_add(1));
        self.image.set_paintable(None::<&gdk::Paintable>);
    }

    pub(super) fn show(self: &Rc<Self>, space: SpaceId, left: SourceFile, right: SourceFile) {
        self.cancel();
        self.render_text("正在读取资料差异…");
        let hold = match crate::device_release::hold_transfer(&[&left.full, &right.full]) {
            Ok(hold) => hold,
            Err(message) => {
                self.render_text(message);
                return;
            }
        };
        let cancel = Cancellation::default();
        self.cancel.replace(Some(cancel.clone()));
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result = gio::spawn_blocking(move || {
                let left = preview::load_for_comparison(space, &left, &cancel)?;
                let right = preview::load_for_comparison(space, &right, &cancel)?;
                compare(&left, &right)
            })
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            pane.cancel.take();
            match result {
                Ok(Ok(Comparison::Lines(lines))) => {
                    pane.lines.replace(Some(lines));
                    pane.render_lines();
                }
                Ok(Ok(Comparison::Images(images))) => {
                    pane.scale_info.set_visible(images.scaled);
                    pane.images.replace(Some(Arc::new(images)));
                    pane.stack.set_visible_child_name("image");
                    pane.request_image();
                }
                Ok(Err(text)) => pane.render_text(&text),
                Err(_) => pane.render_text("无法读取资料差异。"),
            }
        });
    }

    fn render_text(&self, text: &str) {
        self.lines.take();
        self.text_tools.set_visible(false);
        self.text.buffer().set_text(text);
        self.stack.set_visible_child_name("text");
    }

    fn render_lines(&self) {
        let lines = self.lines.borrow();
        let Some(lines) = lines.as_ref() else { return };
        let buffer = self.text.buffer();
        buffer.set_text(lines.heading());
        let changed_only = self.changes_only.is_active();
        let mut hunks = Vec::new();
        let mut inside_change = false;
        for (kind, content) in &lines.rows {
            if *kind == LineKind::Same {
                inside_change = false;
                if changed_only {
                    continue;
                }
            } else if !inside_change {
                hunks.push(buffer.end_iter().line());
                inside_change = true;
            }
            let mut end = buffer.end_iter();
            let line = format!("{}{content}\n", kind.marker());
            if let Some(tag) = kind.tag() {
                buffer.insert_with_tags_by_name(&mut end, &line, &[tag]);
            } else {
                buffer.insert(&mut end, &line);
            }
        }
        self.next_change.set_sensitive(!hunks.is_empty());
        self.next_change.set_label("下一处变动");
        self.hunks.replace(hunks);
        self.next.set(0);
        self.text_tools.set_visible(true);
        self.stack.set_visible_child_name("text");
        self.text
            .scroll_to_iter(&mut buffer.start_iter(), 0.0, false, 0.0, 0.0);
    }

    fn request_image(self: &Rc<Self>) {
        self.image_revision
            .set(self.image_revision.get().wrapping_add(1));
        self.render_image();
    }

    fn render_image(self: &Rc<Self>) {
        if self.image_working.get() {
            return;
        }
        let Some(images) = self.images.borrow().clone() else {
            return;
        };
        self.image_working.set(true);
        let generation = self.image_revision.get();
        let mode = ImageMode::from_id(self.mode.active_id().as_deref().unwrap_or("difference"));
        let amount = self.amount.value();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let image = gio::spawn_blocking(move || images.compose(mode, amount)).await;
            let Some(pane) = weak.upgrade() else { return };
            pane.image_working.set(false);
            if pane.image_revision.get() != generation {
                pane.render_image();
                return;
            }
            if let Ok(image) = image {
                let texture = gdk::MemoryTexture::new(
                    image.width as i32,
                    image.height as i32,
                    gdk::MemoryFormat::R8g8b8a8,
                    &glib::Bytes::from_owned(image.rgba),
                    image.width as usize * 4,
                );
                pane.image.set_paintable(Some(&texture));
            }
        });
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn compare(left: &preview::Loaded, right: &preview::Loaded) -> Result<Comparison, String> {
    if let (Some(left), Some(right)) = (left.comparison_text(), right.comparison_text()) {
        return Ok(Comparison::Lines(LineChanges::new(left, right)));
    }
    if let (Some(left), Some(right)) = (left.comparison_image(), right.comparison_image()) {
        return Ok(Comparison::Images(ImagePair::new(left, right)));
    }
    Err("内容差异支持文本和图像。音视频可在并排视图中同步播放。".into())
}

struct ImagePair {
    width: u32,
    height: u32,
    scaled: bool,
    left: Vec<[u8; 3]>,
    right: Vec<[u8; 3]>,
}

impl ImagePair {
    fn new(left: &ImagePreview, right: &ImagePreview) -> Self {
        let width = left.width.max(right.width);
        let height = left.height.max(right.height);
        let area = u64::from(width) * u64::from(height);
        let scale = (MAX_COMPARE_PIXELS as f64 / area.max(1) as f64)
            .sqrt()
            .min(1.0);
        let (width, height) = (
            scaled_dimension(width, scale),
            scaled_dimension(height, scale),
        );
        Self {
            width,
            height,
            scaled: scale < 1.0,
            left: center(left, width, height, scale),
            right: center(right, width, height, scale),
        }
    }

    fn compose(&self, mode: ImageMode, amount: f64) -> ImagePreview {
        let width = self.width as usize;
        let split = (amount.clamp(0.0, 100.0) * self.width as f64 / 100.0).round() as usize;
        let alpha = (amount.clamp(0.0, 100.0) / 100.0 * 256.0).round() as u16;
        let mut rgba = Vec::with_capacity(self.left.len() * 4);
        for (index, (left, right)) in self.left.iter().zip(&self.right).enumerate() {
            let rgb = match mode {
                ImageMode::Wipe => {
                    if index % width < split {
                        *left
                    } else {
                        *right
                    }
                }
                ImageMode::Blend => std::array::from_fn(|channel| {
                    ((u16::from(left[channel]) * (256 - alpha)
                        + u16::from(right[channel]) * alpha
                        + 128)
                        / 256) as u8
                }),
                ImageMode::Difference => std::array::from_fn(|channel| {
                    (f64::from(left[channel].abs_diff(right[channel])) * amount)
                        .round()
                        .min(255.0) as u8
                }),
            };
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        ImagePreview {
            width: self.width,
            height: self.height,
            rgba,
        }
    }
}

fn scaled_dimension(size: u32, scale: f64) -> u32 {
    (f64::from(size) * scale).floor().max(1.0) as u32
}

fn center(image: &ImagePreview, width: u32, height: u32, scale: f64) -> Vec<[u8; 3]> {
    let image_width = scaled_dimension(image.width, scale);
    let image_height = scaled_dimension(image.height, scale);
    let (left, top) = ((width - image_width) / 2, (height - image_height) / 2);
    let mut flat = vec![[255; 3]; (width * height) as usize];
    for row in 0..image_height {
        let row_start = ((row + top) * width + left) as usize;
        let source_row = row * image.height / image_height;
        for col in 0..image_width {
            let source_col = col * image.width / image_width;
            let offset = ((source_row * image.width + source_col) * 4) as usize;
            let pixel = &image.rgba[offset..offset + 4];
            let alpha = u16::from(pixel[3]);
            flat[row_start + col as usize] = std::array::from_fn(|channel| {
                ((u16::from(pixel[channel]) * alpha + 255 * (255 - alpha)) / 255) as u8
            });
        }
    }
    flat
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Same,
    Added,
    Removed,
}

impl LineKind {
    fn marker(self) -> &'static str {
        match self {
            Self::Same => "  ",
            Self::Added => "+ ",
            Self::Removed => "− ",
        }
    }

    fn tag(self) -> Option<&'static str> {
        match self {
            Self::Same => None,
            Self::Added => Some("added"),
            Self::Removed => Some("removed"),
        }
    }
}

struct LineChanges {
    rows: Vec<(LineKind, String)>,
    left_count: usize,
    right_count: usize,
    truncated: bool,
}

impl LineChanges {
    fn new(before: &str, after: &str) -> Self {
        let left: Vec<_> = before.lines().take(MAX_LINES + 1).collect();
        let right: Vec<_> = after.lines().take(MAX_LINES + 1).collect();
        let truncated = left.len() > MAX_LINES || right.len() > MAX_LINES;
        let left = &left[..left.len().min(MAX_LINES)];
        let right = &right[..right.len().min(MAX_LINES)];
        let columns = right.len() + 1;
        let mut runs = vec![0u16; (left.len() + 1) * columns];
        for row in (0..left.len()).rev() {
            for col in (0..right.len()).rev() {
                let index = row * columns + col;
                runs[index] = if left[row] == right[col] {
                    runs[index + columns + 1] + 1
                } else {
                    runs[index + columns].max(runs[index + 1])
                };
            }
        }
        let mut rows = Vec::new();
        let (mut row, mut col) = (0, 0);
        while row < left.len() || col < right.len() {
            let (kind, line) = if row < left.len() && col < right.len() && left[row] == right[col] {
                row += 1;
                col += 1;
                (LineKind::Same, left[row - 1])
            } else if row < left.len()
                && (col == right.len()
                    || runs[(row + 1) * columns + col] >= runs[row * columns + col + 1])
            {
                row += 1;
                (LineKind::Removed, left[row - 1])
            } else {
                col += 1;
                (LineKind::Added, right[col - 1])
            };
            rows.push((kind, line.to_owned()));
        }
        Self {
            rows,
            left_count: left.len(),
            right_count: right.len(),
            truncated,
        }
    }

    fn heading(&self) -> &'static str {
        if self.truncated {
            "− 左侧资料    + 右侧资料 · 逐行比较前 400 行\n\n"
        } else {
            "− 左侧资料    + 右侧资料\n\n"
        }
    }

    fn unified(&self) -> String {
        let mut text = String::from("--- 左侧资料\n+++ 右侧资料\n");
        if self.truncated {
            text.push_str("# 逐行比较前 400 行\n");
        }
        let _ = writeln!(
            text,
            "@@ -{},{} +{},{} @@",
            usize::from(self.left_count > 0),
            self.left_count,
            usize::from(self.right_count > 0),
            self.right_count
        );
        for (kind, line) in &self.rows {
            let marker = match kind {
                LineKind::Same => ' ',
                LineKind::Added => '+',
                LineKind::Removed => '-',
            };
            let _ = writeln!(text, "{marker}{line}");
        }
        text
    }
}

impl Pane {
    pub(in crate::knowledge_ui) fn show_texts(&self, left: &str, right: &str) {
        self.cancel();
        self.lines.replace(Some(LineChanges::new(left, right)));
        self.render_lines();
    }
}

impl Pane {
    /// Compare the already-decoded original preview textures, without reopening
    /// either backend. Download format is GDK's native premultiplied ARGB32.
    pub(in crate::knowledge_ui) fn show_textures(
        self: &Rc<Self>,
        left: &gdk::Texture,
        right: &gdk::Texture,
    ) {
        self.cancel();
        let snapshots = [left, right].map(texture_snapshot);
        let [Ok(left), Ok(right)] = snapshots else {
            self.render_text("图片预览超过差异比较的安全大小上限。");
            return;
        };
        self.render_text("正在计算已验证图片的差异…");
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let images = gio::spawn_blocking(move || {
                ImagePair::new(&snapshot_image(left), &snapshot_image(right))
            })
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            match images {
                Ok(images) => {
                    pane.scale_info.set_visible(images.scaled);
                    pane.images.replace(Some(Arc::new(images)));
                    pane.stack.set_visible_child_name("image");
                    pane.request_image();
                }
                Err(_) => pane.render_text("无法计算图片差异。"),
            }
        });
    }
}
fn texture_snapshot(texture: &gdk::Texture) -> Result<(u32, u32, Vec<u8>), ()> {
    let width = u32::try_from(texture.width()).map_err(|_| ())?;
    let height = u32::try_from(texture.height()).map_err(|_| ())?;
    if width == 0
        || height == 0
        || width > 8192
        || height > 8192
        || u64::from(width) * u64::from(height) > MAX_COMPARE_PIXELS
    {
        return Err(());
    }
    let mut bytes = vec![0; width as usize * height as usize * 4];
    texture.download(&mut bytes, width as usize * 4);
    Ok((width, height, bytes))
}
fn snapshot_image((width, height, mut pixels): (u32, u32, Vec<u8>)) -> ImagePreview {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        #[cfg(target_endian = "little")]
        let (r, g, b, a) = (pixel[2], pixel[1], pixel[0], pixel[3]);
        #[cfg(target_endian = "big")]
        let (r, g, b, a) = (pixel[1], pixel[2], pixel[3], pixel[0]);
        // Existing image comparison uses a white matte. Composite directly from
        // premultiplied channels, retaining exactly the displayed alpha result.
        pixel.copy_from_slice(&[
            r.saturating_add(255 - a),
            g.saturating_add(255 - a),
            b.saturating_add(255 - a),
            255,
        ]);
    }
    ImagePreview {
        width,
        height,
        rgba: pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_diff_reports_insertions_and_removals() {
        let changes = LineChanges::new("heading\nold\nend", "heading\nnew\nend");
        assert!(changes.unified().ends_with(" heading\n-old\n+new\n end\n"));
        assert!(
            LineChanges::new("", "added")
                .unified()
                .contains("@@ -0,0 +1,1 @@\n+added\n")
        );
    }

    #[test]
    fn image_modes_align_sizes_and_render_wipe_blend_and_gain() {
        let left = ImagePreview {
            width: 2,
            height: 1,
            rgba: vec![0, 80, 0, 255, 10, 0, 0, 255],
        };
        let right = ImagePreview {
            width: 1,
            height: 1,
            rgba: vec![40, 120, 0, 255],
        };
        let images = ImagePair::new(&left, &right);
        assert_eq!(
            images.compose(ImageMode::Wipe, 50.0).rgba,
            [0, 80, 0, 255, 255, 255, 255, 255]
        );
        assert_eq!(
            &images.compose(ImageMode::Blend, 50.0).rgba[..4],
            &[20, 100, 0, 255]
        );
        assert_eq!(
            images.compose(ImageMode::Difference, 2.0).rgba,
            [80, 80, 0, 255, 255, 255, 255, 255]
        );
    }
}
