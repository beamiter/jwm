//! In-document pictures use verified notebook objects or constrained, relative
//! Markdown images. No file access occurs while parsing or painting a frame.
use crate::{
    notes::attachments,
    notes_media::links,
    ui::{self, Rect},
    viewer,
};
use jwm_content_core::FileVersion;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
};

const MAX_PICTURES: usize = 16;
const MAX_RASTER: usize = 48 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Scope {
    pub root: PathBuf,
    pub identity: (u64, u64),
    pub note: PathBuf,
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum Source {
    Attachment(String),
    Local(PathBuf),
}

struct Picture {
    range: Range<usize>,
    source: Source,
    label: String,
}

impl Scope {
    fn pictures(&self, text: &str) -> Vec<Picture> {
        let mut pictures = Vec::new();
        let mut candidate = None;
        let mut label = String::new();
        let options = Options::ENABLE_TABLES
            | Options::ENABLE_MATH
            | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
        for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
            match event {
                Event::Start(tag @ (Tag::Link { .. } | Tag::Image { .. })) => {
                    let image = matches!(tag, Tag::Image { .. });
                    let (Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) = tag else {
                        unreachable!()
                    };
                    let source = attachments::image_digest(&self.root, &self.note, &dest_url)
                        .map(Source::Attachment)
                        .or_else(|| {
                            if image {
                                links::relative_image(&dest_url).map(Source::Local)
                            } else {
                                None
                            }
                        });
                    candidate = source.map(|source| (range, source, image));
                    label.clear();
                }
                Event::Text(s) | Event::Code(s) if candidate.is_some() && label.len() <= 1024 => {
                    label.push_str(&s)
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    let Some((mut extent, source, image)) = candidate.take() else {
                        continue;
                    };
                    // Earlier versions inserted a regular link with the original
                    // escaped filename instead of an image tag.
                    if !image && !crate::image_path(Path::new(&label)) {
                        continue;
                    }
                    extent.end = extent.end.max(range.end);
                    let name = if label.trim().is_empty() {
                        "图片".to_owned()
                    } else {
                        label.chars().take(160).collect()
                    };
                    pictures.push(Picture {
                        range: extent,
                        source,
                        label: name,
                    });
                    if pictures.len() == MAX_PICTURES {
                        break;
                    }
                }
                _ => (),
            }
        }
        pictures
    }

    fn decode(
        &self,
        source: &Source,
        cancel: &AtomicBool,
    ) -> Result<viewer::PreparedImage, String> {
        let (file, version, hint) = match source {
            Source::Attachment(digest) => {
                let (file, version) =
                    attachments::verified_image(&self.root, self.identity, digest, cancel)?;
                (file, version, Path::new("attachment"))
            }
            Source::Local(relative) => {
                let file = links::open_file(&self.note, relative)?;
                let meta = file.metadata().map_err(|e| e.to_string())?;
                if !meta.is_file() || meta.len() > 64 * 1024 * 1024 {
                    return Err("请选择不超过 64 MiB 的图片文件。".into());
                }
                (file, FileVersion::from(&meta), relative.as_path())
            }
        };
        let pixels = viewer::preview_from_file(&file, hint, cancel)?;
        if FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != version {
            return Err("图片读取期间发生了变化。".into());
        }
        Ok(pixels)
    }
}

struct Job {
    key: Source,
    result: Receiver<Result<viewer::PreparedImage, String>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Pictures {
    scope: Option<Scope>,
    rows: Vec<Picture>,
    // The same attachment may appear multiple times or move during editing.
    frames: HashMap<Source, Result<cairo::ImageSurface, String>>,
    job: Option<Job>,
    pub hits: Vec<(Rect, usize, String)>,
    pub reveal: Option<usize>,
}

impl Pictures {
    pub fn bind(&mut self, scope: Scope) {
        *self = Self {
            scope: Some(scope),
            ..Self::default()
        };
    }

    pub fn has_images(&self, text: &str) -> bool {
        text.len() <= super::MAX_PREVIEW_BYTES
            && (text.contains("![") || text.contains(".jwm-attachments/"))
            && self
                .scope
                .as_ref()
                .is_some_and(|scope| !scope.pictures(text).is_empty())
    }

    pub fn clear(&mut self) {
        if !self.rows.is_empty() || self.job.is_some() {
            *self = Self {
                scope: self.scope.take(),
                ..Self::default()
            };
        }
    }

    pub fn refresh(&mut self, text: &str) -> Vec<(Range<usize>, usize)> {
        let Some(scope) = &self.scope else {
            return Vec::new();
        };
        self.rows = if text.contains("![") || text.contains(".jwm-attachments/") {
            scope.pictures(text)
        } else {
            Vec::new()
        };
        let present = |key: &Source| self.rows.iter().any(|row| row.source == *key);
        self.frames.retain(|key, _| present(key));
        if self.job.as_ref().is_some_and(|job| !present(&job.key)) {
            self.job = None;
        }
        self.start();
        self.rows
            .iter()
            .enumerate()
            .map(|(i, row)| (row.range.clone(), i))
            .collect()
    }

    fn start(&mut self) {
        if self.job.is_some() {
            return;
        }
        let Some(next) = self
            .rows
            .iter()
            .find(|row| !self.frames.contains_key(&row.source))
        else {
            return;
        };
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let key = next.source.clone();
        let source = key.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (send, result) = mpsc::channel();
        match std::thread::Builder::new()
            .name("notes-inline-image".into())
            .spawn(move || {
                let _ = send.send(scope.decode(&source, &flag));
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    key,
                    result,
                    cancel,
                })
            }
            Err(e) => {
                self.frames.insert(key, Err(e.to_string()));
            }
        }
    }

    pub fn poll(&mut self) -> bool {
        let Some(job) = &self.job else {
            if !self.rows.is_empty() && self.frames.len() < self.rows.len() {
                self.start();
            }
            return false;
        };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err("图片预览已结束。".into()),
        };
        let key = job.key.clone();
        self.job = None;
        let bytes = |s: &cairo::ImageSurface| s.stride() as usize * s.height() as usize;
        let used: usize = self
            .frames
            .values()
            .filter_map(|r| r.as_ref().ok())
            .map(bytes)
            .sum();
        let frame = result.and_then(viewer::surface).and_then(|s| {
            if used + bytes(&s) > MAX_RASTER {
                Err("图片预览达到内存上限".into())
            } else {
                Ok(s)
            }
        });
        self.frames.insert(key, frame);
        self.start();
        true
    }

    // The height, pixels and click target share the same fitted geometry.
    fn rect(&self, index: usize, width: f64) -> Rect {
        if let Some(Ok(surface)) = self.frames.get(&self.rows[index].source) {
            let scale = (width / f64::from(surface.width())).min(1.);
            Rect::new(
                0.,
                0.,
                f64::from(surface.width()) * scale,
                f64::from(surface.height()) * scale,
            )
        } else {
            Rect::new(0., 0., width, 34.)
        }
    }

    pub fn height(&self, index: usize, width: f64) -> f64 {
        self.rect(index, width).h + 16.
    }

    pub fn starts_at(&self, index: usize, offset: usize) -> bool {
        self.rows[index].range.start == offset
    }

    pub fn draw(&mut self, index: usize, cr: &cairo::Context, viewport: Rect, y: f64) {
        let row = &self.rows[index];
        let r = self.rect(index, viewport.w);
        let top = viewport.y.max(y);
        let bottom = (viewport.y + viewport.h).min(y + r.h);
        if bottom <= top {
            return;
        }
        let x = viewport.x;
        let label = match self.frames.get(&row.source) {
            Some(Ok(surface)) => {
                let _ = cr.save();
                cr.translate(x, y);
                let scale = r.w / f64::from(surface.width());
                cr.scale(scale, scale);
                if cr.set_source_surface(surface, 0., 0.).is_ok() {
                    let _ = cr.paint();
                }
                let _ = cr.restore();
                self.hits.push((
                    Rect::new(x, top, r.w, bottom - top),
                    row.range.start,
                    row.label.clone(),
                ));
                return;
            }
            Some(Err(_)) => format!("{} · 图片不可用", row.label),
            None => format!("正在载入 {}…", row.label),
        };
        ui::text(
            cr,
            &label,
            Rect::new(x, y, viewport.w, r.h),
            13.,
            ui::muted(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::Preview;
    use std::time::{Duration, Instant};

    fn fixture_scope() -> Scope {
        Scope {
            root: "/notebook".into(),
            note: "/notebook/Daily/note.md".into(),
            identity: (1, 2),
        }
    }

    #[test]
    fn only_authored_local_pictures_and_verified_legacy_image_links_are_embedded() {
        let scope = fixture_scope();
        let digest = "ab".repeat(32);
        let object = format!("../.jwm-attachments/{digest}");
        let text = format!(
            "# 日记\n[Policy\\_reward\\.png](<{object}>)\n\n![alt](<{object}>)\n\n![图](images/中文%20A.PNG)\n\n[音频.wav](<{object}>)"
        );
        let pictures = scope.pictures(&text);
        assert_eq!(pictures.len(), 3);
        assert_eq!(pictures[0].label, "Policy_reward.png");
        assert!(matches!(&pictures[0].source, Source::Attachment(s) if s == &digest));
        assert!(pictures[0].source == pictures[1].source);
        assert!(
            matches!(&pictures[2].source, Source::Local(p) if p == Path::new("images/中文 A.PNG"))
        );
        assert_eq!(
            &text[pictures[2].range.clone()],
            "![图](images/中文%20A.PNG)"
        );
        for excluded in [
            format!("\u{60}[x.png](<{object}>)\u{60}"),
            format!("\u{60}\u{60}\u{60}md\n![图](<{object}>)\n\u{60}\u{60}\u{60}"),
            format!("![图](<../{object}>)"),
            "![x](../../elsewhere.png)".into(),
            "![x](%2e%2e/elsewhere.png)".into(),
            "![x](https://example.invalid/p.png)".into(),
            "![x](file:///etc/p.png)".into(),
            "![x](.private/p.png)".into(),
            "[plain](images/p.png)".into(),
            "<img src='images/p.png'>".into(),
            "---\nphoto: ![x](images/p.png)\n---\nbody".into(),
        ] {
            assert!(scope.pictures(&excluded).is_empty(), "{excluded}");
        }
        assert_eq!(
            scope.pictures(&"![test](p.png)\n".repeat(30)).len(),
            MAX_PICTURES
        );
    }

    #[test]
    fn one_decode_serves_repeated_images_reflows_and_clips_hits_to_the_current_viewport() {
        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        std::fs::create_dir(&root).unwrap();
        let identity = FileVersion::from(&root.metadata().unwrap()).identity();
        let source = "![第一张](picture.png)\n\n![同一张](picture.png)\n";
        image::RgbaImage::from_pixel(400, 240, image::Rgba([0, 160, 180, 255]))
            .save(root.join("picture.png"))
            .unwrap();
        let mut preview = Preview::default();
        preview.bind_images(root.clone(), identity, root.join("doc.md"));
        preview.reveal_images_on_open(source);
        assert!(preview.enabled);
        let cr = cairo::Context::new(
            cairo::ImageSurface::create(cairo::Format::ARgb32, 640, 480).unwrap(),
        )
        .unwrap();
        let area = Rect::new(10., 12., 200., 100.);
        preview.draw(&cr, area, source, 1);
        let until = Instant::now() + Duration::from_secs(3);
        while !preview.poll(1) {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        preview.draw(&cr, area, source, 1);
        assert_eq!(preview.pictures.frames.len(), 1);
        assert!(preview.pictures.job.is_none());
        assert_eq!(preview.image_hits().len(), 1);
        let first = preview.image_hits()[0].0;
        assert_eq!((first.x, first.y, first.w, first.h), (10., 12., 200., 100.));
        preview.scroll_by(84.);
        preview.draw(&cr, area, source, 1);
        for (hit, _, _) in preview.image_hits() {
            assert!(hit.y >= area.y && hit.y + hit.h <= area.y + area.h);
        }
        preview.draw(&cr, Rect::new(12., 16., 320., 450.), source, 1);
        assert_eq!(preview.image_hits().len(), 2);
        assert!(preview.pictures.job.is_none());
        preview.draw(&cr, area, "Images removed", 2);
        assert!(preview.image_hits().is_empty() && preview.pictures.frames.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}
