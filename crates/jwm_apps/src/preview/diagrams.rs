//! Flow layout for Pango text, top-level Mermaid fences and local images.
use super::*;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, channel},
};
enum Block {
    Text(pango::Layout),
    Picture(usize),
    Diagram {
        code: String,
        fallback: pango::Layout,
        image: Option<cairo::ImageSurface>,
        done: bool,
    },
}
struct Job {
    index: usize,
    result: Receiver<Result<jwm_content_mermaid::Frame, String>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
pub(super) struct Diagrams {
    pub revision: u64,
    pub(super) ready: crate::worker_wake::Registration,
    key: Option<ui::TextLayoutKey>,
    width: f64,
    scale: f64,
    blocks: Vec<Block>,
    job: Option<Job>,
    bytes: usize,
}
fn fences(source: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let mut output = Vec::new();
    let mut depth = 0;
    let mut active = None::<(std::ops::Range<usize>, String)>;
    for (event, range) in
        Parser::new_ext(source, Options::ENABLE_TABLES | Options::ENABLE_MATH).into_offset_iter()
    {
        match event {
            Event::Start(tag) => {
                if depth == 0
                    && let Tag::CodeBlock(CodeBlockKind::Fenced(info)) = &tag
                    && info.trim().eq_ignore_ascii_case("mermaid")
                    && output.len() < 4
                {
                    active = Some((range, String::new()));
                }
                depth += 1;
            }
            Event::Text(text) => {
                if let Some((_, code)) = &mut active {
                    code.push_str(&text);
                }
            }
            Event::End(tag) => {
                depth -= 1;
                if depth == 0
                    && tag == TagEnd::CodeBlock
                    && let Some((mut extent, code)) = active.take()
                {
                    extent.end = extent.end.max(range.end);
                    output.push((extent, code));
                }
            }
            _ => (),
        }
    }
    output
}
fn text(cr: &cairo::Context, source: &str, width: f64) -> pango::Layout {
    let layout = ui::layout(cr, "", 15., width, true);
    layout.set_markup(&markup(source));
    layout
}
impl Diagrams {
    pub fn new(
        cr: &cairo::Context,
        width: f64,
        source: &str,
        revision: u64,
        pictures: &mut images::Pictures,
    ) -> Option<Self> {
        if source.len() > MAX_PREVIEW_BYTES {
            pictures.clear();
            return None;
        }
        let mut ranges: Vec<_> = fences(source)
            .into_iter()
            .map(|(range, code)| {
                let fallback = text(cr, &source[range.clone()], width);
                (
                    range,
                    Block::Diagram {
                        code,
                        fallback,
                        image: None,
                        done: false,
                    },
                )
            })
            .collect();
        ranges.extend(
            pictures
                .refresh(source)
                .into_iter()
                .map(|(range, i)| (range, Block::Picture(i))),
        );
        ranges.sort_by_key(|(range, _)| range.start);
        if ranges.is_empty() {
            return None;
        }
        let mut blocks = Vec::new();
        let mut start = 0;
        for (range, block) in ranges {
            if start < range.start {
                blocks.push(Block::Text(text(cr, &source[start..range.start], width)));
            }
            blocks.push(block);
            start = range.end;
        }
        if start < source.len() {
            blocks.push(Block::Text(text(cr, &source[start..], width)));
        }
        let matrix = cr.matrix();
        let (device_x, device_y) = cr.target().device_scale();
        let scale = (device_x.abs() * matrix.xx().hypot(matrix.yx()))
            .max(device_y.abs() * matrix.xy().hypot(matrix.yy()))
            .clamp(0.5, 4.);
        let mut result = Self {
            revision,
            ready: Default::default(),
            key: ui::TextLayoutKey::for_draw(cr, width),
            width,
            scale,
            blocks,
            job: None,
            bytes: 0,
        };
        result.start();
        Some(result)
    }
    pub fn current(&self, cr: &cairo::Context, width: f64, revision: u64) -> bool {
        self.revision == revision
            && self.width == width
            && self.key == ui::TextLayoutKey::for_draw(cr, width)
    }
    fn start(&mut self) {
        if self.job.is_some() {
            return;
        }
        let Some((index, code)) =
            self.blocks
                .iter()
                .enumerate()
                .find_map(|(i, block)| match block {
                    Block::Diagram {
                        code, done: false, ..
                    } => Some((i, code.clone())),
                    _ => None,
                })
        else {
            return;
        };
        let width = (self.width * self.scale).ceil().clamp(32., 2048.) as u32;
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (tx, rx) = channel();
        let ready = self.ready.notifier();
        match std::thread::Builder::new()
            .name("notes-mermaid".into())
            .spawn(move || {
                ready.publish(tx, jwm_content_mermaid::render(&code, width, &flag));
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    index,
                    result: rx,
                    cancel,
                })
            }
            Err(_) => {
                if let Block::Diagram { done, .. } = &mut self.blocks[index] {
                    *done = true;
                }
            }
        }
    }
    pub fn poll(&mut self) -> bool {
        let result = self
            .job
            .as_ref()
            .and_then(|job| match job.result.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err("worker unavailable".into()))
                }
                Err(_) => None,
            });
        let Some(result) = result else {
            self.start();
            return false;
        };
        let job = self.job.take().unwrap();
        if let Block::Diagram { image, done, .. } = &mut self.blocks[job.index] {
            *done = true;
            if let Ok(frame) = result
                && self.bytes + frame.pixels.len() <= 24 * 1024 * 1024
            {
                let bytes = frame.pixels.len();
                if let Ok(surface) = cairo::ImageSurface::create_for_data(
                    frame.pixels,
                    cairo::Format::ARgb32,
                    frame.width as i32,
                    frame.height as i32,
                    frame.width as i32 * 4,
                ) {
                    self.bytes += bytes;
                    *image = Some(surface);
                }
            }
        }
        self.start();
        true
    }
    fn block_height(&self, block: &Block, pictures: &images::Pictures) -> f64 {
        match block {
            Block::Picture(i) => pictures.height(*i, self.width),
            Block::Text(layout) => f64::from(layout.pixel_size().1),
            Block::Diagram {
                fallback, image, ..
            } => {
                image.as_ref().map_or_else(
                    || f64::from(fallback.pixel_size().1),
                    |image| f64::from(image.height()) / self.scale,
                ) + 16.
            }
        }
    }

    pub fn height(&self, pictures: &images::Pictures) -> f64 {
        self.blocks
            .iter()
            .map(|block| self.block_height(block, pictures))
            .sum()
    }

    pub fn image_top(&self, pictures: &images::Pictures, offset: usize) -> Option<f64> {
        let mut top = 0.;
        for block in &self.blocks {
            if let Block::Picture(index) = block
                && pictures.starts_at(*index, offset)
            {
                return Some(top);
            }
            top += self.block_height(block, pictures);
        }
        None
    }

    pub fn draw(
        &self,
        cr: &cairo::Context,
        area: Rect,
        scroll: f64,
        pictures: &mut images::Pictures,
    ) {
        let x = area.x;
        let mut y = area.y - scroll;
        for block in &self.blocks {
            match block {
                Block::Picture(index) => pictures.draw(*index, cr, area, y),
                Block::Text(layout) => {
                    cr.move_to(x, y);
                    ui::color(cr, ui::text_color());
                    pangocairo::functions::show_layout(cr, layout);
                }
                Block::Diagram {
                    fallback, image, ..
                } => {
                    if let Some(image) = image {
                        let _ = cr.save();
                        cr.translate(x, y);
                        cr.scale(1. / self.scale, 1. / self.scale);
                        let _ = cr.set_source_surface(image, 0., 0.);
                        let _ = cr.paint();
                        let _ = cr.restore();
                    } else {
                        cr.move_to(x, y);
                        ui::color(cr, ui::text_color());
                        pangocairo::functions::show_layout(cr, fallback);
                    }
                }
            }
            y += self.block_height(block, pictures);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ast_fences_preserve_nested_and_inline_examples_as_source() {
        assert!(fences("` ```mermaid `\n").is_empty());
        assert!(fences("> ```mermaid\n> flowchart LR\n> A-->B\n> ```\n").is_empty());
        let source = "before\n\n```mermaid\nflowchart LR\n A-->B\n```\n\nafter";
        let found = fences(source);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, "flowchart LR\n A-->B\n");
        assert!(source[found[0].0.clone()].starts_with("```mermaid"));
        assert!(fences(&"```mermaid\nA\n```\n\n".repeat(6)).len() == 4);
    }
    #[test]
    fn revision_disable_width_and_scale_retire_worker_and_raster_state() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let source = "```mermaid\nflowchart LR\n A-->B\n```";
        let mut preview = Preview {
            enabled: true,
            ..Default::default()
        };
        preview.draw(&cr, Rect::new(0., 0., 300., 300.), source, 1);
        let diagrams = preview.diagrams.as_mut().unwrap();
        let job = diagrams.job.take().unwrap();
        let flag = job.cancel.clone();
        drop(job);
        assert!(flag.load(Ordering::Relaxed));
        // Inject a completed transport frame to test cache identity independently of
        // the real renderer, which is exercised by the native process fixtures.
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        diagrams.job = Some(Job {
            index: 0,
            result: rx,
            cancel: cancel.clone(),
        });
        tx.send(Ok(jwm_content_mermaid::Frame {
            width: 300,
            height: 150,
            pixels: vec![255; 300 * 150 * 4],
        }))
        .unwrap();
        assert!(preview.poll(1));
        let bytes = preview.diagrams.as_ref().unwrap().bytes;
        assert_eq!(bytes, 300 * 150 * 4);
        preview.draw(&cr, Rect::new(0., 0., 300., 300.), source, 1);
        assert_eq!(preview.diagrams.as_ref().unwrap().bytes, bytes);
        preview.draw(&cr, Rect::new(0., 0., 200., 300.), source, 1);
        assert_eq!(preview.diagrams.as_ref().unwrap().bytes, 0);
        surface.set_device_scale(2., 2.);
        preview.draw(&cr, Rect::new(0., 0., 200., 300.), source, 1);
        assert_eq!(preview.diagrams.as_ref().unwrap().scale, 2.);
        let pending = preview
            .diagrams
            .as_ref()
            .unwrap()
            .job
            .as_ref()
            .unwrap()
            .cancel
            .clone();
        assert!(!preview.poll(2));
        assert!(pending.load(Ordering::Relaxed));
        assert!(preview.diagrams.is_none());
        preview.draw(&cr, Rect::new(0., 0., 200., 300.), source, 2);
        preview.enabled = false;
        preview.poll(2);
        assert!(preview.diagrams.is_none());
    }
}
