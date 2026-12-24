//! Selector-only scene retention. Requests arrive outside the renderer, so
//! both allocation and retirement wait for a current EGL context.
use super::{GL_RGBA16F, WaylandCompositor, create_fbo_texture_fmt, ffi};

#[derive(Default)]
pub(super) struct ScreenshotFreeze {
    requested: bool,
    pending: bool,
    scene: Option<FrozenScene>,
}

struct FrozenScene {
    fbo: u32,
    texture: u32,
    format: u32,
}

impl ScreenshotFreeze {
    pub(super) fn active(&self) -> bool {
        self.requested
    }

    pub(super) fn release(&mut self, gl: &ffi::Gles2) {
        if let Some(scene) = self.scene.take() {
            unsafe {
                gl.DeleteFramebuffers(1, &scene.fbo);
                gl.DeleteTextures(1, &scene.texture);
            }
        }
        self.pending = false;
        self.requested = false;
    }
}

impl WaylandCompositor {
    pub(crate) fn set_screenshot_freeze(&mut self, active: bool) {
        let active = active
            && self.monitor_shades.is_empty()
            && !self.system_ui.as_deref().is_some_and(|ui| ui.locked);
        if active == self.screenshot_freeze.requested {
            return;
        }
        self.screenshot_freeze.requested = active;
        // Starting another selection before the next repaint must capture a
        // fresh scene even if the previous selection still owns its storage.
        self.screenshot_freeze.pending = active;
        self.needs_render = true;
        self.force_full_damage_next = true;
        self.invalidate_glass_backdrop();
    }

    pub(super) fn apply_screenshot_freeze(&mut self, gl: &ffi::Gles2, linear: bool) {
        if !self.screenshot_freeze.requested {
            self.screenshot_freeze.release(gl);
            return;
        }
        let (target, format) = if linear {
            (self.linear_fbo, GL_RGBA16F)
        } else {
            (self.output_fbo, self.output_internal_format)
        };
        let (width, height) = (self.screen_w, self.screen_h);
        // Never interpret a linear snapshot as encoded pixels on a route
        // change. A committed resize has already retired the old target.
        if self
            .screenshot_freeze
            .scene
            .as_ref()
            .is_some_and(|s| s.format != format)
        {
            self.screenshot_freeze.release(gl);
            self.screenshot_freeze.requested = true;
            self.screenshot_freeze.pending = true;
        }
        if self.screenshot_freeze.scene.is_none() {
            let pair = unsafe { create_fbo_texture_fmt(gl, width, height, format) };
            let (fbo, texture) = match pair {
                Ok(pair) => pair,
                Err(status) => {
                    log::warn!(
                        "[wayland] screenshot freeze unavailable (0x{status:x}), keeping selection live"
                    );
                    self.screenshot_freeze.release(gl);
                    unsafe { gl.BindFramebuffer(ffi::FRAMEBUFFER, target) };
                    return;
                }
            };
            self.screenshot_freeze.scene = Some(FrozenScene {
                fbo,
                texture,
                format,
            });
        }
        let Some(scene) = self.screenshot_freeze.scene.as_ref() else {
            return;
        };
        // Frozen frames force full damage. Never copy a partially retained
        // scene or allow stale scissor state to leave a hole in the snapshot.
        unsafe { gl.Disable(ffi::SCISSOR_TEST) };
        if self.screenshot_freeze.pending {
            self.blit_fbo(gl, target, scene.fbo, width, height);
            self.screenshot_freeze.pending = false;
        } else {
            self.blit_fbo(gl, scene.fbo, target, width, height);
        }
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, target);
            let error = gl.GetError();
            if error != ffi::NO_ERROR {
                log::warn!(
                    "[wayland] screenshot freeze copy failed (0x{error:x}), keeping selection live"
                );
                self.screenshot_freeze.release(gl);
            }
        }
    }
}
