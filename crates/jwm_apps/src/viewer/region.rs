//! Real bounded random-access pixels for binary PNM and uncompressed BMP.
use super::*;
use std::os::unix::fs::FileExt;
#[derive(Clone, Copy, Debug)]
pub(super) struct Header {
    pub width: u32,
    pub height: u32,
    offset: u64,
    stride: u64,
    channels: u8,
    bgr: bool,
    bottom_up: bool,
}
impl Header {
    pub fn probe(file: &File) -> Result<Option<Self>, String> {
        Self::probe_size(file, file.metadata().map_err(|e| e.to_string())?.len())
    }
    pub fn probe_size(file: &File, file_len: u64) -> Result<Option<Self>, String> {
        let mut bytes = vec![0; 4096];
        let length = file.read_at(&mut bytes, 0).map_err(|e| e.to_string())?;
        bytes.truncate(length);
        let header = if bytes.starts_with(b"BM") {
            if bytes.len() < 54 {
                return Err("BMP header truncated".into());
            }
            let u32at = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
            let signed_w = u32at(18) as i32;
            let signed_h = u32at(22) as i32;
            let bits = u16::from_le_bytes(bytes[28..30].try_into().unwrap());
            if u32at(14) != 40
                || u16::from_le_bytes(bytes[26..28].try_into().unwrap()) != 1
                || u32at(30) != 0
                || !matches!(bits, 24 | 32)
            {
                return Ok(None);
            }
            if signed_w <= 0 || signed_h == 0 || signed_h == i32::MIN {
                return Err("Invalid BMP dimensions".into());
            }
            let channels = (bits / 8) as u8;
            let width = signed_w as u32;
            let height = signed_h.unsigned_abs();
            Self {
                width,
                height,
                offset: u32at(10) as u64,
                stride: (u64::from(width) * u64::from(channels)).div_ceil(4) * 4,
                channels,
                bgr: true,
                bottom_up: signed_h > 0,
            }
        } else if bytes.starts_with(b"P6") || bytes.starts_with(b"P5") {
            let mut at = 2;
            let mut number = || -> Result<u32, String> {
                loop {
                    while bytes.get(at).is_some_and(|b| b.is_ascii_whitespace()) {
                        at += 1;
                    }
                    if bytes.get(at) == Some(&b'#') {
                        while bytes.get(at).is_some_and(|b| *b != b'\n') {
                            at += 1;
                        }
                    } else {
                        break;
                    }
                }
                let begin = at;
                while bytes.get(at).is_some_and(u8::is_ascii_digit) {
                    at += 1;
                }
                std::str::from_utf8(&bytes[begin..at])
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .ok_or("Invalid PNM header".into())
            };
            let width = number()?;
            let height = number()?;
            let max = number()?;
            if max != 255 {
                return Ok(None);
            }
            if !bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
                return Err("PNM delimiter missing".into());
            }
            at += 1;
            let channels = if bytes[1] == b'6' { 3 } else { 1 };
            Self {
                width,
                height,
                offset: at as u64,
                stride: u64::from(width) * u64::from(channels),
                channels,
                bgr: false,
                bottom_up: false,
            }
        } else {
            return Ok(None);
        };
        if header.width == 0
            || header.height == 0
            || header.width > 65536
            || header.height > 65536
            || header.offset < if header.bgr { 54 } else { 1 }
            || header
                .offset
                .checked_add(
                    header
                        .stride
                        .checked_mul(u64::from(header.height))
                        .ok_or("Raster length overflow")?,
                )
                .is_none_or(|end| end > file_len)
        {
            return Err("Region raster dimensions or length invalid".into());
        }
        Ok(Some(header))
    }
    pub fn overview(self) -> Plan {
        let mut step = 1;
        while self.width.div_ceil(step) > 1024 || self.height.div_ceil(step) > 1024 {
            step *= 2;
        }
        Plan {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
            step,
        }
    }
}
#[derive(Clone)]
pub(super) struct Source {
    pub file: Arc<File>,
    pub path: PathBuf,
    pub version: FileVersion,
    pub geometry: Geometry,
}
#[derive(Clone, Copy)]
pub(super) enum Geometry {
    Raster(Header),
    Tiff(jwm_tiff_region::SourceInfo),
    JpegSequential(u32, u32),
}
impl Geometry {
    pub fn extent(self) -> (u32, u32) {
        match self {
            Self::Raster(header) => (header.width, header.height),
            Self::Tiff(info) => (info.width, info.height),
            Self::JpegSequential(w, h) => (w, h),
        }
    }
    pub fn is_jpeg(self) -> bool {
        matches!(self, Self::JpegSequential(..))
    }
    pub fn is_tiff(self) -> bool {
        matches!(self, Self::Tiff(_))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Plan {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub step: u32,
}
impl Plan {
    pub fn dimensions(self) -> (u32, u32) {
        (
            self.width.div_ceil(self.step.max(1)),
            self.height.div_ceil(self.step.max(1)),
        )
    }
    pub fn valid(self) -> bool {
        let (w, h) = self.dimensions();
        self.width > 0
            && self.height > 0
            && self.step.is_power_of_two()
            && self.step <= 1024
            && w <= 1024
            && h <= 1024
    }
    pub fn argument(self) -> String {
        format!(
            "{},{},{},{},{}",
            self.x, self.y, self.width, self.height, self.step
        )
    }
    pub fn parse(value: &str) -> Option<Self> {
        let mut values = value.split(',');
        let mut n = || values.next()?.parse().ok();
        let plan = Self {
            x: n()?,
            y: n()?,
            width: n()?,
            height: n()?,
            step: n()?,
        };
        (values.next().is_none() && plan.valid()).then_some(plan)
    }
}
#[cfg(test)]
pub(super) fn read(
    file: &File,
    plan: Plan,
    max_pixels: u64,
    cancel: &AtomicBool,
) -> Result<DecodedImage, String> {
    read_with_len(
        file,
        plan,
        max_pixels,
        cancel,
        file.metadata().map_err(|e| e.to_string())?.len(),
    )
}
pub(super) fn read_with_len(
    file: &File,
    plan: Plan,
    max_pixels: u64,
    cancel: &AtomicBool,
    file_len: u64,
) -> Result<DecodedImage, String> {
    read_pixels::<false>(file, plan, max_pixels, cancel, file_len)
}

pub(super) fn read_cairo_with_len(
    file: &File,
    plan: Plan,
    max_pixels: u64,
    cancel: &AtomicBool,
    file_len: u64,
) -> Result<PreparedImage, String> {
    // Specialize full-resolution viewport rows; retain the existing
    // sampled and small-edge path.
    if plan.step == 1 && plan.width >= 256 {
        read_pixels::<true>(file, plan, max_pixels, cancel, file_len).map(PreparedImage::from)
    } else {
        read_with_len(file, plan, max_pixels, cancel, file_len).map(prepare_surface_pixels)
    }
}

// PNM and BI_RGB source pixels are always opaque. The Cairo path emits
// native-endian ARGB32 directly; crop/export still receives straight RGBA.
fn read_pixels<const CAIRO: bool>(
    file: &File,
    plan: Plan,
    max_pixels: u64,
    cancel: &AtomicBool,
    file_len: u64,
) -> Result<DecodedImage, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Region cancelled".into());
    }
    let header = Header::probe_size(file, file_len)?.ok_or("Unsupported region format")?;
    let (w, h) = plan.dimensions();
    if (CAIRO && plan.step != 1)
        || plan.step == 0
        || !plan.step.is_power_of_two()
        || plan
            .x
            .checked_add(plan.width)
            .is_none_or(|end| end > header.width)
        || plan
            .y
            .checked_add(plan.height)
            .is_none_or(|end| end > header.height)
        || w == 0
        || h == 0
        || u64::from(w) * u64::from(h) > max_pixels
    {
        return Err("Region bounds invalid".into());
    }
    let mut output = vec![0u8; w as usize * h as usize * 4];
    let mut row = vec![0u8; plan.width as usize * header.channels as usize];
    for oy in 0..h {
        if cancel.load(Ordering::Relaxed) {
            return Err("Region cancelled".into());
        }
        let sy = plan.y + oy * plan.step;
        let sy = if header.bottom_up {
            header.height - 1 - sy
        } else {
            sy
        };
        file.read_exact_at(
            &mut row,
            header.offset
                + u64::from(sy) * header.stride
                + u64::from(plan.x) * u64::from(header.channels),
        )
        .map_err(|e| e.to_string())?;
        if CAIRO {
            let destination =
                &mut output[oy as usize * w as usize * 4..(oy as usize + 1) * w as usize * 4];
            match (header.channels, header.bgr) {
                (1, _) => write_opaque_row::<1, false>(&row, destination),
                (3, false) => write_opaque_row::<3, false>(&row, destination),
                (3, true) => write_opaque_row::<3, true>(&row, destination),
                (4, true) => write_opaque_row::<4, true>(&row, destination),
                _ => unreachable!("region header validates channels"),
            }
        } else {
            for ox in 0..w {
                let at = ox as usize * plan.step as usize * header.channels as usize;
                let pixel = if header.channels == 1 {
                    [row[at]; 3]
                } else if header.bgr {
                    [row[at + 2], row[at + 1], row[at]]
                } else {
                    [row[at], row[at + 1], row[at + 2]]
                };
                let p = (oy as usize * w as usize + ox as usize) * 4;
                output[p..p + 3].copy_from_slice(&pixel);
                output[p + 3] = 255;
            }
        }
    }
    Ok(DecodedImage {
        pixels: output,
        width: w,
        height: h,
    })
}

fn write_opaque_row<const CHANNELS: usize, const BGR: bool>(row: &[u8], dest: &mut [u8]) {
    debug_assert_eq!(row.len() / CHANNELS, dest.len() / 4);
    for (s, d) in row
        .as_chunks::<CHANNELS>()
        .0
        .iter()
        .zip(dest.as_chunks_mut::<4>().0)
    {
        let [r, g, b] = if CHANNELS == 1 {
            [s[0]; 3]
        } else if BGR {
            [s[2], s[1], s[0]]
        } else {
            [s[0], s[1], s[2]]
        };
        *d = u32::from_be_bytes([255, r, g, b]).to_ne_bytes();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opaque_cairo_rows_match_rgba_conversion_across_formats_and_scale() {
        let root = std::env::temp_dir().join(format!("jwm-region-cairo-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let (width, height) = (521u32, 19u32);
        for (format, channels, bottom_up) in [
            ("p5", 1usize, false),
            ("p6", 3, false),
            ("bmp", 3, true),
            ("bmp", 3, false),
            ("bmp", 4, true),
            ("bmp", 4, false),
        ] {
            let path = root.join(format!("{format}-{channels}-{bottom_up}"));
            let bmp = format == "bmp";
            let active = width as usize * channels;
            let stride = if bmp { active.div_ceil(4) * 4 } else { active };
            let mut bytes = if bmp {
                let mut header = vec![0u8; 54];
                header[0..2].copy_from_slice(b"BM");
                header[2..6].copy_from_slice(&(54 + stride as u32 * height).to_le_bytes());
                header[10..14].copy_from_slice(&54u32.to_le_bytes());
                header[14..18].copy_from_slice(&40u32.to_le_bytes());
                header[18..22].copy_from_slice(&width.to_le_bytes());
                let signed_h = if bottom_up {
                    height as i32
                } else {
                    -(height as i32)
                };
                header[22..26].copy_from_slice(&signed_h.to_le_bytes());
                header[26..28].copy_from_slice(&1u16.to_le_bytes());
                header[28..30].copy_from_slice(&((channels * 8) as u16).to_le_bytes());
                header
            } else {
                format!(
                    "P{}\n{width} {height}\n255\n",
                    if channels == 1 { 5 } else { 6 }
                )
                .into_bytes()
            };
            for y in 0..height {
                bytes.extend(
                    (0..stride).map(|i| ((i as u32 * 37 + y * 59) ^ (i as u32 >> 8)) as u8),
                );
            }
            fs::write(&path, &bytes).unwrap();
            let file = File::open(path).unwrap();
            let length = bytes.len() as u64;
            let cancel = AtomicBool::new(false);
            for (w, step) in [(255, 1), (256, 1), (514, 1), (513, 2), (513, 4)] {
                let plan = Plan {
                    x: 3,
                    y: 2,
                    width: w,
                    height: 13,
                    step,
                };
                let raw = read_with_len(&file, plan, 1024 * 1024, &cancel, length).unwrap();
                // The ordinary crop path preserves straight RGBA, including
                // opaque normalization of reserved BMP32 bytes.
                assert!(raw.pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
                let expected = prepare_surface_pixels(raw);
                let actual =
                    read_cairo_with_len(&file, plan, 1024 * 1024, &cancel, length).unwrap();
                assert_eq!(
                    (expected.width, expected.height),
                    (actual.width, actual.height)
                );
                assert_eq!(expected.pixels.as_ref(), actual.pixels.as_ref());
                assert!(read_cairo_with_len(&file, plan, 1, &cancel, length).is_err());
                assert!(
                    read_cairo_with_len(&file, plan, 1024 * 1024, &AtomicBool::new(true), length)
                        .is_err()
                );
                assert!(
                    read_cairo_with_len(&file, plan, 1024 * 1024, &cancel, length - 1).is_err()
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn genuine_regions_are_exact_bounded_and_cancel_before_pixels() {
        use super::super::crop::export;

        let _export_guard = super::super::crop::EXPORT_TESTS.lock().unwrap();
        let path = std::env::temp_dir().join(format!("jwm-region-{}.ppm", std::process::id()));
        let mut file = File::create(&path).unwrap();
        use std::io::Write;
        file.write_all(b"P6\n# owned\n16000 12000\n255\n").unwrap();
        let offset = file.metadata().unwrap().len();
        file.set_len(offset + 16000 * 12000 * 3).unwrap();
        drop(file);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let plan = Plan {
            x: 7990,
            y: 5990,
            width: 32,
            height: 32,
            step: 1,
        };
        let row: Vec<_> = (0..32).flat_map(|x| [x as u8, 77, 123]).collect();
        for y in 5990..6022 {
            file.write_all_at(&row, offset + (y * 16000 + 7990) * 3)
                .unwrap();
        }
        let image = read(&file, plan, 1024 * 1024, &AtomicBool::new(false)).unwrap();
        assert_eq!((image.width, image.height), (32, 32));
        for row in image.pixels.as_chunks::<{ 32 * 4 }>().0 {
            for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                assert_eq!(*pixel, [x as u8, 77, 123, 255]);
            }
        }
        assert!(read(&file, plan, 1024 * 1024, &AtomicBool::new(true)).is_err());
        assert!(
            read(
                &file,
                Plan {
                    x: 15999,
                    width: 2,
                    ..plan
                },
                1024 * 1024,
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert_eq!(
            Header::probe(&file)
                .unwrap()
                .unwrap()
                .overview()
                .dimensions(),
            (1000, 750)
        );
        let version = FileVersion::from(&file.metadata().unwrap());
        let target = path.with_extension("crop.png");
        let crop = super::super::crop::CropPlan {
            pixels: super::super::crop::Pixels {
                x: 7990,
                y: 5990,
                width: 32,
                height: 32,
            },
            rotation: 1,
            flip_x: true,
            flip_y: false,
        };
        export(&path, version, &target, crop, &AtomicBool::new(false)).unwrap();
        let output = image::open(&target).unwrap().to_rgba8();
        assert_eq!(output.dimensions(), (32, 32));
        for y in 0..32 {
            for x in 0..32 {
                assert_eq!(output.get_pixel(x, y).0, [(31 - y) as u8, 77, 123, 255]);
            }
        }
        std::fs::remove_file(target).unwrap();
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn bmp_bottom_up_top_down_padding_and_gray_are_normalized() {
        for top_down in [false, true] {
            let path = std::env::temp_dir()
                .join(format!("jwm-region-bmp-{}-{top_down}", std::process::id()));
            let mut bytes = vec![0u8; 54];
            bytes[..2].copy_from_slice(b"BM");
            bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
            bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
            bytes[18..22].copy_from_slice(&3i32.to_le_bytes());
            bytes[22..26].copy_from_slice(&(if top_down { -2i32 } else { 2 }).to_le_bytes());
            bytes[26..28].copy_from_slice(&1u16.to_le_bytes());
            bytes[28..30].copy_from_slice(&24u16.to_le_bytes());
            let top = [0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0];
            let bottom = [5, 6, 7, 8, 9, 10, 11, 12, 13, 0, 0, 0];
            if top_down {
                bytes.extend(top);
                bytes.extend(bottom);
            } else {
                bytes.extend(bottom);
                bytes.extend(top);
            }
            std::fs::write(&path, bytes).unwrap();
            let file = File::open(&path).unwrap();
            let image = read(
                &file,
                Plan {
                    x: 1,
                    y: 0,
                    width: 2,
                    height: 2,
                    step: 1,
                },
                100,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(
                image.pixels,
                [
                    0, 255, 0, 255, 0, 0, 255, 255, 10, 9, 8, 255, 13, 12, 11, 255
                ]
            );
            std::fs::remove_file(path).unwrap();
        }
        let path = std::env::temp_dir().join(format!("jwm-region-gray-{}", std::process::id()));
        let mut bytes = b"P5\n3 2\n255\n".to_vec();
        bytes.extend([32, 35, 0, 127, 255, 1]);
        fs::write(&path, bytes).unwrap();
        let file = File::open(&path).unwrap();
        let image = read(
            &file,
            Plan {
                x: 0,
                y: 0,
                width: 3,
                height: 2,
                step: 1,
            },
            100,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            image.pixels,
            [
                32, 32, 32, 255, 35, 35, 35, 255, 0, 0, 0, 255, 127, 127, 127, 255, 255, 255, 255,
                255, 1, 1, 1, 255
            ]
        );
        fs::remove_file(path).unwrap();
        let path =
            std::env::temp_dir().join(format!("jwm-region-delimiter-{}", std::process::id()));
        fs::write(&path, b"P5\n1 1\n255\r\n").unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(
            read(
                &file,
                Plan {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                    step: 1
                },
                1,
                &AtomicBool::new(false)
            )
            .unwrap()
            .pixels,
            [10, 10, 10, 255]
        );
        assert_eq!(
            image::ImageReader::open(&path)
                .unwrap()
                .with_guessed_format()
                .unwrap()
                .decode()
                .unwrap()
                .to_luma8()
                .as_raw(),
            &[10]
        );
        fs::remove_file(path).unwrap();
    }
}
