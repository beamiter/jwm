use image::{ImageFormat, Rgba, RgbaImage};
use std::{
    fs::{self, File},
    io::{Seek, SeekFrom},
    os::unix::fs::FileExt,
    path::Path,
    process::{Command, Output, Stdio},
};

fn request(path: &Path, args: &[&str]) -> Output {
    request_file(&File::open(path).unwrap(), args)
}

fn request_file(file: &File, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jwm-image-viewer"))
        .env_clear()
        .arg("--isolated-image-decode")
        .arg(std::process::id().to_string())
        .args(args)
        .stdin(Stdio::from(file.try_clone().unwrap()))
        .output()
        .unwrap()
}

fn worker(path: &Path, extension: &str, budget: &str) -> Output {
    request(path, &[budget, extension])
}

#[test]
fn installed_entry_decodes_supported_formats_from_descriptors_and_bounds_replies() {
    let directory =
        std::env::temp_dir().join(format!("jwm-image-decode-worker-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(directory.clone());
    let rgba = RgbaImage::from_pixel(32, 24, Rgba([0x12, 0x34, 0x56, 0xff]));
    for (extension, format) in [
        ("png", ImageFormat::Png),
        ("jpg", ImageFormat::Jpeg),
        ("gif", ImageFormat::Gif),
        ("webp", ImageFormat::WebP),
        ("bmp", ImageFormat::Bmp),
        ("tif", ImageFormat::Tiff),
        ("ico", ImageFormat::Ico),
        ("pam", ImageFormat::Pnm),
    ] {
        let source = directory.join(extension);
        image::DynamicImage::from(rgba.clone())
            .save_with_format(&source, format)
            .unwrap();
        let output = worker(&source, extension, "full");
        assert!(output.status.success(), "{extension}: {output:?}");
        assert_eq!(
            &output.stdout[..12],
            b"IMG1\x20\0\0\0\x18\0\0\0",
            "{extension}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(output.stdout.len(), 12 + 32 * 24 * 4);
        if format == ImageFormat::Png {
            assert_eq!(&output.stdout[12..16], &0xff123456_u32.to_ne_bytes());
        }
    }
    let source = directory.join("oversized.ppm");
    fs::write(&source, b"P6\n3000 2000\n255\n").unwrap();
    let output = worker(&source, "ppm", "33554432");
    assert!(output.status.success() && output.stdout.starts_with(b"ERR1"));
    assert!(String::from_utf8_lossy(&output.stdout[12..]).contains("预取内存预算"));
    fs::write(&source, b"invalid image input").unwrap();
    let output = worker(&source, "ppm", "full");
    assert!(output.status.success() && output.stdout.starts_with(b"ERR1"));
    assert!(output.stdout.len() <= 1036);

    let wide = directory.join("wide.png");
    image::RgbImage::from_pixel(640, 320, image::Rgb([0x23, 0x45, 0x67]))
        .save(&wide)
        .unwrap();
    let thumb = request(&wide, &["full", "png", "thumbnail"]);
    assert!(thumb.status.success());
    assert_eq!(&thumb.stdout[..12], b"IMG1\xc0\0\0\0\x60\0\0\0");
    assert_eq!(thumb.stdout.len(), 12 + 192 * 96 * 4);
    assert_eq!(&thumb.stdout[12..16], &0xff234567_u32.to_ne_bytes());
}

#[test]
fn tiff_worker_reports_fit_budget_then_exact_regions_on_same_descriptor() {
    let directory = std::env::temp_dir().join(format!("jwm-tiff-worker-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(directory.clone());
    let path = directory.join("odd.tiff");
    let (w, h, tile) = (8003u32, 4001u32, 256u32);
    let n = w.div_ceil(tile) * h.div_ceil(tile);
    let block = tile * tile * 3;
    let bits = 8 + 2 + 12 * 12 + 4;
    let offsets = bits + 6;
    let counts = offsets + n * 4;
    let data = counts + n * 4;
    let mut header = b"II".to_vec();
    header.extend(42u16.to_le_bytes());
    header.extend(8u32.to_le_bytes());
    header.extend(12u16.to_le_bytes());
    for (id, kind, count, value) in [
        (256u16, 4u16, 1, w),
        (257, 4, 1, h),
        (258, 3, 3, bits),
        (259, 3, 1, 1),
        (262, 3, 1, 2),
        (274, 3, 1, 1),
        (277, 3, 1, 3),
        (284, 3, 1, 1),
        (322, 4, 1, tile),
        (323, 4, 1, tile),
        (324, 4, n, offsets),
        (325, 4, n, counts),
    ] {
        header.extend(id.to_le_bytes());
        header.extend(kind.to_le_bytes());
        header.extend(count.to_le_bytes());
        header.extend(value.to_le_bytes());
    }
    header.extend(0u32.to_le_bytes());
    header.extend([8, 0, 8, 0, 8, 0]);
    for i in 0..n {
        header.extend((data + i * block).to_le_bytes());
    }
    for _ in 0..n {
        header.extend(block.to_le_bytes());
    }
    assert_eq!(header.len(), data as usize);
    fs::write(&path, header).unwrap();
    // Write the independently known colored samples on a sparse RGB8 file.
    let write = fs::OpenOptions::new().write(true).open(&path).unwrap();
    write.set_len(u64::from(data + n * block)).unwrap();
    for (x, y, rgb) in [
        (4001, 2000, [0x12, 0x34, 0x56]),
        (w - 1, h - 1, [0x78, 0x9a, 0xbc]),
    ] {
        let index = (y / tile) * w.div_ceil(tile) + x / tile;
        let offset = data + index * block + ((y % tile) * tile + x % tile) * 3;
        write.write_all_at(&rgb, u64::from(offset)).unwrap();
    }
    drop(write);
    let mut file = File::open(&path).unwrap();
    file.seek(SeekFrom::Start(7)).unwrap();
    let probe = request_file(&file, &["full", "", "tiff-probe"]);
    assert!(probe.status.success(), "{probe:?}");
    let mut expected = b"TIF1".to_vec();
    for value in [w, h, tile, tile] {
        expected.extend(value.to_le_bytes());
    }
    assert_eq!(probe.stdout, expected);
    let fit = request_file(&file, &["full", "", "tiff-region", "0,0,8003,4001,8"]);
    assert!(
        fit.status.success() && fit.stdout.starts_with(b"ERR1"),
        "{fit:?}"
    );
    assert_eq!(&fit.stdout[12..], b"TIFF region budget");
    for (plan, color) in [
        ("4000,1999,2,2,1", 0xff123456u32),
        ("8001,3999,2,2,1", 0xff789abcu32),
    ] {
        let got = request_file(&file, &["full", "", "tiff-region", plan]);
        assert!(got.status.success(), "{got:?}");
        assert_eq!(&got.stdout[..12], b"IMG1\x02\0\0\0\x02\0\0\0");
        assert_eq!(got.stdout.len(), 12 + 16);
        for pixel in got.stdout[12..24].as_chunks::<4>().0 {
            assert_eq!(*pixel, 0xff000000u32.to_ne_bytes());
        }
        assert_eq!(&got.stdout[24..28], &color.to_ne_bytes());
    }
    assert_eq!(file.stream_position().unwrap(), 7);
    // Invalid protocol and bounds must never turn into an image reply.
    assert!(
        !request_file(&file, &["full", "", "tiff-region", "0,0,1,1,0"])
            .status
            .success()
    );
    let bounds = request_file(&file, &["full", "", "tiff-region", "8003,4001,1,1,1"]);
    assert!(bounds.status.success() && bounds.stdout.starts_with(b"ERR1"));
    assert_eq!(&bounds.stdout[12..], b"TIFF region bounds");
}

#[test]
fn jpeg_worker_batches_exact_pixels_and_refuses_incomplete_streams() {
    use jwm_content_image::{
        jpeg_batch_wire::BatchPlan,
        jpeg_fd::{JpegRect, JpegRegionError, decode_jpeg_fd_regions, probe_jpeg_fd},
    };
    use std::sync::atomic::AtomicBool;
    let dir = std::env::temp_dir().join(format!("jwm-jpeg-worker-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let source = dir.join("ordinary.jpg");
    let fixture =
        include_bytes!("../../jwm_content_image/tests/fixtures/jpeg-regions-ordinary.jpg");
    fs::write(&source, fixture).unwrap();
    let mut file = File::open(&source).unwrap();
    file.seek(SeekFrom::Start(7)).unwrap();
    let cancel = AtomicBool::new(false);
    match probe_jpeg_fd(&file, fixture.len() as u64, &cancel) {
        Ok((513, 511)) => {}
        Err(JpegRegionError::Unsupported)
            if std::env::var_os("JWM_REQUIRE_JPEG_REGIONS").is_none() =>
        {
            eprintln!("JPEG worker test skipped: optional libjpeg-turbo unavailable");
            return;
        }
        result => panic!("ordinary tested JFIF probe: {result:?}"),
    }
    let probe = request_file(&file, &["full", "", "jpeg-probe"]);
    assert!(probe.status.success(), "{probe:?}");
    let mut expected = b"JPS1".to_vec();
    for value in [513u32, 511u32] {
        expected.extend(value.to_le_bytes());
    }
    assert_eq!(probe.stdout, expected);
    let rects = vec![
        JpegRect {
            x: 0,
            y: 5,
            width: 48,
            height: 31,
        },
        JpegRect {
            x: 400,
            y: 410,
            width: 113,
            height: 101,
        },
        JpegRect {
            x: 255,
            y: 254,
            width: 3,
            height: 4,
        },
    ];
    let plan = BatchPlan::new((513, 511), 1, rects.clone()).unwrap();
    let output = request_file(&file, &["full", "", "jpeg-batch", &plan.argument()]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout.len(), plan.packet_bytes());
    let got = plan
        .read_packet(&output.stdout)
        .expect("exact sealed-protocol shape");
    let oracle =
        decode_jpeg_fd_regions(&file, fixture.len() as u64, (513, 511), 1, &rects, &cancel)
            .unwrap();
    for ((rect, pixels), expected) in got.into_iter().zip(oracle.regions) {
        assert_eq!(rect, expected.rect);
        let (actual_pixels, actual_tail) = pixels.as_chunks::<4>();
        let (expected_pixels, expected_tail) = expected.rgba.as_chunks::<4>();
        assert!(actual_tail.is_empty() && expected_tail.is_empty());
        assert_eq!(actual_pixels.len(), expected_pixels.len());
        for (actual, rgba) in actual_pixels.iter().zip(expected_pixels) {
            assert_eq!(
                *actual,
                u32::from_be_bytes([255, rgba[0], rgba[1], rgba[2]]).to_ne_bytes()
            );
        }
    }
    assert_eq!(file.stream_position().unwrap(), 7);
    for (i, broken) in [
        fixture[..fixture.len() - 2].to_vec(),
        [fixture.as_slice(), &[0]].concat(),
        [
            fixture[..2].as_ref(),
            b"\xff\xe1\0\x08Exif\0\0",
            &fixture[2..],
        ]
        .concat(),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.join(format!("broken-{i}.jpg"));
        fs::write(&path, broken).unwrap();
        let rejected = request(&path, &["full", "", "jpeg-batch", &plan.argument()]);
        assert!(!rejected.status.success() || rejected.stdout.starts_with(b"ERR1"));
        assert!(plan.read_packet(&rejected.stdout).is_none());
    }
    for plan in ["513,511,2;0,0,1,1", "513,511,1;513,0,1,1", "513,511,1"] {
        assert!(
            !request_file(&file, &["full", "", "jpeg-batch", plan])
                .status
                .success()
        );
    }
    // The only scaled admission is one full 1/8 raster of an oversized
    // source. Exercise the real inherited-FD worker, not a mock decoder.
    let large = dir.join("large.jpg");
    let size = (8192u32, 8194u32);
    let pixels = vec![173u8; (size.0 * size.1) as usize];
    image::codecs::jpeg::JpegEncoder::new_with_quality(File::create(&large).unwrap(), 100)
        .encode(&pixels, size.0, size.1, image::ExtendedColorType::L8)
        .unwrap();
    drop(pixels);
    let mut large_file = File::open(&large).unwrap();
    large_file.seek(SeekFrom::Start(7)).unwrap();
    let plan = BatchPlan::new(
        size,
        8,
        vec![JpegRect {
            x: 0,
            y: 0,
            width: 1024,
            height: 1025,
        }],
    )
    .unwrap();
    let output = request_file(&large_file, &["full", "", "jpeg-batch", &plan.argument()]);
    assert!(output.status.success(), "{output:?}");
    let got = plan
        .read_packet(&output.stdout)
        .expect("whole reduced frame");
    assert_eq!(got.len(), 1);
    let (pixels, tail) = got[0].1.as_chunks::<4>();
    assert!(tail.is_empty());
    assert_eq!(pixels.len(), 1024 * 1025);
    assert!(
        pixels
            .iter()
            .all(|pixel| *pixel == u32::from_be_bytes([255, 173, 173, 173]).to_ne_bytes())
    );
    assert_eq!(large_file.stream_position().unwrap(), 7);
    for invalid in [
        "8192,8194,8;0,0,1024,1024",
        "8192,8194,8;0,0,1,1",
        "513,511,8;0,0,65,64",
    ] {
        assert!(
            !request_file(&large_file, &["full", "", "jpeg-batch", invalid])
                .status
                .success()
        );
    }
    // A full-sized packet request still needs a complete entropy stream.
    let corrupt = dir.join("large-truncated.jpg");
    let mut encoded = fs::read(&large).unwrap();
    encoded.truncate(encoded.len() - 2);
    fs::write(&corrupt, encoded).unwrap();
    let rejected = request(&corrupt, &["full", "", "jpeg-batch", &plan.argument()]);
    assert!(!rejected.status.success() || rejected.stdout.starts_with(b"ERR1"));
    assert!(plan.read_packet(&rejected.stdout).is_none());
    eprintln!("JPEG_REGION_WORKER_NATIVE=1 JPEG_OVERVIEW_EXACT_PIXELS=1049600");
}
