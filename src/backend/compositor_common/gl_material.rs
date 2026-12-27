//! GL material operations shared by the X11 and native Wayland renderers.
//! The caller owns the current GL 3.3 or GLES 3 context and its resources.
use super::wallpaper::WallpaperImageData;
use glow::HasContext;
use std::borrow::Cow;

/// Rewrite a desktop `#version 330 core` source into ESSL 3.00 for the
/// EGL/GLES3 path.
///
/// ESSL has no default precision for `float`, and none at all for the
/// sampler types outside `sampler2D`/`samplerCube` (which default to
/// `lowp`) — a declaration without one is a compile error, which is why
/// every sampler type the shader set uses gets an explicit default here.
/// `sampler2D` is pinned to `highp` rather than left at the spec's `lowp`
/// default because the compositor samples full-screen window textures,
/// where low-precision coordinates would be visible on any GPU that
/// honours the qualifier.
pub(crate) fn prepare_source(source: &str, is_gles: bool) -> Cow<'_, str> {
    if !is_gles {
        return Cow::Borrowed(source);
    }
    let source = source.trim_start();
    let body = source
        .strip_prefix("#version")
        .and_then(|rest| rest.split_once('\n').map(|(_, body)| body))
        .unwrap_or(source);
    Cow::Owned(format!(
        "#version 300 es\n\
         precision highp float;\n\
         precision highp int;\n\
         precision highp sampler2D;\n\
         precision highp sampler3D;\n\
         {body}"
    ))
}

/// Compile and link a material program, cleaning up partial objects on failure.
///
/// # Safety
/// `gl` must denote the current GL context.
pub(crate) unsafe fn create_program(
    gl: &glow::Context,
    vs_src: &str,
    fs_src: &str,
) -> Result<glow::Program, String> {
    unsafe {
        // The shader set is authored as desktop `#version 330 core`, but the
        // compositor also runs on EGL/GLES3. Apply the same ESSL rewrite
        // `ShaderCache` does, so this path (live shader reload) is not the
        // one place that hands raw desktop GLSL to a GLES driver.
        let is_gles = gl.get_parameter_string(glow::VERSION).contains("OpenGL ES");
        let vs_src = prepare_source(vs_src, is_gles);
        let fs_src = prepare_source(fs_src, is_gles);
        let (vs_src, fs_src) = (vs_src.as_ref(), fs_src.as_ref());

        let vs = gl
            .create_shader(glow::VERTEX_SHADER)
            .map_err(|e| format!("create vs: {e}"))?;
        gl.shader_source(vs, vs_src);
        gl.compile_shader(vs);
        if !gl.get_shader_compile_status(vs) {
            let info = gl.get_shader_info_log(vs);
            gl.delete_shader(vs);
            return Err(format!("vertex shader: {info}"));
        }

        let fs = gl.create_shader(glow::FRAGMENT_SHADER).map_err(|e| {
            gl.delete_shader(vs);
            format!("create fs: {e}")
        })?;
        gl.shader_source(fs, fs_src);
        gl.compile_shader(fs);
        if !gl.get_shader_compile_status(fs) {
            let info = gl.get_shader_info_log(fs);
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            return Err(format!("fragment shader: {info}"));
        }

        let program = gl.create_program().map_err(|e| {
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            format!("create program: {e}")
        })?;
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            let info = gl.get_program_info_log(program);
            gl.delete_program(program);
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            return Err(format!("link program: {info}"));
        }
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        Ok(program)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WallpaperUploadFormat {
    internal: i32,
    external: u32,
    pixel_type: u32,
}

/// Decoded wallpapers are RGBA8 source images even when the compositor output
/// is 10-bit. Keep their source texture RGBA8 and let the render target perform
/// the normalized conversion. GLES 3 rejects RGB10_A2 + UNSIGNED_BYTE, while
/// changing only the type would incorrectly reinterpret the unpacked byte data
/// as packed 2:10:10:10 pixels.
fn wallpaper_upload_format() -> WallpaperUploadFormat {
    WallpaperUploadFormat {
        internal: glow::RGBA8 as i32,
        external: glow::RGBA,
        pixel_type: glow::UNSIGNED_BYTE,
    }
}

/// Upload decoded wallpaper RGBA data to a GL texture.
pub(crate) fn upload_wallpaper_texture(
    gl: &glow::Context,
    data: &WallpaperImageData,
) -> Option<(glow::Texture, u32, u32)> {
    upload_texture(
        gl,
        data.width,
        data.height,
        &data.rgba,
        wallpaper_upload_format(),
    )
    .map(|texture| (texture, data.width, data.height))
}

/// A single-channel terrain texture shares the alpha-channel sampling path
/// of RGBA materials, including all mip levels. No expanded RGBA staging copy.
pub(super) fn upload_height_texture(
    gl: &glow::Context,
    grid: &image::GrayImage,
) -> Option<glow::Texture> {
    let format = WallpaperUploadFormat {
        internal: glow::R8 as i32,
        external: glow::RED,
        pixel_type: glow::UNSIGNED_BYTE,
    };
    upload_texture(gl, grid.width(), grid.height(), grid.as_raw(), format)
}

fn upload_texture(
    gl: &glow::Context,
    width: u32,
    height: u32,
    pixels: &[u8],
    upload: WallpaperUploadFormat,
) -> Option<glow::Texture> {
    let single_channel = upload.external == glow::RED;
    let expected_len = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(if single_channel { 1 } else { 4 })?;
    if width == 0 || height == 0 || pixels.len() != expected_len {
        log::warn!(
            "compositor: invalid wallpaper image data ({}x{}, {} bytes)",
            width,
            height,
            pixels.len()
        );
        return None;
    }

    unsafe {
        // Attribute the error check below to this upload rather than an
        // unrelated, already-reported operation.
        for _ in 0..8 {
            if gl.get_error() == glow::NO_ERROR {
                break;
            }
        }
        let tex = match gl.create_texture() {
            Ok(t) => t,
            Err(e) => {
                log::warn!("compositor: failed to create wallpaper texture: {}", e);
                return None;
            }
        };
        let max_size = gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE).max(0) as u32;
        if width > max_size || height > max_size {
            gl.delete_texture(tex);
            return None;
        }
        let previous_texture = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
        let previous_unpack = gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING);
        let unpack_names = [
            glow::UNPACK_ALIGNMENT,
            glow::UNPACK_ROW_LENGTH,
            glow::UNPACK_SKIP_ROWS,
            glow::UNPACK_SKIP_PIXELS,
        ];
        let unpack_values = unpack_names.map(|name| gl.get_parameter_i32(name));
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
        for name in unpack_names {
            gl.pixel_store_i32(name, if name == glow::UNPACK_ALIGNMENT { 1 } else { 0 });
        }
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        if single_channel {
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_SWIZZLE_A, glow::RED as i32);
        }
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            upload.internal,
            width as i32,
            height as i32,
            0,
            upload.external,
            upload.pixel_type,
            glow::PixelUnpackData::Slice(Some(pixels)),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        let upload_error = gl.get_error();
        gl.bind_texture(glow::TEXTURE_2D, previous_texture);
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, previous_unpack);
        for (name, value) in unpack_names.into_iter().zip(unpack_values) {
            gl.pixel_store_i32(name, value);
        }
        if upload_error != glow::NO_ERROR {
            gl.delete_texture(tex);
            log::warn!(
                "compositor: wallpaper texture upload failed with GL error 0x{upload_error:x}"
            );
            return None;
        }
        log::info!(
            "compositor: uploaded wallpaper texture ({}x{})",
            width,
            height
        );
        Some(tex)
    }
}

#[cfg(test)]
mod tests {
    use super::wallpaper_upload_format;

    #[test]
    fn rgba8_wallpaper_source_format_is_valid_for_gles_and_hdr_outputs() {
        let format = wallpaper_upload_format();
        assert_eq!(format.internal, glow::RGBA8 as i32);
        assert_eq!(format.external, glow::RGBA);
        assert_eq!(format.pixel_type, glow::UNSIGNED_BYTE);
    }
}

/// Allocate a color capture target with a filterable texture. The caller
/// restores its framebuffer and texture bindings before resuming drawing.
pub(crate) unsafe fn allocate_capture_target(
    gl: &glow::Context,
    w: u32,
    h: u32,
    label: &str,
    ten_bit: bool,
) -> Result<(glow::Framebuffer, glow::Texture), String> {
    let (internal_format, data_type) = if ten_bit {
        (glow::RGB10_A2, glow::UNSIGNED_INT_2_10_10_10_REV)
    } else {
        (glow::RGBA8, glow::UNSIGNED_BYTE)
    };
    unsafe {
        let tex = gl
            .create_texture()
            .map_err(|e| format!("{label} tex: {e}"))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            internal_format as i32,
            w as i32,
            h as i32,
            0,
            glow::RGBA,
            data_type,
            glow::PixelUnpackData::Slice(None),
        );
        for (name, value) in [
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
        }

        let fbo = match gl.create_framebuffer() {
            Ok(fbo) => fbo,
            Err(error) => {
                gl.bind_texture(glow::TEXTURE_2D, None);
                gl.delete_texture(tex);
                return Err(format!("{label}: {error}"));
            }
        };
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(tex),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.delete_framebuffer(fbo);
            gl.delete_texture(tex);
            return Err(format!(
                "{label} incomplete (format=0x{internal_format:04x}, status=0x{status:04x})"
            ));
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        Ok((fbo, tex))
    }
}
