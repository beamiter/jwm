#![cfg(target_os = "linux")]
use jwm_tiff_region::{Error, Region, read_region};
use std::{
    fs::{self, File},
    io::{Seek, SeekFrom},
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new(bytes: &[u8]) -> Self {
        let p = std::env::temp_dir().join(format!(
            "jwm-tiff-region-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&p, bytes).unwrap();
        Self(p)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn pixel(x: u32, y: u32) -> [u8; 3] {
    [
        (x * 31 + y * 7) as u8,
        (x * 11 + y * 13) as u8,
        (x ^ y) as u8,
    ]
}
// Owned odd-sized RGB8 image with padded edge tiles or final short strip.
fn fixture(w: u32, h: u32, tile: bool, orientation: u32) -> Vec<u8> {
    let bw = if tile { 16 } else { w };
    let bh = 16;
    let across = w.div_ceil(bw);
    let down = h.div_ceil(bh);
    let n = across * down;
    let fields = if tile { 12 } else { 11 };
    let bits = 8 + 2 + fields * 12 + 4;
    let offsets = bits + 6;
    let counts = offsets + 4 * n;
    let start = counts + 4 * n;
    let mut raw = Vec::new();
    raw.extend(b"II");
    raw.extend(42u16.to_le_bytes());
    raw.extend(8u32.to_le_bytes());
    raw.extend((fields as u16).to_le_bytes());
    let mut tag = |id: u16, kind: u16, count: u32, value: u32| {
        raw.extend(id.to_le_bytes());
        raw.extend(kind.to_le_bytes());
        raw.extend(count.to_le_bytes());
        raw.extend(value.to_le_bytes());
    };
    tag(256, 4, 1, w);
    tag(257, 4, 1, h);
    tag(258, 3, 3, bits);
    tag(259, 3, 1, 1);
    tag(262, 3, 1, 2);
    if !tile {
        tag(273, 4, n, offsets);
    }
    tag(274, 3, 1, orientation);
    tag(277, 3, 1, 3);
    if !tile {
        tag(278, 4, 1, bh);
        tag(279, 4, n, counts);
    }
    tag(284, 3, 1, 1);
    if tile {
        tag(322, 4, 1, bw);
        tag(323, 4, 1, bh);
        tag(324, 4, n, offsets);
        tag(325, 4, n, counts);
    }
    raw.extend(0u32.to_le_bytes());
    raw.extend([8, 0, 8, 0, 8, 0]);
    let mut data = Vec::new();
    let mut sizes = Vec::new();
    for by in 0..down {
        for bx in 0..across {
            raw.extend((start + data.len() as u32).to_le_bytes());
            let height = if tile { bh } else { bh.min(h - by * bh) };
            let begin = data.len();
            for dy in 0..height {
                for dx in 0..bw {
                    data.extend(pixel(bx * bw + dx, by * bh + dy));
                }
            }
            sizes.push((data.len() - begin) as u32);
        }
    }
    for size in sizes {
        raw.extend(size.to_le_bytes());
    }
    raw.extend(data);
    raw
}
#[test]
fn exact_rgb_regions_on_odd_tiled_and_stripped_edges() {
    let no = AtomicBool::new(false);
    for tile in [false, true] {
        let bytes = fixture(71, 53, tile, 1);
        let fx = Fixture::new(&bytes);
        let mut file = File::open(&fx.0).unwrap();
        file.seek(SeekFrom::Start(5)).unwrap();
        for step in [1, 2, 4, 16, 32] {
            for (x, y, rw, rh) in [
                (0, 0, 71, 53),
                (14, 15, 43, 35),
                (69, 51, 2, 2),
                (1, 1, 17, 17),
            ] {
                let got = read_region(
                    &file,
                    bytes.len() as u64,
                    Region {
                        x,
                        y,
                        width: rw,
                        height: rh,
                        step,
                    },
                    &no,
                )
                .unwrap();
                assert_eq!(
                    (got.width, got.height),
                    (rw.div_ceil(step), rh.div_ceil(step))
                );
                for oy in 0..got.height {
                    for ox in 0..got.width {
                        let idx = ((oy * got.width + ox) * 4) as usize;
                        let [r, g, b] = pixel(x + ox * step, y + oy * step);
                        assert_eq!(&got.rgba[idx..idx + 4], &[r, g, b, 255]);
                    }
                }
            }
        }
        assert_eq!(file.stream_position().unwrap(), 5);
    }
}
#[test]
fn rejects_truncated_bounds_bad_profile_and_cancelled() {
    let no = AtomicBool::new(false);
    let bytes = fixture(71, 53, true, 1);
    let fx = Fixture::new(&bytes);
    let file = File::open(&fx.0).unwrap();
    let valid = Region {
        x: 0,
        y: 0,
        width: 15,
        height: 15,
        step: 1,
    };
    for n in [0, 7, 100, bytes.len() - 1] {
        assert!(read_region(&file, n as u64, valid, &no).is_err());
    }
    for bad in [
        Region { x: 71, ..valid },
        Region { step: 0, ..valid },
        Region { step: 3, ..valid },
        Region {
            width: u32::MAX,
            ..valid
        },
    ] {
        assert_eq!(
            read_region(&file, bytes.len() as u64, bad, &no),
            Err(Error::Bounds)
        );
    }
    assert_eq!(
        read_region(&file, bytes.len() as u64, valid, &AtomicBool::new(true)),
        Err(Error::Cancelled)
    );
    let rotated = fixture(71, 53, true, 6);
    let fx = Fixture::new(&rotated);
    let file = File::open(&fx.0).unwrap();
    assert_eq!(
        read_region(&file, rotated.len() as u64, valid, &no),
        Err(Error::Unsupported)
    );
}

#[test]
fn compressed_strips_match_full_decode_and_math() {
    use std::io::Cursor;
    use tiff::{
        decoder::{Decoder, DecodingResult},
        encoder::{Compression, DeflateLevel, TiffEncoder, colortype::RGB8},
    };
    let (w, h) = (257, 199);
    let data: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).flat_map(move |x| pixel(x, y)))
        .collect();
    for compression in [
        Compression::Lzw,
        Compression::Deflate(DeflateLevel::Balanced),
    ] {
        let mut encoded = Cursor::new(Vec::new());
        let mut writer = TiffEncoder::new(&mut encoded)
            .unwrap()
            .with_compression(compression);
        let mut image = writer.new_image::<RGB8>(w, h).unwrap();
        image.rows_per_strip(17).unwrap();
        image.write_data(&data).unwrap();
        let encoded = encoded.into_inner();
        let DecodingResult::U8(full) = Decoder::new(Cursor::new(&encoded))
            .unwrap()
            .read_image()
            .unwrap()
        else {
            panic!("unexpected format")
        };
        assert_eq!(full, data);
        let fixture = Fixture::new(&encoded);
        let file = File::open(&fixture.0).unwrap();
        for region in [
            Region {
                x: 128,
                y: 15,
                width: 129,
                height: 184,
                step: 1,
            },
            Region {
                x: 3,
                y: 1,
                width: 254,
                height: 198,
                step: 32,
            },
        ] {
            let got =
                read_region(&file, encoded.len() as u64, region, &AtomicBool::new(false)).unwrap();
            for oy in 0..got.height {
                for ox in 0..got.width {
                    let source = (((region.y + oy * region.step) * w + region.x + ox * region.step)
                        * 3) as usize;
                    let dst = ((oy * got.width + ox) * 4) as usize;
                    assert_eq!(&got.rgba[dst..dst + 3], &full[source..source + 3]);
                    assert_eq!(got.rgba[dst + 3], 255);
                }
            }
        }
    }
}

#[test]
fn too_many_blocks_rejected_but_sparse_samples_are_admitted() {
    let bytes = fixture(1024, 1024, true, 1);
    let fx = Fixture::new(&bytes);
    let file = File::open(&fx.0).unwrap();
    let no = AtomicBool::new(false);
    let full = Region {
        x: 0,
        y: 0,
        width: 1024,
        height: 1024,
        step: 1,
    };
    assert_eq!(
        read_region(&file, bytes.len() as u64, full, &no),
        Err(Error::Budget)
    );
    let sparse = read_region(&file, bytes.len() as u64, Region { step: 64, ..full }, &no).unwrap();
    assert_eq!(sparse.blocks_decoded, 256);
    for (n, p) in sparse.rgba.as_chunks::<4>().0.iter().enumerate() {
        let [r, g, b] = pixel((n % 16) as u32 * 64, (n / 16) as u32 * 64);
        assert_eq!(*p, [r, g, b, 255]);
    }
}

#[test]
fn classic_ifd_preflight_rejects_unbounded_and_multi_page_headers() {
    let bytes = fixture(71, 53, true, 1);
    let plan = Region {
        x: 0,
        y: 0,
        width: 4,
        height: 4,
        step: 1,
    };
    let no = AtomicBool::new(false);
    for (at, field, expected) in [
        (8, 513u16.to_le_bytes().to_vec(), Error::Budget),
        (154, 8u32.to_le_bytes().to_vec(), Error::Unsupported),
        (4, u32::MAX.to_le_bytes().to_vec(), Error::Decode),
        (2, 43u16.to_le_bytes().to_vec(), Error::Unsupported),
    ] {
        let mut modified = bytes.clone();
        modified[at..at + field.len()].copy_from_slice(&field);
        let fx = Fixture::new(&modified);
        let file = File::open(&fx.0).unwrap();
        assert_eq!(
            read_region(&file, modified.len() as u64, plan, &no),
            Err(expected)
        );
    }
}
