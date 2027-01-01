//! Private, bounded serial JPEG region decode. This is not a Viewer worker:
//! callers must also reserve worker/packet credit and check publication identity.
#[cfg(jwm_scaled_jpeg)]
use std::{
    ffi::{c_int, c_void},
    os::fd::AsRawFd,
};
use std::{
    fs::File,
    sync::atomic::{AtomicBool, Ordering},
};

const SOURCE_LIMIT: u64 = 256 * 1024 * 1024;
const OUTPUT_LIMIT: usize = 32 * 1024 * 1024;
const AXIS_LIMIT: u32 = 65_536;
const REGION_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JpegRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Eq, PartialEq)]
pub struct JpegRegion {
    pub rect: JpegRect,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct JpegBatch {
    pub regions: Vec<JpegRegion>,
    pub bytes_read: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub enum JpegRegionError {
    Limit,
    Unsupported,
    InvalidSource,
    Cancelled,
}

#[cfg(jwm_scaled_jpeg)]
#[repr(C)]
struct BridgeRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    out: *mut u8,
    cap: usize,
}

#[cfg(jwm_scaled_jpeg)]
unsafe extern "C" {
    fn jwm_jpeg_fd_version(fd: c_int, length: u64, version: *mut u64) -> c_int;
    fn jwm_probe_jpeg_fd(
        fd: c_int,
        length: u64,
        width: *mut u32,
        height: *mut u32,
        cancelled: extern "C" fn(*const c_void) -> c_int,
        token: *const c_void,
    ) -> c_int;
    fn jwm_decode_jpeg_fd_rects(
        fd: c_int,
        length: u64,
        width: u32,
        height: u32,
        denominator: u32,
        regions: *mut BridgeRect,
        count: usize,
        cancelled: extern "C" fn(*const c_void) -> c_int,
        token: *const c_void,
        bytes_read: *mut usize,
    ) -> c_int;
}

#[cfg(jwm_scaled_jpeg)]
extern "C" fn cancelled(token: *const c_void) -> c_int {
    // SAFETY: the synchronous bridge borrows the atomic for its whole call
    // and never retains it. No caller-provided closure can unwind through C.
    c_int::from(unsafe { &*token.cast::<AtomicBool>() }.load(Ordering::Acquire))
}

/// All rectangles use the reduced raster coordinate space. Validate the whole
/// batch before allocating anything proportional to the requested output.
pub fn region_bytes(
    size: (u32, u32),
    denominator: u32,
    rects: &[JpegRect],
) -> Result<usize, JpegRegionError> {
    let (width, height) = size;
    if !(1..=AXIS_LIMIT).contains(&width)
        || !(1..=AXIS_LIMIT).contains(&height)
        || !matches!(denominator, 1 | 2 | 4 | 8)
        || !(1..=REGION_LIMIT).contains(&rects.len())
    {
        return Err(JpegRegionError::Limit);
    }
    let (w, h) = (width.div_ceil(denominator), height.div_ceil(denominator));
    rects.iter().try_fold(0_usize, |sum, r| {
        if r.width == 0
            || r.height == 0
            || r.x.checked_add(r.width).is_none_or(|x| x > w)
            || r.y.checked_add(r.height).is_none_or(|y| y > h)
        {
            return Err(JpegRegionError::Limit);
        }
        let bytes = (r.width as usize)
            .checked_mul(r.height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(JpegRegionError::Limit)?;
        sum.checked_add(bytes)
            .filter(|n| *n <= OUTPUT_LIMIT)
            .ok_or(JpegRegionError::Limit)
    })
}

/// A single sequential decode from an already-open regular file. Does not
/// change the file offset, reopen a path, or return any incomplete regions.
/// Only ordinary JFIF (no EXIF/ICC/Adobe/other APP/comment metadata) is admitted.
#[cfg(jwm_scaled_jpeg)]
pub fn decode_jpeg_fd_regions(
    source: &File,
    expected_length: u64,
    size: (u32, u32),
    denominator: u32,
    rects: &[JpegRect],
    cancel: &AtomicBool,
) -> Result<JpegBatch, JpegRegionError> {
    use JpegRegionError::*;
    if cancel.load(Ordering::Acquire) {
        return Err(Cancelled);
    }
    region_bytes(size, denominator, rects)?;
    if expected_length == 0 || expected_length > SOURCE_LIMIT {
        return Err(Limit);
    }
    let metadata = source_version(source, expected_length)?;
    let mut regions = Vec::new();
    regions.try_reserve_exact(rects.len()).map_err(|_| Limit)?;
    for rect in rects.iter().copied() {
        if cancel.load(Ordering::Acquire) {
            return Err(Cancelled);
        }
        // Whole-batch validation above established all of these products.
        let bytes = rect.width as usize * rect.height as usize * 4;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(bytes).map_err(|_| Limit)?;
        rgba.resize(bytes, 0);
        regions.push(JpegRegion { rect, rgba });
    }
    let mut bridge = Vec::new();
    bridge.try_reserve_exact(regions.len()).map_err(|_| Limit)?;
    for r in &mut regions {
        bridge.push(BridgeRect {
            x: r.rect.x,
            y: r.rect.y,
            w: r.rect.width,
            h: r.rect.height,
            out: r.rgba.as_mut_ptr(),
            cap: r.rgba.len(),
        });
    }
    let mut bytes_read = 0;
    // SAFETY: all output allocations are distinct, stable and exclusively
    // borrowed for the synchronous call. C checks capacities and catches all
    // libjpeg error jumps internally; the FD and atomic outlive the call.
    let status = unsafe {
        jwm_decode_jpeg_fd_rects(
            source.as_raw_fd(),
            expected_length,
            size.0,
            size.1,
            denominator,
            bridge.as_mut_ptr(),
            bridge.len(),
            cancelled,
            std::ptr::from_ref(cancel).cast(),
            &mut bytes_read,
        )
    };
    if cancel.load(Ordering::Acquire) || status == 3 {
        return Err(Cancelled);
    }
    if source_version(source, expected_length)? != metadata {
        return Err(InvalidSource);
    }
    match status {
        0 if bytes_read as u64 == expected_length => Ok(JpegBatch {
            regions,
            bytes_read,
        }),
        1 => Err(Unsupported),
        _ => Err(InvalidSource),
    }
}

/// Builds without the optional native library retain the same API and report
/// unsupported format without reading or allocating a raster.
#[cfg(not(jwm_scaled_jpeg))]
pub fn decode_jpeg_fd_regions(
    _source: &File,
    expected_length: u64,
    size: (u32, u32),
    denominator: u32,
    rects: &[JpegRect],
    cancel: &AtomicBool,
) -> Result<JpegBatch, JpegRegionError> {
    if cancel.load(Ordering::Acquire) {
        return Err(JpegRegionError::Cancelled);
    }
    region_bytes(size, denominator, rects)?;
    if expected_length == 0 || expected_length > SOURCE_LIMIT {
        return Err(JpegRegionError::Limit);
    }
    Err(JpegRegionError::Unsupported)
}

#[cfg(jwm_scaled_jpeg)]
fn source_version(source: &File, length: u64) -> Result<[u64; 7], JpegRegionError> {
    let mut version = [0; 7];
    // SAFETY: the live descriptor and private fixed output array are borrowed
    // for the synchronous call. The bridge uses only a raw fd metadata syscall.
    let status = unsafe { jwm_jpeg_fd_version(source.as_raw_fd(), length, version.as_mut_ptr()) };
    if status == 0 {
        Ok(version)
    } else {
        Err(JpegRegionError::InvalidSource)
    }
}

/// Probe conservative codec admission and dimensions only. Successful probe
/// is NOT a complete-stream/pixel witness; every decode rechecks the header,
/// consumes the final EOI and revalidates the source version independently.
#[cfg(jwm_scaled_jpeg)]
pub fn probe_jpeg_fd(
    source: &File,
    expected_length: u64,
    cancel: &AtomicBool,
) -> Result<(u32, u32), JpegRegionError> {
    use JpegRegionError::*;
    if cancel.load(Ordering::Acquire) {
        return Err(Cancelled);
    }
    if expected_length == 0 || expected_length > SOURCE_LIMIT {
        return Err(Limit);
    }
    let before = source_version(source, expected_length)?;
    let (mut w, mut h) = (0, 0);
    // SAFETY: live private result fields and immutable atomic borrow; the C
    // bridge owns its setjmp frame and never retains any supplied pointer.
    let status = unsafe {
        jwm_probe_jpeg_fd(
            source.as_raw_fd(),
            expected_length,
            &mut w,
            &mut h,
            cancelled,
            std::ptr::from_ref(cancel).cast(),
        )
    };
    if cancel.load(Ordering::Acquire) || status == 3 {
        return Err(Cancelled);
    }
    if source_version(source, expected_length)? != before {
        return Err(InvalidSource);
    }
    match status {
        0 if (1..=AXIS_LIMIT).contains(&w) && (1..=AXIS_LIMIT).contains(&h) => Ok((w, h)),
        1 => Err(Unsupported),
        _ => Err(InvalidSource),
    }
}
#[cfg(not(jwm_scaled_jpeg))]
pub fn probe_jpeg_fd(
    _source: &File,
    expected_length: u64,
    cancel: &AtomicBool,
) -> Result<(u32, u32), JpegRegionError> {
    if cancel.load(Ordering::Acquire) {
        return Err(JpegRegionError::Cancelled);
    }
    if expected_length == 0 || expected_length > SOURCE_LIMIT {
        return Err(JpegRegionError::Limit);
    }
    Err(JpegRegionError::Unsupported)
}

#[cfg(all(test, jwm_scaled_jpeg))]
#[path = "jpeg_fd_tests.rs"]
mod tests;

#[cfg(all(test, not(jwm_scaled_jpeg)))]
mod unavailable_tests {
    use super::*;
    #[test]
    fn reports_unavailable_without_reading_source() {
        let file = File::open("/tmp").unwrap();
        let r = JpegRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let flag = AtomicBool::new(false);
        assert_eq!(
            probe_jpeg_fd(&file, 1, &flag),
            Err(JpegRegionError::Unsupported)
        );
        assert_eq!(
            decode_jpeg_fd_regions(&file, 1, (1, 1), 1, &[r], &flag),
            Err(JpegRegionError::Unsupported)
        );
        assert_eq!(
            decode_jpeg_fd_regions(&file, 1, (1, 1), 3, &[r], &flag),
            Err(JpegRegionError::Limit)
        );
        flag.store(true, Ordering::Release);
        assert_eq!(
            probe_jpeg_fd(&file, 1, &flag),
            Err(JpegRegionError::Cancelled)
        );
        assert_eq!(
            decode_jpeg_fd_regions(&file, 1, (1, 1), 1, &[r], &flag),
            Err(JpegRegionError::Cancelled)
        );
    }
}
