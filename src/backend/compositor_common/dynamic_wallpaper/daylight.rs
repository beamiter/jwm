//! Keep a small window of original keyframes on the image workers. A minute
//! change normally needs just two cache lookups and a colour interpolation.
use super::{Playback, Schedule, heif, schedule_for};
use image::{DynamicImage, ImageResult, RgbaImage};
use std::collections::VecDeque;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

const CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Source {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    limits: (u32, u32, u64),
}

struct Keyframe {
    source: Source,
    schedule: Arc<Schedule>,
    index: usize,
    image: Arc<RgbaImage>,
}

#[derive(Default)]
struct Cache {
    frames: VecDeque<Keyframe>,
    bytes: usize,
}

impl Cache {
    fn get(
        &mut self,
        source: Source,
        time: Playback,
        next: bool,
    ) -> Option<(Arc<Schedule>, Arc<RgbaImage>)> {
        let pos = self.frames.iter().position(|entry| {
            entry.source == source
                && entry.schedule.sample(time).is_some_and(|sample| {
                    entry.index == if next { sample.next } else { sample.current }
                })
        })?;
        let entry = self.frames.remove(pos)?;
        let hit = (entry.schedule.clone(), entry.image.clone());
        self.frames.push_back(entry);
        Some(hit)
    }

    fn insert(&mut self, frame: Keyframe) {
        let bytes = frame.image.len();
        if bytes > CACHE_BYTES / 2
            || self
                .frames
                .iter()
                .any(|f| f.source == frame.source && f.index == frame.index)
        {
            return;
        }
        while self.bytes + bytes > CACHE_BYTES || self.frames.len() >= 8 {
            let Some(old) = self.frames.pop_front() else {
                break;
            };
            self.bytes -= old.image.len();
        }
        self.bytes += bytes;
        self.frames.push_back(frame);
    }
}

pub(crate) fn decode(
    path: &Path,
    metadata: &Metadata,
    limits: (u32, u32, u64),
    second: Option<u32>,
    read: impl FnOnce() -> ImageResult<Vec<u8>>,
) -> ImageResult<DynamicImage> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let source = Source {
        device: metadata.dev(),
        inode: metadata.ino(),
        bytes: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
        limits,
    };
    let mut time = Playback::now();
    if let Some(second) = second {
        time.second = second;
    }
    let cache = || {
        CACHE
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    };
    // Keep a single bounded file snapshot for both frames on a cold start.
    // Never hold the shared cache lock across I/O, the codec or the blend.
    let mut read = Some(read);
    let mut bytes = None;
    let shared = schedule_for(path);
    let publish = |schedule: &Arc<Schedule>| {
        *shared.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(schedule));
    };
    let mut load = |next: bool| -> ImageResult<(Arc<Schedule>, Arc<RgbaImage>)> {
        if let Some(hit) = cache().get(source, time, next) {
            if !next {
                publish(&hit.0);
            }
            return Ok(hit);
        }
        if let Some(read) = read.take() {
            bytes = Some(read()?);
        }
        let mut table = None;
        let mut index = None;
        let image = heif::decode(
            bytes.as_deref().unwrap(),
            limits.0,
            limits.1,
            limits.2,
            |schedule| {
                index = schedule
                    .sample(time)
                    .map(|s| if next { s.next } else { s.current });
                let schedule = Arc::new(schedule);
                if !next {
                    // Publish before decoding so a damaged current frame cannot
                    // suppress the next scheduled refresh.
                    publish(&schedule);
                }
                table = Some(schedule);
                index
            },
        )?;
        let image = Arc::new(image.into_rgba8());
        let schedule = table.expect("libheif selected the frame before decoding");
        if let Some(index) = index {
            cache().insert(Keyframe {
                source,
                schedule: schedule.clone(),
                index,
                image: image.clone(),
            });
        }
        Ok((schedule, image))
    };

    let (schedule, current) = load(false)?;
    if let Some(sample) = schedule.sample(time)
        && sample.minute != 0
        && current.len() <= CACHE_BYTES / 2
        && let Ok((next_schedule, next)) = load(true)
        && next_schedule == schedule
        && next.dimensions() == current.dimensions()
    {
        return Ok(DynamicImage::ImageRgba8(blend(
            &current,
            &next,
            sample.minute,
        )));
    }
    // A damaged or mismatched upcoming frame must not take down the current one.
    Ok(DynamicImage::ImageRgba8(Arc::unwrap_or_clone(current)))
}

// Find an isolated bright disc in the upper sky. Projection counts ignore
// single stars. Broad clouds, clipped discs and ambiguous clusters fall back
// to the ordinary blend. No file names, hours or absolute coordinates.
#[derive(Clone, Copy, Debug)]
struct Disc {
    x: f32,
    y: f32,
    radius: f32,
}

fn sky_disc(image: &RgbaImage) -> Option<Disc> {
    let (w, h) = image.dimensions();
    if h < 200 || w < 200 {
        return None;
    }
    let mut columns = vec![0u32; w as usize];
    let mut rows = vec![0u32; (h / 5) as usize];
    for (count, row) in rows.iter_mut().zip(image.rows()) {
        for (column, pixel) in columns.iter_mut().zip(row) {
            if pixel[1] >= 165 {
                *column += 1;
                *count += 1;
            }
        }
        if *count > h / 8 {
            return None;
        }
    }
    let span = |counts: &[u32]| {
        let peak = *counts.iter().max()?;
        if peak < h / 25 || peak > h / 8 {
            return None;
        }
        let dense = |&n: &u32| n * 100 > peak * 45;
        let start = counts.iter().position(dense)?;
        let end = counts.iter().rposition(dense)?;
        let width = end + 1 - start;
        if start == 0
            || end + 1 == counts.len()
            || width < (h / 30) as usize
            || width > (h / 8) as usize
        {
            return None;
        }
        Some(((start + end) as f32 * 0.5, width as f32))
    };
    let (x, dx) = span(&columns)?;
    let (y, dy) = span(&rows)?;
    if dx.min(dy) < dx.max(dy) * 0.8 {
        return None;
    }
    // Width at 45% of a circle's peak chord is about 1.79 radii.
    Some(Disc {
        x,
        y,
        radius: (dx + dy) / 3.58,
    })
}

fn align_sky(a: &RgbaImage, b: &RgbaImage, t: f32, output: &mut RgbaImage, lut: &[u8]) {
    let Some(left) = sky_disc(a) else { return };
    let Some(right) = sky_disc(b) else { return };
    let distance = (right.x - left.x).hypot(right.y - left.y);
    let radius = left.radius.max(right.radius);
    if distance > 2. * radius || left.radius.min(right.radius) < 0.5 * radius {
        return;
    }
    let cx = left.x + t * (right.x - left.x);
    let cy = left.y + t * (right.y - left.y);
    let r = left.radius + t * (right.radius - left.radius);
    let inner = r * 1.1;
    let outer = inner + 2. * (distance + (left.radius - right.radius).abs()).max(r);
    let end_y = output.height().min((cy + outer).ceil() as u32);
    let end_x = output.width().min((cx + outer).ceil() as u32);
    for y in (cy - outer) as u32..end_y {
        for x in (cx - outer) as u32..end_x {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d = dx.hypot(dy);
            if d >= outer {
                continue;
            }
            // Match both limbs at the interpolated position and radius. Fade
            // displacement smoothly to zero before reaching the landscape.
            let u = ((outer - d) / (outer - inner)).min(1.);
            let falloff = u * u * (3. - 2. * u);
            let sample = |image: &RgbaImage, disc: Disc| {
                let scale = 1. + (disc.radius / r - 1.) * falloff;
                image::imageops::interpolate_bilinear(
                    image,
                    cx + (disc.x - cx) * falloff + dx * scale,
                    cy + (disc.y - cy) * falloff + dy * scale,
                )
                .unwrap_or_else(|| image[(x, y)])
            };
            let first = sample(a, left);
            let second = sample(b, right);
            let pixel = output.get_pixel_mut(x, y);
            for i in 0..3 {
                pixel[i] = lut[first[i] as usize * 256 + second[i] as usize];
            }
        }
    }
}

// Interpolate radiance rather than sRGB code values, so sunrise and sunset
// retain their glow. The lookup table avoids evaluating transfer functions
// for each pixel of a full-resolution wallpaper.
fn blend(a: &RgbaImage, b: &RgbaImage, minute: u8) -> RgbaImage {
    let t = f32::from(minute) / 60.;
    let linear = std::array::from_fn::<_, 256, _>(|v| {
        let x = v as f32 / 255.;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    });
    let mut lut = vec![0u8; 256 * 256];
    for (x, &left) in linear.iter().enumerate() {
        for (y, &right) in linear.iter().enumerate() {
            let value = left + t * (right - left);
            let srgb = if value <= 0.0031308 {
                12.92 * value
            } else {
                1.055 * value.powf(1. / 2.4) - 0.055
            };
            lut[x * 256 + y] = (srgb * 255.).round() as u8;
        }
    }
    let mut output = a.clone();
    for (dst, src) in output.chunks_exact_mut(4).zip(b.chunks_exact(4)) {
        for i in 0..3 {
            dst[i] = lut[dst[i] as usize * 256 + src[i] as usize];
        }
        dst[3] = ((u16::from(dst[3]) * (60 - u16::from(minute))
            + u16::from(src[3]) * u16::from(minute)
            + 30)
            / 60) as u8;
    }
    align_sky(a, b, t, &mut output, &lut);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn daylight_preserves_endpoints_and_mixes_linear_light() {
        let a = RgbaImage::from_pixel(1, 1, Rgba([40, 50, 60, 255]));
        let b = RgbaImage::from_pixel(1, 1, Rgba([120, 130, 140, 255]));
        assert_eq!(blend(&a, &b, 0), a);
        assert_eq!(blend(&a, &b, 60), b);
        assert_eq!(blend(&a, &b, 30), blend(&b, &a, 30));
        let middle = blend(&a, &b, 30);
        assert!((90..=92).contains(&middle[(0, 0)][0]));
    }

    #[test]
    fn moving_moon_is_a_single_disc_halfway_between_keyframes() {
        let moon = Rgba([235, 235, 235, 255]);
        let sky = Rgba([30, 40, 50, 255]);
        let frame = |cx: i32, r: i32| {
            RgbaImage::from_fn(600, 400, |x, y| {
                if (x as i32 - cx).pow(2) + (y as i32 - 40).pow(2) <= r * r {
                    moon
                } else {
                    sky
                }
            })
        };
        let mid = blend(&frame(240, 17), &frame(266, 11), 30);
        let disc = sky_disc(&mid).unwrap();
        assert!((disc.x - 253.).abs() < 1.);
        assert!((disc.radius - 14.).abs() < 1.);
        assert_eq!(mid[(253, 40)], moon);
        assert_eq!(mid[(228, 40)], sky);
        assert_eq!(mid[(275, 40)], sky);
    }

    #[test]
    #[ignore = "requires libheif with an HEVC decoder"]
    fn bundled_lake_uses_local_keyframes_and_reuses_them_between_minutes() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/wallpapers/gemini_alpine_lake_24h.heic");
        let meta = path.metadata().unwrap();
        let limits = (16384, 16384, 256 * 1024 * 1024);
        let render = |second| {
            decode(&path, &meta, limits, Some(second), || {
                Ok(std::fs::read(&path)?)
            })
            .unwrap()
        };
        let dawn = render(5 * 3600);
        assert_eq!((dawn.width(), dawn.height()), (2720, 1530));
        let sunrise = render(6 * 3600);
        assert_ne!(dawn.as_bytes(), sunrise.as_bytes());
        let half = decode(&path, &meta, limits, Some(5 * 3600 + 1800), || {
            panic!("cache hit must not read")
        })
        .unwrap();
        assert_ne!(half.as_bytes(), dawn.as_bytes());
        assert_ne!(half.as_bytes(), sunrise.as_bytes());
        let table = schedule_for(&path);
        for h in 0..24 {
            assert_eq!(
                table.lock().unwrap().as_ref().unwrap().frame(h * 3600),
                Some(h as usize)
            );
        }
        let midnight = render(0);
        let late = render(86399);
        assert_ne!(late.as_bytes(), midnight.as_bytes());
        let moon = |minute: u32| sky_disc(render(minute * 60).as_rgba8().unwrap()).unwrap();
        let left = moon(1320);
        let middle = moon(1350);
        let right = moon(1380);
        assert!((middle.x - (left.x + right.x) / 2.).abs() < 4.);
        assert!((middle.radius - (left.radius + right.radius) / 2.).abs() < 4.);
    }
}
