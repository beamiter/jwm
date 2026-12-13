//! Dynamic Desktop uses the stable libheif C ABI. Loading it on demand keeps ordinary wallpapers
//! available on machines without an HEVC decoder or development headers.
use super::Schedule;
use dlopen2::wrapper::{Container, WrapperApi};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt as _;
use std::{
    io,
    path::{Path, PathBuf},
    ptr, slice,
    sync::OnceLock,
};

type Handle = *mut c_void;

#[repr(C)]
struct HeifError {
    code: c_int,
    subcode: c_int,
    message: *const c_char,
}

impl HeifError {
    fn check(self) -> io::Result<()> {
        if self.code == 0 {
            return Ok(());
        }
        let message = if self.message.is_null() {
            format!("libheif error {}", self.code)
        } else {
            // libheif owns the NUL-terminated diagnostic.
            unsafe { CStr::from_ptr(self.message) }
                .to_string_lossy()
                .into_owned()
        };
        Err(io::Error::other(message))
    }
}

#[derive(WrapperApi)]
struct Heif {
    heif_context_alloc: unsafe extern "C" fn() -> Handle,
    heif_context_free: unsafe extern "C" fn(ctx: Handle),
    heif_context_set_maximum_image_size_limit: unsafe extern "C" fn(ctx: Handle, width: c_int),
    heif_context_read_from_memory_without_copy: unsafe extern "C" fn(
        ctx: Handle,
        bytes: *const u8,
        len: usize,
        options: Handle,
    ) -> HeifError,
    heif_context_get_number_of_top_level_images: unsafe extern "C" fn(ctx: Handle) -> c_int,
    #[dlopen2_name = "heif_context_get_list_of_top_level_image_IDs"]
    heif_context_get_list_of_top_level_image_ids:
        unsafe extern "C" fn(ctx: Handle, ids: *mut u32, count: c_int) -> c_int,
    heif_context_get_primary_image_handle:
        unsafe extern "C" fn(ctx: Handle, out: *mut Handle) -> HeifError,
    heif_context_get_image_handle:
        unsafe extern "C" fn(ctx: Handle, id: u32, out: *mut Handle) -> HeifError,
    heif_image_handle_release: unsafe extern "C" fn(handle: Handle),
    #[dlopen2_name = "heif_image_handle_get_list_of_metadata_block_IDs"]
    heif_image_handle_get_list_of_metadata_block_ids: unsafe extern "C" fn(
        handle: Handle,
        filter: *const c_char,
        ids: *mut u32,
        count: c_int,
    ) -> c_int,
    heif_image_handle_get_metadata_content_type:
        unsafe extern "C" fn(handle: Handle, id: u32) -> *const c_char,
    heif_image_handle_get_metadata_size: unsafe extern "C" fn(handle: Handle, id: u32) -> usize,
    heif_image_handle_get_metadata:
        unsafe extern "C" fn(handle: Handle, id: u32, out: *mut u8) -> HeifError,
    heif_image_handle_get_width: unsafe extern "C" fn(handle: Handle) -> c_int,
    heif_image_handle_get_height: unsafe extern "C" fn(handle: Handle) -> c_int,
    heif_decode_image: unsafe extern "C" fn(
        handle: Handle,
        out: *mut Handle,
        colorspace: c_int,
        chroma: c_int,
        options: Handle,
    ) -> HeifError,
    heif_image_release: unsafe extern "C" fn(image: Handle),
    heif_image_get_width: unsafe extern "C" fn(image: Handle, channel: c_int) -> c_int,
    heif_image_get_height: unsafe extern "C" fn(image: Handle, channel: c_int) -> c_int,
    heif_image_get_plane_readonly:
        unsafe extern "C" fn(image: Handle, channel: c_int, stride: *mut c_int) -> *const u8,
    heif_context_get_encoder_for_format:
        unsafe extern "C" fn(ctx: Handle, format: c_int, encoder: *mut Handle) -> HeifError,
    heif_encoder_release: unsafe extern "C" fn(encoder: Handle),
    heif_encoder_set_lossy_quality:
        unsafe extern "C" fn(encoder: Handle, quality: c_int) -> HeifError,
    heif_image_create: unsafe extern "C" fn(
        width: c_int,
        height: c_int,
        colorspace: c_int,
        chroma: c_int,
        image: *mut Handle,
    ) -> HeifError,
    heif_image_add_plane: unsafe extern "C" fn(
        image: Handle,
        channel: c_int,
        width: c_int,
        height: c_int,
        bits: c_int,
    ) -> HeifError,
    heif_image_get_plane:
        unsafe extern "C" fn(image: Handle, channel: c_int, stride: *mut c_int) -> *mut u8,
    heif_context_encode_image: unsafe extern "C" fn(
        ctx: Handle,
        image: Handle,
        encoder: Handle,
        options: Handle,
        handle: *mut Handle,
    ) -> HeifError,
    #[dlopen2_name = "heif_context_add_XMP_metadata"]
    heif_context_add_xmp_metadata: unsafe extern "C" fn(
        ctx: Handle,
        handle: Handle,
        data: *const u8,
        size: c_int,
    ) -> HeifError,
    heif_context_write_to_file: unsafe extern "C" fn(ctx: Handle, path: *const c_char) -> HeifError,
}

struct Owned(Handle, unsafe extern "C" fn(Handle));
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { (self.1)(self.0) };
    }
}

impl Heif {
    fn context(&self) -> io::Result<Owned> {
        let ctx = unsafe { (self.heif_context_alloc)() };
        if ctx.is_null() {
            return Err(io::Error::other("could not allocate HEIF context"));
        }
        Ok(Owned(ctx, self.heif_context_free))
    }

    fn schedule(&self, handle: &Owned, count: usize) -> io::Result<Schedule> {
        let mut ids = [0; 64];
        // Only inspect bounded XMP blocks attached to the primary image.
        unsafe {
            let n = (self.heif_image_handle_get_list_of_metadata_block_ids)(
                handle.0,
                c"mime".as_ptr(),
                ids.as_mut_ptr(),
                ids.len() as c_int,
            );
            for &id in ids
                .get(..n as usize)
                .ok_or_else(|| io::Error::other("invalid metadata count"))?
            {
                let content = (self.heif_image_handle_get_metadata_content_type)(handle.0, id);
                if content.is_null() || CStr::from_ptr(content).to_bytes() != b"application/rdf+xml"
                {
                    continue;
                }
                let size = (self.heif_image_handle_get_metadata_size)(handle.0, id);
                if size == 0 || size > 1024 * 1024 {
                    return Err(io::Error::other("invalid XMP size"));
                }
                let mut bytes = vec![0; size];
                (self.heif_image_handle_get_metadata)(handle.0, id, bytes.as_mut_ptr()).check()?;
                if let Some(schedule) = Schedule::from_xmp(&bytes, count)? {
                    return Ok(schedule);
                }
            }
        }
        Ok(Schedule::default())
    }
}

const INTERLEAVED: c_int = 10;

fn api() -> io::Result<&'static Container<Heif>> {
    static API: OnceLock<Result<Container<Heif>, String>> = OnceLock::new();
    API.get_or_init(|| unsafe { Container::load("libheif.so.1") }.map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| io::Error::other(format!("libheif.so.1: {e}")))
}

pub(super) fn decode(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_output: u64,
    select: impl FnOnce(Schedule) -> Option<usize>,
) -> io::Result<image::DynamicImage> {
    let api = api()?;
    // bytes outlives the context. Each acquired handle has exactly one release,
    // including on error, and rows are copied before releasing the decoded plane.
    unsafe {
        let ctx = api.context()?;
        (api.heif_context_set_maximum_image_size_limit)(ctx.0, max_width.max(max_height) as c_int);
        (api.heif_context_read_from_memory_without_copy)(
            ctx.0,
            bytes.as_ptr(),
            bytes.len(),
            ptr::null_mut(),
        )
        .check()?;
        let count = (api.heif_context_get_number_of_top_level_images)(ctx.0);
        if !(1..=1024).contains(&count) {
            return Err(io::Error::other("invalid HEIF frame count"));
        }
        let mut handle = ptr::null_mut();
        (api.heif_context_get_primary_image_handle)(ctx.0, &mut handle).check()?;
        let primary = Owned(handle, api.heif_image_handle_release);
        let frame = if let Some(index) = select(api.schedule(&primary, count as usize)?) {
            let mut ids = vec![0; count as usize];
            if (api.heif_context_get_list_of_top_level_image_ids)(ctx.0, ids.as_mut_ptr(), count)
                != count
            {
                return Err(io::Error::other("incomplete HEIF frame list"));
            }
            (api.heif_context_get_image_handle)(ctx.0, ids[index], &mut handle).check()?;
            Owned(handle, api.heif_image_handle_release)
        } else {
            primary
        };
        let width = (api.heif_image_handle_get_width)(frame.0);
        let height = (api.heif_image_handle_get_height)(frame.0);
        if width <= 0
            || height <= 0
            || width as u32 > max_width
            || height as u32 > max_height
            || width as u64 * height as u64 * 4 > max_output
        {
            return Err(io::Error::other("HEIF frame exceeds decoded output limit"));
        }
        let mut decoded = ptr::null_mut();
        // heif_colorspace_RGB = 1, heif_chroma_interleaved_RGBA = 11.
        (api.heif_decode_image)(frame.0, &mut decoded, 1, 11, ptr::null_mut()).check()?;
        let decoded = Owned(decoded, api.heif_image_release);
        let mut stride = 0;
        let pixels = (api.heif_image_get_plane_readonly)(decoded.0, INTERLEAVED, &mut stride);
        if pixels.is_null()
            || (api.heif_image_get_width)(decoded.0, INTERLEAVED) != width
            || (api.heif_image_get_height)(decoded.0, INTERLEAVED) != height
            || stride < width * 4
        {
            return Err(io::Error::other("invalid HEIF image plane"));
        }
        let row_bytes = width as usize * 4;
        let mut rgba = Vec::with_capacity(row_bytes * height as usize);
        for y in 0..height as usize {
            rgba.extend_from_slice(slice::from_raw_parts(
                pixels.add(y * stride as usize),
                row_bytes,
            ));
        }
        image::RgbaImage::from_raw(width as u32, height as u32, rgba)
            .map(image::DynamicImage::ImageRgba8)
            .ok_or_else(|| io::Error::other("invalid HEIF dimensions"))
    }
}

pub(super) fn encode(paths: &[PathBuf], xmp: &[u8], output: &Path) -> io::Result<()> {
    let api = api()?;
    let ctx = api.context()?;
    let output = CString::new(output.as_os_str().as_bytes())?;
    // Only one uncompressed source frame and its encoder plane are live at a time.
    unsafe {
        let mut encoder = ptr::null_mut();
        (api.heif_context_get_encoder_for_format)(ctx.0, 1, &mut encoder).check()?; // HEVC
        let encoder = Owned(encoder, api.heif_encoder_release);
        (api.heif_encoder_set_lossy_quality)(encoder.0, 80).check()?;
        for (index, source) in paths.iter().enumerate() {
            let pixels = super::super::image_source::open_regular_image(source)
                .map_err(|e| io::Error::other(format!("{}: {e}", source.display())))?;
            let (width, height) = (pixels.width() as c_int, pixels.height() as c_int);
            let (chroma, channels, bytes) = if pixels.color().has_alpha() {
                (11, 4, pixels.into_rgba8().into_raw())
            } else {
                (10, 3, pixels.into_rgb8().into_raw())
            };
            let mut image = ptr::null_mut();
            (api.heif_image_create)(width, height, 1, chroma, &mut image).check()?;
            let image = Owned(image, api.heif_image_release);
            (api.heif_image_add_plane)(image.0, INTERLEAVED, width, height, 8).check()?;
            let mut stride = 0;
            let plane = (api.heif_image_get_plane)(image.0, INTERLEAVED, &mut stride);
            if plane.is_null() || stride < width * channels {
                return Err(io::Error::other("invalid HEIF encoder plane"));
            }
            for (y, row) in bytes.chunks_exact((width * channels) as usize).enumerate() {
                ptr::copy_nonoverlapping(row.as_ptr(), plane.add(y * stride as usize), row.len());
            }
            let mut handle = ptr::null_mut();
            (api.heif_context_encode_image)(
                ctx.0,
                image.0,
                encoder.0,
                ptr::null_mut(),
                &mut handle,
            )
            .check()?;
            let frame = Owned(handle, api.heif_image_handle_release);
            if index == 0 {
                (api.heif_context_add_xmp_metadata)(
                    ctx.0,
                    frame.0,
                    xmp.as_ptr(),
                    xmp.len() as c_int,
                )
                .check()?;
            }
        }
        (api.heif_context_write_to_file)(ctx.0, output.as_ptr()).check()
    }
}
