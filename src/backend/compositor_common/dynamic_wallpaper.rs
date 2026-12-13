//! Apple time-based Dynamic Desktop wallpapers. File access and metadata parsing
//! run on image workers. The maintenance tick only compares in-memory schedules.
mod heif;
mod pack;
pub use pack::pack_hourly_folder;

use base64::prelude::*;
use chrono::Timelike;
use serde::Deserialize;
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(super) const MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn is_heif(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("heic") || ext.eq_ignore_ascii_case("heif"))
}

const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "bmp", "gif"];

pub(crate) fn is_still_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|expected| extension.eq_ignore_ascii_case(expected))
        })
}

pub(crate) fn local_second() -> u32 {
    chrono::Local::now().num_seconds_from_midnight()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Schedule(Vec<(u32, usize)>);

impl Schedule {
    // Before the first entry the last frame of the preceding day still applies.
    fn frame(&self, second: u32) -> Option<usize> {
        let end = self.0.partition_point(|&(start, _)| start <= second);
        self.0[..end]
            .last()
            .or(self.0.last())
            .map(|&(_, index)| index)
    }

    fn from_xmp(bytes: &[u8], image_count: usize) -> io::Result<Option<Self>> {
        const APPLE: &str = "http://ns.apple.com/namespace/1.0/";
        let xml = std::str::from_utf8(bytes).map_err(io::Error::other)?;
        let doc =
            roxmltree::Document::parse(xml.trim_end_matches('\0')).map_err(io::Error::other)?;
        let value = doc.descendants().find_map(|node| {
            node.attribute((APPLE, "h24")).or_else(|| {
                node.has_tag_name((APPLE, "h24"))
                    .then(|| node.text())
                    .flatten()
            })
        });
        let Some(value) = value else { return Ok(None) };
        let encoded: Vec<_> = value.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        let bytes = BASE64_STANDARD.decode(encoded).map_err(io::Error::other)?;
        #[derive(Deserialize)]
        struct Desktop {
            ti: Vec<Entry>,
        }
        #[derive(Deserialize)]
        struct Entry {
            t: f64,
            i: usize,
        }
        let desktop: Desktop = plist::from_bytes(&bytes).map_err(io::Error::other)?;
        if desktop.ti.is_empty() || desktop.ti.len() > 4096 {
            return Err(io::Error::other("invalid h24 schedule length"));
        }
        let mut entries = Vec::with_capacity(desktop.ti.len());
        for entry in desktop.ti {
            if !(0.0..1.0).contains(&entry.t) || entry.i >= image_count {
                return Err(io::Error::other("invalid h24 time or frame index"));
            }
            entries.push((((entry.t * 86400.).round() as u32).min(86399), entry.i));
        }
        entries.sort_unstable();
        if entries.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(io::Error::other("duplicate h24 transition time"));
        }
        Ok(Some(Self(entries)))
    }
}

// Active outputs and the highlighted preview hold their schedules across LRU
// eviction. Workers may finish before the clock first observes a source.
type SharedSchedule = Arc<Mutex<Schedule>>;
fn schedule_for(path: &Path) -> SharedSchedule {
    type Entries = VecDeque<(PathBuf, SharedSchedule)>;
    static CACHE: OnceLock<Mutex<Entries>> = OnceLock::new();
    let mut entries = CACHE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = entries.iter().position(|(key, _)| key == path) {
        let entry = entries.remove(pos).unwrap();
        let table = entry.1.clone();
        entries.push_back(entry);
        return table;
    }
    if entries.len() >= 64 {
        entries.retain(|(_, table)| Arc::strong_count(table) > 1);
    }
    let table = SharedSchedule::default();
    entries.push_back((path.to_owned(), table.clone()));
    table
}

pub(crate) fn current_frame(path: &Path) -> Option<usize> {
    schedule_for(path)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .frame(local_second())
}

fn watch(path: &str) -> Option<SharedSchedule> {
    if !is_heif(Path::new(path)) {
        return None;
    }
    let expanded = if path.starts_with("~/") {
        super::wallpaper::expand_home(path, &dirs::home_dir().unwrap_or_else(|| "/".into()))
    } else {
        PathBuf::from(path)
    };
    Some(schedule_for(&expanded))
}

#[derive(Debug, Default)]
pub(crate) struct Clock {
    wallpapers: Vec<SharedSchedule>,
    preview: Option<SharedSchedule>,
    check: Option<(Instant, u32)>,
}

impl Clock {
    pub(crate) fn set_sources<'a>(&mut self, paths: impl Iterator<Item = &'a str>, now: Instant) {
        self.wallpapers.clear();
        self.wallpapers.extend(paths.filter_map(watch));
        self.arm(now);
    }

    pub(crate) fn set_preview(&mut self, path: Option<&str>, now: Instant) {
        self.preview = path.and_then(watch);
        self.arm(now);
    }

    fn arm(&mut self, now: Instant) {
        if self.wallpapers.is_empty() && self.preview.is_none() {
            self.check = None;
        } else if self.check.is_none() {
            self.check = Some((now + Duration::from_secs(1), local_second()));
        }
    }

    pub(crate) fn next_wakeup(&self, now: Instant) -> Option<Duration> {
        self.check
            .map(|(deadline, _)| deadline.saturating_duration_since(now))
    }

    pub(crate) fn poll(&mut self, now: Instant) -> bool {
        let Some((deadline, previous)) = self.check else {
            return false;
        };
        if now < deadline {
            return false;
        }
        let second = local_second();
        self.check = Some((now + Duration::from_secs(1), second));
        self.wallpapers.iter().chain(&self.preview).any(|table| {
            let schedule = table.lock().unwrap_or_else(|e| e.into_inner());
            schedule.frame(previous) != schedule.frame(second)
        })
    }
}

pub(crate) fn decode(
    path: &Path,
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_output: u64,
) -> image::ImageResult<image::DynamicImage> {
    heif::decode(bytes, max_width, max_height, max_output, |schedule| {
        let table = schedule_for(path);
        let mut shared = table.lock().unwrap_or_else(|e| e.into_inner());
        let frame = schedule.frame(local_second());
        *shared = schedule;
        frame
    })
    .map_err(Into::into)
}
