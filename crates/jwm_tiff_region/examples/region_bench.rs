use jwm_tiff_region::{
    Error, Region, assemble_overview, assess_region, plan_overview, probe, read_region,
};
use std::{fs::File, io::BufReader, sync::atomic::AtomicBool, time::Instant};
use tiff::decoder::{Decoder, DecodingResult};

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("owned 8003x4001 deflate tiled TIFF");
    let file = File::open(&path).unwrap();
    let len = file.metadata().unwrap().len();
    let (w, h) = (8003, 4001);
    let no = AtomicBool::new(false);
    let info = probe(&file, len, &no).unwrap();
    assert_eq!(
        (info.width, info.height, info.block_width, info.block_height),
        (w, h, 256, 256)
    );
    let fit = info.overview();
    assert_eq!(fit.step, 8);
    assert_eq!(assess_region(&file, len, fit, &no), Err(Error::Budget));
    assert_eq!(read_region(&file, len, fit, &no), Err(Error::Budget));
    let edge = Region {
        x: w - 19,
        y: h - 17,
        width: 19,
        height: 17,
        step: 1,
    };
    let edge_work = assess_region(&file, len, edge, &no).unwrap();
    let edge_pixels = read_region(&file, len, edge, &no).unwrap();
    assert_eq!(edge_work.blocks, edge_pixels.blocks_decoded);
    for y in 0..edge.height {
        for x in 0..edge.width {
            let gx = edge.x + x;
            let gy = edge.y + y;
            let i = ((y * edge.width + x) * 4) as usize;
            assert_eq!(
                &edge_pixels.rgba[i..i + 4],
                &[
                    (gx * 31 + gy * 7) as u8,
                    (gx * 11 + gy * 13 + gx / 256 * 17) as u8,
                    ((gx ^ gy) + gy / 256 * 29) as u8,
                    255,
                ]
            );
        }
    }
    println!("fit 1001x501 rejected by budget; exact odd edge 19x17 verified");
    // A disjoint partition keeps the original sample lattice exactly. This
    // directly exercises the backend, not the isolated Viewer child or UI.
    let plan = plan_overview(info).unwrap();
    let start = Instant::now();
    let overview =
        assemble_overview(&plan, &no, |region| read_region(&file, len, region, &no)).unwrap();
    let elapsed = start.elapsed().as_secs_f64() * 1000.;
    assert_eq!((overview.width, overview.height), (1001, 501));
    assert_eq!(overview.blocks_decoded, 512);
    for y in 0..overview.height {
        for x in 0..overview.width {
            let (gx, gy) = (x * fit.step, y * fit.step);
            let i = ((y * overview.width + x) * 4) as usize;
            assert_eq!(
                &overview.rgba[i..i + 4],
                &[
                    (gx * 31 + gy * 7) as u8,
                    (gx * 11 + gy * 13 + gx / 256 * 17) as u8,
                    ((gx ^ gy) + gy / 256 * 29) as u8,
                    255,
                ]
            );
        }
    }
    println!(
        "partitioned fit: {} chunks, {} exact samples, {} native bytes, {} source bytes read, {:.2} ms",
        plan.chunks().len(),
        overview.width * overview.height,
        plan.native_bytes(),
        overview.bytes_read,
        elapsed
    );

    // Warm filesystem, alternate order, exclude open for both, include IFD/decoding/crop.
    let mut baseline = Vec::new();
    let mut region = Vec::new();
    let mut read = Vec::new();
    for i in 0..26 {
        let plan = Region {
            x: (i * 971 + 127) % (w - 513),
            y: (i * 613 + 91) % (h - 511),
            width: 513,
            height: 511,
            step: 1,
        };
        let full = || {
            let source = File::open(&path).unwrap();
            let start = Instant::now();
            let mut d = Decoder::new(BufReader::new(source)).unwrap();
            assert_eq!(d.dimensions().unwrap(), (w, h));
            let DecodingResult::U8(rgb) = d.read_image().unwrap() else {
                panic!("RGB8 required")
            };
            let mut rgba = Vec::with_capacity((plan.width * plan.height * 4) as usize);
            for y in plan.y..plan.y + plan.height {
                let begin = ((y * w + plan.x) * 3) as usize;
                for p in rgb[begin..begin + (plan.width * 3) as usize]
                    .as_chunks::<3>()
                    .0
                {
                    rgba.extend([p[0], p[1], p[2], 255]);
                }
            }
            (start.elapsed().as_secs_f64() * 1000., rgba)
        };
        let roi = || {
            let start = Instant::now();
            let got = read_region(&file, len, plan, &no).unwrap();
            (start.elapsed().as_secs_f64() * 1000., got)
        };
        let (a, b) = if i % 2 == 0 {
            let a = full();
            let b = roi();
            (a, b)
        } else {
            let b = roi();
            let a = full();
            (a, b)
        };
        assert_eq!(a.1, b.1.rgba);
        for y in 0..plan.height {
            for x in 0..plan.width {
                let gx = x + plan.x;
                let gy = y + plan.y;
                let expected = [
                    (gx * 31 + gy * 7) as u8,
                    (gx * 11 + gy * 13 + gx / 256 * 17) as u8,
                    ((gx ^ gy) + gy / 256 * 29) as u8,
                    255,
                ];
                let j = ((y * plan.width + x) * 4) as usize;
                assert_eq!(&b.1.rgba[j..j + 4], &expected);
            }
        }
        if i >= 2 {
            baseline.push(a.0);
            region.push(b.0);
            read.push(b.1.bytes_read as f64 / len as f64 * 100.);
        }
    }
    fn percentiles(mut v: Vec<f64>) -> (f64, f64) {
        v.sort_by(f64::total_cmp);
        let n = v.len();
        (
            (v[(n - 1) / 2] + v[n / 2]) / 2.,
            v[(n * 95).div_ceil(100) - 1],
        )
    }
    println!(
        "24 paired samples, file={len}, baseline_ms={:?}, region_ms={:?}, source_read_percent={:?}, exact all samples",
        percentiles(baseline),
        percentiles(region),
        percentiles(read)
    );
}
