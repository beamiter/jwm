//! In-document media use verified notebook objects or constrained, relative
//! Markdown links. No file access occurs while parsing or painting a frame.
use crate::{
    notes::attachments,
    notes_media::{self, MediaKind, links},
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
    AttachmentMedia(String, PathBuf),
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
                            links::relative_media(&dest_url)
                                .filter(|path| {
                                    image || notes_media::kind(path) != Some(MediaKind::Image)
                                })
                                .map(Source::Local)
                        });
                    candidate = source.map(|source| (range, source, image));
                    label.clear();
                }
                Event::Text(s) | Event::Code(s) if candidate.is_some() && label.len() <= 1024 => {
                    label.push_str(&s)
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    let Some((mut extent, mut source, image)) = candidate.take() else {
                        continue;
                    };
                    // Earlier versions inserted a regular link with the original
                    // escaped filename instead of an image tag.
                    if let Source::Attachment(digest) = &source {
                        match notes_media::kind(Path::new(&label)) {
                            Some(MediaKind::Audio | MediaKind::Video) => {
                                source =
                                    Source::AttachmentMedia(digest.clone(), PathBuf::from(&label));
                            }
                            Some(MediaKind::Image) => (),
                            None if image => (),
                            None => continue,
                        }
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

    fn decode(&self, source: &Source, cancel: &AtomicBool) -> Result<Decoded, String> {
        let (file, version, hint) = match source {
            Source::Attachment(digest) => {
                let (file, version) =
                    attachments::verified_image(&self.root, self.identity, digest, cancel)?;
                (file, version, Path::new("attachment"))
            }
            Source::AttachmentMedia(digest, hint) => {
                let (file, version) =
                    attachments::verified_image(&self.root, self.identity, digest, cancel)?;
                (file, version, hint.as_path())
            }
            Source::Local(relative) => {
                let file = links::open_file(&self.note, relative)?;
                let meta = file.metadata().map_err(|e| e.to_string())?;
                if !meta.is_file() || meta.len() > 64 * 1024 * 1024 {
                    return Err("行内预览支持不超过 64 MiB 的本地媒体文件。".into());
                }
                (file, FileVersion::from(&meta), relative.as_path())
            }
        };
        if let Some(kind @ (MediaKind::Audio | MediaKind::Video)) = notes_media::kind(hint) {
            return notes_media::inline_preview(hint, file, version, cancel)
                .map(|data| Decoded::Media(kind, data));
        }
        let pixels = viewer::preview_from_file(&file, hint, cancel)?;
        if FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != version {
            return Err("图片读取期间发生了变化。".into());
        }
        Ok(Decoded::Image(pixels))
    }
}

enum Decoded {
    Image(viewer::PreparedImage),
    Media(MediaKind, notes_media::Loaded),
}

enum Frame {
    Image(cairo::ImageSurface),
    Media {
        kind: MediaKind,
        image: Option<cairo::ImageSurface>,
        peaks: Vec<f64>,
        duration: Option<f64>,
        status: String,
    },
}

impl Frame {
    fn from_decoded(decoded: Decoded) -> Result<Self, String> {
        match decoded {
            Decoded::Image(pixels) => viewer::surface(pixels).map(Self::Image),
            Decoded::Media(kind, data) => Ok(Self::Media {
                kind,
                image: data.pixels.map(viewer::surface).transpose()?,
                peaks: data.peaks,
                duration: data.duration,
                status: data.status,
            }),
        }
    }

    fn bytes(&self) -> usize {
        let metadata = match self {
            Self::Image(_) => 0,
            Self::Media { peaks, status, .. } => peaks.len() * size_of::<f64>() + status.len(),
        };
        let pixels = match self {
            Self::Image(image) => Some(image),
            Self::Media { image, .. } => image.as_ref(),
        };
        metadata
            + pixels.map_or(0, |surface| {
                surface.stride() as usize * surface.height() as usize
            })
    }
}

struct Job {
    key: Source,
    result: Receiver<Result<Decoded, String>>,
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
    pub(super) ready: crate::worker_wake::Registration,
    rows: Vec<Picture>,
    // The same attachment may appear multiple times or move during editing.
    frames: HashMap<Source, Result<Frame, String>>,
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

    pub fn has_media(&self, text: &str) -> bool {
        text.len() <= super::MAX_PREVIEW_BYTES
            && text.contains('[')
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
        self.rows = if text.contains('[') {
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
        let ready = self.ready.notifier();
        match std::thread::Builder::new()
            .name("notes-inline-image".into())
            .spawn(move || {
                ready.publish(send, scope.decode(&source, &flag));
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

        let used: usize = self
            .frames
            .values()
            .filter_map(|r| r.as_ref().ok())
            .map(Frame::bytes)
            .sum();
        let frame = result.and_then(Frame::from_decoded).and_then(|s| {
            if used + s.bytes() > MAX_RASTER {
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
        if let Some(Ok(Frame::Image(surface))) = self.frames.get(&self.rows[index].source) {
            let scale = (width / f64::from(surface.width())).min(1.);
            Rect::new(
                0.,
                0.,
                f64::from(surface.width()) * scale,
                f64::from(surface.height()) * scale,
            )
        } else if let Some(Ok(Frame::Media { kind, .. })) =
            self.frames.get(&self.rows[index].source)
        {
            let body = if *kind == MediaKind::Video {
                (width * 9. / 16.).clamp(100., 300.)
            } else {
                90.
            };
            Rect::new(0., 0., width, body + 90.)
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
            Some(Ok(Frame::Image(surface))) => {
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
            Some(Ok(frame @ Frame::Media { .. })) => {
                draw_card(cr, Rect::new(x, y, r.w, r.h), &row.label, frame);
                self.hits.push((
                    Rect::new(x, top, r.w, bottom - top),
                    row.range.start,
                    row.label.clone(),
                ));
                return;
            }
            Some(Err(_)) => format!("{} · 媒体不可用", row.label),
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

fn draw_card(cr: &cairo::Context, area: Rect, label: &str, frame: &Frame) {
    let Frame::Media {
        kind,
        image,
        peaks,
        duration,
        status,
    } = frame
    else {
        return;
    };
    ui::rounded(cr, area, ui::hover());
    let duration = duration
        .map(|seconds| format!("{}:{:02}", seconds as u64 / 60, seconds as u64 % 60))
        .unwrap_or_else(|| "时长未知".into());
    ui::text(
        cr,
        &format!("▶  {} · {duration}", kind.label()),
        Rect::new(area.x + 14., area.y + 8., area.w - 28., 25.),
        12.,
        ui::accent(),
    );
    ui::text(
        cr,
        label,
        Rect::new(area.x + 14., area.y + 34., area.w - 28., 28.),
        14.,
        ui::text_color(),
    );
    let body = Rect::new(
        area.x + 14.,
        area.y + 67.,
        (area.w - 28.).max(1.),
        (area.h - 100.).max(1.),
    );
    if let Some(image) = image {
        let scale = (body.w / f64::from(image.width())).min(body.h / f64::from(image.height()));
        let _ = cr.save();
        cr.translate(
            body.x + (body.w - f64::from(image.width()) * scale) / 2.,
            body.y,
        );
        cr.scale(scale, scale);
        if cr.set_source_surface(image, 0., 0.).is_ok() {
            let _ = cr.paint();
        }
        let _ = cr.restore();
    } else if !peaks.is_empty() {
        ui::color(cr, ui::accent());
        let step = body.w / peaks.len() as f64;
        for (i, peak) in peaks.iter().enumerate() {
            let height = (peak * body.h * 0.9).max(2.);
            cr.rectangle(
                body.x + i as f64 * step,
                body.y + (body.h - height) / 2.,
                (step - 1.).max(1.),
                height,
            );
        }
        let _ = cr.fill();
    }
    let hint = if status.is_empty() {
        "点击打开媒体"
    } else {
        "点击打开 · 空格播放 / 暂停"
    };
    ui::text(
        cr,
        hint,
        Rect::new(area.x + 14., area.y + area.h - 28., area.w - 28., 22.),
        11.,
        ui::muted(),
    );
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
        assert_eq!(pictures.len(), 4);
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
    fn audio_video_links_use_local_paths_or_verified_objects_and_preserve_ranges() {
        let scope = fixture_scope();
        let digest = "a0".repeat(32);
        let source = format!(
            "[语音便签.wav](<../.jwm-attachments/{digest}>)\n\n[短片](<video/中文%20片段.webm>)\n\n[听](voice.ogg)"
        );
        let rows = scope.pictures(&source);
        assert_eq!(rows.len(), 3);
        assert!(
            matches!(&rows[0].source, Source::AttachmentMedia(hash, hint) if hash == &digest && hint == Path::new("语音便签.wav"))
        );
        assert!(
            matches!(&rows[1].source, Source::Local(path) if path == Path::new("video/中文 片段.webm"))
        );
        assert!(source[rows[0].range.clone()].starts_with("[语音便签.wav]"));
        for input in [
            "[听](https://example.invalid/audio.wav)",
            "[听](../audio.wav)",
            "[听](%2e%2e/audio.wav)",
            "[听](file:///audio.wav)",
            "[听](.private/audio.wav)",
            "[听](stream.m3u8)",
            "`[听](voice.ogg)`",
            "```md\n[听](voice.ogg)\n```",
        ] {
            assert!(scope.pictures(input).is_empty(), "{input}");
        }
    }

    #[test]
    fn media_card_height_and_click_target_share_visible_geometry_and_cancel_obsolete_work() {
        let mut pictures = Pictures::default();
        pictures.bind(fixture_scope());
        let text = "[听](voice.wav)\n\n[短片](video.webm)";
        let rows = pictures.refresh(text);
        assert_eq!(rows.len(), 2);
        let flag = pictures.job.as_ref().unwrap().cancel.clone();
        pictures.job = None;
        assert!(flag.load(Ordering::Relaxed));
        pictures.frames.insert(
            Source::Local("voice.wav".into()),
            Ok(Frame::Media {
                kind: MediaKind::Audio,
                image: None,
                peaks: vec![0.5; 96],
                duration: Some(62.),
                status: "音频波形".into(),
            }),
        );
        pictures.frames.insert(
            Source::Local("video.webm".into()),
            Ok(Frame::Media {
                kind: MediaKind::Video,
                image: None,
                peaks: Vec::new(),
                duration: Some(3.),
                status: "视频首帧".into(),
            }),
        );
        assert_eq!(pictures.height(0, 320.), 196.);
        assert_eq!(pictures.height(1, 320.), 286.);
        let cr = cairo::Context::new(
            cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 300).unwrap(),
        )
        .unwrap();
        let viewport = Rect::new(10., 20., 320., 100.);
        pictures.draw(0, &cr, viewport, -30.);
        let hit = &pictures.hits[0];
        assert_eq!((hit.0.x, hit.0.y, hit.0.w, hit.0.h), (10., 20., 320., 100.));
        assert_eq!(hit.1, rows[0].0.start);
        pictures.hits.clear();
        pictures.draw(1, &cr, viewport, 121.);
        assert!(pictures.hits.is_empty());
        pictures.refresh("No media remains");
        assert!(pictures.frames.is_empty() && pictures.job.is_none());
    }

    #[test]
    #[ignore = "requires ffmpeg and ffprobe; creates silent local media without playback"]
    fn real_local_voice_and_video_cards_decode_without_starting_playback() {
        use std::process::Command;
        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        std::fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for (name, input, codec) in [
            ("voice.wav", "anullsrc=r=16000:cl=mono", "pcm_s16le"),
            ("video.mkv", "color=c=red:s=96x64:r=5", "ffv1"),
        ] {
            assert!(
                Command::new("ffmpeg")
                    .args([
                        "-nostdin",
                        "-v",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        input,
                        "-t",
                        "0.2",
                        if name.ends_with("wav") {
                            "-c:a"
                        } else {
                            "-c:v"
                        },
                        codec
                    ])
                    .arg(root.join(name))
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let scope = Scope {
            root: root.clone(),
            note: root.join("note.md"),
            identity: FileVersion::from(&root.metadata().unwrap()).identity(),
        };
        for (name, kind) in [
            ("voice.wav", MediaKind::Audio),
            ("video.mkv", MediaKind::Video),
        ] {
            let result = scope
                .decode(&Source::Local(name.into()), &AtomicBool::new(false))
                .unwrap();
            let Frame::Media {
                kind: actual,
                image,
                peaks,
                duration,
                ..
            } = Frame::from_decoded(result).unwrap()
            else {
                panic!()
            };
            assert_eq!(actual, kind);
            assert!(duration.is_some_and(|seconds| seconds > 0. && seconds < 1.));
            if kind == MediaKind::Audio {
                assert!(
                    image.is_none() && peaks.iter().all(|peak| *peak == 0.) && !peaks.is_empty()
                );
            } else {
                assert!(image.is_some() && peaks.is_empty());
            }
        }
        // Extensionless notebook objects retain their authored container hint,
        // and changed bytes are rejected before any decoder is spawned.
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;
        let bytes = std::fs::read(root.join("voice.wav")).unwrap();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let objects = root.join(".jwm-attachments");
        std::fs::create_dir(&objects).unwrap();
        std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o700)).unwrap();
        let object = objects.join(&digest);
        std::fs::write(&object, &bytes).unwrap();
        std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o400)).unwrap();
        let source = Source::AttachmentMedia(digest, "语音.wav".into());
        assert!(matches!(
            scope.decode(&source, &AtomicBool::new(false)).unwrap(),
            Decoded::Media(MediaKind::Audio, _)
        ));
        assert!(!objects.join(".lock").exists());
        std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&object, "changed bytes").unwrap();
        assert!(scope.decode(&source, &AtomicBool::new(false)).is_err());
        assert!(
            scope
                .decode(&Source::Local("voice.wav".into()), &AtomicBool::new(true))
                .is_err()
        );
    }

    #[test]
    fn inline_worker_wakes_for_each_distinct_image_and_continues_after_an_error() {
        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        std::fs::create_dir(&root).unwrap();
        let identity = FileVersion::from(&root.metadata().unwrap()).identity();
        for name in ["first.png", "last.png"] {
            image::RgbaImage::new(20, 10).save(root.join(name)).unwrap();
        }
        let source = "![first](first.png)\n\n![missing](absent.png)\n\n![again](first.png)\n\n![last](last.png)";
        let mut preview = Preview::default();
        preview.bind_media(root.clone(), identity, root.join("doc.md"));
        preview.reveal_media_on_open(source);
        let (tx, rx) = mpsc::channel();
        let wake: crate::worker_wake::Wake = Arc::new(move || tx.send(()).unwrap());
        preview.install_wake(&wake);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 320, 240).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        preview.draw(&cr, Rect::new(0., 0., 320., 240.), source, 1);
        for count in 1..=3 {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(preview.poll(1));
            assert_eq!(preview.pictures.frames.len(), count);
        }
        assert!(preview.pictures.job.is_none());
        assert_eq!(
            preview
                .pictures
                .frames
                .values()
                .filter(|frame| frame.is_ok())
                .count(),
            2
        );
        assert!(rx.try_recv().is_err());
        preview.enabled = false;
        assert!(!preview.poll(1));
        assert!(preview.pictures.frames.is_empty());
        std::fs::remove_dir_all(root).unwrap();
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
        preview.bind_media(root.clone(), identity, root.join("doc.md"));
        preview.reveal_media_on_open(source);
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
        assert_eq!(preview.media_hits().len(), 1);
        let first = preview.media_hits()[0].0;
        assert_eq!((first.x, first.y, first.w, first.h), (10., 12., 200., 100.));
        preview.scroll_by(84.);
        preview.draw(&cr, area, source, 1);
        for (hit, _, _) in preview.media_hits() {
            assert!(hit.y >= area.y && hit.y + hit.h <= area.y + area.h);
        }
        preview.draw(&cr, Rect::new(12., 16., 320., 450.), source, 1);
        assert_eq!(preview.media_hits().len(), 2);
        assert!(preview.pictures.job.is_none());
        preview.draw(&cr, area, "Images removed", 2);
        assert!(preview.media_hits().is_empty() && preview.pictures.frames.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}
