//! Fixed-cost solar system; optional bundled surface/cloud/sky maps load off-thread.
#[path = "solar_flight.rs"]
mod solar_flight;
use super::camera_motion::{LensMotion, ZoomMotion};
use super::planet_map::PlanetMap;
use super::*;
use crate::backend::compositor_common::{
    animated_wallpaper::{
        AstronomyDraw, CelestialArcball, CelestialBody, CelestialRotation, POWER_QUERY_INTERVAL,
        WallpaperClock,
    },
    celestial_layout::{
        CelestialCanvas, CelestialOutput, resolve_celestial_canvases, update_clip_visibility,
    },
    panorama::{PanoramaDrag, PanoramaView},
    solar_ephemeris::{MOON_COUNT, SolarDateClock, SolarEphemeris, illustrative_moon_centers},
    solar_system::{
        BODY_RADII, SolarCamera, SolarProjection, SolarSpinClock, body_center, scene_phases,
        scene_spin_phases,
    },
};
use glow::HasContext;
use solar_flight::Flight;
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime};
const VERTEX: &str = "#version 330 core\nvoid main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.0-1.0,0.0,1.0);}";
const INTERACTION_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const PLANET_MAPS: [(&str, CelestialBody); 8] = [
    ("mercury", CelestialBody::Mercury),
    ("venus", CelestialBody::Venus),
    ("mars", CelestialBody::Mars),
    ("jupiter", CelestialBody::Jupiter),
    ("saturn", CelestialBody::Saturn),
    ("uranus", CelestialBody::Uranus),
    ("neptune", CelestialBody::Neptune),
    ("moon", CelestialBody::Moon),
];
// Earth, clouds and sky occupy units 0..3, followed by surface maps and MOLA.
const FIRST_SURFACE_UNIT: u32 = 3;
const MARS_HEIGHT_UNIT: u32 = FIRST_SURFACE_UNIT + PLANET_MAPS.len() as u32;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SolarNavigation {
    camera: SolarCamera,
    orbit: Option<CelestialRotation>,
    panorama: PanoramaView,
    focus: Option<u8>,
}

impl SolarNavigation {
    fn orbit(&self) -> CelestialRotation {
        self.orbit
            .unwrap_or_else(|| CelestialRotation::from_matrix(&self.camera.orbit_matrix()))
    }

    fn projection(&self, viewport: [u32; 2], phases: [f32; 8]) -> SolarProjection {
        self.projection_with_geometry(viewport, phases, None)
    }

    fn projection_with_geometry(
        &self,
        viewport: [u32; 2],
        phases: [f32; 8],
        geometry: Option<&SolarEphemeris>,
    ) -> SolarProjection {
        let centers = geometry.map(|g| g.centers);
        let target = self
            .focus
            .and_then(|body| {
                centers
                    .as_ref()
                    .and_then(|c| c.get(usize::from(body)).copied())
                    .or_else(|| body_center(body, &phases))
            })
            .unwrap_or([0.0; 3]);
        let default_lens = (PanoramaView::default().fov_degrees().to_radians() * 0.5).tan();
        let lens = (self.panorama.fov_degrees().to_radians() * 0.5).tan();
        let mut projection = self.camera.projection(
            target,
            self.orbit
                .map_or_else(|| self.camera.orbit_matrix(), CelestialRotation::matrix),
            self.panorama.matrix(),
            viewport,
            phases,
            default_lens / lens,
        );
        projection.centers = centers;
        projection.body_axes = geometry.map(|g| g.axes);
        projection.focus = self.focus;
        if self.focus.is_none() {
            // At the home distance the outer orbit plus Neptune subtends
            // ~29 degrees. Leave room at both edges on narrower displays.
            // Apply this before the user's lens multiplier so zoom stays
            // continuous and picking uses the same fitted projection.
            let aspect = viewport[0] as f32 / viewport[1].max(1) as f32;
            projection.focal = (0.84 * aspect.max(1.)).min(1.5) * (default_lens / lens);
        }
        projection
    }
}

#[derive(Clone, Copy, Debug)]
struct SolarPresented {
    navigation: SolarNavigation,
    projection: SolarProjection,
}

impl SolarPresented {
    /// PanoramaView measures its lens against height, Solar against the
    /// shorter side. The product of focal length and tangent is invariant
    /// across a burst of unpresented wheel events on the same canvas.
    fn panorama_size(&self) -> [f64; 2] {
        let viewport = self.projection.viewport.map(f64::from);
        let tangent = (f64::from(self.navigation.panorama.fov_degrees()).to_radians() * 0.5).tan();
        let pixels = viewport[0].min(viewport[1]) * f64::from(self.projection.focal);
        [viewport[0], 2.0 * tangent * pixels]
    }
}

#[derive(Clone, Copy, Debug)]
enum SolarGesture {
    Panorama(PanoramaDrag),
    Orbit {
        ball: CelestialArcball,
        center: [f64; 2],
        radius: f64,
        frame: CelestialRotation,
    },
}

#[derive(Clone, Copy, Debug)]
struct SolarDrag {
    gesture: SolarGesture,
    presented: SolarPresented,
    candidate: Option<u8>,
    origin: [f64; 2],
    moved: bool,
}

struct SolarProgram {
    program: glow::Program,
    resolution: Option<glow::UniformLocation>,
    canvas_origin: Option<glow::UniformLocation>,
    ephemeris_enabled: Option<glow::UniformLocation>,
    body_centers: Option<glow::UniformLocation>,
    body_axes: Option<glow::UniformLocation>,
    ellipse_centers: Option<glow::UniformLocation>,
    ellipse_u: Option<glow::UniformLocation>,
    ellipse_v: Option<glow::UniformLocation>,
    scientific: Option<glow::UniformLocation>,
    sky_scientific: Option<glow::UniformLocation>,
    output_linear: Option<glow::UniformLocation>,
    moons_enabled: Option<glow::UniformLocation>,
    moon_centers: Option<glow::UniformLocation>,
    focus_enabled: Option<glow::UniformLocation>,
    focused_body: Option<glow::UniformLocation>,
    flight_overview: Option<glow::UniformLocation>,
    eye: Option<glow::UniformLocation>,
    basis: Option<glow::UniformLocation>,
    basis_enabled: Option<glow::UniformLocation>,
    focal: Option<glow::UniformLocation>,
    phases: Option<glow::UniformLocation>,
    surface: Option<glow::UniformLocation>,
    spins: Option<glow::UniformLocation>,
    earth_map: Option<glow::UniformLocation>,
    earth_enabled: Option<glow::UniformLocation>,
    cloud_map: Option<glow::UniformLocation>,
    cloud_enabled: Option<glow::UniformLocation>,
    sky_map: Option<glow::UniformLocation>,
    sky_enabled: Option<glow::UniformLocation>,
    mars_height_map: Option<glow::UniformLocation>,
    mars_height_enabled: Option<glow::UniformLocation>,
    planet_maps: [Option<glow::UniformLocation>; PLANET_MAPS.len()],
    planet_enabled: [Option<glow::UniformLocation>; PLANET_MAPS.len()],
}

/// Only these settings can change the solar part of a resolved canvas plan.
/// Connector moves invalidate the key separately. Legacy body assignments
/// choose only between Earth and Moon, never a solar canvas.
struct SolarLayoutKey {
    effect: String,
    layout: String,
    scene: String,
    assignments: BTreeMap<String, crate::config::AstronomyOutputConfig>,
}

impl SolarLayoutKey {
    fn new(b: &crate::config::BehaviorConfig) -> Self {
        Self {
            effect: b.wallpaper_effect.clone(),
            layout: b.wallpaper_astronomy_layout.clone(),
            scene: b.wallpaper_astronomy_scene.clone(),
            assignments: b.wallpaper_astronomy_outputs.clone(),
        }
    }

    fn matches(&self, b: &crate::config::BehaviorConfig) -> bool {
        self.effect == b.wallpaper_effect
            && self.layout == b.wallpaper_astronomy_layout
            && self.scene == b.wallpaper_astronomy_scene
            && self.assignments == b.wallpaper_astronomy_outputs
    }
}

#[derive(Clone, PartialEq)]
struct SolarCanvasCacheKey {
    clip: (i32, i32, i32, i32),
    origin: [f32; 2],
    size: [f32; 2],
    eye: [f32; 3],
    basis: [f32; 9],
    focal: f32,
    focus: Option<u8>,
    flight_overview: f32,
    phases: [f32; 8],
    surface: f32,
    spins: [f32; 8],
    ephemeris: Option<SolarEphemeris>,
    scientific: bool,
    output_linear: bool,
}

#[derive(Default)]
pub(super) struct SolarSystemWallpaper {
    pub(super) cache: procedural_wallpaper_cache::ProceduralFrameCache,
    cached_canvases: Vec<Option<SolarCanvasCacheKey>>,
    cache_refresh: bool,
    enabled: bool,
    powered: bool,
    failed: bool,
    rendered: bool,
    program: Option<SolarProgram>,
    views: BTreeMap<String, SolarView>,
    canvases: Vec<CelestialCanvas>,
    visible_clips: Vec<bool>,
    presentations: Vec<SolarCanvasPresentation>,
    output_identities: Vec<CelestialOutput>,
    layout_screen: (u32, u32),
    layout_key: Option<SolarLayoutKey>,
    active_drag: Option<(String, AstronomyDraw)>,
    date_clock: SolarDateClock,
    ephemeris: Option<SolarEphemeris>,
    scientific: bool,
    orbit_mode: String,
    clock: WallpaperClock,
    last_power_query: Option<Instant>,
    epoch: Option<Instant>,
    sample_seconds: f64,
    spin_clock: SolarSpinClock,
    sample_spin_seconds: f64,
    earth_pending: Option<wallpaper::DeferredWallpaperLoad>,
    earth_staged: Option<striped_upload::StagedTextureUpload>,
    retired_earth_staged: Vec<striped_upload::StagedTextureUpload>,
    earth_texture: Option<glow::Texture>,
    earth_detail_requested: bool,
    cloud_pending: Option<wallpaper::DeferredWallpaperLoad>,
    cloud_texture: Option<glow::Texture>,
    sky_pending: Option<wallpaper::DeferredWallpaperLoad>,
    sky_texture: Option<glow::Texture>,
    sky_path: Option<String>,
    using_shared_sky: bool,
    planet_requested: [bool; PLANET_MAPS.len()],
    planets: [PlanetMap; PLANET_MAPS.len()],
    texture_max_edge: u32,
    frame_changed: bool,
}
#[derive(Default)]
struct SolarView {
    flight: Option<Flight>,
    dolly: Option<ZoomMotion>,
    lens: Option<LensMotion>,
    navigation: SolarNavigation,
    frame_navigation: SolarNavigation,
    overview: Option<SolarNavigation>,
    presented: Option<SolarPresented>,
    drag: Option<SolarDrag>,
    interaction_pending: bool,
    interaction_after: Option<Instant>,
    camera_dirty: bool,
}

#[derive(Clone)]
struct SolarCanvasPresentation {
    group_key: String,
    draw: AstronomyDraw,
    presented: SolarPresented,
}

impl SolarView {
    fn interaction_ready(&self) -> bool {
        self.interaction_pending && self.drag.is_none_or(|drag| drag.moved)
    }

    fn request_interaction(&mut self) {
        self.interaction_pending = true;
    }

    fn advance_interaction(&mut self, now: Instant) -> bool {
        if !self.interaction_ready()
            || self
                .interaction_after
                .is_some_and(|deadline| now < deadline)
        {
            return false;
        }
        self.frame_navigation = self.navigation;
        if self
            .flight
            .as_mut()
            .is_some_and(|flight| flight.advance(now))
        {
            self.flight = None;
        }
        // Interpolate the displayed pose only. Wheel packets accumulate
        // against navigation, even when several arrive in a single frame.
        if let Some(dolly) = self.dolly {
            if dolly.finished(now) {
                self.dolly = None;
            } else {
                self.frame_navigation.camera.distance = dolly.sample(now).0.exp() as f32;
            }
        }
        if let Some(lens) = self.lens {
            if lens.finished(now) {
                self.lens = None;
            } else {
                self.frame_navigation.panorama = lens.sample(now);
            }
        }
        self.interaction_pending =
            self.flight.is_some() || self.dolly.is_some() || self.lens.is_some();
        self.interaction_after = Some(now + INTERACTION_INTERVAL);
        true
    }

    fn finish_zoom(&mut self) {
        self.dolly = None;
        self.lens = None;
    }

    fn reverse_flight(&mut self) {
        if let Some(flight) = &mut self.flight {
            flight.reverse(Instant::now());
            (self.navigation, self.overview) = flight.destination();
            self.request_interaction();
        }
    }

    fn begin_drag(&mut self, point: [f64; 2]) -> bool {
        if self.flight.is_some() {
            return false;
        }
        let Some(presented) = self.presented else {
            return false;
        };
        if self.drag.is_some() || presented.projection.ray_at(point[0], point[1]).is_none() {
            return false;
        }
        let candidate = presented.projection.pick(point[0], point[1]);
        let viewport = presented.projection.viewport.map(f64::from);
        let gesture = if candidate.is_some() {
            let target = presented.navigation.focus;
            let center_world = target
                .and_then(|body| presented.projection.center(body))
                .unwrap_or([0.0; 3]);
            let center = presented
                .projection
                .project(center_world)
                .unwrap_or([viewport[0] * 0.5 - 0.5, viewport[1] * 0.5 - 0.5]);
            let radius = target
                .map_or(viewport[0].min(viewport[1]) * 0.42, |body| {
                    f64::from(
                        BODY_RADII[usize::from(body)] * presented.projection.focal
                            / presented.navigation.camera.distance,
                    ) * viewport[0].min(viewport[1])
                })
                .max(8.0);
            let Some(ball) = CelestialArcball::new(
                [
                    (point[0] - center[0]) / radius,
                    (center[1] - point[1]) / radius,
                ],
                CelestialRotation::default(),
            ) else {
                return false;
            };
            let mut outward = presented.projection.basis;
            for component in &mut outward[6..9] {
                *component = -*component;
            }
            SolarGesture::Orbit {
                ball,
                center,
                radius,
                frame: CelestialRotation::from_matrix(&outward),
            }
        } else {
            let Some(drag) = presented
                .navigation
                .panorama
                .begin_drag([point[0], -point[1]], presented.panorama_size())
            else {
                return false;
            };
            SolarGesture::Panorama(drag)
        };
        // No navigation is changed until a captured MotionNotify arrives. A
        // refused native grab can therefore discard this gesture atomically.
        self.drag = Some(SolarDrag {
            gesture,
            presented,
            candidate,
            origin: point,
            moved: false,
        });
        true
    }

    fn drag_motion(&mut self, point: [f64; 2]) -> bool {
        let Some(mut drag) = self.drag else {
            return false;
        };
        if !drag.moved && point == drag.origin {
            return true;
        }
        let mut navigation = drag.presented.navigation;
        match drag.gesture {
            SolarGesture::Panorama(panorama) => {
                let Some(rotation) = panorama.orientation_at([point[0], -point[1]]) else {
                    return false;
                };
                navigation.panorama.set_orientation(rotation);
            }
            SolarGesture::Orbit {
                ball,
                center,
                radius,
                frame,
            } => {
                let Some(rotation) = ball.orientation_at([
                    (point[0] - center[0]) / radius,
                    (center[1] - point[1]) / radius,
                ]) else {
                    return false;
                };
                navigation.orbit = Some(
                    frame
                        .compose(rotation)
                        .compose(frame.inverse())
                        .compose(navigation.orbit()),
                );
            }
        }
        if drag.presented.navigation.focus.is_none() {
            // A new gesture deliberately takes over the overview actually
            // displayed, even if an earlier click was waiting to enter a body.
            self.overview = None;
        } else if self.navigation.focus.is_none() {
            // A queued leave already took the return slot. Valid motion
            // resumes the close-up captured at press time, even if a newer
            // frame has appeared since, so retain the displaced overview.
            self.overview = Some(self.navigation);
        }
        self.finish_zoom();
        if navigation != self.navigation {
            self.navigation = navigation;
            self.request_interaction();
        }
        drag.moved = true;
        self.drag = Some(drag);
        true
    }

    fn focus_body(&mut self, body: u8, phases: &[f32; 8]) -> bool {
        if usize::from(body) >= BODY_RADII.len() {
            return false;
        }
        let mut navigation = self.navigation;
        let focused =
            if let Some(centers) = self.presented.and_then(|shown| shown.projection.centers) {
                navigation.camera.focus_at(body, centers[usize::from(body)])
            } else {
                navigation.camera.focus(body, phases)
            };
        if !focused {
            return false;
        }
        if self.overview.is_none() {
            // Fly back to the exact lens seen on the press, including a
            // partially completed zoom. No residual wheel tick after return.
            self.overview = Some(if self.lens.is_some() {
                self.presented
                    .map_or(self.navigation, |shown| shown.navigation)
            } else {
                self.navigation
            });
        }
        self.finish_zoom();
        navigation.focus = Some(body);
        navigation.orbit = None;
        navigation.panorama = PanoramaView::default();
        self.navigation = navigation;
        self.request_interaction();
        true
    }

    fn end_drag(&mut self, activate_click: bool) {
        if let Some(drag) = self.drag.take()
            && activate_click
            && let Some(body) = drag.candidate
            && self.navigation.focus != Some(body)
        {
            self.focus_body(body, &drag.presented.projection.phases);
        }
    }

    fn abort_drag(&mut self) {
        self.drag = None;
    }

    fn leave_closeup(&mut self) -> bool {
        if let Some(overview) = self.overview.take() {
            self.finish_zoom();
            self.drag = None;
            self.navigation = overview;
            self.request_interaction();
            true
        } else {
            false
        }
    }

    // In a tour the wheel can enter a pointed body and back out through
    // its initial portrait distance, preserving the exact overview camera.
    fn wheel_focus(&mut self, point: [f64; 2], steps: f64) -> bool {
        let Some(shown) = self.presented else {
            return false;
        };
        if !steps.is_finite() || self.drag.is_some() {
            return false;
        }
        // A second tick may beat presentation even with motion disabled.
        // Never feed that tick to ordinary zoom on the previous projection.
        if self.navigation.focus != shown.navigation.focus {
            return true;
        }
        let Some(body) = shown.projection.pick(point[0], point[1]) else {
            return false;
        };
        match shown.navigation.focus {
            None if steps > 0. => self.focus_body(body, &shown.projection.phases),
            Some(focus)
                if steps < 0.
                    && focus == body
                    && self.navigation.camera.at_portrait_distance(body) =>
            {
                self.leave_closeup()
            }
            _ => false,
        }
    }

    fn zoom(&mut self, point: [f64; 2], steps: f64) -> bool {
        self.zoom_gesture(point, steps, None)
    }

    fn zoom_gesture(&mut self, point: [f64; 2], steps: f64, motion: Option<Instant>) -> bool {
        if !steps.is_finite()
            || self.drag.is_some()
            || self
                .presented
                .is_none_or(|presented| presented.projection.ray_at(point[0], point[1]).is_none())
        {
            return false;
        }
        if steps == 0.0 {
            return true;
        }
        let shown = self.presented.unwrap();
        let mut navigation = self.navigation;
        let mut overview = self.overview;
        if navigation.focus != shown.navigation.focus {
            // A new wheel gesture takes over the view actually displayed,
            // including while another focus transition was admitted but has
            // not reached the screen. Same-focus bursts still accumulate on
            // the pending navigation instead of repeatedly starting over.
            if shown.navigation.focus.is_none() {
                overview = None;
            } else if navigation.focus.is_none() {
                // A queued leave already took the old overview out of its
                // slot. Keep that return destination when retaining the
                // displayed close-up, so a later leave still returns there.
                overview = Some(navigation);
            }
            navigation = shown.navigation;
        }
        let hit = shown.projection.pick(point[0], point[1]);
        let changed = if let Some(body) = navigation.focus.filter(|body| Some(*body) == hit) {
            let changed = navigation.camera.zoom_body(body, steps);
            if changed && let Some(now) = motion {
                self.dolly = Some(ZoomMotion::retarget(
                    self.dolly,
                    shown.navigation.camera.distance,
                    navigation.camera.distance,
                    now,
                ));
            }
            changed
        } else {
            // Preserve the ray through this pixel, including on portrait
            // and mirrored outputs. Match SolarProjection::ray_at's pixel
            // centre and +Y up before recentering on the virtual lens.
            let size = shown.panorama_size();
            let y = (f64::from(shown.projection.viewport[1]) + size[1]) * 0.5 - point[1] - 0.5;
            let pixel = [point[0] + 0.5, y];
            let changed = navigation.panorama.zoom_at(steps, pixel, size);
            if changed && let Some(now) = motion {
                let anchor = std::array::from_fn(|i| (2. * pixel[i] - size[i]) / size[1]);
                self.lens = Some(LensMotion::new(
                    self.lens,
                    shown.navigation.panorama,
                    navigation.panorama,
                    anchor,
                    now,
                ));
            }
            changed
        };
        if changed {
            if motion.is_none() {
                self.finish_zoom();
            }
            // Invalid, zero or saturated input must not cancel a pending
            // transition merely because target resolution needed a rebase.
            self.navigation = navigation;
            self.overview = overview;
            self.request_interaction();
        }
        true
    }

    fn suspend_interaction(&mut self) {
        self.finish_zoom();
        self.flight = None;
        self.drag = None;
        self.frame_navigation = self.navigation;
        self.interaction_pending = false;
        self.interaction_after = None;
    }

    fn interaction_deadline(&self, now: Instant) -> Option<Duration> {
        self.interaction_ready().then(|| {
            self.interaction_after.map_or(Duration::ZERO, |deadline| {
                deadline.saturating_duration_since(now)
            })
        })
    }
}

impl SolarSystemWallpaper {
    fn resolve_canvases(
        screen: (u32, u32),
        outputs: &[CelestialOutput],
        behavior: &crate::config::BehaviorConfig,
    ) -> Vec<CelestialCanvas> {
        let mut canvases = match behavior.wallpaper_effect.as_str() {
            "solar-system" | "astronomy" => resolve_celestial_canvases(screen, outputs, behavior),
            _ => Vec::new(),
        };
        canvases.retain(|canvas| canvas.scene == "solar-system");
        canvases
    }

    fn update_layout(
        &mut self,
        screen: (u32, u32),
        behavior: &crate::config::BehaviorConfig,
    ) -> bool {
        if self.layout_screen == screen
            && self
                .layout_key
                .as_ref()
                .is_some_and(|key| key.matches(behavior))
        {
            return false;
        }
        let canvases = Self::resolve_canvases(screen, &self.output_identities, behavior);
        self.layout_key = Some(SolarLayoutKey::new(behavior));
        if self.layout_screen == screen && self.canvases == canvases {
            return false;
        }
        self.suspend_interaction();
        self.presentations.clear();
        self.views
            .retain(|key, _| canvases.iter().any(|canvas| &canvas.group_key == key));
        for canvas in &canvases {
            self.views.entry(canvas.group_key.clone()).or_default();
        }
        self.canvases = canvases;
        self.layout_screen = screen;
        true
    }

    fn canvas_visible(&self, index: usize) -> bool {
        self.visible_clips.get(index).copied().unwrap_or(true)
    }

    fn fully_occluded(&self) -> bool {
        self.canvases.is_empty()
            || (0..self.canvases.len()).all(|index| !self.canvas_visible(index))
    }

    pub(super) fn has_hidden_clips(&self) -> bool {
        self.enabled
            && !self.failed
            && (0..self.canvases.len()).any(|index| !self.canvas_visible(index))
    }

    fn update_visibility(&mut self, occluders: &[(i32, i32, u32, u32)]) -> bool {
        let changed = update_clip_visibility(
            &mut self.visible_clips,
            self.layout_screen,
            self.canvases.iter().map(|entry| entry.canvas.clip),
            occluders,
        );
        // A captured scene may disappear while another independent scene is
        // still exposed. Drop only hidden groups' pending input deadlines.
        for (key, view) in &mut self.views {
            if !self
                .canvases
                .iter()
                .zip(&self.visible_clips)
                .any(|(canvas, visible)| *visible && &canvas.group_key == key)
            {
                view.suspend_interaction();
            }
        }
        if self.active_drag.as_ref().is_some_and(|(key, _)| {
            !self
                .canvases
                .iter()
                .zip(&self.visible_clips)
                .any(|(canvas, visible)| *visible && &canvas.group_key == key)
        }) {
            self.active_drag = None;
        }
        if changed {
            self.presentations.clear();
        }
        changed
    }

    fn update_frame_clock(&mut self, now: Instant) -> bool {
        let occluded = self.fully_occluded();
        self.clock.set_paused(!self.powered || occluded);
        if !self.powered || occluded {
            self.suspend_interaction();
        }
        if self.clock.tick(now) {
            let epoch = *self.epoch.get_or_insert(now);
            self.sample_seconds = now.saturating_duration_since(epoch).as_secs_f64();
            return true;
        }
        false
    }

    fn suspend_interaction(&mut self) {
        self.active_drag = None;
        for view in self.views.values_mut() {
            view.suspend_interaction();
        }
    }

    pub(super) fn tour_at(&self, point: [f64; 2]) -> Option<&CelestialCanvas> {
        let entry = self.presented_at(point)?;
        self.tour_canvases()
            .find(|c| c.group_key == entry.group_key && c.canvas.clip == entry.draw.clip)
    }

    pub(super) fn tour_canvases(&self) -> impl Iterator<Item = &CelestialCanvas> {
        self.canvases
            .iter()
            .enumerate()
            .filter(|(i, _)| self.canvas_visible(*i))
            .map(|(_, c)| c)
    }

    pub(super) fn settled_focus(&self, group: &str) -> Option<Option<u8>> {
        let view = self.views.get(group)?;
        view.flight.is_none().then_some(view.frame_navigation.focus)
    }

    pub(super) fn stop_flights(&mut self) {
        for view in self.views.values_mut() {
            if view.flight.take().is_some() || view.dolly.is_some() || view.lens.is_some() {
                view.finish_zoom();
                view.request_interaction();
            }
        }
    }

    pub(super) fn tour_ready(&self) -> bool {
        self.cache.valid()
            && self.rendered
            && self.sky_pending.is_none()
            && self.planets.iter().all(|map| map.pending.is_none())
    }

    pub(super) fn tour_visible(&self) -> bool {
        self.enabled && self.powered && !self.failed && !self.fully_occluded()
    }

    fn presented_at(&self, point: [f64; 2]) -> Option<&SolarCanvasPresentation> {
        if !point.iter().all(|v| v.is_finite()) {
            return None;
        }
        let gl_y = f64::from(self.layout_screen.1) - point[1] - 0.5;
        self.presentations.iter().find(|entry| {
            let (x, y, w, h) = entry.draw.clip;
            point[0] + 0.5 >= f64::from(x)
                && point[0] + 0.5 < f64::from(x) + f64::from(w)
                && gl_y >= f64::from(y)
                && gl_y < f64::from(y) + f64::from(h)
        })
    }

    fn local_point(&self, draw: &AstronomyDraw, point: [f64; 2]) -> [f64; 2] {
        [
            point[0] - f64::from(draw.origin[0]),
            point[1]
                - (f64::from(self.layout_screen.1)
                    - f64::from(draw.origin[1])
                    - f64::from(draw.size[1])),
        ]
    }

    fn begin_drag(&mut self, point: [f64; 2]) -> bool {
        if self.active_drag.is_some() {
            return false;
        }
        let Some(entry) = self.presented_at(point).cloned() else {
            return false;
        };
        let local = self.local_point(&entry.draw, point);
        let Some(view) = self.views.get_mut(&entry.group_key) else {
            return false;
        };
        view.presented = Some(entry.presented);
        if !view.begin_drag(local) {
            return false;
        }
        self.active_drag = Some((entry.group_key, entry.draw));
        true
    }

    fn drag_motion(&mut self, point: [f64; 2]) -> bool {
        let Some((key, draw)) = self.active_drag.clone() else {
            return false;
        };
        let local = self.local_point(&draw, point);
        self.views
            .get_mut(&key)
            .is_some_and(|view| view.drag_motion(local))
    }

    fn end_drag(&mut self, activate_click: bool) {
        if let Some((key, _)) = self.active_drag.take()
            && let Some(view) = self.views.get_mut(&key)
        {
            view.end_drag(activate_click);
        }
    }

    fn abort_drag(&mut self) {
        if let Some((key, _)) = self.active_drag.take()
            && let Some(view) = self.views.get_mut(&key)
        {
            view.abort_drag();
        }
    }

    fn zoom(&mut self, point: [f64; 2], steps: f64) -> bool {
        if self.active_drag.is_some() {
            return false;
        }
        let Some(entry) = self.presented_at(point).cloned() else {
            return false;
        };
        let local = self.local_point(&entry.draw, point);
        let Some(view) = self.views.get_mut(&entry.group_key) else {
            return false;
        };
        view.presented = Some(entry.presented);
        view.zoom(local, steps)
    }

    fn leave_closeup_at(&mut self, point: [f64; 2]) -> bool {
        if self.active_drag.is_some() {
            return false;
        }
        let Some(key) = self
            .presented_at(point)
            .map(|entry| entry.group_key.clone())
        else {
            return false;
        };
        let Some(view) = self.views.get_mut(&key) else {
            return false;
        };
        if !view.leave_closeup() {
            view.navigation = SolarNavigation::default();
            view.request_interaction();
        }
        true
    }

    fn sample_spin_for_frame(&mut self) {
        if self.frame_changed {
            self.sample_spin_seconds = self.spin_clock.seconds;
        }
    }
    pub(super) fn deadline(&self, now: Instant) -> Option<Duration> {
        if !self.enabled || self.failed {
            return None;
        }
        let query = self.last_power_query.map_or(Duration::ZERO, |last| {
            POWER_QUERY_INTERVAL.saturating_sub(now.saturating_duration_since(last))
        });
        let ordinary = self
            .clock
            .deadline(now)
            .map_or(query, |frame| frame.min(query));
        let interaction = self
            .powered
            .then(|| {
                self.views
                    .values()
                    .filter_map(|view| view.interaction_deadline(now))
                    .min()
            })
            .flatten();
        let staged = self.earth_staged.is_some().then_some(INTERACTION_INTERVAL);
        let best = [Some(ordinary), interaction, staged]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(ordinary);
        Some(best)
    }

    pub(super) fn is_active(&self) -> bool {
        self.enabled && !self.failed
    }

    pub(super) fn ephemeris_unix(&self) -> Option<f64> {
        (self.enabled && self.ephemeris.is_some()).then(|| self.date_clock.unix_seconds())
    }

    pub(super) fn status_canvases(&self) -> Vec<crate::backend::api::CelestialCanvasStatus> {
        if !self.enabled {
            return Vec::new();
        }
        self.canvases
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let view = self.views.get(&entry.group_key);
                let focused_body = view.and_then(|v| v.frame_navigation.focus).and_then(|id| {
                    crate::backend::compositor_common::celestial_catalog::BODIES
                        .get(usize::from(id))
                        .map(|b| b.id.to_owned())
                });
                let fov_degrees = view.map_or(PanoramaView::default().fov_degrees(), |v| {
                    v.frame_navigation.panorama.fov_degrees()
                });
                let zoom = view.map_or(1.0, |v| {
                    if v.frame_navigation.camera.distance > 0.0 {
                        (18.0 / v.frame_navigation.camera.distance).clamp(0.25, 40.0)
                    } else {
                        1.0
                    }
                });
                crate::backend::api::CelestialCanvasStatus {
                    connector: entry.connector.clone(),
                    scene: "solar-system".to_owned(),
                    group: entry.group_key.clone(),
                    visible: self.canvas_visible(index),
                    focused_body,
                    zoom,
                    fov_degrees,
                }
            })
            .collect()
    }

    pub(super) fn due(&self) -> bool {
        self.deadline(Instant::now()) == Some(Duration::ZERO)
    }
    pub(super) fn bar_metric_source(&self) -> (u64, bool) {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (
            self.enabled,
            self.powered,
            self.failed,
            self.earth_texture,
            self.cloud_texture,
            self.sky_texture,
            self.scientific,
        )
            .hash(&mut h);
        for map in &self.planets {
            (map.texture, map.elevation).hash(&mut h);
        }
        for (key, view) in &self.views {
            key.hash(&mut h);
            view.frame_navigation.camera.distance.to_bits().hash(&mut h);
            view.frame_navigation.focus.hash(&mut h);
            view.frame_navigation
                .orbit()
                .matrix()
                .map(f32::to_bits)
                .hash(&mut h);
            view.frame_navigation
                .panorama
                .matrix()
                .map(f32::to_bits)
                .hash(&mut h);
            view.frame_navigation
                .panorama
                .fov_degrees()
                .to_bits()
                .hash(&mut h);
        }
        (h.finish(), self.enabled && self.powered && !self.failed)
    }
    fn request_planet_maps(&mut self) {
        for (i, &(_, body)) in PLANET_MAPS.iter().enumerate() {
            // Scientific satellites use uniform albedos. Defer LROC without
            // restarting independent loads when the presentation changes.
            if self.planet_requested[i] || (self.scientific && body == CelestialBody::Moon) {
                continue;
            }
            self.planet_requested[i] = true;
            if self.planets[i].texture.is_none() {
                self.planets[i] = PlanetMap::request(body, self.texture_max_edge);
            }
        }
    }

    fn take_materials(&mut self) -> Vec<glow::Texture> {
        self.earth_pending = None;
        if let Some(staged) = self.earth_staged.take() {
            self.retired_earth_staged.push(staged);
        }
        self.earth_detail_requested = false;
        self.cloud_pending = None;
        self.sky_pending = None;
        self.planet_requested.fill(false);
        let planets = std::mem::take(&mut self.planets);
        [
            self.earth_texture.take(),
            self.cloud_texture.take(),
            self.sky_texture.take(),
        ]
        .into_iter()
        .flatten()
        .chain(planets.iter().flat_map(PlanetMap::textures))
        .collect()
    }

    fn cancel_earth_load(&mut self) {
        // A cancelled close-up was never adopted, so the next activation must
        // be allowed to request it again. Completed uploads and terminal
        // failures have no pending slot: retain their one-attempt throttle.
        let cancelled_pending = self.earth_pending.take().is_some();
        let cancelled_staged = if let Some(staged) = self.earth_staged.take() {
            self.retired_earth_staged.push(staged);
            true
        } else {
            false
        };
        if cancelled_pending || cancelled_staged {
            self.earth_detail_requested = false;
        }
    }

    fn needs_earth_detail(&self) -> bool {
        !self.earth_detail_requested
            && self.earth_pending.is_none()
            && self.earth_staged.is_none()
            && self
                .views
                .values()
                .any(|view| view.frame_navigation.focus == Some(3))
    }

    // A partial repair must neither start a decode nor adopt a completed material.
    fn poll_material<T>(frame_changed: bool, receive: impl FnOnce() -> T) -> Option<T> {
        frame_changed.then(receive)
    }
    pub(super) unsafe fn cleanup(&mut self, gl: &glow::Context) {
        unsafe {
            self.cache.cleanup(gl);
        }
        if let Some(p) = self.program.take() {
            unsafe {
                gl.delete_program(p.program);
            }
        }
        for texture in self.take_materials() {
            unsafe {
                gl.delete_texture(texture);
            }
        }
        for staged in self.retired_earth_staged.drain(..) {
            unsafe {
                staged.abort(gl);
            }
        }
        self.cached_canvases.clear();
        self.cache_refresh = false;
        self.rendered = false;
        self.presentations.clear();
        self.suspend_interaction();
    }
}
impl CelestialWallpapers {
    pub(crate) fn solar_system_interactive(&self) -> bool {
        let a = &self.solar_system_wallpaper;
        if !a.enabled
            || !a.powered
            || a.failed
            || !a.rendered
            || a.presentations.is_empty()
            || a.layout_screen != (self.screen_w, self.screen_h)
        {
            return false;
        }
        let cfg = crate::config::CONFIG.load();
        let behavior = self.effective_behavior(cfg.behavior());
        // Between a config edit and the next prepare, retain interaction
        // only if the replacement still yields the exact presented plan.
        a.layout_key
            .as_ref()
            .is_some_and(|key| key.matches(behavior))
            || a.canvases
                == SolarSystemWallpaper::resolve_canvases(
                    a.layout_screen,
                    &a.output_identities,
                    behavior,
                )
    }
    pub(crate) fn solar_system_begin_drag(&mut self, x: f64, y: f64) -> bool {
        self.solar_system_interactive()
            && !self
                .solar_system_wallpaper
                .presented_at([x, y])
                .is_some_and(|e| self.transition.covers(e.draw.clip))
            && self.solar_system_wallpaper.begin_drag([x, y])
    }
    pub(crate) fn solar_system_abort_drag(&mut self) {
        self.solar_system_wallpaper.abort_drag();
    }
    pub(crate) fn solar_system_drag_active(&self) -> bool {
        self.solar_system_interactive() && self.solar_system_wallpaper.active_drag.is_some()
    }
    pub(crate) fn solar_system_drag_motion(&mut self, x: f64, y: f64) -> bool {
        if !self.solar_system_drag_active() || !self.solar_system_wallpaper.drag_motion([x, y]) {
            self.solar_system_wallpaper.end_drag(false);
            return false;
        }
        true
    }
    pub(crate) fn solar_system_end_drag(&mut self, activate_click: bool) {
        let activate_click = activate_click && self.solar_system_interactive();
        let a = &self.solar_system_wallpaper;
        let clicked = a
            .active_drag
            .as_ref()
            .filter(|_| activate_click && self.touring())
            .and_then(|(key, canvas)| {
                let view = a.views.get(key)?;
                let drag = view.drag?;
                // Clicking a different body belongs to flight, including
                // when the next frame has not yet presented the new focus.
                let focus = drag.candidate.is_some() && drag.candidate != view.navigation.focus;
                Some((key.clone(), canvas.clip, focus))
            });
        self.solar_system_wallpaper.end_drag(activate_click);
        if let Some((key, clip, focus)) = clicked {
            if focus {
                self.fly_to_solar_view(&key);
            } else {
                self.tap_tour_title(clip);
            }
        }
    }
    fn fly_to_solar_view(&mut self, key: &str) {
        let Some(tour) = &self.tour else { return };
        let a = &mut self.solar_system_wallpaper;
        if !tour.motion_enabled()
            || !a
                .canvases
                .iter()
                .any(|c| c.group_key == key && c.connector == tour.connector)
        {
            return;
        }
        // Retire the other bodies before the camera enters the inner orbits.
        let fade = tour.fade_duration().min(Duration::from_millis(420));
        let Some(view) = a.views.get_mut(key) else {
            return;
        };
        let Some(shown) = view.presented else { return };
        if let Some(flight) = Flight::new(shown.navigation, view.navigation, shown.projection, fade)
        {
            view.flight = Some(flight);
            self.needs_render = true;
        }
    }

    pub(crate) fn solar_system_zoom(&mut self, x: f64, y: f64, steps: f64) -> bool {
        if !self.solar_system_interactive() {
            return false;
        }
        let a = &mut self.solar_system_wallpaper;
        if let Some(tour) = self.tour.as_ref()
            && a.active_drag.is_none()
            && let Some(entry) = a.presented_at([x, y]).cloned()
            && a.canvases
                .iter()
                .any(|c| c.connector == tour.connector && c.group_key == entry.group_key)
        {
            let point = a.local_point(&entry.draw, [x, y]);
            if let Some(view) = a.views.get_mut(&entry.group_key) {
                if let Some(flight) = view.flight {
                    if steps.is_finite() && steps != 0. && (steps > 0.) == flight.returning {
                        view.reverse_flight();
                    }
                    return true;
                }
                if self.transition.covers(entry.draw.clip) {
                    return true;
                }
                view.presented = Some(entry.presented);
                if view.wheel_focus(point, steps) {
                    self.fly_to_solar_view(&entry.group_key);
                    return true;
                }
                return view.zoom_gesture(point, steps, tour.motion_enabled().then(Instant::now));
            }
        }
        a.zoom([x, y], steps)
    }
    pub(crate) fn solar_system_leave_closeup(&mut self, x: f64, y: f64) -> bool {
        if !self.solar_system_interactive() {
            return false;
        }
        let a = &mut self.solar_system_wallpaper;
        let Some((key, clip)) = a
            .presented_at([x, y])
            .map(|e| (e.group_key.clone(), e.draw.clip))
        else {
            return false;
        };
        if let Some(view) = a.views.get_mut(&key)
            && let Some(flight) = view.flight
        {
            if !flight.returning {
                view.reverse_flight();
            }
            return true;
        }
        if self.transition.covers(clip) {
            return true;
        }
        if !a.leave_closeup_at([x, y]) {
            return false;
        }
        self.fly_to_solar_view(&key);
        true
    }

    pub(crate) fn solar_system_camera_delta(
        &mut self,
        azimuth: f32,
        elevation: f32,
        zoom_steps: f32,
    ) -> bool {
        if !self.solar_system_interactive() {
            return false;
        }
        if !azimuth.is_finite() || !elevation.is_finite() || !zoom_steps.is_finite() {
            return false;
        }
        // IPC camera deltas intentionally affect all solar views; direct mouse
        // gestures are routed only to the connector/group under the pointer.
        for view in self.solar_system_wallpaper.views.values_mut() {
            if view.navigation.camera.delta(azimuth, elevation, zoom_steps) {
                view.navigation.orbit = None;
                view.flight = None;
                view.finish_zoom();
                view.camera_dirty = true;
                self.needs_render = true;
            }
        }
        true
    }

    pub(super) fn set_solar_output_identities(&mut self, identities: &[CelestialOutput]) {
        let a = &mut self.solar_system_wallpaper;
        if a.output_identities != identities {
            a.output_identities.clear();
            a.output_identities.extend_from_slice(identities);
            a.layout_key = None;
            a.presentations.clear();
            a.suspend_interaction();
            a.cache.invalidate();
            self.needs_render = true;
        }
    }

    pub(super) fn prepare_solar_system_wallpaper(
        &mut self,
        behavior: &crate::config::BehaviorConfig,
        power: &mut impl FnMut() -> Option<bool>,
        occluders: &[(i32, i32, u32, u32)],
    ) -> bool {
        let now = Instant::now();
        let a = &mut self.solar_system_wallpaper;
        let screen = (self.screen_w, self.screen_h);
        let mut changed = a.update_layout(screen, behavior);
        let enabled = !a.canvases.is_empty();
        let toggled = a.enabled != enabled;
        changed |= toggled;
        changed |= a.update_visibility(occluders);
        let occluded = a.fully_occluded();
        let scientific = behavior.wallpaper_astronomy_presentation == "scientific";
        changed |=
            a.scientific != scientific || a.orbit_mode != behavior.wallpaper_solar_orbit_mode;
        if a.orbit_mode != behavior.wallpaper_solar_orbit_mode
            && behavior.wallpaper_solar_orbit_mode == "ephemeris"
        {
            log::debug!(
                "solar-system: using date-derived JPL approximation ({})",
                crate::backend::compositor_common::kepler_ephemeris::EPHEMERIS_SOURCE_URL
            );
        }
        a.scientific = scientific;
        a.orbit_mode
            .clone_from(&behavior.wallpaper_solar_orbit_mode);
        if toggled {
            a.cache.invalidate();
            a.enabled = enabled;
            a.failed = false;
            a.rendered = false;
            a.presentations.clear();
            a.suspend_interaction();
            a.last_power_query = None;
            a.clock = WallpaperClock::default();
            a.planet_requested.fill(false);
            for map in &mut a.planets {
                map.pending = None;
            }
            a.cancel_earth_load();
            if enabled && a.earth_texture.is_none() {
                if let Some(path) =
                    crate::backend::compositor_common::animated_wallpaper::resolve_earth_texture("")
                {
                    a.earth_pending = Some(wallpaper::load_wallpaper(
                        &path,
                        2048,
                        1024,
                        WallpaperMode::Stretch,
                    ));
                }
            }
            a.cloud_pending = None;
            if enabled && a.cloud_texture.is_none() {
                a.cloud_pending = Self::load_earth_layers_async();
            }
        }
        // Both shaders use the same packed atlas. Borrow its current binding,
        // never its ownership. Fall back to the Solar loader for legacy setups.
        let shared_sky =
            enabled && a.sky_texture.is_none() && self.astronomy_wallpaper.sky_texture().is_some();
        if toggled || a.using_shared_sky != shared_sky {
            a.using_shared_sky = shared_sky;
            a.sky_pending = None;
            changed = true;
            if enabled && !shared_sky && a.sky_texture.is_none() {
                if let Some(path) =
                    crate::backend::compositor_common::animated_wallpaper::resolve_sky_texture()
                {
                    a.sky_path = Some(path.clone());
                    a.sky_pending = Some(Self::load_astronomy_sky_async(path, a.texture_max_edge));
                }
            }
        }
        if !enabled || a.failed {
            a.suspend_interaction();
            if let Some(epoch) = a.epoch {
                a.spin_clock
                    .sample(now.saturating_duration_since(epoch).as_secs_f64(), 0.0);
            }
            return changed;
        }
        if a.last_power_query
            .is_none_or(|last| now.saturating_duration_since(last) >= POWER_QUERY_INTERVAL)
        {
            let powered = power() == Some(true);
            changed |= a.powered != powered;
            a.powered = powered;
            a.last_power_query = Some(now);
        }
        let epoch = *a.epoch.get_or_insert(now);
        let spin_rate = if a.powered && !occluded {
            behavior.wallpaper_solar_spin_speed
        } else {
            0.0
        };
        changed |= a.spin_clock.sample(
            now.saturating_duration_since(epoch).as_secs_f64(),
            spin_rate,
        );
        changed |= a.update_frame_clock(now);
        for view in a.views.values_mut() {
            if std::mem::take(&mut view.camera_dirty) {
                view.frame_navigation = view.navigation;
                changed = true;
            }
            if a.powered && !occluded {
                changed |= view.advance_interaction(now);
            }
        }
        let unix = crate::backend::compositor_common::animated_wallpaper::wall_clock_seconds(
            SystemTime::now(),
        );
        changed |= a.date_clock.sample(
            now.saturating_duration_since(epoch).as_secs_f64(),
            unix,
            behavior.wallpaper_solar_time_scale,
            behavior.wallpaper_solar_time_offset_days,
        );
        if changed {
            a.ephemeris = (a.orbit_mode == "ephemeris")
                .then(|| SolarEphemeris::at_unix(a.date_clock.unix_seconds()))
                .flatten();
        }
        a.frame_changed = changed;
        a.sample_spin_for_frame();
        if changed {
            self.solar_system_wallpaper.cache_refresh = true;
        }
        changed
    }
    pub(super) fn draw_solar_system_wallpaper(
        &mut self,
        gl: &glow::Context,
        quad_vao: glow::VertexArray,
        precision: procedural_wallpaper_cache::CachePrecision,
        output_linear: bool,
        repair: Option<(i32, i32, i32, i32)>,
    ) {
        let a = &mut self.solar_system_wallpaper;
        for staged in a.retired_earth_staged.drain(..) {
            unsafe {
                staged.abort(gl);
            }
        }
        if !a.enabled || a.failed {
            unsafe {
                a.cache.cleanup(gl);
            }
            a.cached_canvases.clear();
            return;
        }
        if !a.powered || a.fully_occluded() {
            return;
        }
        if a.texture_max_edge == 0 {
            a.texture_max_edge =
                unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) }.clamp(2, 16384) as u32 & !1;
        }
        if let Some(staged) = a.earth_staged.as_mut() {
            match unsafe { staged.advance(gl) } {
                striped_upload::UploadProgress::InProgress => {}
                striped_upload::UploadProgress::Ready(texture) => {
                    a.earth_staged = None;
                    a.cache.invalidate();
                    if let Some(previous) = a.earth_texture.replace(texture) {
                        unsafe {
                            gl.delete_texture(previous);
                        }
                    }
                }
                striped_upload::UploadProgress::Failed => {
                    a.earth_staged = None;
                }
            }
        }
        // Adopt only on a full material frame, never on unrelated partial client damage.
        if a.frame_changed {
            a.request_planet_maps();
            for map in &mut a.planets {
                if map.poll(gl) {
                    a.cache.invalidate();
                }
            }
            if let Some(load) = a.earth_pending.as_ref() {
                match SolarSystemWallpaper::poll_material(a.frame_changed, || load.try_recv()) {
                    Some(Ok(data)) => {
                        a.earth_pending = None;
                        if data.width == data.height.saturating_mul(2) {
                            unsafe {
                                gl.active_texture(glow::TEXTURE0);
                            }
                            let adopted = if a.earth_texture.is_some()
                                && striped_upload::should_use_striped_upload(&data)
                            {
                                match unsafe {
                                    striped_upload::StagedTextureUpload::begin(gl, data)
                                } {
                                    Ok(mut upload) => match unsafe { upload.advance(gl) } {
                                        striped_upload::UploadProgress::Ready(tex) => Some(tex),
                                        striped_upload::UploadProgress::InProgress => {
                                            a.earth_staged = Some(upload);
                                            None
                                        }
                                        striped_upload::UploadProgress::Failed => None,
                                    },
                                    Err(fallback) => unsafe {
                                        striped_upload::upload_equirectangular_sync(gl, &fallback)
                                    },
                                }
                            } else {
                                unsafe { striped_upload::upload_equirectangular_sync(gl, &data) }
                            };
                            if let Some(texture) = adopted {
                                a.cache.invalidate();
                                if let Some(previous) = a.earth_texture.replace(texture) {
                                    unsafe {
                                        gl.delete_texture(previous);
                                    }
                                }
                            }
                        }
                    }
                    Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                        a.earth_pending = None
                    }
                    Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
                }
            }
            // Keep the light 2K overview. Only approaching Earth requests the
            // bundled 5400-pixel map; the previous complete mip pyramid stays
            // visible until the off-thread decode and upload both succeed.
            if a.needs_earth_detail() {
                a.earth_detail_requested = true;
                if let Some(path) =
                    crate::backend::compositor_common::animated_wallpaper::resolve_earth_texture("")
                {
                    let width = 5400.min(a.texture_max_edge);
                    a.earth_pending = Some(wallpaper::load_wallpaper(
                        &path,
                        width,
                        width / 2,
                        WallpaperMode::Stretch,
                    ));
                }
            }
            if let Some(load) = a.cloud_pending.as_ref() {
                match SolarSystemWallpaper::poll_material(a.frame_changed, || load.try_recv()) {
                    Some(Ok(data)) => {
                        a.cache.invalidate();
                        a.cloud_pending = None;
                        if data.width == data.height.saturating_mul(2) {
                            unsafe {
                                gl.active_texture(glow::TEXTURE0);
                            }
                            a.cloud_texture =
                                gl_material::upload_wallpaper_texture(gl, &data).map(|v| v.0);
                            if let Some(texture) = a.cloud_texture
                                && !unsafe {
                                    procedural_wallpaper_cache::prepare_equirectangular_texture(
                                        gl, texture,
                                    )
                                }
                            {
                                log::warn!(
                                    "solar-system wallpaper: mipmaps unavailable; retaining base texture"
                                );
                            }
                        }
                    }
                    Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                        a.cloud_pending = None
                    }
                    Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
                }
            }
            if let Some(load) = a.sky_pending.as_ref() {
                match SolarSystemWallpaper::poll_material(a.frame_changed, || load.try_recv()) {
                    Some(Ok(data)) => {
                        a.cache.invalidate();
                        a.sky_pending = None;
                        if data.width > a.texture_max_edge {
                            if let Some(path) = a.sky_path.clone() {
                                a.sky_pending =
                                    Some(Self::load_astronomy_sky_async(path, a.texture_max_edge));
                            }
                        } else if data.width == data.height.saturating_mul(2) {
                            unsafe {
                                gl.active_texture(glow::TEXTURE0);
                            }
                            a.sky_texture =
                                gl_material::upload_wallpaper_texture(gl, &data).map(|v| v.0);
                            if let Some(texture) = a.sky_texture
                                && !unsafe {
                                    procedural_wallpaper_cache::prepare_equirectangular_texture(
                                        gl, texture,
                                    )
                                }
                            {
                                log::warn!(
                                    "solar-system wallpaper: mipmaps unavailable; retaining base texture"
                                );
                            }
                        }
                    }
                    Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => a.sky_pending = None,
                    Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
                }
            }
        }
        if a.program.is_none() {
            match unsafe {
                gl_shader_cache::create_or_load_program(
                    gl,
                    "celestial_solar_system",
                    VERTEX,
                    &crate::backend::compositor_common::panorama::cosmic_shader_source(
                        include_str!("shaders/solar_system.frag"),
                    ),
                )
            } {
                Ok(program) => {
                    a.program = Some(unsafe {
                        SolarProgram {
                            program,
                            resolution: gl.get_uniform_location(program, "resolution"),
                            canvas_origin: gl.get_uniform_location(program, "canvas_origin"),
                            ephemeris_enabled: gl
                                .get_uniform_location(program, "ephemeris_enabled"),
                            body_centers: gl.get_uniform_location(program, "body_centers[0]"),
                            body_axes: gl.get_uniform_location(program, "body_axes[0]"),
                            ellipse_centers: gl.get_uniform_location(program, "ellipse_centers[0]"),
                            ellipse_u: gl.get_uniform_location(program, "ellipse_u[0]"),
                            ellipse_v: gl.get_uniform_location(program, "ellipse_v[0]"),
                            scientific: gl.get_uniform_location(program, "scientific_mode"),
                            sky_scientific: gl.get_uniform_location(program, "cosmic_scientific"),
                            output_linear: gl.get_uniform_location(program, "output_linear"),
                            moons_enabled: gl.get_uniform_location(program, "moons_enabled"),
                            moon_centers: gl.get_uniform_location(program, "moon_centers[0]"),
                            focus_enabled: gl.get_uniform_location(program, "focus_enabled"),
                            focused_body: gl.get_uniform_location(program, "focused_body"),
                            flight_overview: gl.get_uniform_location(program, "flight_overview"),
                            eye: gl.get_uniform_location(program, "camera_eye"),
                            basis: gl.get_uniform_location(program, "camera_basis"),
                            basis_enabled: gl.get_uniform_location(program, "camera_basis_enabled"),
                            focal: gl.get_uniform_location(program, "camera_focal"),
                            phases: gl.get_uniform_location(program, "orbit_phase[0]"),
                            surface: gl.get_uniform_location(program, "surface_phase"),
                            spins: gl.get_uniform_location(program, "spin_phase[0]"),
                            earth_map: gl.get_uniform_location(program, "earth_map"),
                            earth_enabled: gl.get_uniform_location(program, "earth_enabled"),
                            cloud_map: gl.get_uniform_location(program, "cloud_map"),
                            cloud_enabled: gl.get_uniform_location(program, "cloud_enabled"),
                            sky_map: gl.get_uniform_location(program, "sky_map"),
                            sky_enabled: gl.get_uniform_location(program, "sky_enabled"),
                            mars_height_map: gl.get_uniform_location(program, "mars_height_map"),
                            mars_height_enabled: gl
                                .get_uniform_location(program, "mars_height_enabled"),
                            planet_maps: std::array::from_fn(|i| {
                                gl.get_uniform_location(
                                    program,
                                    &format!("{}_map", PLANET_MAPS[i].0),
                                )
                            }),
                            planet_enabled: std::array::from_fn(|i| {
                                gl.get_uniform_location(
                                    program,
                                    &format!("{}_enabled", PLANET_MAPS[i].0),
                                )
                            }),
                        }
                    });
                }
                Err(error) => {
                    for texture in a.take_materials() {
                        unsafe {
                            gl.delete_texture(texture);
                        }
                    }
                    a.failed = true;
                    a.rendered = false;
                    a.presentations.clear();
                    a.suspend_interaction();
                    log::warn!("solar-system shader failed; retaining static wallpaper: {error}");
                    return;
                }
            }
        }
        let allocated_precision = unsafe {
            a.cache
                .ensure_precision(gl, self.screen_w, self.screen_h, precision)
        };
        let cached = allocated_precision.is_some();
        let active_linear = output_linear
            && allocated_precision == Some(procedural_wallpaper_cache::CachePrecision::Rgba16f);
        let reusable = cached && a.cache.valid();
        if reusable && !a.cache_refresh {
            unsafe {
                a.cache.present(
                    gl,
                    a.canvases
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| a.canvas_visible(*index))
                        .map(|(_, entry)| entry.canvas.clip),
                );
            }
            a.rendered = true;
            return;
        }
        if !reusable {
            a.cached_canvases.clear();
        }
        if a.cached_canvases.len() != a.canvases.len() {
            a.cached_canvases.resize(a.canvases.len(), None);
        }
        let cache_state = cached.then(|| unsafe { a.cache.begin(gl) });
        let active_repair = if cached { None } else { repair };
        let p = a.program.as_ref().unwrap();
        let (phases, surface) = scene_phases(a.sample_seconds);
        let spins = scene_spin_phases(a.sample_spin_seconds);
        let geometry = a.ephemeris.as_ref();
        a.presentations.clear();
        let mut program_bound = false;
        unsafe {
            for (index, entry) in a.canvases.iter().enumerate() {
                if !a.visible_clips.get(index).copied().unwrap_or(true) {
                    a.cached_canvases[index] = None;
                    continue;
                }
                let Some(view) = a.views.get_mut(&entry.group_key) else {
                    a.cached_canvases[index] = None;
                    continue;
                };
                let draw = entry.canvas.clone();
                let viewport = draw.size.map(|v| v as u32);
                let projection = if let Some(flight) = view.flight {
                    flight.projection(viewport, phases, geometry)
                } else if geometry.is_some() {
                    view.frame_navigation
                        .projection_with_geometry(viewport, phases, geometry)
                } else {
                    view.frame_navigation.projection(viewport, phases)
                };
                let flight_overview = view.flight.as_ref().map_or(0., Flight::overview_weight);
                let cache_key = SolarCanvasCacheKey {
                    clip: draw.clip,
                    origin: draw.origin,
                    size: draw.size,
                    eye: projection.eye,
                    basis: projection.basis,
                    focal: projection.focal,
                    focus: projection.focus,
                    flight_overview,
                    phases,
                    surface,
                    spins,
                    ephemeris: a.ephemeris,
                    scientific: a.scientific,
                    output_linear: active_linear,
                };
                let unchanged = reusable && a.cached_canvases[index].as_ref() == Some(&cache_key);
                if !unchanged && let Some((x, y, w, h)) = draw.repair_clip(active_repair) {
                    if !program_bound {
                        program_bound = true;
                        gl.use_program(Some(p.program));
                        gl.uniform_1_i32(p.basis_enabled.as_ref(), 1);
                        gl.uniform_1_f32_slice(p.phases.as_ref(), &phases);
                        gl.uniform_1_f32(p.surface.as_ref(), surface);
                        gl.uniform_1_f32_slice(p.spins.as_ref(), &spins);
                        gl.uniform_1_i32(
                            p.ephemeris_enabled.as_ref(),
                            i32::from(a.ephemeris.is_some()),
                        );
                        gl.uniform_1_i32(p.scientific.as_ref(), i32::from(a.scientific));
                        gl.uniform_1_i32(p.sky_scientific.as_ref(), i32::from(a.scientific));
                        gl.uniform_1_i32(p.output_linear.as_ref(), i32::from(active_linear));
                        let moon_centers: [[f32; 3]; MOON_COUNT] = if let Some(geometry) =
                            &a.ephemeris
                        {
                            geometry.moon_centers
                        } else {
                            let centers: [[f32; 3]; 9] = std::array::from_fn(|body| {
                                body_center(body as u8, &phases).unwrap_or([0.0; 3])
                            });
                            let axes: [[f32; 3]; 9] = std::array::from_fn(|body| {
                                if body == 0 {
                                    [0.0, 1.0, 0.0]
                                } else {
                                    let obliq = crate::backend::compositor_common::celestial_catalog::BODIES[body]
                                            .obliquity_degrees
                                            .to_radians();
                                    let orbit = crate::backend::compositor_common::solar_system::ORBIT_RADII[body - 1];
                                    let ny = orbit;
                                    let nz = -0.025 * (body as f32);
                                    let inv = 1.0 / ny.hypot(nz);
                                    [
                                        obliq.sin() as f32,
                                        (obliq.cos() as f32) * ny * inv,
                                        (obliq.cos() as f32) * nz * inv,
                                    ]
                                }
                            });
                            illustrative_moon_centers(&centers, &axes, a.sample_seconds)
                        };
                        gl.uniform_1_i32(p.moons_enabled.as_ref(), 1);
                        gl.uniform_3_f32_slice(
                            p.moon_centers.as_ref(),
                            moon_centers.as_flattened(),
                        );
                        if let Some(geometry) = &a.ephemeris {
                            gl.uniform_3_f32_slice(
                                p.body_centers.as_ref(),
                                geometry.centers.as_flattened(),
                            );
                            gl.uniform_3_f32_slice(
                                p.body_axes.as_ref(),
                                geometry.axes.as_flattened(),
                            );
                            gl.uniform_3_f32_slice(
                                p.ellipse_centers.as_ref(),
                                geometry.ellipse_centers.as_flattened(),
                            );
                            gl.uniform_3_f32_slice(
                                p.ellipse_u.as_ref(),
                                geometry.ellipse_u.as_flattened(),
                            );
                            gl.uniform_3_f32_slice(
                                p.ellipse_v.as_ref(),
                                geometry.ellipse_v.as_flattened(),
                            );
                        }
                        for (unit, map, enabled, texture) in [
                            (
                                0,
                                p.earth_map.as_ref(),
                                p.earth_enabled.as_ref(),
                                a.earth_texture,
                            ),
                            (
                                1,
                                p.cloud_map.as_ref(),
                                p.cloud_enabled.as_ref(),
                                a.cloud_texture,
                            ),
                            (
                                2,
                                p.sky_map.as_ref(),
                                p.sky_enabled.as_ref(),
                                a.sky_texture
                                    .or_else(|| self.astronomy_wallpaper.sky_texture()),
                            ),
                        ] {
                            gl.active_texture(glow::TEXTURE0 + unit);
                            gl.bind_texture(glow::TEXTURE_2D, texture);
                            gl.uniform_1_i32(map, unit as i32);
                            gl.uniform_1_i32(enabled, i32::from(texture.is_some()));
                        }
                        let elevation = a.planets.iter().find_map(|map| map.elevation);
                        gl.active_texture(glow::TEXTURE0 + MARS_HEIGHT_UNIT);
                        gl.bind_texture(glow::TEXTURE_2D, elevation);
                        gl.uniform_1_i32(p.mars_height_map.as_ref(), MARS_HEIGHT_UNIT as i32);
                        gl.uniform_1_i32(
                            p.mars_height_enabled.as_ref(),
                            i32::from(elevation.is_some()),
                        );
                        for (idx, map) in a.planets.iter().enumerate() {
                            let texture = map.texture;
                            let unit = FIRST_SURFACE_UNIT + idx as u32;
                            gl.active_texture(glow::TEXTURE0 + unit);
                            gl.bind_texture(glow::TEXTURE_2D, texture);
                            gl.uniform_1_i32(p.planet_maps[idx].as_ref(), unit as i32);
                            gl.uniform_1_i32(
                                p.planet_enabled[idx].as_ref(),
                                i32::from(texture.is_some()),
                            );
                        }
                        gl.bind_vertex_array(Some(quad_vao));
                        gl.enable(glow::SCISSOR_TEST);
                    }
                    gl.scissor(x, y, w, h);
                    gl.uniform_2_f32(p.canvas_origin.as_ref(), draw.origin[0], draw.origin[1]);
                    gl.uniform_2_f32(p.resolution.as_ref(), draw.size[0], draw.size[1]);
                    gl.uniform_3_f32(
                        p.eye.as_ref(),
                        projection.eye[0],
                        projection.eye[1],
                        projection.eye[2],
                    );
                    gl.uniform_matrix_3_f32_slice(p.basis.as_ref(), false, &projection.basis);
                    gl.uniform_1_f32(p.focal.as_ref(), projection.focal);
                    gl.uniform_1_i32(
                        p.focus_enabled.as_ref(),
                        i32::from(projection.focus.is_some()),
                    );
                    gl.uniform_1_i32(
                        p.focused_body.as_ref(),
                        i32::from(projection.focus.unwrap_or(0)),
                    );
                    gl.uniform_1_f32(p.flight_overview.as_ref(), flight_overview);
                    gl.draw_arrays(glow::TRIANGLES, 0, 3);
                }
                if cached {
                    a.cached_canvases[index] = Some(cache_key);
                }
                let presented = SolarPresented {
                    navigation: view.frame_navigation,
                    projection,
                };
                view.presented = Some(presented);
                a.presentations.push(SolarCanvasPresentation {
                    group_key: entry.group_key.clone(),
                    draw,
                    presented,
                });
            }
            if program_bound {
                if let Some((x, y, w, h)) = repair {
                    gl.scissor(x, y, w, h);
                } else {
                    gl.disable(glow::SCISSOR_TEST);
                }
                gl.bind_vertex_array(None);
                for unit in (0..=MARS_HEIGHT_UNIT).rev() {
                    gl.active_texture(glow::TEXTURE0 + unit);
                    gl.bind_texture(glow::TEXTURE_2D, None);
                }
                gl.use_program(None);
            }
        }
        drop(cache_state);
        if cached {
            a.cache.finish();
            a.cache_refresh = false;
            unsafe {
                a.cache.present(
                    gl,
                    a.canvases
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| a.canvas_visible(*index))
                        .map(|(_, entry)| entry.canvas.clip),
                );
            }
        }
        a.rendered = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::celestial_layout::MAX_CELESTIAL_OCCLUSION_CLIPS;

    /// Run alone. The optional allocator counts calls from every test thread.
    #[cfg(feature = "alloc-counter")]
    #[test]
    #[ignore = "isolated CPU benchmark; use --release --ignored --test-threads=1"]
    fn solar_preparation_allocation_profile() {
        use crate::config::{AstronomyOutputConfig, Config};
        use std::hint::black_box;
        const ITERATIONS: u64 = 20_000;
        for (case, effect, layout, scene) in [
            ("earth", "astronomy", "span", "earth"),
            ("legacy", "solar-system", "span", "earth"),
            ("mixed", "astronomy", "independent", "earth"),
            ("mirrored", "astronomy", "mirror", "solar-system"),
        ] {
            let mut config = Config::default().behavior().clone();
            config.wallpaper_effect = effect.into();
            config.wallpaper_astronomy_layout = layout.into();
            config.wallpaper_astronomy_scene = scene.into();
            config.wallpaper_astronomy_outputs.insert(
                "DP-2".into(),
                AstronomyOutputConfig::independent("solar-system"),
            );
            let mut wm = CelestialWallpapers {
                screen_w: 3840,
                screen_h: 1080,
                solar_system_wallpaper: SolarSystemWallpaper {
                    // Start already enabled to avoid spawning asset workers.
                    enabled: case != "earth",
                    output_identities: vec![
                        ("DP-1".into(), 0, 0, 1920, 1080),
                        ("DP-2".into(), 1920, 0, 1920, 1080),
                    ],
                    ..Default::default()
                },
                ..Default::default()
            };
            let windows = [
                (0, 0, 1920, 1080),
                (1920, 0, 900, 1080),
                (2840, 0, 1000, 1080),
            ];
            let mut run = || {
                black_box(wm.prepare_solar_system_wallpaper(
                    black_box(&config),
                    &mut || Some(true),
                    black_box(&windows),
                ));
            };
            for _ in 0..100 {
                run();
            }
            let start = Instant::now();
            let before = crate::alloc_counter::current().unwrap();
            for _ in 0..ITERATIONS {
                run();
            }
            let count = crate::alloc_counter::current().unwrap() - before;
            let ns = start.elapsed().as_nanos() / u128::from(ITERATIONS);
            eprintln!(
                "{case}: {ns} ns/prepare, {:.2} allocations/prepare",
                count as f64 / ITERATIONS as f64
            );
        }
    }

    #[test]
    fn solar_layout_reuse_honours_selection_group_topology_and_screen_changes() {
        let mut wm = CelestialWallpapers::default();
        let mut config = crate::config::Config::default().behavior().clone();
        config.wallpaper_effect = "astronomy".into();
        config.wallpaper_astronomy_layout = "independent".into();
        config.wallpaper_astronomy_scene = "mars".into();
        config.wallpaper_astronomy_outputs.insert(
            "DP-2".into(),
            crate::config::AstronomyOutputConfig::independent("solar-system"),
        );
        let mut outputs = [
            ("DP-1".into(), 0, 0, 400, 300),
            ("DP-2".into(), 400, 0, 400, 300),
        ];
        wm.set_solar_output_identities(&outputs);
        let a = &mut wm.solar_system_wallpaper;
        let screen = (800, 300);
        assert!(a.update_layout(screen, &config));
        assert_eq!(a.canvases.len(), 1);
        assert_eq!(a.canvases[0].connector, "DP-2");
        let storage = a.canvases.as_ptr();
        a.views.values_mut().next().unwrap().interaction_pending = true;
        config.wallpaper_solar_spin_speed = 2.;
        assert!(!a.update_layout(screen, &config));
        assert_eq!(a.canvases.as_ptr(), storage);
        assert!(a.views.values().next().unwrap().interaction_pending);
        config
            .wallpaper_astronomy_outputs
            .get_mut("DP-2")
            .unwrap()
            .group = "desk".into();
        assert!(a.update_layout(screen, &config));
        assert!(a.views.contains_key("group:desk:solar-system"));
        config.wallpaper_astronomy_scene = "solar-system".into();
        assert!(a.update_layout(screen, &config));
        assert_eq!(a.canvases.len(), 2);
        config.wallpaper_astronomy_layout = "mirror".into();
        assert!(a.update_layout(screen, &config));
        assert_eq!(a.views.len(), 1);
        assert_eq!(a.canvases[0].canvas.size, [400., 300.]);
        config.wallpaper_effect = "solar-system".into();
        assert!(a.update_layout(screen, &config));
        assert_eq!(a.canvases[0].canvas.size, [800., 300.]);
        assert!(a.update_layout((750, 300), &config));
        assert_eq!(a.canvases[1].canvas.clip, (400, 0, 350, 300));
        outputs[1].1 = 500;
        wm.set_solar_output_identities(&outputs);
        let a = &mut wm.solar_system_wallpaper;
        assert!(a.update_layout((750, 300), &config));
        assert_eq!(a.canvases[1].canvas.clip, (500, 0, 250, 300));
        config.wallpaper_effect = "none".into();
        assert!(a.update_layout((750, 300), &config));
        assert!(a.views.is_empty() && a.canvases.is_empty());
    }

    fn visibility_wallpaper() -> SolarSystemWallpaper {
        let canvases: Vec<_> = ["left", "right"]
            .into_iter()
            .enumerate()
            .map(|(index, group)| CelestialCanvas {
                scene: "solar-system".into(),
                group_key: group.into(),
                connector: group.into(),
                canvas: AstronomyDraw {
                    origin: [index as f32 * 100.0, 0.0],
                    size: [100.0, 100.0],
                    radius: 42.0,
                    clip: (index as i32 * 100, 0, 100, 100),
                },
            })
            .collect();
        SolarSystemWallpaper {
            enabled: true,
            powered: true,
            layout_screen: (200, 100),
            views: canvases
                .iter()
                .map(|canvas| (canvas.group_key.clone(), SolarView::default()))
                .collect(),
            canvases,
            ..Default::default()
        }
    }

    #[test]
    fn solar_visibility_is_per_scene_and_clears_hidden_group_input() {
        let mut a = visibility_wallpaper();
        a.views.get_mut("left").unwrap().interaction_pending = true;
        a.views.get_mut("right").unwrap().interaction_pending = true;
        a.active_drag = Some(("right".into(), a.canvases[1].canvas.clone()));
        assert!(a.update_visibility(&[(100, 0, 100, 100)]));
        assert_eq!(a.visible_clips, [true, false]);
        assert!(!a.fully_occluded());
        assert!(a.has_hidden_clips());
        assert!(a.views["left"].interaction_pending);
        assert!(!a.views["right"].interaction_pending);
        assert!(a.active_drag.is_none());
        assert!(!a.update_visibility(&[(100, 0, 100, 100)]));
        assert!(a.update_visibility(&[(0, 0, 200, 100)]));
        assert!(a.fully_occluded());
        assert!(!a.views["left"].interaction_pending);
    }

    #[test]
    fn partial_celestial_coverage_disables_wallpaper_only_readback() {
        let mut a = visibility_wallpaper();
        a.update_visibility(&[]);
        assert!(!a.has_hidden_clips());
        a.update_visibility(&[(100, 0, 100, 100)]);
        assert!(a.has_hidden_clips() && !a.fully_occluded());
        let mut effects = CelestialWallpapers {
            solar_system_wallpaper: a,
            ..Default::default()
        };
        assert!(!effects.can_sample_wallpaper());
        let a = &mut effects.solar_system_wallpaper;
        a.update_visibility(&[]);
        assert!(!a.has_hidden_clips());
        a.enabled = false;
        a.visible_clips = vec![false, false];
        assert!(!a.has_hidden_clips());
    }

    #[test]
    fn fragmented_solar_layout_bounds_coverage_work_conservatively() {
        let mut a = visibility_wallpaper();
        let canvas = a.canvases[0].clone();
        a.canvases = vec![canvas.clone(); MAX_CELESTIAL_OCCLUSION_CLIPS];
        a.update_visibility(&[(0, 0, 200, 100)]);
        assert!(a.fully_occluded());
        a.canvases.push(canvas);
        a.update_visibility(&[(0, 0, 200, 100)]);
        assert!(a.visible_clips.iter().all(|visible| *visible));
        assert!(!a.fully_occluded());
        assert!(!a.has_hidden_clips());
    }

    #[test]
    fn solar_hidden_clock_has_no_tick_and_reveal_samples_current_time_once() {
        let now = Instant::now();
        let mut a = visibility_wallpaper();
        a.update_visibility(&[]);
        assert!(a.update_frame_clock(now));
        a.update_visibility(&[(0, 0, 200, 100)]);
        assert!(!a.update_frame_clock(now + Duration::from_secs(1)));
        assert_eq!(a.clock.deadline(now + Duration::from_secs(3600)), None);
        a.update_visibility(&[]);
        assert!(a.update_frame_clock(now + Duration::from_secs(3600)));
        assert_eq!(a.sample_seconds, 3600.0);
        assert!(!a.update_frame_clock(now + Duration::from_secs(3600)));
        assert_eq!(
            a.clock.deadline(now + Duration::from_secs(3600)),
            Some(crate::backend::compositor_common::animated_wallpaper::FRAME_INTERVAL)
        );
        a.powered = false;
        assert!(!a.update_frame_clock(now + Duration::from_secs(3601)));
        a.powered = true;
        assert!(a.update_frame_clock(now + Duration::from_secs(7200)));
        assert_eq!(a.sample_seconds, 7200.0);
    }

    #[test]
    fn solar_shared_group_retains_input_while_any_clip_is_visible() {
        let mut a = visibility_wallpaper();
        a.canvases[1].group_key = "left".into();
        a.views.get_mut("left").unwrap().interaction_pending = true;
        a.active_drag = Some(("left".into(), a.canvases[1].canvas.clone()));
        a.update_visibility(&[(100, 0, 100, 100)]);
        assert!(a.views["left"].interaction_pending);
        assert!(a.active_drag.is_some());
        a.canvases.remove(0);
        a.update_visibility(&[(100, 0, 100, 100)]);
        assert!(a.fully_occluded());
        assert!(!a.views["left"].interaction_pending);
        assert!(a.active_drag.is_none());
    }

    #[test]
    fn overview_leaves_room_for_neptune_across_display_shapes() {
        for viewport in [[1920, 1080], [1280, 800], [800, 600], [640, 920]] {
            let navigation = SolarNavigation::default();
            for step in 0..96 {
                let phases = [step as f32 * std::f32::consts::TAU / 96.; 8];
                let p = navigation.projection(viewport, phases);
                let center = p.center(8).unwrap();
                for side in [-1., 1.] {
                    let edge =
                        std::array::from_fn(|i| center[i] + side * p.basis[i] * BODY_RADII[8]);
                    let [x, y] = p.project(edge).unwrap();
                    let [w, h] = viewport.map(f64::from);
                    assert!(x > 0.02 * w && x < 0.98 * w && y > 0. && y < h);
                }
            }
        }
    }

    fn visible_scene() -> SolarView {
        let navigation = SolarNavigation::default();
        SolarView {
            presented: Some(SolarPresented {
                navigation,
                projection: navigation.projection([800, 600], scene_phases(0.0).0),
            }),
            ..Default::default()
        }
    }

    fn show_navigation(a: &mut SolarView, now: Instant, seconds: f64) {
        a.advance_interaction(now);
        a.presented = Some(SolarPresented {
            navigation: a.frame_navigation,
            projection: a
                .frame_navigation
                .projection([800, 600], scene_phases(seconds).0),
        });
    }

    fn multiple_outputs(layout: &str, left_scene: &str, group: &str) -> SolarSystemWallpaper {
        let behavior = crate::config::BehaviorConfig {
            wallpaper_effect: "astronomy".into(),
            wallpaper_astronomy_layout: layout.into(),
            wallpaper_astronomy_scene: "solar-system".into(),
            wallpaper_astronomy_outputs: [
                (
                    "DP-1".into(),
                    crate::config::AstronomyOutputConfig {
                        scene: left_scene.into(),
                        group: group.into(),
                    },
                ),
                (
                    "HDMI-1".into(),
                    crate::config::AstronomyOutputConfig {
                        scene: "solar-system".into(),
                        group: group.into(),
                    },
                ),
            ]
            .into(),
            ..crate::config::Config::default().behavior().clone()
        };
        let screen = (1050, 500);
        let outputs = vec![
            ("DP-1".into(), 0, 0, 400, 300),
            ("HDMI-1".into(), 450, 100, 600, 400),
        ];
        let canvases = SolarSystemWallpaper::resolve_canvases(screen, &outputs, &behavior);
        let mut a = SolarSystemWallpaper {
            layout_screen: screen,
            output_identities: outputs,
            canvases,
            sample_seconds: 125.0,
            ..Default::default()
        };
        for entry in &a.canvases {
            let view = a.views.entry(entry.group_key.clone()).or_default();
            let presented = SolarPresented {
                navigation: view.navigation,
                projection: view
                    .navigation
                    .projection(entry.canvas.size.map(|v| v as u32), scene_phases(0.0).0),
            };
            view.presented = Some(presented);
            a.presentations.push(SolarCanvasPresentation {
                group_key: entry.group_key.clone(),
                draw: entry.canvas.clone(),
                presented,
            });
        }
        a
    }

    #[test]
    fn independent_output_capture_and_zoom_do_not_move_another_solar_view() {
        let mut a = multiple_outputs("independent", "solar-system", "");
        assert_eq!(a.views.len(), 2);
        let left = a.presented_at([20.0, 20.0]).unwrap().group_key.clone();
        let right = a.presented_at([500.0, 120.0]).unwrap().group_key.clone();
        let original_right = a.views[&right].navigation;
        assert!(a.zoom([20.0, 20.0], 3.0));
        assert_ne!(a.views[&left].navigation.panorama, original_right.panorama);
        assert_eq!(a.views[&right].navigation, original_right);
        assert!(a.begin_drag([20.0, 20.0]));
        assert!(a.drag_motion([900.0, 400.0])); // Native capture follows outside the initiating screen.
        assert_eq!(a.active_drag.as_ref().unwrap().0, left);
        assert_eq!(a.views[&right].navigation, original_right);
        assert!(!a.zoom([500.0, 120.0], 1.0)); // No competing wheel gesture during capture.
        a.end_drag(false);
        assert!(a.active_drag.is_none());
        assert_eq!(a.sample_seconds, 125.0);
    }

    #[test]
    fn solar_routing_excludes_other_themes_and_real_desktop_gaps() {
        let mut a = multiple_outputs("independent", "earth", "");
        assert_eq!(a.views.len(), 1);
        for point in [
            [20.0, 20.0],
            [425.0, 200.0],
            [451.0, 80.0],
            [1050.0, 300.0],
            [f64::NAN, 200.0],
        ] {
            assert!(a.presented_at(point).is_none());
            assert!(!a.begin_drag(point));
            assert!(!a.zoom(point, 1.0));
            assert!(!a.leave_closeup_at(point));
        }
        assert!(a.begin_drag([500.0, 120.0]));
        a.abort_drag();
        assert!(a.active_drag.is_none());
    }

    #[test]
    fn mirrored_screens_share_navigation_but_pick_their_own_presented_lens() {
        let mut a = multiple_outputs("mirror", "solar-system", "");
        assert_eq!(a.views.len(), 1);
        let entry = a.presented_at([20.0, 20.0]).unwrap().clone();
        let center = entry.presented.projection.project([0.0; 3]).unwrap();
        let point = [center[0], center[1]];
        assert!(a.begin_drag(point));
        let drag = a.views[&entry.group_key].drag.unwrap();
        assert_eq!(drag.presented.projection.viewport, [400, 300]);
        assert_eq!(drag.candidate, Some(0));
        a.end_drag(true);
        assert_eq!(a.views[&entry.group_key].navigation.focus, Some(0));
        assert!(a.leave_closeup_at([700.0, 300.0]));
        assert_eq!(a.views[&entry.group_key].navigation.focus, None);
        assert_eq!(a.sample_seconds, 125.0);
    }

    #[test]
    fn named_solar_group_spans_its_screens_and_keeps_dead_space_unpickable() {
        let mut a = multiple_outputs("independent", "solar-system", "observatory");
        assert_eq!(a.views.len(), 1);
        let left = a.presented_at([20.0, 20.0]).unwrap();
        let right = a.presented_at([500.0, 120.0]).unwrap();
        assert_eq!(left.group_key, right.group_key);
        assert_eq!(left.draw.origin, right.draw.origin);
        assert_eq!(left.draw.size, [1050.0, 500.0]);
        assert!(!a.begin_drag([425.0, 200.0]));
        assert!(a.zoom([500.0, 120.0], 2.0));
        let changed = a.views.values().next().unwrap().navigation;
        assert_ne!(changed.panorama, PanoramaView::default());
        assert!(a.leave_closeup_at([20.0, 20.0]));
        assert_eq!(
            a.views.values().next().unwrap().navigation,
            SolarNavigation::default()
        );
    }

    #[test]
    fn dated_closeup_keeps_the_selected_body_visible_and_tracks_its_date() {
        let now = SolarEphemeris::at_unix(1_792_195_200.0).unwrap();
        let later = SolarEphemeris::at_unix(1_795_219_200.0).unwrap();
        let mut a = visible_scene();
        a.presented.as_mut().unwrap().projection.centers = Some(now.centers);
        assert!(a.focus_body(3, &scene_phases(0.0).0));
        let viewed =
            a.navigation
                .projection_with_geometry([800, 600], scene_phases(0.0).0, Some(&now));
        assert_eq!(viewed.pick(399.5, 299.5), Some(3));
        assert_eq!(viewed.focus, Some(3));
        let next =
            a.navigation
                .projection_with_geometry([800, 600], scene_phases(20.0).0, Some(&later));
        assert_eq!(next.pick(399.5, 299.5), Some(3));
        assert_ne!(viewed.eye, next.eye);
        assert_eq!(viewed.basis, next.basis);
        // A foreground enlarged neighbour must not steal the selected closeup.
        let mut obstructed = viewed;
        obstructed.centers.as_mut().unwrap()[2] =
            std::array::from_fn(|i| (viewed.eye[i] + now.centers[3][i]) * 0.5);
        assert_eq!(obstructed.pick(399.5, 299.5), Some(3));
        obstructed.focus = None;
        assert_eq!(obstructed.pick(399.5, 299.5), Some(2));
    }

    #[test]
    fn planet_click_enters_its_closeup_and_back_restores_the_overview() {
        let mut a = visible_scene();
        let initial = a.navigation;
        let displayed = a.presented.unwrap().projection;
        let earth = displayed
            .project(body_center(3, &displayed.phases).unwrap())
            .unwrap();
        assert!(a.begin_drag(earth));
        assert_eq!(a.drag.unwrap().candidate, Some(3));
        assert_eq!(a.navigation, initial);
        a.end_drag(true);
        assert_eq!(a.navigation.focus, Some(3));
        assert!(a.navigation.camera.distance < initial.camera.distance);
        assert_eq!(a.overview, Some(initial));
        assert!(a.interaction_pending);
        let now = Instant::now();
        show_navigation(&mut a, now, 20.0);
        let projected = a.presented.unwrap().projection;
        assert_eq!(projected.pick(399.5, 299.5), Some(3));
        assert!(a.focus_body(6, &projected.phases));
        assert_eq!(a.overview, Some(initial));
        assert!(a.leave_closeup());
        assert_eq!(a.navigation, initial);
        assert!(!a.leave_closeup());
    }

    #[test]
    fn cancel_or_drag_release_never_activates_a_planet_candidate() {
        let mut a = visible_scene();
        assert!(a.begin_drag([399.5, 299.5]));
        assert_eq!(a.drag.unwrap().candidate, Some(0));
        assert!(a.drag_motion([470.0, 230.0]));
        let dragged = a.navigation;
        assert!(dragged.orbit.is_some());
        a.end_drag(false);
        assert_eq!(a.navigation, dragged);
        assert_eq!(a.navigation.focus, None);
        assert!(a.overview.is_none());
        assert!(a.drag.is_none());
    }

    #[test]
    fn sky_gesture_rotates_all_rays_retraces_and_ignores_coalescing() {
        let mut a = visible_scene();
        assert!(a.begin_drag([10.0, 10.0]));
        assert!(matches!(a.drag.unwrap().gesture, SolarGesture::Panorama(_)));
        let initial = a.navigation;
        assert!(a.drag_motion([300.0, 170.0]));
        let direct = a.navigation;
        assert_ne!(direct.panorama.matrix(), initial.panorama.matrix());
        assert_eq!(direct.camera, initial.camera);
        assert_eq!(direct.orbit, initial.orbit);
        let old = initial.projection([800, 600], scene_phases(0.0).0);
        let new = direct.projection([800, 600], scene_phases(0.0).0);
        assert_eq!(old.eye, new.eye);
        assert_ne!(old.basis, new.basis);
        for point in [
            [-500.0, 900.0],
            [3000.0, -1400.0],
            [100.0, 50.0],
            [300.0, 170.0],
        ] {
            assert!(a.drag_motion(point));
        }
        assert_eq!(a.navigation, direct);
        assert!(a.drag_motion([10.0, 10.0]));
        assert_eq!(a.navigation, initial);
        a.end_drag(true);
        assert_eq!(a.navigation.focus, None);
    }

    #[test]
    fn focus_orbit_passes_poles_while_its_target_tracks_the_decorative_clock() {
        let now = Instant::now();
        let mut a = visible_scene();
        assert!(a.focus_body(3, &scene_phases(0.0).0));
        show_navigation(&mut a, now, 0.0);
        assert!(a.begin_drag([399.5, 299.5]));
        let distance = a.navigation.camera.distance;
        for point in [
            [399.5, -300.0],
            [-700.0, 300.0],
            [399.5, 1200.0],
            [1800.0, -1200.0],
        ] {
            assert!(a.drag_motion(point));
            let projection = a.navigation.projection([800, 600], scene_phases(30.0).0);
            assert_eq!(projection.pick(399.5, 299.5), Some(3));
            assert!(projection.basis.iter().all(|v| v.is_finite()));
            assert_eq!(a.navigation.camera.distance, distance);
        }
        let before = a.navigation.projection([800, 600], scene_phases(30.0).0);
        let after = a.navigation.projection([800, 600], scene_phases(31.0).0);
        assert_ne!(before.eye, after.eye);
        assert_eq!(before.basis, after.basis);
        a.end_drag(false);
        assert_eq!(a.navigation.focus, Some(3));
    }

    #[test]
    fn pointer_frames_are_coalesced_without_mutating_partial_repair_navigation() {
        let now = Instant::now();
        let mut a = visible_scene();
        assert!(a.begin_drag([10.0, 10.0]));
        let original = a.frame_navigation;
        for x in 20..120 {
            assert!(a.drag_motion([f64::from(x), 50.0]));
        }
        assert_eq!(a.frame_navigation, original);
        assert_eq!(a.interaction_deadline(now), Some(Duration::ZERO));
        assert!(a.advance_interaction(now));
        assert_eq!(a.frame_navigation, a.navigation);
        let displayed = a.frame_navigation;
        assert!(a.drag_motion([300.0, 150.0]));
        assert!(!a.advance_interaction(now + Duration::from_millis(1)));
        assert_eq!(a.frame_navigation, displayed);
        assert_eq!(a.interaction_deadline(now), Some(INTERACTION_INTERVAL));
        assert!(a.advance_interaction(now + INTERACTION_INTERVAL));
        assert_eq!(a.frame_navigation, a.navigation);
        a.end_drag(false);
        assert!(!a.interaction_pending);
        assert_eq!(a.interaction_deadline(now), None);
    }

    #[test]
    fn rejected_grab_and_stationary_release_preserve_an_earlier_pending_pose() {
        let mut a = visible_scene();
        assert!(a.begin_drag([10.0, 10.0]));
        assert!(a.drag_motion([110.0, 90.0]));
        a.end_drag(false);
        let pending = a.navigation;
        let presented = a.presented.unwrap();
        assert!(a.begin_drag([10.0, 10.0]));
        a.abort_drag();
        assert_eq!(a.navigation, pending);
        assert!(a.interaction_pending);
        assert_eq!(a.presented.unwrap().projection, presented.projection);
        assert!(a.begin_drag([10.0, 10.0]));
        assert!(a.drag_motion([10.0, 10.0]));
        a.end_drag(true);
        assert_eq!(a.navigation, pending);
        assert_eq!(a.navigation.focus, None);
    }

    #[test]
    fn pending_focus_never_appears_behind_a_stationary_older_view_grab() {
        let now = Instant::now();
        let mut a = visible_scene();
        assert!(a.focus_body(3, &scene_phases(0.0).0));
        let pending = a.navigation;
        let displayed = a.frame_navigation;
        assert!(a.begin_drag([10.0, 10.0]));
        assert!(!a.advance_interaction(now));
        assert_eq!(a.frame_navigation, displayed);
        assert_eq!(a.navigation, pending);
        assert_eq!(a.interaction_deadline(now), None);
        a.abort_drag();
        assert_eq!(a.navigation, pending);
        assert!(a.advance_interaction(now));

        // A deliberate movement takes over what was actually visible and
        // discards the unpresented focus plus its stale return destination.
        let mut a = visible_scene();
        assert!(a.focus_body(3, &scene_phases(0.0).0));
        assert!(a.begin_drag([10.0, 10.0]));
        assert!(a.drag_motion([100.0, 80.0]));
        assert_eq!(a.navigation.focus, None);
        assert!(a.overview.is_none());
        assert!(a.advance_interaction(now));
        assert_eq!(a.frame_navigation, a.navigation);
        assert!(!a.leave_closeup());
    }

    #[test]
    fn solar_wheel_preserves_the_cursor_ray_across_lenses_and_rolled_views() {
        let phases = scene_phases(0.0).0;
        for viewport in [[480, 900], [800, 600], [3440, 1440]] {
            for closeup in [false, true] {
                let mut a = visible_scene();
                if closeup {
                    assert!(a.focus_body(3, &phases));
                }
                a.navigation
                    .panorama
                    .set_orientation(CelestialRotation::axis_angle([0.0, 0.0, 1.0], 1.3).unwrap());
                let point = [23.25, 32.5];
                let projection = a.navigation.projection(viewport, phases);
                a.presented = Some(SolarPresented {
                    navigation: a.navigation,
                    projection,
                });
                let ray = projection.ray_at(point[0], point[1]).unwrap();
                let original = a.navigation;
                for steps in [1.0, 2.0, -3.0] {
                    assert!(a.zoom(point, steps));
                    let next = a.navigation.projection(viewport, phases);
                    let current = next.ray_at(point[0], point[1]).unwrap();
                    assert!(ray.iter().zip(current).all(|(a, b)| (a - b).abs() < 1e-6));
                    assert_eq!(next.eye, projection.eye);
                    if steps > 0.0 {
                        assert!(next.focal > projection.focal);
                    }
                }
                assert!(
                    (a.navigation.panorama.fov_degrees() - original.panorama.fov_degrees()).abs()
                        < 1e-5
                );
            }
        }
    }

    #[test]
    fn tour_burst_does_not_cancel_an_unpresented_entry_or_return() {
        let mut view = visible_scene();
        let overview = view.navigation;
        let point = [399.5, 299.5];
        assert!(view.wheel_focus(point, 1.));
        let closeup = view.navigation;
        assert!(closeup.focus.is_some());
        assert!(view.wheel_focus(point, 1.));
        assert_eq!(view.navigation, closeup);
        show_navigation(&mut view, Instant::now(), 0.);
        assert!(view.wheel_focus(point, -1.));
        assert!(view.wheel_focus(point, -1.));
        assert_eq!(view.navigation, overview);
    }

    #[test]
    fn tour_wheel_focus_uses_presented_body_and_restores_overview_after_zoom() {
        let mut view = visible_scene();
        let overview = view.navigation;
        let point = [399.5, 299.5];
        assert!(!view.wheel_focus([5., 5.], 1.));
        assert!(view.wheel_focus(point, 1.));
        assert!(view.navigation.focus.is_some());
        let now = Instant::now();
        show_navigation(&mut view, now, 0.);
        assert!(view.zoom(point, 2.));
        assert!(!view.wheel_focus(point, -1.));
        assert!(view.zoom(point, -2.));
        assert!(view.wheel_focus(point, -1.));
        assert_eq!(view.navigation, overview);
    }

    #[test]
    fn zoom_targets_the_active_closeup_and_suspension_retires_pointer_wakes() {
        let mut a = visible_scene();
        let original = a.navigation;
        assert!(a.zoom([10.0, 10.0], 4.0));
        assert!(a.navigation.panorama.fov_degrees() < original.panorama.fov_degrees());
        assert_eq!(a.navigation.camera, original.camera);
        assert!(a.focus_body(5, &scene_phases(0.0).0));
        show_navigation(&mut a, Instant::now(), 0.0);
        let focused = a.navigation;
        assert!(a.zoom([399.5, 299.5], 4.0));
        assert!(a.navigation.camera.distance < focused.camera.distance);
        assert_eq!(a.navigation.panorama, focused.panorama);
        let distance = a.navigation.camera.distance;
        assert!(a.zoom([0.0, 0.0], 3.0));
        assert_eq!(a.navigation.camera.distance, distance);
        assert!(a.navigation.panorama.fov_degrees() < focused.panorama.fov_degrees());
        let valid = a.navigation;
        assert!(!a.zoom([10.0, 10.0], f64::NAN));
        assert_eq!(a.navigation, valid);
        a.suspend_interaction();
        assert!(!a.interaction_pending);
        assert!(a.interaction_after.is_none());
        assert!(a.drag.is_none());
        assert_eq!(a.frame_navigation, a.navigation);
    }

    fn closeup_with_nondefault_overview() -> (SolarView, SolarNavigation, Instant) {
        let now = Instant::now();
        let mut a = visible_scene();
        assert!(a.zoom([10.0, 10.0], 2.0));
        show_navigation(&mut a, now, 0.0);
        let overview = a.navigation;
        assert!(a.focus_body(3, &scene_phases(0.0).0));
        show_navigation(&mut a, now + Duration::from_secs(1), 0.0);
        (a, overview, now + Duration::from_secs(2))
    }

    #[test]
    fn tour_solar_dolly_retargets_without_jumps_and_retires() {
        let (mut view, _, now) = closeup_with_nondefault_overview();
        let point = [399.5, 299.5];
        let before = view.navigation.camera.distance;
        assert!(view.zoom_gesture(point, 4., Some(now)));
        let near = view.navigation.camera.distance;
        let half = now + ZoomMotion::DURATION / 2;
        show_navigation(&mut view, half, 0.);
        let mid = view.frame_navigation.camera.distance;
        assert!(near < mid && mid < before);
        assert!(view.zoom_gesture(point, -4., Some(half)));
        assert_eq!(view.dolly.unwrap().sample(half).0.exp() as f32, mid);
        show_navigation(&mut view, half + ZoomMotion::DURATION, 0.);
        assert!((view.frame_navigation.camera.distance - before).abs() < 1e-5);
        assert_eq!(view.frame_navigation, view.navigation);
        assert!(view.interaction_deadline(half).is_none());
    }

    #[test]
    fn immersive_solar_lens_holds_cursor_ray_during_zoom_and_uses_presented_overview() {
        let now = Instant::now();
        for viewport in [[1920, 1080], [900, 1200]] {
            let mut view = visible_scene();
            let phases = scene_phases(0.).0;
            let point = [18., 64.];
            let projection = view.navigation.projection(viewport, phases);
            view.presented.as_mut().unwrap().projection = projection;
            let ray = projection.ray_at(point[0], point[1]).unwrap();
            assert!(view.zoom_gesture(point, 3., Some(now)));
            for ms in [30, 70, 100] {
                assert!(view.advance_interaction(now + Duration::from_millis(ms)));
                let projection = view.frame_navigation.projection(viewport, phases);
                let actual = projection.ray_at(point[0], point[1]).unwrap();
                for (v, w) in actual.into_iter().zip(ray) {
                    assert!((v - w).abs() < 2e-6, "{v} vs {w}");
                }
                view.presented = Some(SolarPresented {
                    navigation: view.frame_navigation,
                    projection,
                });
            }
            assert!(view.lens.is_some());
            let visible = view.frame_navigation;
            assert!(view.focus_body(0, &phases));
            assert!(view.lens.is_none());
            assert!(view.leave_closeup());
            assert_eq!(view.navigation, visible);
            view.suspend_interaction();
            assert!(view.interaction_deadline(now).is_none());
        }
    }

    #[test]
    fn zoom_does_not_resume_after_drag_or_suspend() {
        let (mut view, _, now) = closeup_with_nondefault_overview();
        let point = [399.5, 299.5];
        assert!(view.zoom_gesture(point, 3., Some(now)));
        show_navigation(&mut view, now + Duration::from_millis(60), 0.);
        assert!(view.dolly.is_some());
        assert!(view.begin_drag(point));
        view.abort_drag();
        assert!(view.dolly.is_some());
        assert!(view.begin_drag(point));
        let distance = view.frame_navigation.camera.distance;
        assert!(view.drag_motion([425., 302.]));
        assert!(view.dolly.is_none());
        view.end_drag(false);
        show_navigation(&mut view, now + Duration::from_secs(1), 0.);
        assert_eq!(view.navigation.camera.distance, distance);
        assert!(view.zoom_gesture(point, 2., Some(now + Duration::from_secs(1))));
        view.suspend_interaction();
        assert!(view.dolly.is_none() && view.lens.is_none());
        assert_eq!(view.navigation, view.frame_navigation);
        assert!(view.interaction_deadline(now).is_none());
    }

    #[test]
    fn drag_after_unpresented_leave_preserves_original_overview() {
        for admitted in [false, true] {
            for origin in [[10.0, 10.0], [399.5, 299.5]] {
                let (mut a, overview, now) = closeup_with_nondefault_overview();
                assert!(a.leave_closeup());
                if admitted {
                    assert!(a.advance_interaction(now));
                    assert_eq!(a.frame_navigation, overview);
                }
                assert!(a.begin_drag(origin));
                assert!(a.drag_motion([origin[0] + 50.0, origin[1] + 30.0]));
                assert_eq!(a.navigation.focus, Some(3));
                assert_eq!(a.overview, Some(overview));
                // More motion and retracing keep the same return destination.
                assert!(a.drag_motion([origin[0] + 100.0, origin[1] - 20.0]));
                assert!(a.drag_motion(origin));
                assert_eq!(a.overview, Some(overview));
                a.end_drag(false);
                assert!(a.leave_closeup());
                assert_eq!(a.navigation, overview);
            }
        }
    }

    #[test]
    fn drag_without_valid_motion_preserves_queued_leave() {
        for action in 0..3 {
            let (mut a, overview, _) = closeup_with_nondefault_overview();
            assert!(a.leave_closeup());
            let frame = a.frame_navigation;
            let after = a.interaction_after;
            assert!(a.begin_drag([10.0, 10.0]));
            if action == 1 {
                assert!(a.drag_motion([10.0, 10.0]));
            } else if action == 2 {
                for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                    assert!(!a.drag_motion([invalid, 10.0]));
                    assert!(!a.drag_motion([10.0, invalid]));
                }
            }
            assert!(!a.drag.unwrap().moved);
            if action == 0 {
                // Same path used when the native grab is refused.
                a.abort_drag();
            } else {
                // Empty-sky release cannot activate a planet candidate.
                a.end_drag(true);
            }
            assert_eq!(a.navigation, overview);
            assert!(a.overview.is_none());
            assert_eq!(a.frame_navigation, frame);
            assert_eq!(a.interaction_after, after);
            assert!(a.interaction_pending);
            assert!(a.drag.is_none());
        }
    }

    #[test]
    fn drag_started_after_presented_leave_stays_in_overview() {
        let (mut a, overview, now) = closeup_with_nondefault_overview();
        assert!(a.leave_closeup());
        show_navigation(&mut a, now, 0.0);
        assert_eq!(a.presented.unwrap().navigation, overview);
        assert!(a.begin_drag([10.0, 10.0]));
        assert!(a.drag_motion([90.0, 60.0]));
        assert_eq!(a.navigation.focus, None);
        assert_ne!(a.navigation.panorama, overview.panorama);
        assert!(a.overview.is_none());
        a.end_drag(false);
        assert!(!a.leave_closeup());
    }

    #[test]
    fn drag_keeps_capture_when_earlier_return_frame_is_presented() {
        let (mut a, overview, now) = closeup_with_nondefault_overview();
        assert!(a.leave_closeup());
        assert!(a.advance_interaction(now));
        assert!(a.begin_drag([10.0, 10.0]));
        // An already-admitted return frame may appear after capture began.
        // Motion still uses the close-up projection saved at press time.
        a.presented = Some(SolarPresented {
            navigation: a.frame_navigation,
            projection: a
                .frame_navigation
                .projection([800, 600], scene_phases(0.0).0),
        });
        assert_eq!(a.presented.unwrap().navigation.focus, None);
        assert!(a.drag_motion([100.0, 80.0]));
        assert_eq!(a.navigation.focus, Some(3));
        assert_eq!(a.overview, Some(overview));
        let moved = a.navigation;
        a.abort_drag();
        assert_eq!(a.navigation, moved);
        assert_eq!(a.overview, Some(overview));
        assert!(a.leave_closeup());
        assert_eq!(a.navigation, overview);
    }

    #[test]
    fn wheel_before_focus_is_presented_targets_the_visible_overview() {
        for admitted in [false, true] {
            let mut a = visible_scene();
            let shown = a.presented.unwrap();
            let earth = shown
                .projection
                .project(body_center(3, &shown.projection.phases).unwrap())
                .unwrap();
            assert!(a.focus_body(3, &shown.projection.phases));
            if admitted {
                assert!(a.advance_interaction(Instant::now()));
                assert_eq!(a.frame_navigation.focus, Some(3));
            }
            assert!(a.zoom(earth, 2.0));
            assert_eq!(a.navigation.focus, None);
            assert_eq!(a.navigation.camera, shown.navigation.camera);
            assert!(a.navigation.panorama.fov_degrees() < shown.navigation.panorama.fov_degrees());
            assert!(a.overview.is_none());
            assert!(a.interaction_pending);
            assert!(!a.leave_closeup());
        }
    }

    #[test]
    fn wheel_before_leave_is_presented_preserves_body_and_overview_return() {
        let mut a = visible_scene();
        let now = Instant::now();
        assert!(a.zoom([10.0, 10.0], 2.0));
        show_navigation(&mut a, now, 0.0);
        let overview = a.navigation;
        assert!(a.focus_body(3, &scene_phases(0.0).0));
        show_navigation(&mut a, now + Duration::from_secs(1), 0.0);
        let shown = a.presented.unwrap();
        assert!(a.leave_closeup());
        assert_eq!(a.navigation, overview);
        assert!(a.zoom([399.5, 299.5], 2.0));
        assert_eq!(a.navigation.focus, Some(3));
        assert!(a.navigation.camera.distance < shown.navigation.camera.distance);
        assert_eq!(a.navigation.panorama, shown.navigation.panorama);
        assert_eq!(a.overview, Some(overview));
        assert!(a.leave_closeup());
        assert_eq!(a.navigation, overview);
    }

    #[test]
    fn wheel_invalid_or_saturated_requests_preserve_pending_focus_transition() {
        for leaving in [false, true] {
            let mut a = visible_scene();
            assert!(a.focus_body(3, &scene_phases(0.0).0));
            if leaving {
                show_navigation(&mut a, Instant::now(), 0.0);
                assert!(a.leave_closeup());
            }
            let pending = a.navigation;
            let overview = a.overview;
            let after = a.interaction_after;
            for steps in [0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                // Finite events on this view are consumed, even at a limit;
                // consumption is independent of whether navigation changes.
                assert_eq!(a.zoom([399.5, 299.5], steps), steps.is_finite());
                assert_eq!(a.navigation, pending);
                assert_eq!(a.overview, overview);
                assert_eq!(a.interaction_after, after);
            }
        }
        let mut a = visible_scene();
        assert!(a.zoom([10.0, 10.0], 1000.0));
        show_navigation(&mut a, Instant::now(), 0.0);
        assert!(a.focus_body(3, &scene_phases(0.0).0));
        let pending = a.navigation;
        let overview = a.overview;
        assert!(a.zoom([10.0, 10.0], 1.0));
        assert_eq!(a.navigation, pending);
        assert_eq!(a.overview, overview);
    }

    #[test]
    fn wheel_same_displayed_focus_accumulates_unpresented_steps() {
        let mut a = visible_scene();
        assert!(a.focus_body(3, &scene_phases(0.0).0));
        show_navigation(&mut a, Instant::now(), 0.0);
        let shown = a.presented.unwrap();
        assert!(a.zoom([399.5, 299.5], 1.0));
        let first = a.navigation.camera.distance;
        assert!(a.zoom([399.5, 299.5], 1.0));
        assert!(a.navigation.camera.distance < first);
        let mut expected = shown.navigation.camera;
        assert!(expected.zoom_body(3, 2.0));
        assert!((a.navigation.camera.distance - expected.distance).abs() < 0.00001);
        assert_eq!(a.navigation.focus, shown.navigation.focus);
        assert_eq!(a.frame_navigation, shown.navigation);
    }
    #[test]
    fn optional_material_polling_is_frozen_during_partial_damage() {
        let mut polls = 0;
        assert_eq!(
            SolarSystemWallpaper::poll_material(false, || {
                polls += 1;
                42
            }),
            None
        );
        assert_eq!(polls, 0);
        assert_eq!(
            SolarSystemWallpaper::poll_material(true, || {
                polls += 1;
                42
            }),
            Some(42)
        );
        assert_eq!(polls, 1);
    }

    #[test]
    fn cancelled_earth_detail_retries_when_focused_again() {
        let mut a = SolarSystemWallpaper::default();
        let base = glow::NativeTexture(std::num::NonZeroU32::new(1).unwrap());
        a.earth_texture = Some(base);
        a.views
            .entry("test".into())
            .or_default()
            .frame_navigation
            .focus = Some(3);
        a.earth_detail_requested = true;
        a.earth_pending = Some(wallpaper::DeferredWallpaperLoad::new(|_| {
            panic!("cancelling a queued Earth detail must not start its decode")
        }));
        assert!(!a.needs_earth_detail());

        // Switching away drops this unadopted request. Returning starts with
        // an overview; focusing Earth again must be able to retry the detail.
        a.cancel_earth_load();
        a.views.clear();
        assert!(a.earth_pending.is_none());
        assert!(!a.earth_detail_requested);
        assert_eq!(a.earth_texture, Some(base));
        assert!(!a.needs_earth_detail());
        a.views
            .entry("test".into())
            .or_default()
            .frame_navigation
            .focus = Some(3);
        assert!(a.needs_earth_detail());
    }

    #[test]
    fn completed_earth_detail_attempts_remain_throttled_across_activation() {
        // Both a successful high-resolution adoption and a terminal failure
        // clear the pending slot. Neither should trigger repeated I/O merely
        // because the user switches scenes; the displayed texture is retained.
        for texture_id in [1, 2] {
            let mut a = SolarSystemWallpaper::default();
            let retained = glow::NativeTexture(std::num::NonZeroU32::new(texture_id).unwrap());
            a.earth_texture = Some(retained);
            a.earth_detail_requested = true;
            a.views
                .entry("test".into())
                .or_default()
                .frame_navigation
                .focus = Some(3);
            a.cancel_earth_load();
            assert!(a.earth_detail_requested);
            assert_eq!(a.earth_texture, Some(retained));
            assert!(!a.needs_earth_detail());
        }
    }

    #[test]
    fn earth_detail_waits_for_base_load_and_a_focused_view() {
        let mut a = SolarSystemWallpaper::default();
        assert!(!a.needs_earth_detail());
        a.views
            .entry("test".into())
            .or_default()
            .frame_navigation
            .focus = Some(3);
        a.earth_pending = Some(wallpaper::DeferredWallpaperLoad::new(|_| None));
        assert!(!a.needs_earth_detail());
        a.cancel_earth_load();
        assert!(!a.earth_detail_requested);
        assert!(a.needs_earth_detail());
    }

    #[test]
    fn scientific_start_defers_lroc_until_the_first_illustrative_frame() {
        let mut a = SolarSystemWallpaper::default();
        let moon = PLANET_MAPS
            .iter()
            .position(|&(_, body)| body == CelestialBody::Moon)
            .unwrap();
        // Simulate retained maps from an earlier activation, except for LROC.
        for (i, map) in a.planets.iter_mut().enumerate() {
            if i != moon {
                map.texture = std::num::NonZeroU32::new(i as u32 + 1).map(glow::NativeTexture);
            }
        }
        a.scientific = true;
        a.request_planet_maps();
        assert_eq!(a.planet_requested, std::array::from_fn(|i| i != moon));
        assert!(a.planets[moon].pending.is_none());
        a.scientific = false;
        a.texture_max_edge = 2048;
        a.request_planet_maps();
        assert!(a.planet_requested[moon]);
        assert_eq!(a.take_materials().len(), PLANET_MAPS.len() - 1);
        assert!(!a.planet_requested.contains(&true));
        assert!(a.planets[moon].pending.is_none());
    }

    #[test]
    fn optional_handles_invalidate_bar_identity_and_release_once() {
        let mut a = SolarSystemWallpaper::default();
        let earth = glow::NativeTexture(std::num::NonZeroU32::new(1).unwrap());
        let cloud = glow::NativeTexture(std::num::NonZeroU32::new(2).unwrap());
        let sky = glow::NativeTexture(std::num::NonZeroU32::new(3).unwrap());
        a.earth_texture = Some(earth);
        let old = a.bar_metric_source().0;
        a.cloud_texture = Some(cloud);
        assert_ne!(a.bar_metric_source().0, old);
        let old = a.bar_metric_source().0;
        a.sky_texture = Some(sky);
        assert_ne!(a.bar_metric_source().0, old);
        a.cloud_pending = Some(wallpaper::DeferredWallpaperLoad::new(|_| None));
        a.sky_pending = Some(wallpaper::DeferredWallpaperLoad::new(|_| None));
        assert_eq!(a.take_materials(), vec![earth, cloud, sky]);
        assert!(a.take_materials().is_empty());
        assert!(a.earth_pending.is_none() && a.cloud_pending.is_none() && a.sky_pending.is_none());
    }
    #[test]
    fn partial_damage_reuses_frozen_spin_uniforms() {
        let mut a = SolarSystemWallpaper::default();
        a.spin_clock.sample(0.0, 718.035);
        a.spin_clock.sample(1.0, 718.035);
        a.frame_changed = true;
        a.sample_spin_for_frame();
        let held = scene_spin_phases(a.sample_spin_seconds);
        a.spin_clock.sample(1.01, 718.035);
        a.frame_changed = false;
        a.sample_spin_for_frame();
        assert_eq!(scene_spin_phases(a.sample_spin_seconds), held);
        a.frame_changed = true;
        a.sample_spin_for_frame();
        assert_ne!(scene_spin_phases(a.sample_spin_seconds), held);
    }
    #[test]
    fn disabled_and_failed_states_stop_wakes() {
        let mut a = SolarSystemWallpaper::default();
        assert_eq!(a.deadline(Instant::now()), None);
        a.enabled = true;
        assert_eq!(a.deadline(Instant::now()), Some(Duration::ZERO));
        a.failed = true;
        assert_eq!(a.deadline(Instant::now()), None);
    }
    #[test]
    fn sleeping_outputs_only_poll_power_and_active_frames_are_capped() {
        let now = Instant::now();
        let mut a = SolarSystemWallpaper {
            enabled: true,
            last_power_query: Some(now),
            ..Default::default()
        };
        assert_eq!(a.deadline(now), Some(POWER_QUERY_INTERVAL));
        a.clock.set_paused(false);
        assert!(a.clock.tick(now));
        assert_eq!(
            a.deadline(now),
            Some(crate::backend::compositor_common::animated_wallpaper::FRAME_INTERVAL)
        );
        assert!(!a.clock.tick(now + Duration::from_millis(1)));
        a.clock.set_paused(true);
        assert_eq!(a.deadline(now), Some(POWER_QUERY_INTERVAL));
    }
    #[test]
    fn camera_identity_changes_without_resetting_animation_time() {
        let mut a = SolarSystemWallpaper {
            enabled: true,
            powered: true,
            sample_seconds: 125.0,
            ..Default::default()
        };
        let old = a.bar_metric_source();
        assert!(old.1);
        let view = a.views.entry("test".into()).or_default();
        assert!(view.navigation.camera.delta(0.3, 0.1, 1.0));
        view.frame_navigation = view.navigation;
        assert_ne!(a.bar_metric_source().0, old.0);
        assert_eq!(a.sample_seconds, 125.0);
    }
}
