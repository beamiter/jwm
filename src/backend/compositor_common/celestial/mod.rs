//! Live wallpaper scenes for the X11 and native Wayland GL compositors.
//! Keep scene clocks and interaction state per compositor. The host supplies
//! output power, visibility, a current GL context and its repair rectangle.
mod astronomy_materials;
mod astronomy_navigation;
mod astronomy_programs;
mod astronomy_wallpaper;
mod camera_motion;
mod controls;
mod planet_map;
mod procedural_wallpaper_cache;
mod sky_kinetics;
mod sky_labels;
mod sky_motion;
mod solar_system_wallpaper;
mod striped_upload;
mod tour;
mod tour_titles;
mod tour_transition;

use super::{
    gl_material, gl_shader_cache,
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
    tour: Option<Box<tour::Tour>>,
    transition: tour_transition::Transition,
    title: tour_titles::Title,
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
        monitors: impl Iterator<Item = Rect> + Clone,
        occluders: &[Rect],
        mut power: impl FnMut() -> Option<bool>,
    ) -> bool {
        let configured = Self::enabled(behavior);
        if !configured && !self.configured {
            self.needs_render = false;
            return false;
        }
        if self
            .tour
            .as_ref()
            .is_some_and(|t| !t.matches(behavior) || !self.matches_layout(screen, monitors.clone()))
        {
            self.end_tour();
        }
        self.configured = configured;
        (self.screen_w, self.screen_h) = screen;
        self.monitor_rects.clear();
        self.monitor_rects.extend(monitors.take(129));
        let tour = self.tour.take();
        let behavior = tour.as_ref().map_or(behavior, |t| &t.view);
        let astronomy = self.prepare_astronomy_wallpaper(
            behavior,
            &mut power,
            occluders,
            tour.as_ref().map(|t| t.connector.as_str()),
        );
        let solar = self.prepare_solar_system_wallpaper(behavior, &mut power, occluders);
        self.tour = tour;
        self.prepare_transition();
        if self.tour.is_none()
            || !(self.astronomy_wallpaper.tour_visible()
                || self.solar_system_wallpaper.tour_visible())
        {
            self.title.suspend();
        }
        std::mem::take(&mut self.needs_render)
            || astronomy
            || solar
            || self.transition.due()
            || self.title.due()
    }

    pub(crate) fn deadline(&self, now: Instant) -> Option<Duration> {
        if self.needs_render {
            return Some(Duration::ZERO);
        }
        [
            self.astronomy_wallpaper.deadline(now),
            self.solar_system_wallpaper.deadline(now),
            self.transition.deadline(now),
            self.title.deadline(now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn due(&self) -> bool {
        self.needs_render
            || self.transition.due()
            || self.title.due()
            || self.astronomy_wallpaper.due()
            || self.solar_system_wallpaper.due()
    }

    pub(crate) fn bar_metric_source(&self) -> ((u64, u64), bool) {
        let (sky, sky_live) = self.astronomy_wallpaper.bar_metric_source();
        let (solar, solar_live) = self.solar_system_wallpaper.bar_metric_source();
        ((sky, solar), sky_live || solar_live)
    }

    /// The bar samples a whole-output wallpaper image. Reuse the exact
    /// output geometry prepared for this frame, including the overflow
    /// sentinel, and only run the coverage sweep when a sample is due.
    #[cfg(feature = "x11-backends")]
    pub(crate) fn outputs_fully_occluded(&self, occluders: &[Rect]) -> bool {
        self.configured
            && super::animated_wallpaper::astronomy_fully_covered(
                (self.screen_w, self.screen_h),
                &self.monitor_rects,
                true,
                occluders,
            )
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
        let precision = if ten_bit {
            procedural_wallpaper_cache::CachePrecision::Rgb10A2
        } else {
            procedural_wallpaper_cache::CachePrecision::Rgba8
        };
        self.draw_astronomy_wallpaper(gl, quad, precision, false, repair);
        self.draw_solar_system_wallpaper(gl, quad, precision, false, repair);
        self.draw_transition(gl, quad, repair);
        self.draw_title(gl, quad, repair);
    }

    /// Scene-linear FP16 HDR pass for Wayland's common-linear workspace when
    /// the desktop is uncovered, preserving >1.0 solar/star/city-light headroom.
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) fn draw_linear(
        &mut self,
        gl: &glow::Context,
        quad: glow::VertexArray,
        repair: Option<(i32, i32, i32, i32)>,
    ) {
        let precision = procedural_wallpaper_cache::CachePrecision::Rgba16f;
        self.draw_astronomy_wallpaper(gl, quad, precision, true, repair);
        self.draw_solar_system_wallpaper(gl, quad, precision, true, repair);
        self.draw_transition(gl, quad, repair);
        self.draw_title(gl, quad, repair);
    }

    pub(crate) fn status_snapshot(&self) -> crate::backend::api::CelestialStatusSnapshot {
        let stats = gl_shader_cache::stats();
        let astronomy_prec = self.astronomy_wallpaper.cache.precision();
        let solar_prec = self.solar_system_wallpaper.cache.precision();
        let precision = if solar_prec == procedural_wallpaper_cache::CachePrecision::Rgba16f
            || astronomy_prec == procedural_wallpaper_cache::CachePrecision::Rgba16f
        {
            procedural_wallpaper_cache::CachePrecision::Rgba16f
        } else if solar_prec == procedural_wallpaper_cache::CachePrecision::Rgb10A2
            || astronomy_prec == procedural_wallpaper_cache::CachePrecision::Rgb10A2
        {
            procedural_wallpaper_cache::CachePrecision::Rgb10A2
        } else {
            procedural_wallpaper_cache::CachePrecision::Rgba8
        };
        let mut canvases = self.astronomy_wallpaper.status_canvases();
        canvases.extend(self.solar_system_wallpaper.status_canvases());
        crate::backend::api::CelestialStatusSnapshot {
            configured: self.configured,
            touring: self.touring(),
            cache_precision: precision.as_str().to_owned(),
            shader_cache_hits: stats.hits,
            shader_cache_misses: stats.misses,
            shader_cache_writes: stats.writes,
            solar_ephemeris_unix: self.solar_system_wallpaper.ephemeris_unix(),
            solar_moons_enabled: self.solar_system_wallpaper.is_active(),
            canvases,
        }
    }

    /// # Safety
    /// The context that created these GL objects must be current.
    pub(crate) unsafe fn cleanup(&mut self, gl: &glow::Context) {
        unsafe {
            self.transition.cleanup(gl);
            self.title.cleanup(gl);
            self.astronomy_wallpaper.cleanup(gl);
            self.solar_system_wallpaper.cleanup(gl);
        }
    }
}
