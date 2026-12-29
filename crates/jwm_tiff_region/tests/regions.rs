#![cfg(target_os = "linux")]
use jwm_tiff_region::{Error, Region, SourceInfo, assess_region, probe, read_region};
use std::{
    fs::{self, File},
    io::{Seek, SeekFrom},
    os::unix::fs::FileExt,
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

#[test]
fn large_fit_is_not_a_successful_region_or_silent_coarse_fallback() {
    // Same 8,003 x 4,001 / 256 tile geometry as the compressed benchmark,
    // but sparse uncompressed storage keeps this CI fixture cheap to create.
    // Every offset and declared extent refers to real file storage.
    let (w, h, tile) = (8003u32, 4001u32, 256u32);
    let n = w.div_ceil(tile) * h.div_ceil(tile);
    let block_bytes = tile * tile * 3;
    let bits = 8 + 2 + 12 * 12 + 4;
    let offsets = bits + 6;
    let counts = offsets + 4 * n;
    let start = counts + 4 * n;
    let mut raw = fixture(71, 53, true, 1);
    raw.truncate(offsets as usize);
    for entry in raw[10..10 + 12 * 12].as_chunks_mut::<12>().0 {
        let tag = u16::from_le_bytes(entry[..2].try_into().unwrap());
        let value = match tag {
            256 => w,
            257 => h,
            322 | 323 => tile,
            324 => offsets,
            325 => counts,
            _ => continue,
        };
        if matches!(tag, 324 | 325) {
            entry[4..8].copy_from_slice(&n.to_le_bytes());
        }
        entry[8..12].copy_from_slice(&value.to_le_bytes());
    }
    for i in 0..n {
        raw.extend((start + i * block_bytes).to_le_bytes());
    }
    for _ in 0..n {
        raw.extend(block_bytes.to_le_bytes());
    }
    assert_eq!(raw.len(), start as usize);
    let fx = Fixture::new(&raw);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fx.0)
        .unwrap();
    let len = u64::from(start + n * block_bytes);
    file.set_len(len).unwrap();
    let last =
        u64::from(start + (n - 1) * block_bytes + ((h - 1) % tile * tile + (w - 1) % tile) * 3);
    file.write_all_at(&[19, 77, 201], last).unwrap();
    let no = AtomicBool::new(false);
    let info = probe(&file, len, &no).unwrap();
    assert_eq!(
        info,
        SourceInfo {
            width: w,
            height: h,
            block_width: tile,
            block_height: tile
        }
    );
    let fit = info.overview();
    assert_eq!(fit.step, 8);
    assert_eq!((w.div_ceil(fit.step), h.div_ceil(fit.step)), (1001, 501));
    assert_eq!(assess_region(&file, len, fit, &no), Err(Error::Budget));
    assert_eq!(read_region(&file, len, fit, &no), Err(Error::Budget));
    // A coarse sample is a different geometry, never an admission of fit.
    let coarse = assess_region(&file, len, Region { step: 512, ..fit }, &no).unwrap();
    assert_eq!((coarse.width, coarse.height, coarse.blocks), (16, 8, 128));
    assert_eq!(coarse.native_bytes, 24 * 1024 * 1024);
    let edge = Region {
        x: w - 2,
        y: h - 2,
        width: 2,
        height: 2,
        step: 1,
    };
    let work = assess_region(&file, len, edge, &no).unwrap();
    assert_eq!(
        (work.blocks, work.native_bytes),
        (1, u64::from(block_bytes))
    );
    assert_eq!(work.compressed_bytes, u64::from(block_bytes));
    assert!(work.metadata_bytes_read < 4 * 1024 * 1024);
    let got = read_region(&file, len, edge, &no).unwrap();
    assert_eq!(
        got.rgba,
        [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 19, 77, 201, 255]
    );
    assert_eq!(got.blocks_decoded, work.blocks);
    assert_eq!(probe(&file, len - 1, &no), Err(Error::Decode));
    assert_eq!(
        probe(&file, len, &AtomicBool::new(true)),
        Err(Error::Cancelled)
    );
    assert_eq!(
        assess_region(&file, len, edge, &AtomicBool::new(true)),
        Err(Error::Cancelled)
    );
}

#[test]
fn admission_is_not_evidence_of_successful_pixel_decode() {
    use std::io::Cursor;
    use tiff::{
        decoder::Decoder,
        encoder::{Compression, DeflateLevel, TiffEncoder, colortype::RGB8},
        tags::Tag,
    };
    let mut encoded = Cursor::new(Vec::new());
    let mut writer = TiffEncoder::new(&mut encoded)
        .unwrap()
        .with_compression(Compression::Deflate(DeflateLevel::Balanced));
    let mut image = writer.new_image::<RGB8>(32, 32).unwrap();
    image.rows_per_strip(16).unwrap();
    image.write_data(&vec![123; 32 * 32 * 3]).unwrap();
    let mut bytes = encoded.into_inner();
    let mut decoder = Decoder::new(Cursor::new(&bytes)).unwrap();
    let offsets = decoder.get_tag_u64_vec(Tag::StripOffsets).unwrap();
    assert_eq!(offsets.len(), 2);
    drop(decoder);
    // Invalid zlib header in the first strip; the directory and second
    // strip remain valid. An assessment must never be called decoded pixels.
    bytes[offsets[0] as usize..offsets[0] as usize + 2].fill(0);
    let fx = Fixture::new(&bytes);
    let mut f = File::open(&fx.0).unwrap();
    f.seek(SeekFrom::Start(7)).unwrap();
    let len = bytes.len() as u64;
    let no = AtomicBool::new(false);
    let info = probe(&f, len, &no).unwrap();
    assert_eq!((info.width, info.height), (32, 32));
    let first = Region {
        x: 0,
        y: 0,
        width: 32,
        height: 16,
        step: 1,
    };
    assert_eq!(assess_region(&f, len, first, &no).unwrap().blocks, 1);
    assert_eq!(read_region(&f, len, first, &no), Err(Error::Decode));
    let second = Region { y: 16, ..first };
    let pixels = read_region(&f, len, second, &no).unwrap();
    assert!(
        pixels
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [123, 123, 123, 255])
    );
    assert_eq!(f.stream_position().unwrap(), 7);
}

#[test]
fn partitioned_overview_matches_original_lattice_and_keeps_worker_gates() {
    use jwm_tiff_region::{assemble_overview, plan_overview};
    use std::io::Cursor;
    use tiff::encoder::{Compression, DeflateLevel, TiffEncoder, colortype::RGB8};
    // Native strips are intentionally over 64 MiB in aggregate, and
    // the last source coordinates are not a multiple of the fit step.
    let (w, h) = (8003u32, 4001u32);
    let data: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).flat_map(move |x| pixel(x, y)))
        .collect();
    let mut encoded = Cursor::new(Vec::new());
    let mut writer = TiffEncoder::new(&mut encoded)
        .unwrap()
        .with_compression(Compression::Deflate(DeflateLevel::Fast));
    let mut image = writer.new_image::<RGB8>(w, h).unwrap();
    image.rows_per_strip(19).unwrap();
    image.write_data(&data).unwrap();
    let encoded = encoded.into_inner();
    let fx = Fixture::new(&encoded);
    let mut file = File::open(&fx.0).unwrap();
    file.seek(SeekFrom::Start(7)).unwrap();
    let len = encoded.len() as u64;
    let no = AtomicBool::new(false);
    let source = probe(&file, len, &no).unwrap();
    let fit = source.overview();
    assert_eq!(fit.step, 8);
    assert_eq!(read_region(&file, len, fit, &no), Err(Error::Budget));
    let plan = plan_overview(source).unwrap();
    assert_eq!(plan.dimensions(), (1001, 501));
    assert!(plan.chunks().len() > 1 && plan.chunks().len() <= 16);
    let mut assessed = 0u64;
    let result = assemble_overview(&plan, &no, |region| {
        let work = assess_region(&file, len, region, &no)?;
        assert!(work.native_bytes <= 32 * 1024 * 1024);
        assert!(work.blocks <= 512);
        assessed += work.native_bytes;
        read_region(&file, len, region, &no)
    })
    .unwrap();
    assert_eq!(assessed, plan.native_bytes());
    for y in 0..result.height {
        for x in 0..result.width {
            let i = ((y * result.width + x) * 4) as usize;
            let [r, g, b] = pixel(x * fit.step, y * fit.step);
            assert_eq!(&result.rgba[i..i + 4], &[r, g, b, 255]);
        }
    }
    assert_eq!(file.stream_position().unwrap(), 7);
    let cancel = AtomicBool::new(false);
    let mut calls = 0;
    assert_eq!(
        assemble_overview(&plan, &cancel, |region| {
            calls += 1;
            let p = read_region(&file, len, region, &no)?;
            cancel.store(true, Ordering::Relaxed);
            Ok(p)
        }),
        Err(Error::Cancelled)
    );
    assert_eq!(calls, 1);
    let mut calls = 0;
    assert_eq!(
        assemble_overview(&plan, &no, |region| {
            calls += 1;
            if calls == 2 {
                return Err(Error::Decode);
            }
            read_region(&file, len, region, &no)
        }),
        Err(Error::Decode)
    );
    assert_eq!(calls, 2);
}

#[test]
fn overview_geometry_covers_all_samples_once_and_refuses_excess_work() {
    use jwm_tiff_region::{Pixels, assemble_overview, plan_overview};
    for (width, height, block_width, block_height) in [
        (8003, 4001, 256, 256),
        (8191, 4097, 127, 193),
        (16001, 4501, 256, 256),
        (1025, 1027, 1, 1027),
        (257, 129, 16, 17),
        (4097, 4099, 37, 205),
    ] {
        let source = SourceInfo {
            width,
            height,
            block_width,
            block_height,
        };
        let plan = plan_overview(source).unwrap();
        let (w, h) = plan.dimensions();
        let fit = source.overview();
        let mut seen = vec![0u8; (w * h) as usize];
        for region in plan.chunks() {
            assert_eq!(region.step, fit.step);
            assert_eq!(region.x % fit.step, 0);
            assert_eq!(region.y % fit.step, 0);
            assert!(region.x + region.width <= width);
            assert!(region.y + region.height <= height);
            for y in 0..region.height.div_ceil(region.step) {
                for x in 0..region.width.div_ceil(region.step) {
                    seen[((region.y / region.step + y) * w + region.x / region.step + x)
                        as usize] += 1;
                }
            }
        }
        assert!(seen.iter().all(|n| *n == 1));
        assert_eq!(
            assemble_overview(&plan, &AtomicBool::new(false), |_| Ok(Pixels {
                width: 0,
                height: 0,
                rgba: vec![],
                bytes_read: 0,
                blocks_decoded: 0
            })),
            Err(Error::Decode)
        );
    }
    for (width, height, block_width, block_height) in [
        (65536, 65536, 256, 256),
        (65536, 65536, 65536, 65536),
        (65536, 65536, 1, 1),
    ] {
        assert_eq!(
            plan_overview(SourceInfo {
                width,
                height,
                block_width,
                block_height
            }),
            Err(Error::Budget)
        );
    }
    assert_eq!(
        plan_overview(SourceInfo {
            width: 0,
            height: 1,
            block_width: 1,
            block_height: 1
        }),
        Err(Error::Bounds)
    );
}

#[test]
fn horizontal_predictor_odd_strips_and_late_corruption_preserve_exact_samples() {
    use std::io::Cursor;
    use tiff::{
        decoder::Decoder,
        encoder::{Compression, DeflateLevel, Predictor, TiffEncoder, colortype::RGB8},
        tags::Tag,
    };
    let (w, h) = (259, 197);
    let data: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).flat_map(move |x| pixel(x, y)))
        .collect();
    let no = AtomicBool::new(false);
    for compression in [Compression::Lzw, Compression::Deflate(DeflateLevel::Fast)] {
        let mut encoded = Cursor::new(Vec::new());
        let mut writer = TiffEncoder::new(&mut encoded)
            .unwrap()
            .with_compression(compression)
            .with_predictor(Predictor::Horizontal);
        let mut image = writer.new_image::<RGB8>(w, h).unwrap();
        image.rows_per_strip(19).unwrap();
        image.write_data(&data).unwrap();
        let mut bytes = encoded.into_inner();
        let fx = Fixture::new(&bytes);
        let mut file = File::open(&fx.0).unwrap();
        file.seek(SeekFrom::Start(11)).unwrap();
        for step in [1, 2, 8, 32, 128] {
            for (x, y, width, height) in [(0, 0, w, h), (3, 17, 255, 180), (251, 188, 8, 9)] {
                let region = Region {
                    x,
                    y,
                    width,
                    height,
                    step,
                };
                let got = read_region(&file, bytes.len() as u64, region, &no).unwrap();
                assert_eq!(
                    (got.width, got.height),
                    (width.div_ceil(step), height.div_ceil(step))
                );
                for oy in 0..got.height {
                    for ox in 0..got.width {
                        let [r, g, b] = pixel(x + ox * step, y + oy * step);
                        let offset = ((oy * got.width + ox) * 4) as usize;
                        assert_eq!(&got.rgba[offset..offset + 4], &[r, g, b, 255]);
                    }
                }
            }
        }
        assert_eq!(file.stream_position().unwrap(), 11);
        if matches!(compression, Compression::Deflate(_)) {
            let mut decoder = Decoder::new(Cursor::new(&bytes)).unwrap();
            let offsets = decoder.get_tag_u64_vec(Tag::StripOffsets).unwrap();
            drop(decoder);
            // The previous decoded strip must not mask a failed next strip.
            bytes[offsets[1] as usize..offsets[1] as usize + 2].fill(0);
            let bad = Fixture::new(&bytes);
            let f = File::open(&bad.0).unwrap();
            let first = Region {
                x: 0,
                y: 0,
                width: w,
                height: 19,
                step: 1,
            };
            assert!(read_region(&f, bytes.len() as u64, first, &no).is_ok());
            let spanning = Region {
                height: 38,
                ..first
            };
            assert_eq!(
                assess_region(&f, bytes.len() as u64, spanning, &no)
                    .unwrap()
                    .blocks,
                2
            );
            assert_eq!(
                read_region(&f, bytes.len() as u64, spanning, &no),
                Err(Error::Decode)
            );
        }
    }
}

// The fixture builder above emits classic little-endian tiled TIFF. Convert
// only its IFD and LONG arrays; the independent RGB8 sample bytes stay exact.
fn big_endian_tile_fixture(mut bytes: Vec<u8>, w: u32, h: u32) -> Vec<u8> {
    let fields = 12;
    let bits = 8 + 2 + fields * 12 + 4;
    let count = (w.div_ceil(16) * h.div_ceil(16)) as usize;
    bytes[..2].copy_from_slice(b"MM");
    bytes[2..4].reverse();
    bytes[4..8].reverse();
    bytes[8..10].reverse();
    for pos in (10..10 + fields * 12).step_by(12) {
        let kind = u16::from_le_bytes(bytes[pos + 2..pos + 4].try_into().unwrap());
        let n = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
        bytes[pos..pos + 2].reverse();
        bytes[pos + 2..pos + 4].reverse();
        bytes[pos + 4..pos + 8].reverse();
        if kind == 3 && n == 1 {
            bytes[pos + 8..pos + 10].reverse();
        } else {
            bytes[pos + 8..pos + 12].reverse();
        }
    }
    bytes[bits - 4..bits].reverse();
    for chunk in bytes[bits..bits + 6].as_chunks_mut::<2>().0 {
        chunk.reverse();
    }
    for chunk in bytes[bits + 6..bits + 6 + count * 8].as_chunks_mut::<4>().0 {
        chunk.reverse();
    }
    bytes
}

#[test]
fn packed_long_directory_tables_preserve_exact_samples_and_full_validation() {
    let no = AtomicBool::new(false);
    for (w, h) in [
        (112u32, 1168u32),
        (512, 256),
        (1008, 1040),
        (1024, 1024),
        (1025, 1027),
    ] {
        let count = w.div_ceil(16) * h.div_ceil(16);
        for big in [false, true] {
            let mut bytes = fixture(w, h, true, 1);
            if big {
                bytes = big_endian_tile_fixture(bytes, w, h);
            }
            let fx = Fixture::new(&bytes);
            let mut f = File::open(&fx.0).unwrap();
            let len = bytes.len() as u64;
            f.seek(SeekFrom::Start(17)).unwrap();
            assert_eq!(
                probe(&f, len, &no).unwrap(),
                SourceInfo {
                    width: w,
                    height: h,
                    block_width: 16,
                    block_height: 16,
                }
            );
            for r in [
                Region {
                    x: 11,
                    y: 13,
                    width: 51,
                    height: 55,
                    step: 1,
                },
                Region {
                    x: w - 19,
                    y: h - 17,
                    width: 19,
                    height: 17,
                    step: 2,
                },
            ] {
                let work = assess_region(&f, len, r, &no).unwrap();
                let got = read_region(&f, len, r, &no).unwrap();
                assert_eq!(
                    (got.width, got.height, got.blocks_decoded),
                    (work.width, work.height, work.blocks)
                );
                for py in 0..got.height {
                    for px in 0..got.width {
                        let [r0, g, b] = pixel(r.x + px * r.step, r.y + py * r.step);
                        let i = ((py * got.width + px) * 4) as usize;
                        assert_eq!(&got.rgba[i..i + 4], &[r0, g, b, 255]);
                    }
                }
                assert_eq!(f.stream_position().unwrap(), 17);
            }
            let r = Region {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                step: 1,
            };
            // Corrupt an unrequested final block's declared location/size.
            // The entire directory is still validated before any pixel work.
            let offsets = 8 + 2 + 12 * 12 + 4 + 6;
            let n = count as usize;
            for (at, value) in [
                (offsets + (n - 1) * 4, u32::MAX),
                (offsets + (2 * n - 1) * 4, 0u32),
            ] {
                let mut bad = bytes.clone();
                bad[at..at + 4].copy_from_slice(&if big {
                    value.to_be_bytes()
                } else {
                    value.to_le_bytes()
                });
                let fixture = Fixture::new(&bad);
                let f = File::open(&fixture.0).unwrap();
                assert_eq!(probe(&f, len, &no), Err(Error::Decode));
                assert_eq!(assess_region(&f, len, r, &no), Err(Error::Decode));
                assert_eq!(read_region(&f, len, r, &no), Err(Error::Decode));
            }
            assert_eq!(
                read_region(&f, len, r, &AtomicBool::new(true)),
                Err(Error::Cancelled)
            );
        }
    }
}
