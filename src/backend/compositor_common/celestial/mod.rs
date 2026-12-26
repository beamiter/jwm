//! Live wallpaper scenes for the X11 and native Wayland GL compositors.
//! Keep scene clocks and interaction state per compositor. The host supplies
//! output power, visibility, a current GL context and its repair rectangle.
mod astronomy_wallpaper;
mod controls;
mod procedural_wallpaper_cache;
mod sky_kinetics;
mod sky_labels;
mod sky_motion;
mod solar_system_wallpaper;

use super::{
    gl_material,
    wallpaper::{WallpaperImageData, WallpaperMode},
    wallpaper_decode as wallpaper,
};
use std::time::{Duration, Instant};

pub(crate) use controls::delegate_celestial_controls;
#[cfg(feature = "x11-backends")]
pub(crate) use procedural_wallpaper_cache::uses_ten_bit;

type Rect = (i32, i32, u32, u32);

#[derive(Default)]
pub(crate) struct CelestialWallpapers {
    astronomy_wallpaper: astronomy_wallpaper::AstronomyWallpaper,
    solar_system_wallpaper: solar_system_wallpaper::SolarSystemWallpaper,
    screen_w: u32,
    screen_h: u32,
    monitor_rects: Vec<Rect>,
    needs_render: bool,
    configured: bool,
}

impl CelestialWallpapers {
    pub(crate) fn configured(&self) -> bool {
        self.configured
    }

    pub(crate) fn enabled(behavior: &crate::config::BehaviorConfig) -> bool {
        matches!(
            behavior.wallpaper_effect.as_str(),
            "astronomy" | "solar-system"
        )
    }

    pub(crate) fn matches_layout(
        &self,
        screen: (u32, u32),
        monitors: impl Iterator<Item = Rect>,
    ) -> bool {
        screen == (self.screen_w, self.screen_h)
            && monitors.take(129).eq(self.monitor_rects.iter().copied())
    }

    /// Both scenes may be present on different outputs. Prepare both even
    /// when the first has already requested a repaint.
    pub(crate) fn prepare(
        &mut self,
        behavior: &crate::config::BehaviorConfig,
        screen: (u32, u32),
        monitors: &[Rect],
        occluders: &[Rect],
        mut power: impl FnMut() -> Option<bool>,
    ) -> bool {
        let configured = Self::enabled(behavior);
        if !configured && !self.configured {
            self.needs_render = false;
            return false;
        }
        self.configured = configured;
        (self.screen_w, self.screen_h) = screen;
        self.monitor_rects.clear();
        self.monitor_rects
            .extend(monitors.iter().take(129).copied());
        let astronomy = self.prepare_astronomy_wallpaper(behavior, &mut power, occluders);
        let solar = self.prepare_solar_system_wallpaper(behavior, &mut power, occluders);
        std::mem::take(&mut self.needs_render) || astronomy || solar
    }

    pub(crate) fn deadline(&self, now: Instant) -> Option<Duration> {
        if self.needs_render {
            return Some(Duration::ZERO);
        }
        [
            self.astronomy_wallpaper.deadline(now),
            self.solar_system_wallpaper.deadline(now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn due(&self) -> bool {
        self.needs_render || self.astronomy_wallpaper.due() || self.solar_system_wallpaper.due()
    }

    pub(crate) fn bar_metric_source(&self) -> ((u64, u64), bool) {
        let (sky, sky_live) = self.astronomy_wallpaper.bar_metric_source();
        let (solar, solar_live) = self.solar_system_wallpaper.bar_metric_source();
        ((sky, solar), sky_live || solar_live)
    }

    pub(crate) fn can_sample_wallpaper(&self) -> bool {
        !self.astronomy_wallpaper.has_hidden_clips()
            && !self.solar_system_wallpaper.has_hidden_clips()
    }

    /// Draw after the static wallpaper, before sampling or client composition.
    /// The repair rectangle is in bottom-left GL framebuffer coordinates.
    pub(crate) fn draw(
        &mut self,
        gl: &glow::Context,
        quad: glow::VertexArray,
        ten_bit: bool,
        repair: Option<(i32, i32, i32, i32)>,
    ) {
        self.draw_astronomy_wallpaper(gl, quad, ten_bit, repair);
        self.draw_solar_system_wallpaper(gl, quad, ten_bit, repair);
    }

    /// # Safety
    /// The context that created these GL objects must be current.
    pub(crate) unsafe fn cleanup(&mut self, gl: &glow::Context) {
        unsafe {
            self.astronomy_wallpaper.cleanup(gl);
            self.solar_system_wallpaper.cleanup(gl);
        }
    }
}
