//! Full-resolution procedural output, reused for unrelated client damage.
//! Astronomy copies only its canvases: holes retain the underlying static layer.
use glow::HasContext;

/// SDR color effects also render through the compositor's RGB10_A2 scene FBO.
/// Match that destination before quantizing procedural shader output.
pub(crate) fn uses_ten_bit(hdr: bool, output_ten_bit: bool, postprocess_active: bool) -> bool {
    hdr || output_ten_bit || postprocess_active
}

/// Surface and panorama maps rotate and may become much smaller than their
/// uploaded size. Build one mip pyramid when adopting a material, never during
/// a repaint. Explicit gradients in the shaders avoid false longitude-seam LODs
/// and undefined implicit derivatives inside ray/silhouette branches.
///
/// The base RGBA8 image remains usable if mip allocation fails. Only the bound
/// texture is touched; the caller's active unit and prior binding are preserved.
pub(super) unsafe fn prepare_equirectangular_texture(
    gl: &glow::Context,
    texture: glow::Texture,
) -> bool {
    unsafe {
        let previous = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::REPEAT as i32);
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.generate_mipmap(glow::TEXTURE_2D);
        let mipmaps_ready = gl.get_error() == glow::NO_ERROR;
        if !mipmaps_ready {
            // An incomplete pyramid must never make an otherwise valid surface
            // sample black. Retain the original base-level filtering fallback.
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAX_LEVEL, 0);
        }
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            if mipmaps_ready {
                glow::LINEAR_MIPMAP_LINEAR
            } else {
                glow::LINEAR
            } as i32,
        );
        gl.bind_texture(glow::TEXTURE_2D, previous);
        mipmaps_ready
    }
}

/// Color precision tier for the full-resolution procedural wallpaper cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum CachePrecision {
    #[default]
    Rgba8,
    Rgb10A2,
    Rgba16f,
}

impl CachePrecision {
    #[allow(dead_code)] // Used by Phase 4 celestial diagnostics and standalone cache harness.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Rgba8 => "rgba8",
            Self::Rgb10A2 => "rgb10_a2",
            Self::Rgba16f => "rgba16f",
        }
    }

    fn from_ten_bit(ten_bit: bool) -> Self {
        if ten_bit { Self::Rgb10A2 } else { Self::Rgba8 }
    }
}

#[derive(Default)]
pub(super) struct ProceduralFrameCache {
    target: Option<(glow::Framebuffer, glow::Texture)>,
    size: (u32, u32, CachePrecision),
    failed_size: Option<(u32, u32, CachePrecision)>,
    valid: bool,
}

impl ProceduralFrameCache {
    pub(super) fn invalidate(&mut self) {
        self.valid = false;
    }

    /// Requires the owning GL context current, including during destruction.
    pub(super) unsafe fn cleanup(&mut self, gl: &glow::Context) {
        if let Some((fbo, texture)) = self.target.take() {
            unsafe {
                gl.delete_framebuffer(fbo);
                gl.delete_texture(texture);
            }
        }
        self.valid = false;
        self.failed_size = None;
    }

    /// Preserve bindings even on allocation failure. A failed size is not retried
    /// on every repaint; rendering directly remains a correct fallback.
    #[allow(dead_code)]
    pub(super) unsafe fn ensure(
        &mut self,
        gl: &glow::Context,
        w: u32,
        h: u32,
        ten_bit: bool,
    ) -> bool {
        unsafe {
            self.allocate(
                gl,
                w,
                h,
                CachePrecision::from_ten_bit(ten_bit),
                glow::NEAREST,
            )
        }
    }

    /// Allocate the requested precision tier (including FP16 scene-linear HDR).
    /// When `Rgba16f` is unsupported by the driver, gracefully falls back to
    /// `Rgb10A2` or `Rgba8` and returns the actually allocated tier.
    #[allow(dead_code)]
    pub(super) unsafe fn ensure_precision(
        &mut self,
        gl: &glow::Context,
        w: u32,
        h: u32,
        precision: CachePrecision,
    ) -> Option<CachePrecision> {
        unsafe {
            if self.allocate(gl, w, h, precision, glow::NEAREST) {
                return Some(precision);
            }
            if precision == CachePrecision::Rgba16f {
                if self.allocate(gl, w, h, CachePrecision::Rgb10A2, glow::NEAREST) {
                    return Some(CachePrecision::Rgb10A2);
                }
                if self.allocate(gl, w, h, CachePrecision::Rgba8, glow::NEAREST) {
                    return Some(CachePrecision::Rgba8);
                }
            }
            None
        }
    }

    #[allow(dead_code)]
    pub(super) fn precision(&self) -> CachePrecision {
        if self.target.is_some() {
            self.size.2
        } else {
            CachePrecision::Rgba8
        }
    }

    /// A dedicated scratch target for moving sky clips. Normal frame caches
    /// are blitted at 1:1 and never use this texture as their destination.
    #[allow(dead_code)] // Exercised directly by scripts/test-procedural-wallpaper-cache.rs.
    pub(super) unsafe fn motion_target(
        &mut self,
        gl: &glow::Context,
        size: [u32; 2],
        ten_bit: bool,
    ) -> Option<glow::Texture> {
        unsafe { self.motion_target_precision(gl, size, CachePrecision::from_ten_bit(ten_bit)) }
    }

    #[allow(dead_code)]
    pub(super) unsafe fn motion_target_precision(
        &mut self,
        gl: &glow::Context,
        size: [u32; 2],
        precision: CachePrecision,
    ) -> Option<glow::Texture> {
        if unsafe { self.allocate(gl, size[0], size[1], precision, glow::LINEAR) } {
            self.target.map(|pair| pair.1)
        } else if precision == CachePrecision::Rgba16f
            && unsafe { self.allocate(gl, size[0], size[1], CachePrecision::Rgb10A2, glow::LINEAR) }
        {
            self.target.map(|pair| pair.1)
        } else {
            None
        }
    }

    unsafe fn allocate(
        &mut self,
        gl: &glow::Context,
        w: u32,
        h: u32,
        precision: CachePrecision,
        filter: u32,
    ) -> bool {
        let size = (w, h, precision);
        if self.target.is_some() && self.size == size {
            return true;
        }
        if self.failed_size == Some(size) {
            return false;
        }
        unsafe {
            self.cleanup(gl);
        }
        self.size = size;
        self.failed_size = Some(size);
        unsafe {
            let max = gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE).max(0) as u32;
            if w == 0 || h == 0 || w > max || h > max || w > i32::MAX as u32 || h > i32::MAX as u32
            {
                return false;
            }
            let old_texture = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            let old_unpack = gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING);
            let old_draw = gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING);
            let Ok(texture) = gl.create_texture() else {
                return false;
            };
            let Ok(fbo) = gl.create_framebuffer() else {
                gl.delete_texture(texture);
                return false;
            };
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            let (format, kind) = storage_format(precision);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                format as i32,
                w as i32,
                h as i32,
                0,
                glow::RGBA,
                kind,
                glow::PixelUnpackData::Slice(None),
            );
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, filter as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, filter as i32);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            let complete =
                gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, old_draw);
            gl.bind_texture(glow::TEXTURE_2D, old_texture);
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, old_unpack);
            if !complete {
                gl.delete_framebuffer(fbo);
                gl.delete_texture(texture);
                return false;
            }
            self.target = Some((fbo, texture));
            self.failed_size = None;
            true
        }
    }

    pub(super) fn texture(&self) -> Option<glow::Texture> {
        self.target
            .filter(|_| self.valid)
            .map(|(_, texture)| texture)
    }

    pub(super) fn valid(&self) -> bool {
        self.valid && self.target.is_some()
    }

    /// Render with global gl_FragCoord unchanged and no damage clipping.
    pub(super) unsafe fn begin<'a>(&self, gl: &'a glow::Context) -> CacheRenderState<'a> {
        unsafe {
            let state = CacheRenderState::capture(gl);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, self.target.map(|t| t.0));
            gl.viewport(0, 0, self.size.0 as i32, self.size.1 as i32);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            state
        }
    }

    pub(super) fn finish(&mut self) {
        self.valid = true;
    }

    /// The caller's scissor restricts repairs; only initialized canvas pixels
    /// are copied. Blits avoid shader reruns, texture filtering and alpha loss.
    pub(super) unsafe fn present(
        &self,
        gl: &glow::Context,
        clips: impl IntoIterator<Item = (i32, i32, i32, i32)>,
    ) {
        let Some((fbo, _)) = self.target else {
            return;
        };
        unsafe {
            let old_read = gl.get_parameter_framebuffer(glow::READ_FRAMEBUFFER_BINDING);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
            for (x, y, w, h) in clips {
                gl.blit_framebuffer(
                    x,
                    y,
                    x + w,
                    y + h,
                    x,
                    y,
                    x + w,
                    y + h,
                    glow::COLOR_BUFFER_BIT,
                    glow::NEAREST,
                );
            }
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, old_read);
        }
    }
}

fn storage_format(precision: CachePrecision) -> (u32, u32) {
    match precision {
        CachePrecision::Rgba8 => (glow::RGBA8, glow::UNSIGNED_BYTE),
        CachePrecision::Rgb10A2 => (glow::RGB10_A2, glow::UNSIGNED_INT_2_10_10_10_REV),
        CachePrecision::Rgba16f => (glow::RGBA16F, glow::HALF_FLOAT),
    }
}

pub(super) struct CacheRenderState<'a> {
    gl: &'a glow::Context,
    draw: Option<glow::Framebuffer>,
    viewport: [i32; 4],
    scissor: [i32; 4],
    scissor_enabled: bool,
    blend: bool,
}
impl<'a> CacheRenderState<'a> {
    unsafe fn capture(gl: &'a glow::Context) -> Self {
        unsafe {
            let mut viewport = [0; 4];
            let mut scissor = [0; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
            gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor);
            Self {
                gl,
                draw: gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING),
                viewport,
                scissor,
                scissor_enabled: gl.is_enabled(glow::SCISSOR_TEST),
                blend: gl.is_enabled(glow::BLEND),
            }
        }
    }
}
impl Drop for CacheRenderState<'_> {
    fn drop(&mut self) {
        unsafe {
            self.gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, self.draw);
            let [x, y, w, h] = self.viewport;
            self.gl.viewport(x, y, w, h);
            let [x, y, w, h] = self.scissor;
            self.gl.scissor(x, y, w, h);
            for (cap, enabled) in [
                (glow::SCISSOR_TEST, self.scissor_enabled),
                (glow::BLEND, self.blend),
            ] {
                if enabled {
                    self.gl.enable(cap);
                } else {
                    self.gl.disable(cap);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_precision_matches_sdr_postprocess_destination() {
        assert!(!uses_ten_bit(false, false, false));
        assert!(uses_ten_bit(false, false, true));
        assert!(uses_ten_bit(true, false, false));
        assert!(uses_ten_bit(false, true, false));
    }
    #[test]
    fn cache_invalidation_and_cleanup_identity() {
        let mut cache = ProceduralFrameCache::default();
        assert!(!cache.valid());
        cache.target = Some((
            glow::NativeFramebuffer(std::num::NonZeroU32::new(1).unwrap()),
            glow::NativeTexture(std::num::NonZeroU32::new(2).unwrap()),
        ));
        cache.finish();
        assert!(cache.valid());
        cache.invalidate();
        assert!(!cache.valid());
    }
    #[test]
    fn cache_storage_preserves_output_precision_with_legal_types() {
        assert_eq!(
            storage_format(CachePrecision::Rgba8),
            (glow::RGBA8, glow::UNSIGNED_BYTE)
        );
        assert_eq!(
            storage_format(CachePrecision::Rgb10A2),
            (glow::RGB10_A2, glow::UNSIGNED_INT_2_10_10_10_REV)
        );
        assert_eq!(
            storage_format(CachePrecision::Rgba16f),
            (glow::RGBA16F, glow::HALF_FLOAT)
        );
    }
}
