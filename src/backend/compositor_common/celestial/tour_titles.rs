//! A brief identification after the camera settles. Keep text out of both
//! cached materials, so a change of destination cannot dissolve two names
//! into each other and a title fade never re-shades the planet.
use super::super::{
    animated_wallpaper::AstronomyDraw, celestial_catalog::BODIES, deep_sky::DEEP_SKY_TARGETS,
    sky_catalog::FIELDS, wallpaper::wallpaper_fade,
};
use super::{
    CelestialWallpapers, WallpaperImageData, WallpaperMode, gl_material, sky_labels, wallpaper,
};
use crate::{backend::compositor_font, config::CONFIG};
use glow::HasContext;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::TryRecvError,
};
use std::time::{Duration, Instant};

type Clip = (i32, i32, i32, i32);
const FRAME: Duration = Duration::from_millis(16);
const HOLD_END: Duration = Duration::from_millis(3800);
const END: Duration = Duration::from_millis(4700);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Subject {
    Body(usize),
    System,
    Galaxy,
    Field(usize),
}

impl Subject {
    fn lines(self) -> [String; 3] {
        match self {
            Self::Body(i) => {
                let b = &BODIES[i];
                [
                    b.name.to_uppercase(),
                    b.name_zh.into(),
                    format!("平均半径约  {:.0} km", b.radius_km),
                ]
            }
            Self::System => [
                "SOLAR SYSTEM".into(),
                "太阳系".into(),
                "八大行星   ·   非等比示意".into(),
            ],
            Self::Galaxy => [
                "MILKY WAY".into(),
                "银河系".into(),
                format!("全天星图   ·   {} 个深空目标", FIELDS.len()),
            ],
            Self::Field(i) => {
                let (_, en, zh, code) = FIELDS[i];
                let d = DEEP_SKY_TARGETS[i].distance_ly();
                let distance = if d >= 1e6 {
                    format!("{:.0} 万", d / 1e4)
                } else {
                    format!("{d:.0} ")
                };
                [
                    format!("{}   /   {code}", en.to_uppercase()),
                    zh.into(),
                    format!("距太阳约  {distance}光年"),
                ]
            }
        }
    }
}

/// Physical pixels occupied by the longest plate credit for this canvas,
/// including its bottom margin and feather. Match the reflow breakpoints
/// in cosmic_sky.glsl. Reserve one stable band across the entire catalogue.
fn credit_band(subject: Subject, [width, height]: [i32; 2]) -> i32 {
    if !matches!(subject, Subject::Field(_)) {
        return 0;
    }
    if height < 240 {
        match width {
            720.. => 56,
            380.. => 70,
            304.. => 84,
            _ => 98,
        }
    } else {
        match width {
            900.. => 95,
            480.. => 112,
            390.. => 129,
            _ => 146,
        }
    }
}

/// Ink occupies the middle half of the title texture. Keep it above the
/// credit and away from the central object. On a short display the upper
/// left has more room than the gap between the centre and the credit.
fn title_lift(subject: Subject, size: [i32; 2], texture_height: i32) -> i32 {
    let band = credit_band(subject, size);
    if band == 0 {
        return 0;
    }
    let lower = (band - texture_height / 4).max(0);
    let top = texture_height * 3 / 4;
    if lower + top > size[1] / 2 {
        (size[1] - top - size[1] / 24).max(0)
    } else {
        lower
    }
}

fn rasterize(
    subject: Subject,
    size: [i32; 2],
    font: &str,
    cancel: &AtomicBool,
) -> Option<WallpaperImageData> {
    if size[0] <= 0 || size[1] <= 0 {
        return None;
    }
    let scale = (size[1] as f32 / 920.)
        .min(size[0] as f32 / 820.)
        .clamp(0.45, 3.0);
    let px = |n: f32| (n * scale).round() as usize;
    let left = px(81.);
    let height = px(320.);
    let lift = title_lift(subject, size, height as i32);
    let band = credit_band(subject, size);
    let mut width = 0;
    let mut rows = Vec::new();
    let gold = [255, 208, 139, 255];
    for (line, (pitch, x, y, color)) in subject.lines().iter().zip([
        (22., 60., 99., gold),
        (64., 0., 148., [255, 255, 255, 255]),
        (25., 0., 201., [222, 234, 242, 255]),
    ]) {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let spaced;
        let label = if x > 0. {
            spaced = line
                .chars()
                .flat_map(|ch| [ch, '\u{200a}'])
                .collect::<String>();
            &spaced
        } else {
            line
        };
        let x = left + px(x);
        let available = (size[0] as usize).saturating_sub(x + px(16.));
        let render =
            |text| compositor_font::render_ui_text_to_rgba(text, font, pitch * scale, [255; 4]);
        let mut raster = render(label);
        if raster.1 as usize > available && label != line {
            // Drop decorative tracking before sacrificing any letters of
            // the name or catalogue number on a narrow portrait output.
            raster = render(line);
        }
        let (rgba, w, h) = raster;
        let (w, h) = (w as usize, h as usize);
        let y = px(y).saturating_sub(h / 2);
        if w == 0 || h == 0 || w > available || y + h > height {
            return None;
        }
        let top = lift + (height - y) as i32;
        if top > size[1] || top - (h as i32) < band {
            return None;
        }
        width = width.max(x + w + px(150.));
        rows.push((rgba, w, h, x, y, color));
    }
    let mut pixels = vec![0u8; width * height * 4];
    for (rgba, w, h, x, y, mut ink) in rows {
        for j in 0..h {
            let start = ((y + j) * width + x) * 4;
            for (i, p) in pixels[start..start + 4 * w].chunks_exact_mut(4).enumerate() {
                ink[3] = rgba[(j * w + i) * 4 + 3];
                if ink[3] > 0 {
                    p.copy_from_slice(&ink);
                }
            }
        }
    }
    for j in px(98.)..px(98.) + px(2.).max(1) {
        for i in left..left + px(44.) {
            let idx = (j * width + i) * 4;
            pixels[idx..idx + 4].copy_from_slice(&gold);
        }
    }
    Some(WallpaperImageData {
        width: width as u32,
        height: height as u32,
        rgba: pixels.into(),
        mode: WallpaperMode::Stretch,
    })
}

// Sleep through the hold, then stop entirely. A reduced-motion user only
// needs one wake, to remove the identification.
fn timing(elapsed: Duration, motion: bool) -> (f32, Option<Duration>) {
    if elapsed >= END {
        return (0., None);
    }
    if !motion {
        return (1., Some(END - elapsed));
    }
    if elapsed < Duration::from_millis(480) {
        (wallpaper_fade(elapsed.as_secs_f32() / 0.48), Some(FRAME))
    } else if elapsed < HOLD_END {
        (1., Some(HOLD_END - elapsed))
    } else {
        (
            wallpaper_fade((END - elapsed).as_secs_f32() / 0.9),
            Some(FRAME),
        )
    }
}

#[derive(Default)]
pub(super) struct Title {
    shown: Option<(Subject, Clip)>,
    pending: Option<wallpaper::DeferredWallpaperLoad>,
    started: Option<Instant>,
    next: Option<Instant>,
    opacity: f32,
    texture: Option<(glow::Texture, u32, u32)>,
    program: Option<glow::Program>,
}

impl CelestialWallpapers {
    fn title_subject(&self) -> Option<(Subject, AstronomyDraw)> {
        let t = self.tour.as_ref()?;
        if self.transition.active() || t.view.wallpaper_galaxy_guide != "atlas" {
            return None;
        }
        let a = &self.astronomy_wallpaper;
        let s = &self.solar_system_wallpaper;
        let a_visible = a.tour_visible();
        let s_visible = s.tour_visible();
        let c = a
            .tour_canvases()
            .filter(|_| a_visible)
            .chain(s.tour_canvases().filter(|_| s_visible))
            .find(|c| c.connector == t.connector)?;
        // Portrait and short outputs may still fit the entire caption.
        // Let the rasterizer decide from the real glyph and credit bounds.
        let subject = match c.scene.as_str() {
            "solar-system" => match s.settled_focus(&c.group_key)? {
                Some(i) if usize::from(i) < BODIES.len() => Subject::Body(i.into()),
                _ => Subject::System,
            },
            "galaxy" => match a.settled_field(&c.group_key)? {
                Some(i) if usize::from(i) < FIELDS.len() => Subject::Field(i.into()),
                _ => Subject::Galaxy,
            },
            id => Subject::Body(BODIES.iter().position(|b| b.id == id)?),
        };
        Some((subject, c.canvas.clone()))
    }

    /// Only clicks left over after navigation can toggle identification.
    /// Hiding follows this tour, including scene changes. Tapping an already
    /// clean scene replays its title even if the automatic hold has expired.
    pub(super) fn tap_tour_title(&mut self, clip: Clip) {
        let Some((subject, canvas)) = self.title_subject() else {
            return;
        };
        if canvas.clip != clip {
            return;
        }
        if let Some(tour) = &mut self.tour {
            tour.titles_hidden = self.title.showing(subject, clip);
            self.title.suspend();
            self.needs_render = true;
        }
    }

    pub(super) fn draw_title(
        &mut self,
        gl: &glow::Context,
        quad: glow::VertexArray,
        repair: Option<Clip>,
    ) {
        let enabled = self.tour.as_ref().is_some_and(|t| !t.titles_hidden);
        let Some((subject, canvas)) = enabled.then(|| self.title_subject()).flatten() else {
            self.title.suspend();
            self.title.release_texture(gl);
            return;
        };
        let title = &mut self.title;
        if repair.is_none() {
            let motion = self.tour.as_ref().is_some_and(|t| t.motion_enabled());
            title.update(gl, subject, canvas.clip, motion);
        }
        if title.shown != Some((subject, canvas.clip)) || title.opacity <= 0. {
            return;
        }
        let Some((x, y, w, h)) = canvas.repair_clip(repair) else {
            return;
        };
        let (Some((tex, tw, th)), Some(program)) = (title.texture, title.program) else {
            return;
        };
        unsafe {
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(x, y, w, h);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.bind_vertex_array(Some(quad));
            gl.use_program(Some(program));
            let loc = |name| gl.get_uniform_location(program, name);
            let sx = 2. / self.screen_w as f32;
            let sy = 2. / self.screen_h as f32;
            let size = [canvas.clip.2, canvas.clip.3];
            let lift = title_lift(subject, size, th as i32);
            gl.uniform_4_f32(
                loc("rect").as_ref(),
                canvas.clip.0 as f32 * sx - 1.,
                (canvas.clip.1 + lift) as f32 * sy - 1.,
                tw as f32 * sx,
                th as f32 * sy,
            );
            gl.uniform_1_f32(
                loc("credit_end").as_ref(),
                (credit_band(subject, size) - lift) as f32 / th as f32,
            );
            gl.uniform_1_f32(loc("opacity").as_ref(), title.opacity);
            gl.uniform_1_i32(loc("ink").as_ref(), 0);
            sky_labels::with_premultiplied_blend(gl, || gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4));
            gl.bind_vertex_array(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.use_program(None);
            if let Some((x, y, w, h)) = repair {
                gl.scissor(x, y, w, h)
            } else {
                gl.disable(glow::SCISSOR_TEST)
            }
        }
    }
}

impl Title {
    fn showing(&self, subject: Subject, clip: Clip) -> bool {
        self.shown == Some((subject, clip)) && self.next.is_some()
    }

    pub(super) fn deadline(&self, now: Instant) -> Option<Duration> {
        self.next.map(|next| next.saturating_duration_since(now))
    }
    pub(super) fn due(&self) -> bool {
        self.deadline(Instant::now()) == Some(Duration::ZERO)
    }
    pub(super) fn suspend(&mut self) {
        self.shown = None;
        self.pending = None;
        self.started = None;
        self.next = None;
        self.opacity = 0.;
    }
    fn release_texture(&mut self, gl: &glow::Context) {
        if let Some((t, ..)) = self.texture.take() {
            unsafe { gl.delete_texture(t) }
        }
    }
    pub(super) unsafe fn cleanup(&mut self, gl: &glow::Context) {
        self.suspend();
        self.release_texture(gl);
        if let Some(p) = self.program.take() {
            unsafe { gl.delete_program(p) }
        }
    }
    fn update(&mut self, gl: &glow::Context, subject: Subject, clip: Clip, motion: bool) {
        let now = Instant::now();
        if self.shown != Some((subject, clip)) {
            self.suspend();
            self.release_texture(gl);
            self.shown = Some((subject, clip));
            let font = CONFIG.load().system_ui_font().to_owned();
            self.pending = Some(wallpaper::DeferredWallpaperLoad::new(move |cancel| {
                rasterize(subject, [clip.2, clip.3], &font, cancel)
            }));
        } else if self.next.is_none_or(|next| next > now) {
            return;
        }
        self.next = None;
        if let Some(load) = &self.pending {
            let result = load.try_recv();
            if matches!(result, Err(TryRecvError::Empty)) {
                self.next = Some(now + FRAME);
                return;
            }
            self.pending = None;
            let Ok(data) = result else { return };
            if self.program.is_none() {
                self.program = unsafe {
                    super::gl_shader_cache::create_or_load_program(
                        gl,
                        "celestial_tour_titles",
                        VERTEX,
                        FRAGMENT,
                    )
                }
                .map_err(|e| log::warn!("Tour title unavailable: {e}"))
                .ok();
            }
            if self.program.is_none() {
                return;
            }
            self.texture = gl_material::upload_wallpaper_texture(gl, &data);
            if self.texture.is_none() {
                return;
            }
            self.started = Some(now);
        }
        if let Some(start) = self.started {
            let (opacity, delay) = timing(now.duration_since(start), motion);
            self.opacity = opacity;
            self.next = delay.map(|d| now + d);
            if delay.is_none() {
                self.release_texture(gl)
            }
        }
    }
}

const VERTEX: &str = r#"#version 330 core
uniform vec4 rect;
out vec2 uv;
void main() {
    vec2 p = vec2(gl_VertexID & 1, (gl_VertexID >> 1) & 1);
    uv = vec2(p.x, 1.0-p.y);
    gl_Position = vec4(rect.xy + rect.zw*p, 0., 1.);
}"#;

const FRAGMENT: &str = r#"#version 330 core
uniform sampler2D ink;
uniform float opacity;
uniform float credit_end;
in vec2 uv;
out vec4 frag_color;
void main() {
    vec4 glyph = texture(ink,uv);
    // Feather into the image on bright limbs. Leave the lowermost strip
    // untouched for source credits printed on the deep sky plates.
    float shade = 0.62 * (1.-smoothstep(0.42,1.,uv.x))
                   * (1.-smoothstep(0.12,0.46,abs(uv.y-0.46)));
    vec2 d = vec2(0.,1.5)/vec2(textureSize(ink,0));
    shade += (1.-shade)*0.72*texture(ink,uv-d).a;
    shade *= smoothstep(credit_end, credit_end+0.075, 1.-uv.y);
    frag_color = opacity*vec4(glyph.rgb*glyph.a,glyph.a+(1.-glyph.a)*shade);
}"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_identifications_leave_the_credit_band_and_the_centre_clear() {
        let subject = Subject::Field(4);
        for (size, band, th) in [
            ([320, 180], 84, 144),
            ([480, 200], 70, 144),
            ([720, 230], 56, 144),
            ([320, 240], 146, 144),
            ([390, 844], 129, 152),
            ([640, 360], 112, 144),
            ([1280, 800], 95, 278),
            ([1920, 1080], 95, 376),
            ([1080, 1920], 95, 421),
        ] {
            assert_eq!(credit_band(subject, size), band);
            let lift = title_lift(subject, size, th);
            let bottom = lift + th / 4;
            let top = lift + th * 3 / 4;
            assert!(bottom >= band && top <= size[1], "{size:?}");
            assert!(top <= size[1] / 2 || bottom >= size[1] / 2, "{size:?}");
            for other in [Subject::Galaxy, Subject::System, Subject::Body(3)] {
                assert_eq!(credit_band(other, size), 0);
                assert_eq!(title_lift(other, size, th), 0);
            }
        }
    }

    #[test]
    fn empty_or_unusable_title_surfaces_do_not_start_a_partial_caption() {
        let cancel = AtomicBool::new(false);
        for size in [[-1, 200], [1920, 0], [0, 0]] {
            assert!(rasterize(Subject::Field(0), size, "sans", &cancel).is_none());
        }
        cancel.store(true, Ordering::Release);
        assert!(rasterize(Subject::Galaxy, [1280, 800], "sans", &cancel).is_none());
    }

    #[test]
    fn tour_identifications_use_the_physical_catalogues() {
        assert_eq!(Subject::Body(3).lines()[1], "地球");
        assert_eq!(Subject::Body(3).lines()[2], "平均半径约  6371 km");
        for (i, field) in FIELDS.iter().enumerate() {
            let lines = Subject::Field(i).lines();
            assert!(lines[0].ends_with(field.3));
            assert_eq!(lines[1], field.2);
        }
        assert_eq!(Subject::Field(0).lines()[2], "距太阳约  1400 光年");
        assert_eq!(Subject::Field(4).lines()[2], "距太阳约  250 万光年");
    }
    #[test]
    fn only_a_live_identification_on_its_own_display_can_be_dismissed() {
        let clip = (0, 0, 1280, 800);
        let mut title = Title {
            shown: Some((Subject::System, clip)),
            next: Some(Instant::now()),
            ..Default::default()
        };
        assert!(title.showing(Subject::System, clip));
        assert!(!title.showing(Subject::Galaxy, clip));
        assert!(!title.showing(Subject::System, (1280, 0, 1280, 800)));
        title.next = None;
        assert!(!title.showing(Subject::System, clip));
        title.suspend();
        assert!(!title.due() && title.shown.is_none());
    }

    #[test]
    fn title_wakes_only_for_fades_and_removal() {
        assert_eq!(timing(Duration::ZERO, false), (1., Some(END)));
        assert_eq!(timing(Duration::ZERO, true), (0., Some(FRAME)));
        let hold = Duration::from_secs(2);
        assert_eq!(timing(hold, true), (1., Some(HOLD_END - hold)));
        assert!(timing(END - FRAME, true).0 < 0.01);
        for motion in [true, false] {
            assert_eq!(timing(END, motion), (0., None))
        }
    }
}
