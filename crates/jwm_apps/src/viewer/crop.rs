//! A crop lives in EXIF-oriented source pixel coordinates until export.
use super::{CHANGED_IMAGE, ImageSurface, open_image_file, verify_image_source, worker};
use crate::ui::Rect;
use cairo::{Context, Matrix};
use image::ImageEncoder;
use jwm_content_core::FileVersion;
use jwm_content_image::{ImageSamples, SampleLayout};
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{self, BufWriter, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub(super) const MAX_EXPORT_BYTES: u64 = 64 * 1024 * 1024;
static EXPORT: Mutex<()> = Mutex::new(());
// API tests share the process-wide export admission lock; serialize their callers.
#[cfg(test)]
pub(super) static EXPORT_TESTS: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Pixels {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Pixels {
    fn between(a: (f64, f64), b: (f64, f64), extent: (u32, u32)) -> Self {
        let edges = |a: f64, b: f64, length: u32| {
            let start = a.min(b).round().clamp(0., f64::from(length - 1)) as u32;
            let end = a
                .max(b)
                .round()
                .clamp(f64::from(start + 1), f64::from(length)) as u32;
            (start, end - start)
        };
        let (x, width) = edges(a.0, b.0, extent.0);
        let (y, height) = edges(a.1, b.1, extent.1);
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn bounds(self, matrix: &Matrix) -> Rect {
        let a = matrix.transform_point(f64::from(self.x), f64::from(self.y));
        let b = matrix.transform_point(
            f64::from(self.x + self.width),
            f64::from(self.y + self.height),
        );
        Rect::new(
            a.0.min(b.0),
            a.1.min(b.1),
            (a.0 - b.0).abs(),
            (a.1 - b.1).abs(),
        )
    }
}

pub(super) struct Selection {
    pub pixels: Pixels,
    anchor: Option<(f64, f64)>,
}

impl Selection {
    pub fn centered(image: &ImageSurface) -> Self {
        Self::centered_extent((image.width() as u32, image.height() as u32))
    }
    pub fn centered_extent(extent: (u32, u32)) -> Self {
        Self {
            pixels: Pixels::between(
                (f64::from(extent.0) * 0.25, f64::from(extent.1) * 0.25),
                (f64::from(extent.0) * 0.75, f64::from(extent.1) * 0.75),
                extent,
            ),
            anchor: None,
        }
    }

    pub fn begin(&mut self, transform: &Matrix, cursor: (f64, f64), extent: (u32, u32)) {
        let Ok(inverse) = transform.try_invert() else {
            return;
        };
        let anchor = inverse.transform_point(cursor.0, cursor.1);
        if (0. ..=f64::from(extent.0)).contains(&anchor.0)
            && (0. ..=f64::from(extent.1)).contains(&anchor.1)
        {
            self.anchor = Some(anchor);
        }
    }

    pub fn drag(&mut self, transform: &Matrix, cursor: (f64, f64), extent: (u32, u32)) {
        if let Some(anchor) = self.anchor
            && let Ok(inverse) = transform.try_invert()
        {
            let target = inverse.transform_point(cursor.0, cursor.1);
            self.pixels = Pixels::between(anchor, target, extent);
        }
    }

    pub fn release(&mut self) {
        self.anchor = None;
    }

    pub fn nudge(&mut self, (dx, dy): (i32, i32), resize: bool, extent: (u32, u32)) {
        let pixels = &mut self.pixels;
        if resize {
            pixels.width = (i64::from(pixels.width) + i64::from(dx))
                .clamp(1, i64::from(extent.0 - pixels.x)) as u32;
            pixels.height = (i64::from(pixels.height) + i64::from(dy))
                .clamp(1, i64::from(extent.1 - pixels.y)) as u32;
        } else {
            pixels.x = pixels
                .x
                .saturating_add_signed(dx)
                .min(extent.0 - pixels.width);
            pixels.y = pixels
                .y
                .saturating_add_signed(dy)
                .min(extent.1 - pixels.height);
        }
    }

    pub fn draw(&self, context: &Context, transform: &Matrix, area: Rect, extent: (u32, u32)) {
        let selected = self.pixels.bounds(transform);
        let image = (Pixels {
            x: 0,
            y: 0,
            width: extent.0,
            height: extent.1,
        })
        .bounds(transform);
        let _ = context.save();
        context.rectangle(area.x, area.y, area.w, area.h);
        context.clip();
        context.rectangle(image.x, image.y, image.w, image.h);
        context.rectangle(selected.x, selected.y, selected.w, selected.h);
        context.set_fill_rule(cairo::FillRule::EvenOdd);
        context.set_source_rgba(0., 0., 0., 0.55);
        let _ = context.fill();
        context.rectangle(selected.x, selected.y, selected.w, selected.h);
        context.set_source_rgb(1., 1., 1.);
        context.set_line_width(2.);
        let _ = context.stroke();
        let _ = context.restore();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CropPlan {
    pub pixels: Pixels,
    pub rotation: u8,
    pub flip_x: bool,
    pub flip_y: bool,
}

impl CropPlan {
    pub fn argument(self) -> String {
        let Pixels {
            x,
            y,
            width,
            height,
        } = self.pixels;
        format!(
            "{x},{y},{width},{height},{},{},{}",
            self.rotation,
            u8::from(self.flip_x),
            u8::from(self.flip_y)
        )
    }

    pub fn parse(value: &str) -> Option<Self> {
        let mut fields = value.split(',');
        let mut next = || fields.next()?.parse::<u32>().ok();
        let pixels = Pixels {
            x: next()?,
            y: next()?,
            width: next()?,
            height: next()?,
        };
        let rotation = next()?.try_into().ok()?;
        let flip_x = match next()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let flip_y = match next()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let plan = Self {
            pixels,
            rotation,
            flip_x,
            flip_y,
        };
        if fields.next().is_some() || !plan.valid() {
            return None;
        }
        Some(plan)
    }

    pub fn valid(self) -> bool {
        let Pixels {
            x,
            y,
            width,
            height,
        } = self.pixels;
        self.rotation < 4
            && width > 0
            && height > 0
            && x.checked_add(width).is_some_and(|end| end <= 65536)
            && y.checked_add(height).is_some_and(|end| end <= 65536)
            && u64::from(width) * u64::from(height) * 4 <= MAX_EXPORT_BYTES
    }

    pub fn dimensions(self) -> (u32, u32) {
        let Pixels { width, height, .. } = self.pixels;
        if self.rotation.is_multiple_of(2) {
            (width, height)
        } else {
            (height, width)
        }
    }

    pub fn apply(self, source: &image::DynamicImage) -> Result<ImageSamples, String> {
        use image::GenericImageView;
        if !self.valid() {
            return Err("裁剪范围超过 1600 万像素。".into());
        }
        let Pixels {
            x,
            y,
            width,
            height,
        } = self.pixels;
        if x + width > source.width() || y + height > source.height() {
            return Err(CHANGED_IMAGE.into());
        }
        let (out_width, out_height) = self.dimensions();
        let mut bytes = Vec::with_capacity(out_width as usize * out_height as usize * 4);
        for row in 0..out_height {
            for col in 0..out_width {
                let (sx, sy) = match self.rotation {
                    0 => (col, row),
                    1 => (row, height - 1 - col),
                    2 => (width - 1 - col, height - 1 - row),
                    _ => (width - 1 - row, col),
                };
                let sx = if self.flip_x { width - 1 - sx } else { sx };
                let sy = if self.flip_y { height - 1 - sy } else { sy };
                bytes.extend(source.get_pixel(x + sx, y + sy).0);
            }
        }
        Ok(ImageSamples {
            width: out_width,
            height: out_height,
            layout: SampleLayout::Rgba,
            bytes,
        })
    }
}

pub(super) fn export(
    source_path: &Path,
    version: FileVersion,
    target: &Path,
    plan: CropPlan,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let _slot = EXPORT
        .try_lock()
        .map_err(|_| "另一窗口正在导出裁剪，请稍后重试。")?;
    if cancelled.load(Ordering::Relaxed) {
        return Err("裁剪导出已取消。".into());
    }
    let (source, actual_version) = open_image_file(source_path)?;
    if actual_version != version {
        return Err(CHANGED_IMAGE.into());
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent.canonicalize().map_err(|error| error.to_string())?;
    let leaf = target.file_name().ok_or("请选择 PNG 文件名。")?;
    let leaf = CString::new(leaf.as_bytes()).map_err(|_| "PNG 文件名无效。")?;
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&parent)
        .map_err(|error| error.to_string())?;
    let directory_id =
        FileVersion::from(&directory.metadata().map_err(|e| e.to_string())?).identity();
    verify_directory(&parent, directory_id)?;
    let samples = worker::crop(
        &source,
        source_path.extension().unwrap_or_default(),
        plan,
        cancelled,
    )?;
    verify_image_source(&source, source_path, version)?;
    let mut file = anonymous_output(&directory)?;
    {
        let mut output = BufWriter::new(&mut file);
        let mut encoder = image::codecs::png::PngEncoder::new(&mut output);
        let profile = jwm_content_image::srgb_icc_profile().map_err(|error| error.to_string())?;
        encoder
            .set_icc_profile(profile)
            .map_err(|error| error.to_string())?;
        encoder
            .write_image(
                &samples.bytes,
                samples.width,
                samples.height,
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|error| error.to_string())?;
        output.flush().map_err(|error| error.to_string())?;
    }
    file.sync_all().map_err(|error| error.to_string())?;
    if cancelled.load(Ordering::Relaxed) {
        return Err("裁剪导出已取消。".into());
    }
    verify_image_source(&source, source_path, version)?;
    verify_directory(&parent, directory_id)?;
    link_output(&directory, &file, &leaf)?;
    directory
        .sync_all()
        .map_err(|error| format!("PNG 已发布，但无法确认目标目录已同步：{error}"))
}

fn verify_directory(path: &Path, identity: (u64, u64)) -> Result<(), String> {
    if !path
        .symlink_metadata()
        .is_ok_and(|current| current.is_dir() && FileVersion::from(&current).identity() == identity)
    {
        return Err("导出目录已变化，请重新选择。".into());
    }
    Ok(())
}

fn anonymous_output(directory: &File) -> Result<File, String> {
    // SAFETY: the directory is pinned. On success openat transfers ownership of a new FD.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c".".as_ptr(),
            libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(format!(
            "目标文件系统无法暂存 PNG：{}",
            io::Error::last_os_error()
        ));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn link_output(directory: &File, file: &File, leaf: &CString) -> Result<(), String> {
    let from =
        CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).expect("numeric descriptor");
    // SAFETY: both C strings and the two pinned descriptors remain alive through linkat.
    if unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            from.as_ptr(),
            directory.as_raw_fd(),
            leaf.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::AlreadyExists {
            return Err("目标已存在，请换一个文件名。".into());
        }
        return Err(error.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgba, RgbaImage, imageops};

    #[test]
    fn crop_transform_matches_independent_reference_without_losing_alpha() {
        let source = RgbaImage::from_fn(17, 13, |x, y| {
            Rgba([x as u8 * 9, y as u8 * 17, (x + y) as u8, (x * y) as u8])
        });
        let pixels = Pixels {
            x: 3,
            y: 2,
            width: 9,
            height: 5,
        };
        for rotation in 0..4 {
            for flip_x in [false, true] {
                for flip_y in [false, true] {
                    let plan = CropPlan {
                        pixels,
                        rotation,
                        flip_x,
                        flip_y,
                    };
                    let mut expected = imageops::crop_imm(&source, 3, 2, 9, 5).to_image();
                    if flip_x {
                        imageops::flip_horizontal_in_place(&mut expected);
                    }
                    if flip_y {
                        imageops::flip_vertical_in_place(&mut expected);
                    }
                    for _ in 0..rotation {
                        expected = imageops::rotate90(&expected);
                    }
                    let actual = plan
                        .apply(&DynamicImage::ImageRgba8(source.clone()))
                        .unwrap();
                    assert_eq!(CropPlan::parse(&plan.argument()), Some(plan));
                    assert_eq!((actual.width, actual.height), expected.dimensions());
                    assert_eq!(actual.bytes, expected.into_raw());
                }
            }
        }
        assert!(CropPlan::parse("0,0,32768,32768,0,0,0").is_none());
        assert!(CropPlan::parse("1,2,3,4,0,0,2").is_none());
        assert!(CropPlan::parse("1,2,3,4,0,0,0,0").is_none());
    }

    #[test]
    fn exports_atomic_png_and_preserves_existing_targets_and_replaced_sources() {
        use std::{fs, os::unix::fs::symlink, path::PathBuf};

        let _export_guard = EXPORT_TESTS.lock().unwrap();
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let scratch =
            Scratch(std::env::temp_dir().join(format!("jwm-crop-{}", std::process::id())));
        fs::create_dir(&scratch.0).unwrap();
        let source = scratch.0.join("source.png");
        let output = scratch.0.join("output.png");
        let link = scratch.0.join("link.png");
        let missing = scratch.0.join("missing.png");
        let image = RgbaImage::from_pixel(8, 4, Rgba([225, 142, 28, 31]));
        image.save(&source).unwrap();
        let before = fs::read(&source).unwrap();
        let version = FileVersion::from(&source.metadata().unwrap());
        let plan = CropPlan {
            pixels: Pixels {
                x: 2,
                y: 0,
                width: 4,
                height: 3,
            },
            rotation: 1,
            flip_x: true,
            flip_y: false,
        };
        let cancelled = AtomicBool::new(false);
        export(&source, version, &output, plan, &cancelled).unwrap();
        let result = image::open(&output).unwrap().to_rgba8();
        assert_eq!(result.dimensions(), (3, 4));
        assert!(
            result
                .pixels()
                .all(|pixel| *pixel == Rgba([225, 142, 28, 31]))
        );
        assert_eq!(fs::read(&source).unwrap(), before);
        let output_bytes = fs::read(&output).unwrap();
        symlink(&output, &link).unwrap();
        for existing in [&source, &output, &link] {
            assert!(
                export(&source, version, existing, plan, &cancelled)
                    .unwrap_err()
                    .contains("已存在")
            );
        }
        assert!(link.is_symlink());
        assert_eq!(fs::read(&output).unwrap(), output_bytes);
        cancelled.store(true, Ordering::Relaxed);
        assert!(export(&source, version, &missing, plan, &cancelled).is_err());
        assert!(!missing.exists());
        cancelled.store(false, Ordering::Relaxed);
        let replacement = scratch.0.join("replacement.png");
        RgbaImage::new(8, 4).save(&replacement).unwrap();
        fs::rename(replacement, &source).unwrap();
        assert_eq!(
            export(&source, version, &missing, plan, &cancelled).unwrap_err(),
            CHANGED_IMAGE
        );
        assert!(!missing.exists());
    }
}
