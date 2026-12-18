//! Apple time-based Dynamic Desktop wallpapers. File access and metadata parsing
//! run on image workers. The maintenance tick only compares in-memory schedules.
mod daylight;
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

#[derive(Clone, Copy, Debug)]
struct Playback {
    second: u32,
    blend: bool,
}

/// Anchor every worker and the picker to the same civil clock. Include the
/// date so periods that do not divide 24 hours continue across midnight.
fn playback_second(local: chrono::NaiveDateTime, day_minutes: u32) -> u32 {
    if day_minutes == 1440 || day_minutes == 0 {
        return local.num_seconds_from_midnight();
    }
    let period_ms = i64::from(day_minutes) * 60_000;
    let elapsed_ms = local.and_utc().timestamp_millis().rem_euclid(period_ms);
    (elapsed_ms * 86_400 / period_ms) as u32
}

pub(crate) fn day_label(minutes: u32) -> String {
    match minutes {
        1440 => "Local time".into(),
        60 => "1 h/day".into(),
        _ => format!("{minutes} min/day"),
    }
}

impl Playback {
    fn now() -> Self {
        let config = crate::config::CONFIG.load();
        let behavior = config.behavior();
        Self {
            second: playback_second(
                chrono::Local::now().naive_local(),
                behavior.wallpaper_heic_day_minutes,
            ),
            blend: behavior.wallpaper_crossfade,
        }
    }
}

/// The full sampling identity matters for both the tick and the resized image cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sample {
    current: usize,
    next: usize,
    minute: u8,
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

    fn sample(&self, time: Playback) -> Option<Sample> {
        let current = self.frame(time.second)?;
        let mut sample = Sample {
            current,
            next: current,
            minute: 0,
        };
        // A full set of hourly keyframes describes the day. Preserve the exact
        // switch times of sparse or irregular h24 schedules from other tools.
        let minute = (time.second / 60 % 60) as u8;
        if time.blend
            && minute != 0
            && self.0.len() == 24
            && self
                .0
                .iter()
                .enumerate()
                .all(|(h, &(t, _))| t == h as u32 * 3600)
        {
            sample.next = self.0[(time.second as usize / 3600 + 1) % 24].1;
            if sample.next != current {
                sample.minute = minute;
            }
        }
        Some(sample)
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
// None means the worker has not read metadata yet. An empty schedule is
// a successfully inspected still image and has no time controls.
type SharedSchedule = Arc<Mutex<Option<Arc<Schedule>>>>;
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

pub(super) fn current_frame(path: &Path) -> Option<Sample> {
    schedule_for(path)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_deref()
        .and_then(|s| s.sample(Playback::now()))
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

#[derive(Debug)]
struct Preview {
    schedule: SharedSchedule,
    time: Playback,
    pinned: bool,
    timed: bool,
}

fn is_timed(schedule: &SharedSchedule) -> bool {
    schedule
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| s.0.len() > 1)
}

#[derive(Debug, Default)]
pub(crate) struct Clock {
    wallpapers: Vec<SharedSchedule>,
    preview: Option<Preview>,
    check: Option<(Instant, Playback)>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Refresh {
    pub wallpapers: bool,
    pub preview: bool,
}

impl Clock {
    pub(crate) fn set_sources<'a>(&mut self, paths: impl Iterator<Item = &'a str>, now: Instant) {
        self.wallpapers.clear();
        for table in paths.filter_map(watch) {
            if !self.wallpapers.iter().any(|seen| Arc::ptr_eq(seen, &table)) {
                self.wallpapers.push(table);
            }
        }
        self.arm(now);
    }

    pub(crate) fn set_preview(&mut self, path: Option<&str>, now: Instant) {
        match path.and_then(watch) {
            Some(schedule)
                if !self
                    .preview
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(&p.schedule, &schedule)) =>
            {
                self.preview = Some(Preview {
                    timed: is_timed(&schedule),
                    schedule,
                    time: Playback::now(),
                    pinned: false,
                });
            }
            None => self.preview = None,
            _ => {}
        }
        self.arm(now);
    }

    /// Scrubbing belongs only to the highlighted thumbnail. Enter still applies
    /// the original path using the live HEIC clock.
    pub(crate) fn step_preview(&mut self, hours: i32) {
        if let Some(preview) = &mut self.preview {
            if preview
                .schedule
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|s| s.0.len() <= 1)
            {
                return;
            }
            let hour = (preview.time.second / 3600) as i32;
            preview.time.second = (hour + hours).rem_euclid(24) as u32 * 3600;
            preview.pinned = true;
        }
    }

    pub(crate) fn preview_second(&self) -> Option<u32> {
        self.preview.as_ref().map(|p| p.time.second)
    }

    pub(crate) fn has_timed_preview(&self) -> bool {
        self.preview.as_ref().is_some_and(|p| is_timed(&p.schedule))
    }

    /// Resume the live thumbnail on the next UI sync. Wake active desktops
    /// immediately, retaining the previous sample for change detection.
    pub(crate) fn reset_playback(&mut self, now: Instant) {
        self.set_preview(None, now);
        if let Some((deadline, _)) = &mut self.check {
            *deadline = now;
        }
    }

    pub(crate) fn preview_hint(&self) -> Option<String> {
        let preview = self.preview.as_ref()?;
        if !preview.timed && !preview.pinned {
            return None;
        }
        let status = if preview.pinned {
            "Preview".into()
        } else {
            day_label(
                crate::config::CONFIG
                    .load()
                    .behavior()
                    .wallpaper_heic_day_minutes,
            )
        };
        let t = if preview.pinned {
            preview.time.second
        } else {
            Playback::now().second
        };
        Some(format!(
            "{status}  {:02}:{:02}    F6 speed    ← → hour    F5 live    Enter apply",
            t / 3600,
            t / 60 % 60
        ))
    }

    fn arm(&mut self, now: Instant) {
        if self.wallpapers.is_empty() && self.preview.as_ref().is_none_or(|p| p.pinned) {
            self.check = None;
        } else if self.check.is_none() {
            self.check = Some((now + Duration::from_secs(1), Playback::now()));
        }
    }

    pub(crate) fn next_wakeup(&self, now: Instant) -> Option<Duration> {
        self.check
            .map(|(deadline, _)| deadline.saturating_duration_since(now))
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Refresh {
        let Some((deadline, previous)) = self.check else {
            return Refresh::default();
        };
        if now < deadline {
            return Refresh::default();
        }
        let time = Playback::now();
        self.check = Some((now + Duration::from_secs(1), time));
        self.advance(previous, time)
    }

    fn advance(&mut self, previous: Playback, time: Playback) -> Refresh {
        // Sample civil time afresh, never replay missed ticks after sleep,
        // time-zone changes, DST folds or a backwards clock correction.
        let changed = |table: &SharedSchedule, from: Playback| {
            let schedule = table.lock().unwrap_or_else(|e| e.into_inner());
            schedule
                .as_deref()
                .is_some_and(|s| s.sample(from) != s.sample(time))
        };
        let wallpapers = self.wallpapers.iter().any(|table| changed(table, previous));
        let mut preview = false;
        if let Some(p) = &mut self.preview
            && !p.pinned
        {
            let timed = is_timed(&p.schedule);
            // The worker can discover a time table after the picker opens.
            // Updating the label alone must not restart the thumbnail decoder.
            preview = p.timed != timed || (timed && previous.second / 60 != time.second / 60);
            p.timed = timed;
            if changed(&p.schedule, p.time) {
                p.time = time;
                preview = true;
            }
        }
        Refresh {
            wallpapers,
            preview,
        }
    }
}

pub(super) use daylight::decode;

#[cfg(test)]
mod tests {
    use super::*;

    fn hourly() -> Schedule {
        Schedule((0..24).map(|h| (h * 3600, h as usize)).collect())
    }

    fn at(second: u32) -> Playback {
        Playback {
            second,
            blend: true,
        }
    }

    #[test]
    fn one_hour_day_visits_every_keyframe_and_blend_minute_then_wraps() {
        let start = chrono::NaiveDate::from_ymd_opt(2026, 12, 18)
            .unwrap()
            .and_hms_opt(23, 0, 0)
            .unwrap();
        let table = hourly();
        for minute in 0..1440 {
            let local = start + chrono::Duration::milliseconds(minute * 2500);
            assert_eq!(
                playback_second(local, 1440),
                local.num_seconds_from_midnight()
            );
            let second = playback_second(local, 60);
            assert_eq!(second, minute as u32 * 60);
            let sample = table.sample(at(second)).unwrap();
            assert_eq!(sample.current, minute as usize / 60);
            assert_eq!(sample.minute, (minute % 60) as u8);
        }
        assert_eq!(playback_second(start + chrono::Duration::hours(1), 60), 0);
        let midnight = start + chrono::Duration::hours(1);
        for period in [1, 15, 30, 60, 77, 1440, 525600] {
            let before = midnight - chrono::Duration::seconds(1);
            let later = before + chrono::Duration::minutes(period.into());
            assert_eq!(
                playback_second(before, period),
                playback_second(later, period)
            );
        }
    }

    #[test]
    fn changing_speed_releases_scrubbing_and_rechecks_active_sources() {
        let path = "/test/virtual-day.heic";
        *schedule_for(Path::new(path)).lock().unwrap() = Some(Arc::new(hourly()));
        let mut clock = Clock::default();
        let now = Instant::now();
        clock.set_sources([path].into_iter(), now);
        clock.set_preview(Some(path), now);
        clock.step_preview(1);
        assert!(clock.has_timed_preview());
        clock.reset_playback(now);
        assert_eq!(clock.next_wakeup(now), Some(Duration::ZERO));
        clock.set_preview(Some(path), now);
        assert!(!clock.preview.as_ref().unwrap().pinned);
        clock.preview.as_mut().unwrap().time = at(3599);
        assert_eq!(
            clock.advance(at(3599), at(3600)),
            Refresh {
                wallpapers: true,
                preview: true
            }
        );
        assert_eq!(clock.preview_second(), Some(3600));
    }

    #[test]
    fn local_minutes_follow_the_schedule_across_midnight_and_clock_changes() {
        let mut table = hourly();
        for hour in 0..24 {
            let t = hour * 3600;
            assert_eq!(table.sample(at(t)).unwrap().current, hour as usize);
            assert_eq!(table.sample(at(t)), table.sample(at(t + 59)));
            assert_eq!(
                table.sample(at(t + 3599)),
                Some(Sample {
                    current: hour as usize,
                    next: (hour as usize + 1) % 24,
                    minute: 59
                })
            );
            assert_eq!(
                table.sample(Playback {
                    second: t + 1800,
                    blend: false
                }),
                table.sample(at(t))
            );
        }
        table.0[1].0 = 3900;
        assert_eq!(table.sample(at(3899)), table.sample(at(0)));
        assert_eq!(table.sample(at(3900)).unwrap().current, 1);
        assert_eq!(Schedule::default().sample(at(0)), None);
    }

    #[test]
    fn still_heic_does_not_offer_the_time_cursor() {
        let path = "/test/still-clock.heic";
        *schedule_for(Path::new(path)).lock().unwrap() = Some(Arc::new(Schedule::default()));
        let mut clock = Clock::default();
        clock.set_preview(Some(path), Instant::now());
        let before = clock.preview_second();
        clock.step_preview(1);
        assert_eq!(clock.preview_second(), before);
        assert_eq!(clock.preview_hint(), None);
        assert_eq!(clock.advance(at(3599), at(3600)), Refresh::default());
    }

    #[test]
    fn preview_can_scrub_independently_and_never_wakes_a_static_desktop() {
        let now = Instant::now();
        let path = "/test/preview-clock.heic";
        let mut clock = Clock::default();
        clock.set_sources(["plain.jpg"].into_iter(), now);
        assert!(clock.next_wakeup(now).is_none());
        clock.set_preview(Some(path), now);
        *schedule_for(Path::new(path)).lock().unwrap() = Some(Arc::new(hourly()));
        clock.preview.as_mut().unwrap().time = at(86399);
        assert_eq!(
            clock.advance(at(86399), at(0)),
            Refresh {
                preview: true,
                wallpapers: false
            }
        );
        clock.step_preview(-1);
        clock.set_preview(Some(path), now);
        assert_eq!(clock.preview_second(), Some(23 * 3600));
        assert!(clock.next_wakeup(now).is_none());
        clock.set_sources([path, path].into_iter(), now);
        assert_eq!(clock.wallpapers.len(), 1);
        for (from, to, reload) in [
            (0, 59, false),
            (59, 60, true),
            (60, 61000, true),
            (61000, 3600, true),
            (86399, 0, true),
        ] {
            assert_eq!(
                clock.advance(at(from), at(to)),
                Refresh {
                    wallpapers: reload,
                    preview: false
                }
            );
            assert_eq!(clock.preview_second(), Some(23 * 3600));
        }
        clock.step_preview(1);
        assert_eq!(clock.preview_second(), Some(0));
        clock.set_preview(None, now);
        assert!(clock.preview_second().is_none());
        clock.set_sources(std::iter::empty(), now);
        assert!(clock.next_wakeup(now).is_none());
    }
}
