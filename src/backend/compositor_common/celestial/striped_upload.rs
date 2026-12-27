//! Multi-frame striped PBO uploader for large 5.4K/8K celestial surface maps.
//!
//! Synchronously calling `glTexImage2D` on an 8192×4096 RGBA8 lunar detail map
//! (128 MiB) or 5400×2700 Earth detail map (58 MiB) can stall the compositor
//! thread for several frame periods. This uploader allocates the target texture
//! once and streams bounded horizontal stripes (~8 MiB/frame) through a single
//! reusable PBO with a fence guard, keeping the base texture live until all
//! rows and mipmaps are ready.
use super::{gl_material, procedural_wallpaper_cache};
use crate::backend::compositor_common::wallpaper::WallpaperImageData;
use glow::HasContext;

/// Textures at or above 8 MiB use multi-frame striped PBO uploads.
pub(super) const STRIPED_UPLOAD_THRESHOLD_BYTES: usize = 8 * 1024 * 1024;
/// Maximum bytes uploaded per compositor frame (~0.5 ms DMA on modern GPUs).
const STRIPE_BUDGET_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum UploadProgress {
    /// More stripes remain; schedule another frame while keeping the base map visible.
    InProgress,
    /// Full texture and mipmaps are ready to adopt atomically.
    Ready(glow::Texture),
    /// Allocation or GL upload failed; caller retains the previous base map.
    Failed,
}

/// Pure stripe planner: returns how many rows fit inside `budget_bytes` for a
/// texture of `width` RGBA8 pixels, clamped to `[1, remaining_rows]`.
pub(super) fn stripe_rows(width: u32, remaining_rows: u32, budget_bytes: usize) -> u32 {
    if width == 0 || remaining_rows == 0 {
        return 0;
    }
    let row_bytes = (width as usize).saturating_mul(4).max(4);
    let rows = (budget_bytes / row_bytes).max(1);
    rows.min(remaining_rows as usize) as u32
}

pub(super) fn should_use_striped_upload(data: &WallpaperImageData) -> bool {
    let expected = (data.width as usize)
        .saturating_mul(data.height as usize)
        .saturating_mul(4);
    data.width > 0
        && data.height > 0
        && data.rgba.len() == expected
        && expected >= STRIPED_UPLOAD_THRESHOLD_BYTES
}

pub(super) struct StagedTextureUpload {
    data: WallpaperImageData,
    texture: glow::Texture,
    pbo: glow::Buffer,
    pbo_capacity: usize,
    fence: Option<glow::Fence>,
    next_row: u32,
}

impl StagedTextureUpload {
    /// Begin an asynchronous striped upload, or return `Err(data)` if a PBO or
    /// texture cannot be allocated so the caller can fall back synchronously.
    ///
    /// # Safety
    /// Requires a current GL 3.3 or GLES 3.0+ context.
    pub(super) unsafe fn begin(
        gl: &glow::Context,
        data: WallpaperImageData,
    ) -> Result<Self, WallpaperImageData> {
        let expected = (data.width as usize)
            .saturating_mul(data.height as usize)
            .saturating_mul(4);
        if data.width == 0 || data.height == 0 || data.rgba.len() != expected {
            return Err(data);
        }
        unsafe {
            let max_size = gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE).max(0) as u32;
            if data.width > max_size || data.height > max_size {
                return Err(data);
            }
            for _ in 0..8 {
                if gl.get_error() == glow::NO_ERROR {
                    break;
                }
            }
            let prev_tex = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            let prev_pbo = gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING);
            let Ok(texture) = gl.create_texture() else {
                return Err(data);
            };
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                data.width as i32,
                data.height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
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
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::REPEAT as i32);
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            if gl.get_error() != glow::NO_ERROR {
                gl.delete_texture(texture);
                gl.bind_texture(glow::TEXTURE_2D, prev_tex);
                gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, prev_pbo);
                return Err(data);
            }

            let rows_per_stripe = stripe_rows(data.width, data.height, STRIPE_BUDGET_BYTES);
            let pbo_capacity = (rows_per_stripe as usize) * (data.width as usize) * 4;
            let Ok(pbo) = gl.create_buffer() else {
                gl.delete_texture(texture);
                gl.bind_texture(glow::TEXTURE_2D, prev_tex);
                gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, prev_pbo);
                return Err(data);
            };
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, Some(pbo));
            gl.buffer_data_size(
                glow::PIXEL_UNPACK_BUFFER,
                pbo_capacity as i32,
                glow::STREAM_DRAW,
            );
            let err = gl.get_error();
            gl.bind_texture(glow::TEXTURE_2D, prev_tex);
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, prev_pbo);
            if err != glow::NO_ERROR {
                gl.delete_buffer(pbo);
                gl.delete_texture(texture);
                return Err(data);
            }

            Ok(Self {
                data,
                texture,
                pbo,
                pbo_capacity,
                fence: None,
                next_row: 0,
            })
        }
    }

    /// Upload the next stripe (or finalize mipmaps once every row has been
    /// submitted). Never blocks waiting on the GPU if the previous stripe's
    /// fence has not yet signaled.
    ///
    /// # Safety
    /// Requires the owning GL context to be current.
    pub(super) unsafe fn advance(&mut self, gl: &glow::Context) -> UploadProgress {
        unsafe {
            if let Some(fence) = self.fence {
                let status = gl.get_sync_status(fence);
                if status != glow::SIGNALED {
                    return UploadProgress::InProgress;
                }
                gl.delete_sync(fence);
                self.fence = None;
            }

            if self.next_row >= self.data.height {
                gl.delete_buffer(self.pbo);
                if !procedural_wallpaper_cache::prepare_equirectangular_texture(gl, self.texture) {
                    log::warn!("astronomy wallpaper: staged detail mipmaps unavailable");
                }
                return UploadProgress::Ready(self.texture);
            }

            let remaining = self.data.height - self.next_row;
            let rows = stripe_rows(self.data.width, remaining, self.pbo_capacity);
            let row_bytes = (self.data.width as usize) * 4;
            let start = (self.next_row as usize) * row_bytes;
            let end = start + (rows as usize) * row_bytes;
            let Some(slice) = self.data.rgba.get(start..end) else {
                self.cleanup_internal(gl, true);
                return UploadProgress::Failed;
            };

            let prev_tex = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            let prev_pbo = gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING);
            let unpack_names = [
                glow::UNPACK_ALIGNMENT,
                glow::UNPACK_ROW_LENGTH,
                glow::UNPACK_SKIP_ROWS,
                glow::UNPACK_SKIP_PIXELS,
            ];
            let unpack_values = unpack_names.map(|name| gl.get_parameter_i32(name));
            for name in unpack_names {
                gl.pixel_store_i32(name, if name == glow::UNPACK_ALIGNMENT { 1 } else { 0 });
            }

            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, Some(self.pbo));
            gl.buffer_data_u8_slice(glow::PIXEL_UNPACK_BUFFER, slice, glow::STREAM_DRAW);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                self.next_row as i32,
                self.data.width as i32,
                rows as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::BufferOffset(0),
            );
            let err = gl.get_error();

            gl.bind_texture(glow::TEXTURE_2D, prev_tex);
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, prev_pbo);
            for (name, value) in unpack_names.into_iter().zip(unpack_values) {
                gl.pixel_store_i32(name, value);
            }

            if err != glow::NO_ERROR {
                log::warn!("astronomy wallpaper: staged stripe upload failed (GL 0x{err:x})");
                self.cleanup_internal(gl, true);
                return UploadProgress::Failed;
            }

            self.next_row += rows;
            self.fence = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0).ok();
            UploadProgress::InProgress
        }
    }

    /// Cancel an unfinished staged upload and release all its GL objects.
    ///
    /// # Safety
    /// Requires the owning GL context to be current.
    pub(super) unsafe fn abort(mut self, gl: &glow::Context) {
        unsafe {
            self.cleanup_internal(gl, true);
        }
    }

    unsafe fn cleanup_internal(&mut self, gl: &glow::Context, delete_texture: bool) {
        unsafe {
            if let Some(fence) = self.fence.take() {
                gl.delete_sync(fence);
            }
            gl.delete_buffer(self.pbo);
            if delete_texture {
                gl.delete_texture(self.texture);
            }
        }
    }
}

/// Helper for small maps or PBO fallback: synchronous upload + mipmap chain.
pub(super) unsafe fn upload_equirectangular_sync(
    gl: &glow::Context,
    data: &WallpaperImageData,
) -> Option<glow::Texture> {
    let (texture, _, _) = gl_material::upload_wallpaper_texture(gl, data)?;
    if !unsafe { procedural_wallpaper_cache::prepare_equirectangular_texture(gl, texture) } {
        log::warn!("astronomy wallpaper: detail mipmaps unavailable");
    }
    Some(texture)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::wallpaper::WallpaperMode;

    #[test]
    fn stripe_partition_covers_8k_and_5400_maps_in_bounded_chunks() {
        for (w, h) in [(8192u32, 4096u32), (5400, 2700), (4096, 2048)] {
            let mut uploaded = 0u32;
            let mut steps = 0usize;
            while uploaded < h {
                let rows = stripe_rows(w, h - uploaded, STRIPE_BUDGET_BYTES);
                assert!(rows >= 1);
                let bytes = (rows as usize) * (w as usize) * 4;
                assert!(bytes <= STRIPE_BUDGET_BYTES);
                uploaded += rows;
                steps += 1;
            }
            assert_eq!(uploaded, h);
            // 8K (128 MiB) takes 16 bounded stripes; 5.4K (~58 MiB) takes 8 stripes.
            assert!((4..=32).contains(&steps), "{w}x{h} took {steps} steps");
        }
    }

    #[test]
    fn stripe_partition_handles_wide_row_and_zero_inputs_safely() {
        assert_eq!(stripe_rows(0, 100, STRIPE_BUDGET_BYTES), 0);
        assert_eq!(stripe_rows(100, 0, STRIPE_BUDGET_BYTES), 0);
        // Even if a single row exceeds budget, progress is guaranteed with 1 row.
        assert_eq!(stripe_rows(4096, 10, 1024), 1);
    }

    #[test]
    fn threshold_gates_striped_upload_to_large_valid_maps_only() {
        let small = WallpaperImageData {
            width: 1024,
            height: 512,
            rgba: vec![0u8; 1024 * 512 * 4].into(),
            mode: WallpaperMode::Stretch,
        };
        assert!(!should_use_striped_upload(&small));

        let large = WallpaperImageData {
            width: 2048,
            height: 1024,
            rgba: vec![0u8; 2048 * 1024 * 4].into(),
            mode: WallpaperMode::Stretch,
        };
        assert!(should_use_striped_upload(&large));

        let truncated = WallpaperImageData {
            width: 2048,
            height: 1024,
            rgba: vec![0u8; 16].into(),
            mode: WallpaperMode::Stretch,
        };
        assert!(!should_use_striped_upload(&truncated));
    }
}
