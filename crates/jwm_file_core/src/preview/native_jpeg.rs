use super::{ImagePreview, PreviewDecodeTimings, PreviewError, check_image_size, ensure_active};
use crate::Cancellation;
use std::time::Instant;

use std::ffi::{c_int, c_void};
unsafe extern "C" {
    fn jwm_decode_scaled_jpeg(
        bytes: *const u8,
        length: usize,
        width: u32,
        height: u32,
        denominator: u32,
        rgba: *mut u8,
        capacity: usize,
        cancelled: extern "C" fn(*const c_void) -> c_int,
        token: *const c_void,
    ) -> c_int;
}
extern "C" fn cancelled(token: *const c_void) -> c_int {
    // SAFETY: a synchronous C call holds the borrow and never retains the pointer.
    let cancel = unsafe { &*token.cast::<Cancellation>() };
    c_int::from(cancel.check().is_err())
}

pub(super) fn reduced_jpeg(
    bytes: &[u8],
    source: (u32, u32),
    requested: (u32, u32),
    cancel: &Cancellation,
    timings: &mut PreviewDecodeTimings,
) -> Result<Option<ImagePreview>, PreviewError> {
    let (source_w, source_h) = source;
    let Some(denominator) = [8, 4, 2]
        .into_iter()
        .find(|&d| source_w.div_ceil(d) >= requested.0 && source_h.div_ceil(d) >= requested.1)
    else {
        return Ok(None);
    };
    let (width, height) = (
        source_w.div_ceil(denominator),
        source_h.div_ceil(denominator),
    );
    let start = Instant::now();
    let mut rgba = vec![0; check_image_size(width, height)? * 4];
    timings.allocate += start.elapsed();
    let start = Instant::now();
    // SAFETY: input and output are separate live slices for this synchronous
    // call. The C bridge checks the exact row dimensions and capacity before
    // writing and handles all libjpeg error exits without crossing this frame.
    let result = unsafe {
        jwm_decode_scaled_jpeg(
            bytes.as_ptr(),
            bytes.len(),
            source_w,
            source_h,
            denominator,
            rgba.as_mut_ptr(),
            rgba.len(),
            cancelled,
            std::ptr::from_ref(cancel).cast(),
        )
    };
    timings.decode += start.elapsed();
    ensure_active(cancel)?;
    match result {
        0 => Ok(Some(ImagePreview {
            width,
            height,
            rgba,
        })),
        3 => Err(PreviewError::Cancelled),
        // Preserve the established strict decoder's error/format handling if
        // the optional backend fails or encounters a non-single-scan input.
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn native_decoder_can_stop_between_output_scanlines() {
        // No scheduler timing is involved: the third row callback cancels.
        extern "C" fn stop_after_two_rows(token: *const c_void) -> c_int {
            // SAFETY: this test supplies a live local Cell and the callback is synchronous.
            let rows = unsafe { &*token.cast::<Cell<u32>>() };
            rows.set(rows.get() + 1);
            c_int::from(rows.get() == 3)
        }
        let bytes = include_bytes!("../../tests/fixtures/preview-oriented-quadrants.jpg");
        let mut rgba = vec![0xa5; 16 * 8 * 4];
        let rows = Cell::new(0u32);
        // SAFETY: input is a 64×32 JPEG; the output holds the entire 1/4 raster.
        let result = unsafe {
            jwm_decode_scaled_jpeg(
                bytes.as_ptr(),
                bytes.len(),
                64,
                32,
                4,
                rgba.as_mut_ptr(),
                rgba.len(),
                stop_after_two_rows,
                std::ptr::from_ref(&rows).cast(),
            )
        };
        // The C bridge delegates when built against a non-turbo libjpeg without RGBA.
        if result == 1 {
            assert_eq!(rows.get(), 0);
            return;
        }
        assert_eq!(result, 3);
        assert_eq!(rows.get(), 3);
        assert!(rgba[..16 * 2 * 4].iter().any(|&v| v != 0xa5));
        assert!(rgba[16 * 2 * 4..].iter().all(|&v| v == 0xa5));
    }
}
