use super::*;
use std::os::fd::AsRawFd;
use std::{
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    sync::atomic::AtomicBool,
};

unsafe extern "C" {
    fn jwm_decode_scaled_jpeg(
        bytes: *const u8,
        length: usize,
        width: u32,
        height: u32,
        denominator: u32,
        output: *mut u8,
        cap: usize,
        cancel: extern "C" fn(*const std::ffi::c_void) -> i32,
        token: *const std::ffi::c_void,
    ) -> i32;
}

extern "C" fn never(_: *const std::ffi::c_void) -> i32 {
    0
}

struct Input(File);
impl Input {
    fn new(data: &[u8]) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "jwm-jpeg-fd-test-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        f.write_all(data).unwrap();
        f.seek(SeekFrom::Start(7)).unwrap();
        Self(f)
    }
}
fn rect(x: u32, y: u32, width: u32, height: u32) -> JpegRect {
    JpegRect {
        x,
        y,
        width,
        height,
    }
}
const W: u32 = 513;
const H: u32 = 511;
const IMAGE: &[u8] = include_bytes!("../tests/fixtures/jpeg-regions-ordinary.jpg");

fn native_supported() -> bool {
    let input = Input::new(IMAGE);
    match probe_jpeg_fd(&input.0, IMAGE.len() as u64, &AtomicBool::new(false)) {
        Ok((W, H)) => true,
        Err(JpegRegionError::Unsupported) => {
            // Only skip if the pre-existing native shim also delegates this
            // exact ordinary JFIF. A regression in our header gate is failure.
            let mut out = vec![0; W as usize * H as usize * 4];
            let status = unsafe {
                jwm_decode_scaled_jpeg(
                    IMAGE.as_ptr(),
                    IMAGE.len(),
                    W,
                    H,
                    1,
                    out.as_mut_ptr(),
                    out.len(),
                    never,
                    std::ptr::null(),
                )
            };
            assert_eq!(status, 1);
            false
        }
        result => panic!("ordinary JFIF admission: {result:?}"),
    }
}
#[test]
fn same_decoder_all_scales_regions_and_offset() {
    if !native_supported() {
        return;
    }
    for d in [1, 2, 4, 8] {
        let (w, h) = (W.div_ceil(d), H.div_ceil(d));
        let mut input = Input::new(IMAGE);
        let rects = [
            rect(0, 0, 16, 21),
            rect(w / 2, h / 2, 19, 17),
            rect(w - 1, h - 1, 1, 1),
            rect(0, 0, 16, 21),
        ];
        let mut old = vec![0; w as usize * h as usize * 4];
        // SAFETY: exact dimensions/cap and live buffers; synchronous no-op cancellation.
        assert_eq!(
            unsafe {
                jwm_decode_scaled_jpeg(
                    IMAGE.as_ptr(),
                    IMAGE.len(),
                    W,
                    H,
                    d,
                    old.as_mut_ptr(),
                    old.len(),
                    never,
                    std::ptr::null(),
                )
            },
            0
        );
        let result = decode_jpeg_fd_regions(
            &input.0,
            IMAGE.len() as u64,
            (W, H),
            d,
            &rects,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(result.bytes_read, IMAGE.len());
        assert_eq!(input.0.stream_position().unwrap(), 7);
        for (r, t) in rects.iter().zip(result.regions) {
            assert_eq!(*r, t.rect);
            for y in 0..r.height as usize {
                let start = ((r.y as usize + y) * w as usize + r.x as usize) * 4;
                let n = r.width as usize * 4;
                assert_eq!(&t.rgba[y * n..(y + 1) * n], &old[start..start + n]);
            }
        }
    }
}

#[test]
fn requested_geometry_and_total_budget_fail_before_output() {
    assert_eq!(region_bytes((W, H), 1, &[]), Err(JpegRegionError::Limit));
    assert_eq!(
        region_bytes((W, H), 3, &[rect(0, 0, 1, 1)]),
        Err(JpegRegionError::Limit)
    );
    assert_eq!(
        region_bytes((0, H), 1, &[rect(0, 0, 1, 1)]),
        Err(JpegRegionError::Limit)
    );
    assert_eq!(
        region_bytes((65_537, H), 1, &[rect(0, 0, 1, 1)]),
        Err(JpegRegionError::Limit)
    );
    assert_eq!(
        region_bytes((W, H), 8, &[rect(64, 63, 2, 1)]),
        Err(JpegRegionError::Limit)
    );
    assert_eq!(
        region_bytes((W, H), 1, &[rect(u32::MAX, 0, 2, 1)]),
        Err(JpegRegionError::Limit)
    );
    assert_eq!(
        region_bytes((W, H), 1, &[rect(0, 0, 0, 1)]),
        Err(JpegRegionError::Limit)
    );
    assert_eq!(
        region_bytes((W, H), 1, &[rect(0, 0, 1, 1); 65]),
        Err(JpegRegionError::Limit)
    );
    assert_eq!(
        region_bytes((4096, 4096), 1, &[rect(0, 0, 4096, 2048)]),
        Ok(32 * 1024 * 1024)
    );
    assert_eq!(
        region_bytes((4096, 4096), 1, &[rect(0, 0, 4096, 2048), rect(0, 0, 1, 1)]),
        Err(JpegRegionError::Limit)
    );
}
#[test]
fn corrupt_metadata_and_source_refuse_without_regions() {
    if !native_supported() {
        return;
    }
    let cancel = AtomicBool::new(false);
    let rects = [rect(0, 0, 16, 16)];
    let run = |data: &[u8], len: u64, size| {
        let mut input = Input::new(data);
        assert!(input.0.as_raw_fd() >= 0);
        let r = decode_jpeg_fd_regions(&input.0, len, size, 1, &rects, &cancel);
        assert_eq!(input.0.stream_position().unwrap(), 7);
        r
    };
    assert_eq!(
        run(IMAGE, IMAGE.len() as u64 - 1, (W, H)),
        Err(JpegRegionError::InvalidSource)
    );
    assert_eq!(
        run(IMAGE, IMAGE.len() as u64, (W + 1, H)),
        Err(JpegRegionError::InvalidSource)
    );
    for n in [2, IMAGE.len() / 2, IMAGE.len() - 2, IMAGE.len() - 1] {
        assert!(run(&IMAGE[..n], n as u64, (W, H)).is_err());
    }
    for marker in 0xe1..=0xef {
        let mut bad = IMAGE[..2].to_vec();
        bad.extend([0xff, marker, 0, 4, 0, 0]);
        bad.extend(&IMAGE[2..]);
        assert_eq!(
            run(&bad, bad.len() as u64, (W, H)),
            Err(JpegRegionError::Unsupported)
        );
    }
    let mut trailing = IMAGE.to_vec();
    trailing.push(0);
    assert!(run(&trailing, trailing.len() as u64, (W, H)).is_err());
    let input = Input::new(IMAGE);
    assert_eq!(
        decode_jpeg_fd_regions(
            &input.0,
            IMAGE.len() as u64,
            (W, H),
            1,
            &rects,
            &AtomicBool::new(true)
        ),
        Err(JpegRegionError::Cancelled)
    );
    let directory = File::open("/tmp").unwrap();
    assert_eq!(
        decode_jpeg_fd_regions(&directory, 1, (W, H), 1, &rects, &cancel),
        Err(JpegRegionError::InvalidSource)
    );
}

#[test]
fn probe_is_only_geometry_admission_not_complete_decode() {
    if !native_supported() {
        return;
    }
    let flag = AtomicBool::new(false);
    let mut input = Input::new(IMAGE);
    assert_eq!(
        probe_jpeg_fd(&input.0, IMAGE.len() as u64, &flag),
        Ok((W, H))
    );
    assert_eq!(input.0.stream_position().unwrap(), 7);
    let shortened = Input::new(&IMAGE[..IMAGE.len() - 2]);
    assert_eq!(
        probe_jpeg_fd(&shortened.0, IMAGE.len() as u64 - 2, &flag),
        Ok((W, H))
    );
    assert!(
        decode_jpeg_fd_regions(
            &shortened.0,
            IMAGE.len() as u64 - 2,
            (W, H),
            1,
            &[rect(0, 0, 1, 1)],
            &flag
        )
        .is_err()
    );
    let mut bad = IMAGE[..2].to_vec();
    bad.extend([0xff, 0xe1, 0, 4, 0, 0]);
    bad.extend(&IMAGE[2..]);
    let exif = Input::new(&bad);
    assert_eq!(
        probe_jpeg_fd(&exif.0, bad.len() as u64, &flag),
        Err(JpegRegionError::Unsupported)
    );
    assert_eq!(
        probe_jpeg_fd(&input.0, IMAGE.len() as u64 - 1, &flag),
        Err(JpegRegionError::InvalidSource)
    );
    assert_eq!(
        probe_jpeg_fd(&input.0, IMAGE.len() as u64, &AtomicBool::new(true)),
        Err(JpegRegionError::Cancelled)
    );
}
