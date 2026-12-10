//! Limited differences for the same verified inputs used in split preview.

use super::{SourceFile, preview};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, ImagePreview};
use jwm_knowledge::store::SpaceId;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const MAX_LINES: usize = 400;

pub(super) struct Pane {
    stack: gtk::Stack,
    text: gtk::TextView,
    image: gtk::Picture,
    epoch: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
}

enum Difference {
    Text(String),
    Image(ImagePreview),
}

impl Pane {
    pub(super) fn new() -> Rc<Self> {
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
        let image = gtk::Picture::builder()
            .can_shrink(true)
            .vexpand(true)
            .hexpand(true)
            .alternative_text("图像像素差异，黑色为相同，亮色为差异")
            .build();
        stack.add_named(
            &gtk::ScrolledWindow::builder().child(&text).build(),
            Some("text"),
        );
        stack.add_named(&image, Some("image"));
        Rc::new(Self {
            stack,
            text,
            image,
            epoch: Cell::default(),
            cancel: RefCell::default(),
        })
    }

    pub(super) fn widget(&self) -> &gtk::Stack {
        &self.stack
    }

    pub(super) fn cancel(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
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
                let left = preview::load(space, &left, &cancel)?;
                let right = preview::load(space, &right, &cancel)?;
                compare(&left, &right)
            })
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            pane.cancel.take();
            match result {
                Ok(Ok(Difference::Text(text))) | Ok(Err(text)) => pane.render_text(&text),
                Ok(Ok(Difference::Image(image))) => {
                    let texture = gdk::MemoryTexture::new(
                        image.width as i32,
                        image.height as i32,
                        gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(image.rgba),
                        image.width as usize * 4,
                    );
                    pane.image.set_paintable(Some(&texture));
                    pane.stack.set_visible_child_name("image");
                }
                Err(_) => pane.render_text("无法读取资料差异。"),
            }
        });
    }

    fn render_text(&self, text: &str) {
        self.image.set_paintable(None::<&gdk::Paintable>);
        self.text.buffer().set_text(text);
        self.stack.set_visible_child_name("text");
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn compare(left: &preview::Loaded, right: &preview::Loaded) -> Result<Difference, String> {
    if let (Some(left), Some(right)) = (left.comparison_text(), right.comparison_text()) {
        return Ok(Difference::Text(line_diff(left, right)));
    }
    if let (Some(left), Some(right)) = (left.comparison_image(), right.comparison_image()) {
        if (left.width, left.height) != (right.width, right.height) {
            return Err("像素差异需要两个同尺寸预览。可切回并排视图。".into());
        }
        let mut rgba = Vec::with_capacity(left.rgba.len());
        let (left_pixels, _) = left.rgba.as_chunks::<4>();
        let (right_pixels, _) = right.rgba.as_chunks::<4>();
        for (left, right) in left_pixels.iter().zip(right_pixels) {
            for channel in 0..3 {
                let composite = |pixel: &[u8]| {
                    let alpha = u16::from(pixel[3]);
                    ((u16::from(pixel[channel]) * alpha + 255 * (255 - alpha)) / 255) as u8
                };
                rgba.push(composite(left).abs_diff(composite(right)));
            }
            rgba.push(255);
        }
        return Ok(Difference::Image(ImagePreview {
            width: left.width,
            height: left.height,
            rgba,
        }));
    }
    Err("逐行差异支持文本，像素差异支持图像。音视频可在并排视图中同步播放。".into())
}

fn line_diff(before: &str, after: &str) -> String {
    let left: Vec<_> = before.lines().take(MAX_LINES + 1).collect();
    let right: Vec<_> = after.lines().take(MAX_LINES + 1).collect();
    let prefix = left.len() > MAX_LINES || right.len() > MAX_LINES;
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
    let mut result = String::from("− 左侧资料    + 右侧资料\n");
    if prefix {
        result.push_str(&format!("逐行比较前 {MAX_LINES} 行\n"));
    }
    result.push('\n');
    let (mut row, mut col) = (0, 0);
    while row < left.len() || col < right.len() {
        let (marker, line) = if row < left.len() && col < right.len() && left[row] == right[col] {
            row += 1;
            col += 1;
            ("  ", left[row - 1])
        } else if row < left.len()
            && (col == right.len()
                || runs[(row + 1) * columns + col] >= runs[row * columns + col + 1])
        {
            row += 1;
            ("− ", left[row - 1])
        } else {
            col += 1;
            ("+ ", right[col - 1])
        };
        result.push_str(marker);
        result.push_str(line);
        result.push('\n');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_diff_reports_insertions_and_removals() {
        assert!(
            line_diff("heading\nold\nend", "heading\nnew\nend")
                .ends_with("  heading\n− old\n+ new\n  end\n")
        );
        assert!(line_diff("", "added").ends_with("+ added\n"));
    }
}
