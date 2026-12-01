//! Read-only, bounded photo metadata for callers that own file identity and isolation.

use exif::{DateTime, Exif, In, Tag, Value};
use image::{ImageDecoder, ImageFormat, ImageReader};
use serde::{Deserialize, Serialize};
use std::io::{self, BufReader, Cursor, Read};

pub const MAX_SCAN_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub enum ColorProfile {
    Unavailable,
    Absent,
    Invalid,
    Embedded { color_space: String, bytes: usize },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PhotoMetadata {
    pub format: Option<String>,
    pub dimensions: Option<(u32, u32)>,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub captured_at: Option<String>,
    pub orientation: Option<u8>,
    pub location: Option<(f64, f64)>,
    pub color_profile: ColorProfile,
    pub scan_limited: bool,
}

/// Inspect a bounded prefix. The image decoders here read headers and metadata
/// only. A TIFF directory or a trailing chunk outside the prefix may be absent.
pub fn inspect_image(source: impl Read, file_bytes: u64) -> io::Result<PhotoMetadata> {
    let mut bytes = Vec::new();
    source
        .take(file_bytes.min(MAX_SCAN_BYTES as u64))
        .read_to_end(&mut bytes)?;
    let mut reader = ImageReader::new(Cursor::new(bytes.as_slice())).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image_format = reader.format();
    let mut color_profile = ColorProfile::Unavailable;
    let mut dimensions = None;
    if matches!(
        image_format,
        Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP | ImageFormat::Tiff)
    ) && let Ok(mut decoder) = reader.into_decoder()
    {
        dimensions = Some(decoder.dimensions());
        color_profile = match decoder.icc_profile() {
            Ok(Some(profile)) => inspect_profile(&profile),
            Ok(None) => ColorProfile::Absent,
            Err(_) => ColorProfile::Unavailable,
        };
    }

    let mut info = PhotoMetadata {
        format: image_format.map(|format| format!("{format:?}")),
        dimensions,
        camera: None,
        lens: None,
        captured_at: None,
        orientation: None,
        location: None,
        color_profile,
        scan_limited: file_bytes > MAX_SCAN_BYTES as u64,
    };
    if let Ok(exif) =
        exif::Reader::new().read_from_container(&mut BufReader::new(Cursor::new(bytes.as_slice())))
    {
        info.camera = camera(&exif);
        info.lens = text(&exif, Tag::LensModel);
        info.captured_at = capture_time(&exif);
        info.orientation = exif
            .get_field(Tag::Orientation, In::PRIMARY)
            .and_then(|field| field.value.get_uint(0))
            .filter(|value| (1..=8).contains(value))
            .map(|value| value as u8);
        info.location = coordinate(
            &exif,
            Tag::GPSLatitude,
            Tag::GPSLatitudeRef,
            b'N',
            b'S',
            90.,
        )
        .zip(coordinate(
            &exif,
            Tag::GPSLongitude,
            Tag::GPSLongitudeRef,
            b'E',
            b'W',
            180.,
        ));
    }
    Ok(info)
}

fn ascii(exif: &Exif, tag: Tag) -> Option<&[u8]> {
    let Value::Ascii(parts) = &exif.get_field(tag, In::PRIMARY)?.value else {
        return None;
    };
    parts.first().map(Vec::as_slice)
}

fn text(exif: &Exif, tag: Tag) -> Option<String> {
    let source = ascii(exif, tag)?;
    let sanitized: String = String::from_utf8_lossy(&source[..source.len().min(512)])
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .take(80)
        .collect();
    let sanitized = sanitized.trim();
    (!sanitized.is_empty()).then(|| sanitized.to_owned())
}

fn camera(exif: &Exif) -> Option<String> {
    match (text(exif, Tag::Make), text(exif, Tag::Model)) {
        (Some(make), Some(model)) if !model.to_lowercase().starts_with(&make.to_lowercase()) => {
            Some(format!("{make} {model}"))
        }
        (make, model) => model.or(make),
    }
}

fn capture_time(exif: &Exif) -> Option<String> {
    let time = DateTime::from_ascii(ascii(exif, Tag::DateTimeOriginal)?).ok()?;
    let days = [
        31,
        28 + u8::from(
            time.year.is_multiple_of(4)
                && (!time.year.is_multiple_of(100) || time.year.is_multiple_of(400)),
        ),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let maximum = days.get(usize::from(time.month.checked_sub(1)?))?;
    if time.year == 0
        || time.day == 0
        || time.day > *maximum
        || time.hour > 23
        || time.minute > 59
        || time.second > 60
    {
        return None;
    }
    let mut formatted = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        time.year, time.month, time.day, time.hour, time.minute, time.second
    );
    if let Some(subseconds) = ascii(exif, Tag::SubSecTimeOriginal)
        && (1..=9).contains(&subseconds.len())
        && subseconds.iter().all(u8::is_ascii_digit)
    {
        formatted.push('.');
        formatted.push_str(std::str::from_utf8(subseconds).ok()?);
    }
    let offset = ascii(exif, Tag::OffsetTimeOriginal).and_then(|offset| {
        let [
            sign @ (b'+' | b'-'),
            hours_a,
            hours_b,
            b':',
            minutes_a,
            minutes_b,
        ] = *offset
        else {
            return None;
        };
        let pair = |a: u8, b: u8| {
            (a.is_ascii_digit() && b.is_ascii_digit()).then(|| (a - b'0') * 10 + b - b'0')
        };
        (pair(hours_a, hours_b)? <= 23 && pair(minutes_a, minutes_b)? <= 59).then(|| {
            format!(
                " {}{}{}:{}{}",
                char::from(sign),
                char::from(hours_a),
                char::from(hours_b),
                char::from(minutes_a),
                char::from(minutes_b)
            )
        })
    });
    if let Some(offset) = offset {
        formatted.push_str(&offset);
    }
    Some(formatted)
}

fn coordinate(
    exif: &Exif,
    value: Tag,
    reference: Tag,
    pos: u8,
    neg: u8,
    limit: f64,
) -> Option<f64> {
    let [direction] = *ascii(exif, reference)? else {
        return None;
    };
    let sign = if direction == pos {
        1.
    } else if direction == neg {
        -1.
    } else {
        return None;
    };
    let Value::Rational(values) = &exif.get_field(value, In::PRIMARY)?.value else {
        return None;
    };
    let [degrees, minutes, seconds] = values.as_slice() else {
        return None;
    };
    if [degrees, minutes, seconds]
        .iter()
        .any(|value| value.denom == 0)
    {
        return None;
    }
    let (degrees, minutes, seconds) = (degrees.to_f64(), minutes.to_f64(), seconds.to_f64());
    let result = degrees + minutes / 60. + seconds / 3600.;
    (minutes < 60. && seconds < 60. && result <= limit).then_some(sign * result)
}

fn inspect_profile(profile: &[u8]) -> ColorProfile {
    if profile.len() < 128 || &profile[36..40] != b"acsp" {
        return ColorProfile::Invalid;
    }
    let size = u32::from_be_bytes(profile[..4].try_into().unwrap()) as usize;
    if size < 128 || size > profile.len() {
        return ColorProfile::Invalid;
    }
    let color_space = match &profile[16..20] {
        b"RGB " => "RGB",
        b"GRAY" => "Gray",
        b"CMYK" => "CMYK",
        b"Lab " => "Lab",
        b"XYZ " => "XYZ",
        b"YCbr" => "YCbCr",
        _ => "Other",
    };
    ColorProfile::Embedded {
        color_space: color_space.into(),
        bytes: size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exif::{Field, experimental::Writer};

    #[test]
    fn recovers_primary_capture_fields_and_signed_coordinates_in_both_byte_orders() {
        let field = |tag, value| Field {
            tag,
            ifd_num: In::PRIMARY,
            value,
        };
        let string = |text: &str| Value::Ascii(vec![text.as_bytes().to_vec()]);
        let gps =
            |parts: [(u32, u32); 3]| Value::Rational(parts.into_iter().map(Into::into).collect());
        let fields = [
            field(Tag::Make, string("Fixture")),
            field(Tag::Model, string("Fixture Camera")),
            field(Tag::LensModel, string("35 mm\nWide")),
            field(Tag::DateTimeOriginal, string("2024:02:29 08:09:10")),
            field(Tag::SubSecTimeOriginal, string("125")),
            field(Tag::OffsetTimeOriginal, string("+08:30")),
            field(Tag::Orientation, Value::Short(vec![6])),
            field(Tag::GPSLatitudeRef, string("S")),
            field(Tag::GPSLatitude, gps([(33, 1), (51, 1), (30, 1)])),
            field(Tag::GPSLongitudeRef, string("E")),
            field(Tag::GPSLongitude, gps([(151, 1), (12, 1), (53, 1)])),
        ];
        for little_endian in [false, true] {
            let mut writer = Writer::new();
            for field in &fields {
                writer.push_field(field);
            }
            let mut tiff = Cursor::new(Vec::new());
            writer.write(&mut tiff, little_endian).unwrap();
            let tiff = tiff.into_inner();
            let info = inspect_image(tiff.as_slice(), tiff.len() as u64).unwrap();
            assert_eq!(info.camera.as_deref(), Some("Fixture Camera"));
            assert_eq!(info.lens.as_deref(), Some("35 mmWide"));
            assert_eq!(
                info.captured_at.as_deref(),
                Some("2024-02-29 08:09:10.125 +08:30")
            );
            assert_eq!(info.orientation, Some(6));
            let (lat, lon) = info.location.unwrap();
            assert!((lat + 33.858_333).abs() < 0.000_001);
            assert!((lon - 151.214_722).abs() < 0.000_001);
        }
    }

    #[test]
    fn bounds_metadata_reads_and_does_not_claim_an_incomplete_icc_header() {
        let mut source = io::repeat(0);
        let mut guarded = io::Read::by_ref(&mut source).take((MAX_SCAN_BYTES + 1) as u64);
        let info = inspect_image(&mut guarded, u64::MAX).unwrap();
        assert!(info.scan_limited);
        let mut terminal = [0; 2];
        assert_eq!(guarded.limit(), 1);
        assert_eq!(guarded.read(&mut terminal).unwrap(), 1);
        assert!(matches!(inspect_profile(&[0; 127]), ColorProfile::Invalid));
        let mut header = [0; 128];
        header[..4].copy_from_slice(&128_u32.to_be_bytes());
        header[16..20].copy_from_slice(b"CMYK");
        header[36..40].copy_from_slice(b"acsp");
        assert!(matches!(
            inspect_profile(&header),
            ColorProfile::Embedded { color_space, bytes: 128 } if color_space == "CMYK"
        ));
        header[..4].copy_from_slice(&200_u32.to_be_bytes());
        assert!(matches!(inspect_profile(&header), ColorProfile::Invalid));
    }
}
