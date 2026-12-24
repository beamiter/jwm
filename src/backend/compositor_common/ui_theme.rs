//! Backend-neutral look-and-feel for the compositor's own surfaces.
//!
//! Every panel JWM draws itself — the debug HUD, the modal system-UI card, the
//! toast stack and the volume/brightness OSD — used to carry Material tones
//! hardcoded at each draw site in both compositors. This module turns that into
//! one switchable palette so a second design language can exist beside Material
//! without either backend growing its own opinion.
//!
//! Seven themes ship today, chosen by `appearance.ui_theme`:
//!
//! * [`UiTheme::Glass`] (default) — Apple's light frosted glass ("毛玻璃"),
//!   the material iOS and macOS use for folders, sheets and Control Center: a
//!   luminous sheet that *lifts* what is behind it, with continuous (squircle)
//!   corners, a beveled edge that refracts the backdrop, and a rim hairline
//!   all the way around. Depth comes from the optics, so the shadow is nearly
//!   absent.
//! * [`UiTheme::GlassDark`] — the same optics with a graphite veil, for people
//!   who want frosted panels without a light UI.
//! * [`UiTheme::Aurora`] — the glass optics under a deep indigo veil with an
//!   aurora-teal rim and richer chroma: tinted glass rather than neutral.
//! * [`UiTheme::Material`] — the original elevated surfaces: near-opaque dark
//!   cards separated from the desktop by a drop shadow.
//! * [`UiTheme::Nord`] — flat cards in the Nord palette: Polar Night surfaces
//!   under Snow Storm inks.
//! * [`UiTheme::TokyoNight`] — flat cards in the Tokyo Night palette: a
//!   near-black indigo ground under periwinkle inks.
//! * [`UiTheme::Paper`] — a light flat material: warm off-white opaque cards
//!   with dark ink, for desktops where frost is unwanted but Material's dark
//!   cards are too heavy.
//!
//! The glass themes carry a [`GlassParams`] block; the flat themes' is `None`,
//! which is also how a renderer decides whether it needs a backdrop capture at
//! all.
//!
//! One surface does not take those params as written: the status bar, which is
//! thin and always on screen rather than a summoned card, draws through
//! [`GlassParams::for_status_bar`], tints at [`STATUS_BAR_GLASS_TINT_ALPHA`]
//! and rounds its sheet through [`UiPalette::status_bar_sheet_radius`] rather
//! than with the window radius its pixmap uses.

use crate::backend::common_define::{ArgbColor, ColorScheme};
use xbar_core::shell_palette::ShellPalette;

/// Which design language the compositor's own surfaces follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum UiTheme {
    /// Material elevation: opaque surface plus drop shadow.
    Material,
    /// Apple's light frosted glass over a blurred backdrop.
    #[default]
    Glass,
    /// The same optics, tinted dark.
    GlassDark,
    /// The glass optics under an indigo veil with an aurora-teal rim.
    Aurora,
    /// Flat Nord: Polar Night surfaces, Snow Storm inks.
    Nord,
    /// Flat Tokyo Night: indigo ground, periwinkle inks.
    TokyoNight,
    /// Flat light material: off-white cards, dark ink.
    Paper,
}

impl UiTheme {
    /// Parse `appearance.ui_theme`. Unknown values fall back to the default
    /// ([`UiTheme::Glass`]), which matches how the rest of the config treats
    /// an unrecognized choice: the validator reports it, the compositor still
    /// starts.
    pub(crate) fn from_config(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "material" => Self::Material,
            "glass-dark" | "glass_dark" => Self::GlassDark,
            "aurora" | "glass-aurora" | "glass_aurora" => Self::Aurora,
            "nord" => Self::Nord,
            "tokyo-night" | "tokyo_night" | "tokyonight" => Self::TokyoNight,
            "paper" | "light" => Self::Paper,
            "glass" | "glass-light" | "glass_light" | "acrylic" | "frosted" => Self::Glass,
            _ => Self::default(),
        }
    }

    /// The tones, metrics and glass parameters for this theme.
    pub(crate) fn palette(self) -> &'static UiPalette {
        match self {
            Self::Material => &MATERIAL,
            Self::Glass => &GLASS,
            Self::GlassDark => &GLASS_DARK,
            Self::Aurora => &AURORA,
            Self::Nord => &NORD,
            Self::TokyoNight => &TOKYO_NIGHT,
            Self::Paper => &PAPER,
        }
    }

    /// True when surfaces sample a blurred copy of the scene, so the renderer
    /// must keep the blur FBO chain alive even with window blur switched off.
    pub(crate) fn needs_backdrop(self) -> bool {
        self.palette().glass.is_some()
    }
}

/// The active theme, read from the live config.
pub(crate) fn theme() -> UiTheme {
    UiTheme::from_config(crate::config::CONFIG.load().ui_theme())
}

/// The active theme's palette.
pub(crate) fn palette() -> &'static UiPalette {
    theme().palette()
}

/// Strength of the tab bar's hover chip relative to the focused cell's: the
/// hovered cell takes the same chip fill and accent wash at this scale, so
/// the pointer's target reads as raised without competing with the focus
/// indicator. The palette carries no hover token of its own — only
/// [`UiPalette::selection_alpha`] — and one shared scale keeps the two
/// compositors' bars pixel-identical.
pub(crate) const TAB_HOVER_ALPHA_SCALE: f32 = 0.5;

/// Screenshot toolbar hover wash; same scale as the tab strip so both chrome
/// families raise the pointer target identically.
pub(crate) const TOOLBAR_HOVER_ALPHA_SCALE: f32 = TAB_HOVER_ALPHA_SCALE;

const METER_GOOD: [f32; 4] = [0.31, 0.85, 0.55, 0.95];
const METER_WARN: [f32; 4] = [0.98, 0.75, 0.29, 0.95];
const METER_BAD: [f32; 4] = [0.95, 0.42, 0.45, 0.95];
const METER_OVER: [f32; 4] = [0.35, 0.78, 0.95, 0.95];
const URGENCY_CRITICAL: [f32; 4] = [0.95, 0.30, 0.30, 1.0];
const URGENCY_LOW: [f32; 4] = [0.45, 0.50, 0.62, 1.0];
const URGENCY_NORMAL: [f32; 4] = [0.55, 0.62, 0.90, 1.0];
const CAPTURE_ACCENT: [f32; 4] = [0.30, 0.55, 1.0, 0.12];
const RECORDING_LIVE: [f32; 4] = [1.0, 0.2, 0.12, 0.95];

/// How much of the bar's tint covers the solid-glass sheet drawn under the
/// status bar.
///
/// The bar is the one surface JWM frosts that it does not also paint: the
/// client owns its own background, and every bar in `bars/` washes
/// `xbar_core::glass::DEFAULT_BACKGROUND_OPACITY` (0.55) of its theme colour
/// over whatever the compositor put behind it. That veil is deliberate — it is
/// what holds the bar's own text at contrast on an arbitrary wallpaper — so the
/// compositor's tint is only the *hue* of the sheet, not its opacity. Stacking
/// the panels' stronger coverage under a 0.55 client wash would hide most of
/// the backdrop and the sheet would read as a muddy stripe rather than glass.
///
/// Both backends read this, so the two compositors' bars stay identical.
pub(crate) const STATUS_BAR_GLASS_TINT_ALPHA: f32 = 0.08;

/// Most of the bar's height the solid-glass sheet's corner radius may spend.
///
/// Below one half the corners cannot meet, which is the whole point: see
/// [`UiPalette::status_bar_sheet_radius`].
pub(crate) const STATUS_BAR_SHEET_RADIUS_HEIGHT_FRACTION: f32 = 0.45;

/// Extra knobs the frosted-glass surface shader needs. All of them are uniform
/// inputs; a renderer that cannot supply a backdrop texture falls back to the
/// plain [`UiPalette`] fills.
///
/// The set models a *thick sheet of glass* rather than a translucent rectangle,
/// which is what separates Apple's material from a plain blur: the sheet has a
/// beveled edge that bends light ([`refraction`](Self::refraction)), a hairline
/// where that bevel meets the air ([`rim_intensity`](Self::rim_intensity)), and
/// continuous corners rather than circular ones
/// ([`corner_exponent`](Self::corner_exponent)).
#[derive(Debug, Clone, Copy)]
pub(crate) struct GlassParams {
    /// Kawase levels to run for the backdrop. Apple's material is blurred far
    /// past legibility of the content behind it, so this runs deeper than the
    /// per-window frost. Both compositors build a six-level chain and clamp to
    /// it; this is the chrome's own dial, independent of the client blur
    /// strength a user may have turned down for cost.
    pub(crate) blur_levels: u32,
    /// Chroma multiplier on the blurred backdrop: glass keeps the color of what
    /// it covers, slightly enriched, instead of graying it out.
    pub(crate) saturation: f32,
    /// Brightness multiplier on the blurred backdrop, applied before the tint.
    /// Above 1.0 for a light material — the sheet *lifts* what is behind it.
    pub(crate) luminance: f32,
    /// Superellipse exponent for the corners. 2.0 is an ordinary circular
    /// rounded rect; Apple's "continuous" corner is a squircle around 4–5,
    /// where the curvature ramps in instead of starting abruptly at the
    /// tangent point. This is the single most recognizable difference in
    /// silhouette between an Apple panel and a CSS `border-radius`.
    pub(crate) corner_exponent: f32,
    /// Width in pixels of the beveled band inside the edge, over which the
    /// lensing, inner glow and contact shade ramp up.
    pub(crate) bevel_width: f32,
    /// How far, in pixels, the bevel drags the backdrop outward. This is the
    /// refraction of a thick edge: content just outside the panel is squeezed
    /// into the rim, so the glass reads as having depth rather than being a
    /// decal. The shader also spends a fraction of it on the sheet's interior,
    /// as the parallax of looking through a slab rather than a film.
    pub(crate) refraction: f32,
    /// Width in pixels of the specular hairline at the very edge.
    pub(crate) rim_width: f32,
    /// Strength of that hairline.
    pub(crate) rim_intensity: f32,
    /// Color of the rim. A faint cyan reads as glass; pure white reads as a
    /// plain stroke.
    pub(crate) rim_tint: [f32; 3],
    /// Strength of the light the face reflects: a real specular glint where the
    /// bevel's normal sweeps through the mirror angle, plus the broad soft lift
    /// toward the top-left that is the diffuse half of the same illumination.
    /// (It replaced a flat diagonal wash, so it runs roughly twice as high as
    /// the value that wash wanted.)
    pub(crate) sheen: f32,
    /// Strength of the contact shade along the bottom edge.
    pub(crate) edge_shade: f32,
    /// Amplitude of the dither grain that keeps wide blurred gradients from
    /// banding on 8-bit outputs.
    pub(crate) grain: f32,
}

impl GlassParams {
    /// The same material, retuned for the status bar.
    ///
    /// Every other surface these params describe is a card the user summoned:
    /// tall enough that an 18px bevel is a band along its edge, and gone again
    /// in a second. The bar is neither. It is ~28–40px tall and always on
    /// screen, so the panel tuning fails it in both directions:
    ///
    /// * The bevel and its refraction are sized for a panel's depth. On a bar
    ///   two bevels nearly meet in the middle, and the whole strip becomes edge
    ///   — a smeared lens instead of a sheet with a rim. So the band narrows and
    ///   the refraction it drags in shortens with it, roughly in proportion to
    ///   the height.
    /// * The rim and the specular are what read as *glass* rather than as a
    ///   translucent stripe, and on something this thin they are nearly all the
    ///   user sees. A floating pill bar in particular is mostly edge, so its
    ///   edges have to earn it: the hairline widens and brightens a little, and
    ///   the sheen comes up with it.
    ///
    /// Saturation, luminance, corner exponent, tint, contact shade and grain are
    /// the theme's identity rather than a function of the surface's size, so
    /// they pass through untouched — a bar under [`AURORA`] still catches the
    /// same teal rim as its panels.
    pub(crate) fn for_status_bar(self) -> Self {
        Self {
            bevel_width: self.bevel_width * 0.70,
            refraction: self.refraction * 0.75,
            rim_width: self.rim_width + 0.2,
            rim_intensity: self.rim_intensity * 1.1,
            sheen: self.sheen * 1.15,
            ..self
        }
    }
}

/// Every tone and metric the self-drawn surfaces use, in one switchable set.
///
/// Surface colors are straight (non-premultiplied) RGBA; the renderers fold in
/// premultiplication. Under [`UiTheme::Glass`] the `card`/`panel`/`toast`/`osd`
/// entries are read as *tint over the blurred backdrop*: RGB is the tint hue,
/// alpha is how much of it covers the backdrop.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UiPalette {
    /// `Some` for frosted themes; `None` means flat fills only.
    pub(crate) glass: Option<GlassParams>,

    // --- Surfaces ---
    /// Debug HUD card.
    pub(crate) card: [f32; 4],
    /// Modal system-UI panel (launcher, keybinding viewer, lock card).
    pub(crate) panel: [f32; 4],
    /// Toast card.
    pub(crate) toast: [f32; 4],
    /// OSD pill.
    pub(crate) osd: [f32; 4],
    /// Raised fill for the HUD state chip.
    pub(crate) chip: [f32; 4],
    /// Search/query field inside the modal panel.
    pub(crate) field: [f32; 4],
    /// Unfilled part of a meter or slider.
    pub(crate) track: [f32; 4],
    /// Filled part of the OSD slider, before the accent tint is applied.
    pub(crate) slider_track: [f32; 4],
    /// Full-screen dim behind the modal panel.
    pub(crate) scrim: [f32; 4],
    /// Opaque backdrop the lock card sits on.
    pub(crate) lock_backdrop: [f32; 4],
    /// Drop shadow under every card.
    pub(crate) shadow: [f32; 4],
    /// Multiplier on each surface's shadow spread. Glass leans on the blur for
    /// separation, so its shadow is wider and far softer.
    pub(crate) shadow_spread_scale: f32,
    /// Alpha multiplier on the accent ring around the HUD and the smaller cards.
    pub(crate) ring_alpha: f32,
    /// Alpha multiplier on the modal panel's ring, which is drawn heavier than
    /// the HUD's so a launcher reads as the frontmost thing on screen.
    pub(crate) panel_ring_alpha: f32,
    /// Ring thickness in pixels.
    pub(crate) ring_width: f32,
    /// Modal accents may follow the shell family instead of the window ring.
    selection_accent: Option<[f32; 4]>,
    /// Alpha of the selection pill under the highlighted list row.
    pub(crate) selection_alpha: f32,

    // --- Text tones, brightest first ---
    pub(crate) title_ink: [u8; 4],
    pub(crate) chip_ink: [u8; 4],
    pub(crate) label_ink: [u8; 4],
    pub(crate) value_ink: [u8; 4],
    /// Modal panel title.
    pub(crate) panel_title_ink: [u8; 4],
    /// Query line inside the panel's search field.
    pub(crate) query_ink: [u8; 4],
    /// Panel list rows.
    pub(crate) item_ink: [u8; 4],
    /// Panel footer hint.
    pub(crate) hint_ink: [u8; 4],
    /// OSD icon + reading.
    pub(crate) osd_ink: [u8; 4],

    // --- Metrics ---
    pub(crate) card_radius: f32,
    pub(crate) chip_radius: f32,
    pub(crate) panel_radius: f32,
    pub(crate) toast_radius: f32,
    pub(crate) osd_radius: f32,
    /// Card padding.
    pub(crate) pad: f32,
    /// Vertical rhythm inside a card.
    pub(crate) gap: f32,
    /// Space between the HUD's label and value columns.
    pub(crate) gutter: f32,
    /// Height of the HUD frame-rate meter.
    pub(crate) meter_h: f32,
}

/// The compositor-owned sheet underneath an ARGB shell window. The client
/// remains responsible for its foreground and any additional tint.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowGlass {
    pub(crate) params: GlassParams,
    pub(crate) tint: [f32; 4],
    pub(crate) radius: f32,
    pub(crate) bar_frost: bool,
}

impl UiPalette {
    /// Resolve the same optical material for both GL implementations.
    pub(crate) fn window_glass(
        &self,
        class_name: &str,
        has_alpha: bool,
        status_bar: bool,
        window_radius: f32,
        (width, height): (f32, f32),
    ) -> Option<WindowGlass> {
        if has_alpha && class_name == super::border_style::CLOCK_GLASS {
            // face.c paints its own tint in a 460 x 261 design coordinate
            // system. The explicit glass setting works with flat themes too.
            return Some(WindowGlass {
                params: self.glass.or(GLASS.glass)?,
                tint: [0.0; 4],
                radius: self.panel_radius.clamp(18.0, 36.0) * (width / 460.0).min(height / 261.0),
                bar_frost: false,
            });
        }
        if !status_bar {
            return None;
        }
        Some(WindowGlass {
            params: self.glass?.for_status_bar(),
            tint: [
                self.toast[0],
                self.toast[1],
                self.toast[2],
                STATUS_BAR_GLASS_TINT_ALPHA,
            ],
            radius: self.status_bar_sheet_radius(window_radius, width.min(height)),
            bar_frost: true,
        })
    }

    /// Keep the thumb's boundary visible without flattening the lens face.
    /// The light theme needs a darker edge on the pale inactive track.
    pub(crate) fn dnd_thumb_edge(&self, on: bool) -> [f32; 4] {
        if on || self.panel[0] < 0.5 {
            [0.96, 0.98, 1.0, 0.95]
        } else {
            [0.16, 0.22, 0.29, 0.93]
        }
    }

    /// Solid elevated thumb fill for flat themes and solid Control Center mode.
    /// Light themes lift pure white over the track; dark themes use bright cool
    /// white so toggles and slider grips pop cleanly without a backdrop lens.
    pub(crate) fn control_thumb_fill(&self) -> [f32; 4] {
        if self.panel[0] < 0.5 {
            [0.95, 0.97, 1.0, 0.98]
        } else {
            [1.0, 1.0, 1.0, 0.99]
        }
    }

    /// Smoothly blend an inactive control track into the active accent tint
    /// according to a `0.0..=1.0` switch progress value.
    pub(crate) fn switch_track_fill(&self, accent: [f32; 4], progress: f32) -> [f32; 4] {
        let t = if progress.is_finite() {
            progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let off = self.track;
        let on = [accent[0], accent[1], accent[2], 0.78];
        let inv = 1.0 - t;
        [
            off[0] * inv + on[0] * t,
            off[1] * inv + on[1] * t,
            off[2] * inv + on[2] * t,
            off[3] * inv + on[3] * t,
        ]
    }

    /// Signature accent color for a Theme picker swatch pill so each of the
    /// seven themes reads distinctly at a glance.
    pub(crate) fn swatch_accent(&self, theme: UiTheme, fallback: [f32; 4]) -> [f32; 4] {
        match theme {
            UiTheme::Aurora => {
                let rim = self.glass.map_or([0.36, 0.88, 0.84], |g| g.rim_tint);
                [rim[0], rim[1], rim[2], 1.0]
            }
            UiTheme::Nord => [0.53, 0.75, 0.82, 1.0],
            UiTheme::TokyoNight => [0.48, 0.64, 0.97, 1.0],
            UiTheme::Material => [0.32, 0.66, 0.98, 1.0],
            UiTheme::Paper => [0.16, 0.45, 0.86, 1.0],
            UiTheme::Glass | UiTheme::GlassDark => self.panel_accent(fallback),
        }
    }

    /// Representative opaque surface color for a mini Theme picker swatch pill.
    /// Translucent glass palettes are composited over a soft sky-slate backdrop
    /// so light frosted Glass reads unmistakably light while GlassDark and
    /// Aurora keep their dark graphite and indigo-teal character.
    pub(crate) fn swatch_surface(&self) -> [f32; 4] {
        let backdrop = if self.glass.is_some() {
            if self.panel[0] >= 0.5 {
                [0.74, 0.84, 0.96, 1.0]
            } else {
                [0.24, 0.34, 0.48, 1.0]
            }
        } else {
            [0.08, 0.09, 0.12, 1.0]
        };
        let a = self.panel[3].clamp(0.0, 1.0);
        [
            self.panel[0] * a + backdrop[0] * (1.0 - a),
            self.panel[1] * a + backdrop[1] * (1.0 - a),
            self.panel[2] * a + backdrop[2] * (1.0 - a),
            1.0,
        ]
    }

    /// Reuse the card's captured backdrop for an inset control, with a
    /// shallow bevel sized to the shorter side. Movement adds bounded lens
    /// depth but does not ask the compositor to capture or animate anything.
    pub(crate) fn control_lens(&self, short_side: f32, motion: f32) -> Option<Self> {
        if !short_side.is_finite() || short_side < 12.0 || !motion.is_finite() {
            return None;
        }
        let material = self.glass?;
        let bevel = (short_side * 0.2).clamp(2.0, 8.0).min(material.bevel_width);
        let bend = (bevel * (0.85 + 0.35 * motion.clamp(0.0, 1.0))).min(material.refraction);
        Some(Self {
            glass: Some(GlassParams {
                bevel_width: bevel,
                refraction: bend,
                rim_width: material.rim_width.min(bevel * 0.4),
                rim_intensity: material.rim_intensity * 1.18,
                sheen: material.sheen * 0.82,
                ..material
            }),
            ..*self
        })
    }

    pub(crate) fn effective_pad(&self) -> f32 {
        self.pad * crate::config::CONFIG.load().ui_density()
    }
    pub(crate) fn effective_gap(&self) -> f32 {
        self.gap * crate::config::CONFIG.load().ui_density()
    }
    /// Resolve the live configured desktop accent (updated by wallpaper color
    /// extraction or explicit border config) into a sanitized opaque sRGB color
    /// safe for IPC `SemanticTokens`.
    pub(crate) fn configured_accent(cfg: &crate::config::Config) -> [f32; 4] {
        const FALLBACK: [f32; 4] = [0.08, 0.43, 0.94, 1.0];
        let sanitize = |c: [f32; 4]| -> Option<[f32; 4]> {
            if c.iter().all(|v| v.is_finite()) && c[3] > 0.0 {
                Some([
                    c[0].clamp(0.0, 1.0),
                    c[1].clamp(0.0, 1.0),
                    c[2].clamp(0.0, 1.0),
                    1.0,
                ])
            } else {
                None
            }
        };
        sanitize(cfg.behavior().border_gradient_color_a)
            .or_else(|| sanitize(cfg.behavior().border_color_focused))
            .unwrap_or(FALLBACK)
    }

    /// One adapter shared by native applications, diagnostics, and future
    /// frontends. Values come from the active authored palette, not its name.
    pub(crate) fn semantic_tokens(&self) -> xbar_core::shell_palette::SemanticTokens {
        let cfg = crate::config::CONFIG.load();
        self.semantic_tokens_with_config(cfg.ui_surface_opacity(), Self::configured_accent(&cfg))
    }

    pub(crate) fn semantic_tokens_with_config(
        &self,
        opacity: f32,
        configured_accent: [f32; 4],
    ) -> xbar_core::shell_palette::SemanticTokens {
        let cfg = crate::config::CONFIG.load();
        let ink = |rgba: [u8; 4]| rgba.map(|channel| f32::from(channel) / 255.0);
        let accent = self.panel_accent(configured_accent);
        xbar_core::shell_palette::SemanticTokens {
            surface: Self::faded(self.panel, opacity),
            text: ink(self.item_ink),
            muted: ink(self.hint_ink),
            accent,
            focus: accent,
            warning: METER_WARN,
            radius: self.panel_radius,
            spacing: self.pad,
            density: cfg.ui_density(),
            motion_ms: if cfg.motion_enabled() {
                cfg.animation_duration()
                    .as_millis()
                    .min(u128::from(u32::MAX)) as u32
            } else {
                0
            },
            glass_quality: if self.glass.is_some() { 2 } else { 0 },
        }
    }

    #[cfg(test)]
    fn semantic_tokens_with_opacity(
        &self,
        opacity: f32,
    ) -> xbar_core::shell_palette::SemanticTokens {
        self.semantic_tokens_with_config(opacity, [0.08, 0.43, 0.94, 1.0])
    }

    /// Menus opened from the default shell retain its accent. Alternate themes
    /// continue to use the configured window accent.
    pub(crate) fn panel_accent(&self, configured: [f32; 4]) -> [f32; 4] {
        self.selection_accent.unwrap_or(configured)
    }

    /// Resolve the base fill of a text-bearing card in the renderer's domain.
    ///
    /// The authored palette is tuned for the legacy encoded-sRGB path. A
    /// translucent dark veil mixed in linear light lets much more luminance
    /// through: its encoded-mode alpha cannot safely be reused over a white
    /// window. Increase coverage just enough for the quietest normal text,
    /// including the glass shader's maximum face sheen and half-step grain.
    /// This applies to the settled interior, outside the decorative bevel;
    /// fade envelopes and arbitrary user accent washes are separate effects.
    ///
    /// Status-bar glass does not call this helper. Its independently authored
    /// transparency and material stay unchanged.
    pub(crate) fn readable_surface_fill(
        &self,
        mut surface: [f32; 4],
        scene_linear: bool,
        glass_available: bool,
    ) -> [f32; 4] {
        surface[3] *= crate::config::CONFIG.load().ui_surface_opacity();
        // Light surfaces get brighter in linear light, which already helps
        // their dark ink. Opaque surfaces need no additional coverage either.
        if !scene_linear || surface[3] >= 1.0 {
            return surface;
        }
        let tint_luminance = srgb_luminance([surface[0], surface[1], surface[2]]);
        if ink_luminance(self.item_ink) < tint_luminance {
            return surface;
        }
        let ink_luminance = [self.label_ink, self.hint_ink, self.chip_ink]
            .into_iter()
            .map(ink_luminance)
            .fold(1.0_f32, f32::min);
        // A little headroom covers 8-bit framebuffer rounding at the minimum.
        let max_background = (ink_luminance + 0.05) / 4.65 - 0.05;
        let lift = self.glass.filter(|_| glass_available).map_or(0.0, |glass| {
            // In the flat face bevel/spec/rim are zero, Fresnel weight is
            // zero, and face is in [0, 1]: sheen contributes at most 0.55.
            0.55 * glass.sheen + 0.5 * glass.grain
        });
        let required = (1.0 + lift - max_background) / (1.0 - tint_luminance).max(f32::EPSILON);
        surface[3] = surface[3].max(required).clamp(0.0, 1.0);
        surface
    }

    /// Shadow spread for a surface whose Material spread is `base`.
    pub(crate) fn spread(&self, base: f32) -> f32 {
        base * self.shadow_spread_scale
    }

    /// The card tint with its alpha scaled by a fade envelope.
    pub(crate) fn faded(color: [f32; 4], alpha: f32) -> [f32; 4] {
        [color[0], color[1], color[2], color[3] * alpha]
    }

    /// Corner radius for the solid-glass sheet drawn under a status bar
    /// `bar_h` pixels tall, given the `window_radius` the bar's own pixmap is
    /// rounded with.
    ///
    /// The sheet cannot simply take that radius. `window_radius` is the user's
    /// `behavior.corner_radius`, chosen for windows hundreds of pixels tall,
    /// and on a 28–40px bar it routinely lands at or past `bar_h / 2` — a
    /// stadium. A stadium is the one silhouette the squircle mask cannot
    /// express: the corner term of the superellipse SDF subtracts the radius
    /// from the half-height, so once the radius reaches it the straight-edge
    /// term is dead and the sheet has no flat top or bottom left to ease the
    /// curvature out into. The ends stop reading as continuous corners and
    /// start reading as the tapered tips of a lens — the more so because the
    /// bar optics already brighten the rim that traces them.
    ///
    /// So the sheet keeps a flat edge by construction
    /// ([`STATUS_BAR_SHEET_RADIUS_HEIGHT_FRACTION`] of the height), and on a
    /// bar tall enough for that cap to exceed the theme's own pill radius it
    /// takes [`Self::toast_radius`] instead, so a floating bar's corners match
    /// the toasts and OSD pills that float beside it rather than growing with
    /// the bar.
    ///
    /// It is never *rounder* than the pixmap above it: a larger radius would
    /// cut the sheet inside the bar's own corner and leave the bar's edge
    /// hanging over bare desktop. A square bar (`window_radius == 0`, which is
    /// what a shaped or excluded window reports) keeps a square sheet.
    pub(crate) fn status_bar_sheet_radius(&self, window_radius: f32, bar_h: f32) -> f32 {
        if !window_radius.is_finite() || window_radius <= 0.0 {
            return 0.0;
        }
        let mut radius = window_radius.min(self.toast_radius);
        if bar_h.is_finite() && bar_h > 0.0 {
            radius = radius.min(bar_h * STATUS_BAR_SHEET_RADIUS_HEIGHT_FRACTION);
        }
        radius.max(0.0)
    }

    /// Chip corner radius that cannot exceed half the painted pill's height.
    #[must_use]
    pub(crate) fn chip_radius_for(&self, height: f32) -> f32 {
        let h = if height.is_finite() {
            height.max(0.0)
        } else {
            0.0
        };
        self.chip_radius.min(h * 0.5)
    }

    /// HUD / OSD meter fill when the reading is healthy.
    #[must_use]
    pub(crate) fn meter_good(&self) -> [f32; 4] {
        METER_GOOD
    }

    /// HUD / OSD meter fill when the reading is elevated.
    #[must_use]
    pub(crate) fn meter_warn(&self) -> [f32; 4] {
        METER_WARN
    }

    /// HUD / OSD meter fill when the reading is critical.
    #[must_use]
    pub(crate) fn meter_bad(&self) -> [f32; 4] {
        METER_BAD
    }

    /// HUD / OSD meter fill past the scale (over 100%, over-refresh).
    #[must_use]
    pub(crate) fn meter_over(&self) -> [f32; 4] {
        METER_OVER
    }

    /// Toast urgency stripe: critical.
    #[must_use]
    pub(crate) fn urgency_critical(&self) -> [f32; 4] {
        URGENCY_CRITICAL
    }

    /// Toast urgency stripe: low.
    #[must_use]
    pub(crate) fn urgency_low(&self) -> [f32; 4] {
        URGENCY_LOW
    }

    /// Toast urgency stripe: normal.
    #[must_use]
    pub(crate) fn urgency_normal(&self) -> [f32; 4] {
        URGENCY_NORMAL
    }

    /// Capture-selection veil: the theme scrim's hue at a pick-isolation alpha.
    #[must_use]
    pub(crate) fn capture_scrim(&self) -> [f32; 4] {
        [self.scrim[0], self.scrim[1], self.scrim[2], 0.52]
    }

    /// Soft wash inside a capture hole so the pick still reads as selected.
    #[must_use]
    pub(crate) fn capture_accent(&self) -> [f32; 4] {
        CAPTURE_ACCENT
    }

    /// Live recording / mic chip. Stays red across themes so "recording" never
    /// retints into the wallpaper.
    #[must_use]
    pub(crate) fn recording_live(&self) -> [f32; 4] {
        RECORDING_LIVE
    }

    /// Outer card radius that shrinks on a nested/tiny viewport.
    #[must_use]
    pub(crate) fn shrink_panel_radius(&self, w: f32, h: f32) -> f32 {
        let radius = self.panel_radius;
        let m = w.min(h);
        if m.is_finite() && m > 0.0 && m < 4.0 * radius {
            radius.min(m * 0.08).max(4.0).min(m * 0.5)
        } else if m.is_finite() && m > 0.0 {
            radius.min(m * 0.5)
        } else {
            radius
        }
    }

    /// One of the palette's text colors as a fill color, so a surface drawn
    /// with the ink of the labels beside it stays in step with the theme.
    pub(crate) fn ink(color: [u8; 4], alpha: f32) -> [f32; 4] {
        [
            color[0] as f32 / 255.0,
            color[1] as f32 / 255.0,
            color[2] as f32 / 255.0,
            (color[3] as f32 / 255.0) * alpha,
        ]
    }

    /// Opaque RGB for a native X11 root letterbox, matching the lock card's
    /// ground so compositor-off gaps do not flash a different black.
    pub(crate) fn native_letterbox_rgb(&self) -> [u8; 3] {
        let (red, green, blue) = native_border_pixel(self.lock_backdrop).rgb();
        [red, green, blue]
    }
}

/// X11 `BorderPixel` cannot carry alpha, so a compositor colour that is
/// translucent is composited over an opaque ground before it becomes a
/// colormap entry.
pub(crate) fn native_border_pixel(rgba: [f32; 4]) -> ArgbColor {
    opaque_over(rgba, [0.0, 0.0, 0.0, 1.0])
}

/// Native X11 colour schemes: the same inks as the theme's panels, the same
/// focused / unfocused / urgent / PiP rings as the compositor.
///
/// Without a compositor those rings *are* the window manager's chrome — the
/// historical mint/cyan `colors.*` hexes never tracked `appearance.ui_theme`
/// or `behavior.border_color_*`. Translucent rings composite over the theme
/// letterbox rather than over black, so unfocused frames do not collapse to
/// a muddy outline against the wallpaper.
pub(crate) fn native_color_schemes(
    palette: &UiPalette,
    focused_border: [f32; 4],
    unfocused_border: [f32; 4],
    urgent_border: [f32; 4],
    pip_border: [f32; 4],
) -> (ColorScheme, ColorScheme, ColorScheme, ColorScheme) {
    let fg = ink_argb(palette.item_ink);
    let bg = opaque_over(palette.panel, palette.lock_backdrop);
    let ground = palette.lock_backdrop;
    let scheme = |border: [f32; 4]| ColorScheme::new(fg, bg, opaque_over(border, ground));
    (
        scheme(unfocused_border),
        scheme(focused_border),
        scheme(urgent_border),
        scheme(pip_border),
    )
}

fn finite01(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn srgb_luminance(rgb: [f32; 3]) -> f32 {
    let decode = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * decode(rgb[0]) + 0.7152 * decode(rgb[1]) + 0.0722 * decode(rgb[2])
}

pub(super) fn ink_luminance(ink: [u8; 4]) -> f32 {
    srgb_luminance([
        f32::from(ink[0]) / 255.0,
        f32::from(ink[1]) / 255.0,
        f32::from(ink[2]) / 255.0,
    ])
}

fn ink_argb(ink: [u8; 4]) -> ArgbColor {
    ArgbColor::new(ink[3], ink[0], ink[1], ink[2])
}

fn opaque_over(over: [f32; 4], under: [f32; 4]) -> ArgbColor {
    let a = finite01(over[3]);
    let inv = 1.0 - a;
    ArgbColor::from_rgba_f32([
        finite01(over[0]) * a + finite01(under[0]) * inv,
        finite01(over[1]) * a + finite01(under[1]) * inv,
        finite01(over[2]) * a + finite01(under[2]) * inv,
        1.0,
    ])
}

/// Material: elevated opaque surfaces on the 8dp grid. The original look.
pub(crate) const MATERIAL: UiPalette = UiPalette {
    glass: None,

    card: [0.071, 0.082, 0.114, 0.94],
    panel: [0.071, 0.082, 0.114, 0.985],
    toast: [0.075, 0.086, 0.118, 0.97],
    osd: [0.075, 0.086, 0.118, 0.97],
    chip: [0.108, 0.122, 0.165, 1.0],
    field: [0.108, 0.122, 0.165, 1.0],
    track: [1.0, 1.0, 1.0, 0.10],
    slider_track: [0.22, 0.25, 0.33, 0.9],
    scrim: [0.012, 0.016, 0.028, 0.62],
    lock_backdrop: [0.016, 0.020, 0.032, 1.0],
    shadow: [0.0, 0.0, 0.0, 0.55],
    shadow_spread_scale: 1.0,
    ring_alpha: 0.55,
    panel_ring_alpha: 0.95,
    ring_width: 1.0,
    selection_accent: None,
    selection_alpha: 0.26,

    title_ink: [214, 228, 255, 255],
    chip_ink: [150, 162, 186, 255],
    label_ink: [136, 148, 172, 255],
    value_ink: [232, 238, 250, 255],
    panel_title_ink: [205, 224, 255, 255],
    query_ink: [238, 242, 252, 255],
    item_ink: [216, 224, 240, 255],
    hint_ink: [140, 150, 172, 255],
    osd_ink: [232, 238, 250, 255],
    card_radius: 16.0,
    chip_radius: 9.0,
    panel_radius: 18.0,
    toast_radius: 14.0,
    osd_radius: 18.0,
    pad: 18.0,
    gap: 12.0,
    gutter: 18.0,
    meter_h: 4.0,
};

/// Apple's light frosted glass: the sheet is mostly the blurred desktop behind
/// it, *lifted* rather than darkened, veiled with enough white to hold dark
/// text over any wallpaper, and finished with the three optical cues that make
/// it read as a physical pane — continuous corners, a refracting bevel and a
/// rim hairline. Radii are larger and paddings roomier, matching the
/// proportions of iOS sheets and macOS Control Center.
///
/// The white veil is deliberately heavy enough (0.62–0.64) that even over a
/// black desktop the normal-size secondary inks remain readable. The quiet
/// tones use the same 4.5:1 floor as primary text: translucency must not turn
/// a keyboard hint or notification body into decorative, unreadable detail.
pub(crate) const GLASS: UiPalette = UiPalette {
    glass: Some(GlassParams {
        blur_levels: 5,
        saturation: 1.20,
        // Above 1: the sheet is a light source, not a filter.
        luminance: 1.06,
        corner_exponent: 4.2,
        bevel_width: 18.0,
        refraction: 11.5,
        rim_width: 2.2,
        rim_intensity: 0.62,
        rim_tint: [0.86, 0.95, 1.0],
        sheen: 0.11,
        edge_shade: 0.08,
        grain: 0.014,
    }),

    // A cool veil ties summoned cards to the four-edge shell. The modal
    // panel carries the most text, so it takes the heaviest coverage.
    card: [0.94, 0.98, 1.0, 0.62],
    panel: ShellPalette::LIGHT.panel,
    toast: [0.94, 0.98, 1.0, 0.62],
    osd: [0.94, 0.98, 1.0, 0.62],
    // Raised controls go lighter still; recessed tracks go dark, the way
    // they do on a light material.
    chip: [1.0, 1.0, 1.0, 0.55],
    field: ShellPalette::LIGHT.field,
    track: [0.06, 0.16, 0.29, 0.12],
    slider_track: [0.06, 0.16, 0.29, 0.14],
    // The optics already separate the panel, so the scrim only needs to keep
    // the desktop from competing for attention.
    scrim: [0.04, 0.08, 0.14, 0.28],
    lock_backdrop: [0.10, 0.11, 0.14, 1.0],
    // Wide and faint: an ambient occlusion pool rather than an elevation cue.
    shadow: [0.04, 0.12, 0.22, 0.26],
    shadow_spread_scale: 1.5,
    // No accent ring: the shader's own rim hairline already outlines the
    // sheet, and the ring program draws a *circular* rounded rect, which would
    // trace a visibly different silhouette than the squircle mask.
    ring_alpha: 0.0,
    panel_ring_alpha: 0.0,
    ring_width: 1.0,
    // Blue selection stays translucent so dark text retains its contrast.
    selection_accent: Some(ShellPalette::LIGHT.accent),
    selection_alpha: 0.26,

    title_ink: ShellPalette::ink8(ShellPalette::LIGHT.ink),
    chip_ink: [30, 45, 64, 255],
    label_ink: [30, 44, 62, 255],
    value_ink: [12, 30, 54, 255],
    panel_title_ink: ShellPalette::ink8(ShellPalette::LIGHT.ink),
    query_ink: [12, 30, 54, 255],
    item_ink: [22, 36, 56, 255],
    // Keyboard hints are normal-size guidance, so they need the same 4.5:1
    // minimum as rows. The divider and placement supply the quieter hierarchy.
    hint_ink: ShellPalette::ink8(ShellPalette::LIGHT.muted_ink),
    osd_ink: [12, 30, 54, 255],
    card_radius: 22.0,
    chip_radius: 11.0,
    panel_radius: 26.0,
    toast_radius: 20.0,
    osd_radius: 24.0,
    pad: 20.0,
    gap: 13.0,
    gutter: 20.0,
    meter_h: 5.0,
};

/// The same glass optics under a blue graphite veil — macOS's dark vibrancy rather
/// than iOS's light sheet. Geometry and metrics are shared with [`GLASS`]; only
/// the veil, the inks and the rim's warmth differ.
pub(crate) const GLASS_DARK: UiPalette = UiPalette {
    glass: Some(GlassParams {
        blur_levels: 5,
        saturation: 1.30,
        // Below 1: a dark sheet absorbs before it tints.
        luminance: 0.90,
        corner_exponent: 4.2,
        bevel_width: 18.0,
        refraction: 11.5,
        rim_width: 2.0,
        // A dark pane catches a brighter, cooler-white rim.
        rim_intensity: 0.50,
        rim_tint: [0.92, 0.97, 1.0],
        sheen: 0.09,
        edge_shade: 0.10,
        grain: 0.016,
    }),

    card: [0.07, 0.14, 0.24, 0.78],
    panel: ShellPalette::DARK.panel,
    toast: [0.07, 0.14, 0.24, 0.78],
    osd: [0.07, 0.14, 0.24, 0.78],
    // Authored dark controls retain their text contrast in both blend domains;
    // a translucent white wash became much too bright on the linear path.
    chip: ShellPalette::DARK.control_top,
    field: ShellPalette::DARK.field,
    track: [1.0, 1.0, 1.0, 0.22],
    slider_track: [1.0, 1.0, 1.0, 0.24],
    scrim: [0.02, 0.03, 0.05, 0.34],
    lock_backdrop: [0.03, 0.04, 0.06, 1.0],
    shadow: [0.0, 0.0, 0.0, 0.34],
    shadow_spread_scale: 1.45,
    // As in [`GLASS`]: the rim hairline is the boundary, and a circular ring
    // would not follow the squircle.
    ring_alpha: 0.0,
    panel_ring_alpha: 0.0,
    ring_width: 1.0,
    selection_accent: Some(ShellPalette::DARK.accent),
    selection_alpha: 0.34,

    title_ink: [244, 248, 255, 255],
    chip_ink: [216, 226, 244, 255],
    label_ink: [220, 228, 244, 255],
    value_ink: [250, 252, 255, 255],
    panel_title_ink: [246, 250, 255, 255],
    query_ink: [252, 253, 255, 255],
    item_ink: ShellPalette::ink8(ShellPalette::DARK.ink),
    hint_ink: ShellPalette::ink8(ShellPalette::DARK.muted_ink),
    osd_ink: [250, 252, 255, 255],
    card_radius: 22.0,
    chip_radius: 11.0,
    panel_radius: 26.0,
    toast_radius: 20.0,
    osd_radius: 24.0,
    pad: 20.0,
    gap: 13.0,
    gutter: 20.0,
    meter_h: 5.0,
};

/// Tinted glass: the same pane as [`GLASS_DARK`] but the veil is a deep
/// indigo and the rim catches an aurora teal, so the panels read as colored
/// glass rather than smoked glass. Saturation is pushed harder — a tinted
/// pane is allowed to enrich the desktop it shows — and the shadow picks up
/// a violet cast instead of pure black.
pub(crate) const AURORA: UiPalette = UiPalette {
    glass: Some(GlassParams {
        blur_levels: 5,
        saturation: 1.45,
        luminance: 0.94,
        corner_exponent: 4.2,
        bevel_width: 18.0,
        refraction: 11.5,
        rim_width: 2.0,
        rim_intensity: 0.55,
        // Aurora teal, not neutral white: the rim is where the tint shows.
        rim_tint: [0.62, 0.95, 0.90],
        sheen: 0.10,
        edge_shade: 0.10,
        grain: 0.016,
    }),

    card: [0.10, 0.08, 0.20, 0.79],
    panel: [0.09, 0.07, 0.19, 0.79],
    toast: [0.10, 0.08, 0.20, 0.79],
    osd: [0.10, 0.08, 0.20, 0.79],
    chip: [0.18, 0.17, 0.32, 0.92],
    field: [0.15, 0.14, 0.28, 0.90],
    track: [1.0, 1.0, 1.0, 0.20],
    slider_track: [0.62, 0.95, 0.90, 0.30],
    scrim: [0.02, 0.02, 0.06, 0.36],
    lock_backdrop: [0.04, 0.03, 0.09, 1.0],
    shadow: [0.02, 0.0, 0.08, 0.36],
    shadow_spread_scale: 1.45,
    // As in the other glass themes: the rim hairline is the boundary.
    ring_alpha: 0.0,
    panel_ring_alpha: 0.0,
    ring_width: 1.0,
    selection_accent: None,
    selection_alpha: 0.36,

    title_ink: [240, 240, 255, 255],
    chip_ink: [224, 228, 252, 255],
    label_ink: [222, 226, 250, 255],
    value_ink: [248, 248, 255, 255],
    panel_title_ink: [242, 242, 255, 255],
    query_ink: [250, 250, 255, 255],
    item_ink: [232, 234, 252, 255],
    hint_ink: [218, 222, 246, 255],
    osd_ink: [248, 248, 255, 255],
    card_radius: 22.0,
    chip_radius: 11.0,
    panel_radius: 26.0,
    toast_radius: 20.0,
    osd_radius: 24.0,
    pad: 20.0,
    gap: 13.0,
    gutter: 20.0,
    meter_h: 5.0,
};

/// Flat Nord: Polar Night surfaces (nord0/nord1) under Snow Storm inks
/// (nord4–nord6). Material's geometry and elevation model, retoned — the
/// drop shadow stays, the accent ring stays, only the temperature changes.
pub(crate) const NORD: UiPalette = UiPalette {
    glass: None,

    card: [0.180, 0.204, 0.251, 0.96],
    panel: [0.180, 0.204, 0.251, 0.985],
    toast: [0.188, 0.212, 0.259, 0.97],
    osd: [0.188, 0.212, 0.259, 0.97],
    chip: [0.231, 0.259, 0.322, 1.0],
    field: [0.231, 0.259, 0.322, 1.0],
    track: [1.0, 1.0, 1.0, 0.10],
    slider_track: [0.298, 0.337, 0.416, 0.9],
    scrim: [0.08, 0.09, 0.12, 0.62],
    lock_backdrop: [0.145, 0.161, 0.196, 1.0],
    // Polar Night is lighter than Material's ground, so the shadow works a
    // little less hard and carries a hint of the palette's blue.
    shadow: [0.01, 0.02, 0.05, 0.50],
    shadow_spread_scale: 1.0,
    ring_alpha: 0.55,
    panel_ring_alpha: 0.95,
    ring_width: 1.0,
    selection_accent: None,
    selection_alpha: 0.28,

    title_ink: [236, 239, 244, 255],
    chip_ink: [170, 182, 200, 255],
    label_ink: [160, 172, 192, 255],
    value_ink: [229, 233, 240, 255],
    panel_title_ink: [236, 239, 244, 255],
    query_ink: [236, 239, 244, 255],
    item_ink: [216, 222, 233, 255],
    hint_ink: [158, 172, 194, 255],
    osd_ink: [229, 233, 240, 255],
    card_radius: 16.0,
    chip_radius: 9.0,
    panel_radius: 18.0,
    toast_radius: 14.0,
    osd_radius: 18.0,
    pad: 18.0,
    gap: 12.0,
    gutter: 18.0,
    meter_h: 4.0,
};

/// Flat Tokyo Night: the editor theme's near-black indigo ground under its
/// periwinkle foreground. Darker than Nord, cooler than Material.
pub(crate) const TOKYO_NIGHT: UiPalette = UiPalette {
    glass: None,

    card: [0.102, 0.106, 0.149, 0.95],
    panel: [0.102, 0.106, 0.149, 0.985],
    toast: [0.110, 0.114, 0.157, 0.97],
    osd: [0.110, 0.114, 0.157, 0.97],
    chip: [0.161, 0.180, 0.259, 1.0],
    field: [0.161, 0.180, 0.259, 1.0],
    track: [1.0, 1.0, 1.0, 0.09],
    slider_track: [0.253, 0.278, 0.400, 0.9],
    scrim: [0.035, 0.037, 0.055, 0.64],
    lock_backdrop: [0.063, 0.065, 0.094, 1.0],
    shadow: [0.0, 0.0, 0.02, 0.58],
    shadow_spread_scale: 1.0,
    ring_alpha: 0.55,
    panel_ring_alpha: 0.95,
    ring_width: 1.0,
    selection_accent: None,
    selection_alpha: 0.26,

    title_ink: [192, 202, 245, 255],
    chip_ink: [154, 165, 206, 255],
    label_ink: [139, 148, 189, 255],
    value_ink: [205, 214, 250, 255],
    panel_title_ink: [192, 202, 245, 255],
    query_ink: [212, 220, 252, 255],
    item_ink: [169, 177, 214, 255],
    hint_ink: [128, 138, 180, 255],
    osd_ink: [205, 214, 250, 255],
    card_radius: 16.0,
    chip_radius: 9.0,
    panel_radius: 18.0,
    toast_radius: 14.0,
    osd_radius: 18.0,
    pad: 18.0,
    gap: 12.0,
    gutter: 18.0,
    meter_h: 4.0,
};

/// Flat light material: warm off-white opaque cards with dark ink. The one
/// theme for people who want a light UI without the blur chain the glass
/// themes keep alive. Shadows are soft and slightly warm — a hard black
/// elevation shadow looks punched-out on a light ground.
pub(crate) const PAPER: UiPalette = UiPalette {
    glass: None,

    card: [0.976, 0.973, 0.965, 0.97],
    panel: [0.984, 0.982, 0.976, 0.99],
    toast: [0.976, 0.973, 0.965, 0.97],
    osd: [0.976, 0.973, 0.965, 0.97],
    // Raised controls recess slightly instead of lightening: there is no
    // headroom above an off-white card.
    chip: [0.922, 0.918, 0.906, 1.0],
    field: [0.929, 0.925, 0.914, 1.0],
    track: [0.0, 0.0, 0.0, 0.10],
    slider_track: [0.0, 0.0, 0.0, 0.14],
    scrim: [0.20, 0.20, 0.22, 0.30],
    lock_backdrop: [0.906, 0.902, 0.890, 1.0],
    shadow: [0.15, 0.14, 0.12, 0.30],
    shadow_spread_scale: 1.2,
    ring_alpha: 0.45,
    panel_ring_alpha: 0.8,
    ring_width: 1.0,
    // An accent wash has to work harder on a light surface, as in [`GLASS`].
    selection_accent: None,
    selection_alpha: 0.32,

    title_ink: [28, 27, 24, 255],
    chip_ink: [92, 90, 84, 255],
    label_ink: [108, 106, 100, 255],
    value_ink: [22, 21, 18, 255],
    panel_title_ink: [26, 25, 22, 255],
    query_ink: [16, 15, 12, 255],
    item_ink: [36, 35, 30, 255],
    hint_ink: [112, 110, 102, 255],
    osd_ink: [22, 21, 18, 255],
    card_radius: 14.0,
    chip_radius: 8.0,
    panel_radius: 16.0,
    toast_radius: 12.0,
    osd_radius: 16.0,
    pad: 18.0,
    gap: 12.0,
    gutter: 18.0,
    meter_h: 4.0,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_names_parse_case_insensitively() {
        assert_eq!(UiTheme::from_config("glass"), UiTheme::Glass);
        assert_eq!(UiTheme::from_config("  Glass "), UiTheme::Glass);
        assert_eq!(UiTheme::from_config("Glass-Dark"), UiTheme::GlassDark);
        assert_eq!(UiTheme::from_config("MATERIAL"), UiTheme::Material);
        assert_eq!(UiTheme::from_config("Aurora"), UiTheme::Aurora);
        assert_eq!(UiTheme::from_config("Nord"), UiTheme::Nord);
        assert_eq!(UiTheme::from_config("Tokyo-Night"), UiTheme::TokyoNight);
        assert_eq!(UiTheme::from_config("tokyonight"), UiTheme::TokyoNight);
        assert_eq!(UiTheme::from_config("Paper"), UiTheme::Paper);
        // Anything unrecognized falls back to the default look.
        assert_eq!(UiTheme::from_config("neumorphic"), UiTheme::Glass);
        assert_eq!(UiTheme::from_config(""), UiTheme::Glass);
    }

    #[test]
    fn only_glass_wants_a_backdrop_capture() {
        assert!(UiTheme::Glass.needs_backdrop());
        assert!(UiTheme::GlassDark.needs_backdrop());
        assert!(UiTheme::Aurora.needs_backdrop());
        assert!(!UiTheme::Material.needs_backdrop());
        assert!(!UiTheme::Nord.needs_backdrop());
        assert!(!UiTheme::TokyoNight.needs_backdrop());
        assert!(!UiTheme::Paper.needs_backdrop());
    }

    #[test]
    fn glass_surfaces_stay_translucent_enough_to_see_through() {
        for theme in [UiTheme::Glass, UiTheme::GlassDark, UiTheme::Aurora] {
            let glass = theme.palette();
            for tint in [glass.card, glass.panel, glass.toast, glass.osd] {
                assert!(
                    tint[3] < 0.8,
                    "{theme:?}: a tint at {} would hide the backdrop it is meant to show",
                    tint[3]
                );
            }
        }
        // The flat themes are the opposite contract: the surface must hide
        // what's under it.
        for theme in [
            UiTheme::Material,
            UiTheme::Nord,
            UiTheme::TokyoNight,
            UiTheme::Paper,
        ] {
            let flat = theme.palette();
            assert!(
                flat.glass.is_none(),
                "{theme:?} must not ask for a backdrop"
            );
            assert!(
                flat.card[3] > 0.9,
                "{theme:?}: a flat card at {} would show through",
                flat.card[3]
            );
        }
    }

    /// Relative luminance, the WCAG way, for an 8-bit ink.
    fn relative_luminance(ink: [u8; 4]) -> f32 {
        let channel = |c: u8| {
            let c = f32::from(c) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(ink[0]) + 0.7152 * channel(ink[1]) + 0.0722 * channel(ink[2])
    }

    /// Worst-case encoded fill: dark ink is tested over black, light ink over
    /// white. Testing every theme only over black hid dark-glass regressions.
    fn worst_case_panel(palette: &UiPalette) -> [u8; 4] {
        worst_case_fill(palette.panel, palette.item_ink)
    }

    fn contrast(a: [u8; 4], b: [u8; 4]) -> f32 {
        let (a, b) = (relative_luminance(a) + 0.05, relative_luminance(b) + 0.05);
        if a > b { a / b } else { b / a }
    }

    /// The footer hint is the one line on the panel that tells a first-time
    /// user which keys do anything, and it used to be the least legible thing
    /// on screen — 1.6:1 under the default theme, against 4.7:1 for the rows
    /// above it. Footer shortcuts use the ordinary text size, so the normal
    /// 4.5:1 floor applies. Their location and divider establish hierarchy.
    #[test]
    fn every_theme_keeps_its_footer_hint_readable() {
        for theme in [
            UiTheme::Glass,
            UiTheme::GlassDark,
            UiTheme::Aurora,
            UiTheme::Material,
            UiTheme::Nord,
            UiTheme::TokyoNight,
            UiTheme::Paper,
        ] {
            let palette = theme.palette();
            let surface = worst_case_panel(palette);
            let hint = contrast(surface, palette.hint_ink);
            assert!(hint >= 4.5, "{theme:?} draws its hint at {hint:.1}:1");

            // ... and still recessed relative to the rows it sits under, or it
            // stops reading as a footer.
            let item = contrast(surface, palette.item_ink);
            assert!(
                item > hint,
                "{theme:?} hint ({hint:.1}:1) is not quieter than its rows ({item:.1}:1)"
            );
        }
    }

    /// The typed query is the opposite case: it is what the user is looking at
    /// while they type, so it gets the body ratio.
    #[test]
    fn every_theme_keeps_its_query_line_readable() {
        for theme in [
            UiTheme::Glass,
            UiTheme::GlassDark,
            UiTheme::Aurora,
            UiTheme::Material,
            UiTheme::Nord,
            UiTheme::TokyoNight,
            UiTheme::Paper,
        ] {
            let palette = theme.palette();
            let ratio = contrast(worst_case_panel(palette), palette.query_ink);
            assert!(ratio >= 4.5, "{theme:?} draws its query at {ratio:.1}:1");
        }
    }

    fn worst_case_fill(fill: [f32; 4], ink: [u8; 4]) -> [u8; 4] {
        let backdrop = if relative_luminance(ink) > srgb_luminance([fill[0], fill[1], fill[2]]) {
            1.0
        } else {
            0.0
        };
        let channel =
            |c: f32| ((c * fill[3] + backdrop * (1.0 - fill[3])) * 255.0).clamp(0.0, 255.0) as u8;
        [channel(fill[0]), channel(fill[1]), channel(fill[2]), 255]
    }

    #[test]
    fn every_theme_keeps_osd_and_toast_ink_readable() {
        for theme in [
            UiTheme::Glass,
            UiTheme::GlassDark,
            UiTheme::Aurora,
            UiTheme::Material,
            UiTheme::Nord,
            UiTheme::TokyoNight,
            UiTheme::Paper,
        ] {
            let palette = theme.palette();
            let osd_ratio = contrast(
                worst_case_fill(palette.osd, palette.osd_ink),
                palette.osd_ink,
            );
            assert!(
                osd_ratio >= 4.5,
                "{theme:?} draws OSD ink at {osd_ratio:.1}:1"
            );
            let toast_ratio = contrast(
                worst_case_fill(palette.toast, palette.title_ink),
                palette.title_ink,
            );
            assert!(
                toast_ratio >= 4.5,
                "{theme:?} draws toast titles at {toast_ratio:.1}:1"
            );
        }
    }

    fn decode_channel(c: f32) -> f32 {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn encode_channel(c: f32) -> f32 {
        if c <= 0.0031308 {
            c * 12.92
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    }

    fn composite_fill(fill: [f32; 4], under: [f32; 3], linear: bool, light: f32) -> [f32; 3] {
        std::array::from_fn(|channel| {
            let (over, under) = if linear {
                (
                    decode_channel(fill[channel]),
                    decode_channel(under[channel]),
                )
            } else {
                (fill[channel], under[channel])
            };
            let value = (over * fill[3] + under * (1.0 - fill[3]) + light).clamp(0.0, 1.0);
            if linear { encode_channel(value) } else { value }
        })
    }

    /// Exercise the actual text/surface pairs, including the second blend for
    /// fields and action chips. Bound the settled glass interior by every
    /// possible backdrop channel in [0, 1], maximum face sheen and ±half grain.
    /// This deliberately does not rely on the modal scrim or dark wallpaper.
    #[test]
    fn normal_text_survives_bright_and_dark_backdrops_in_both_color_domains() {
        for theme in [
            UiTheme::Glass,
            UiTheme::GlassDark,
            UiTheme::Aurora,
            UiTheme::Material,
            UiTheme::Nord,
            UiTheme::TokyoNight,
            UiTheme::Paper,
        ] {
            let p = theme.palette();
            let pairs = [
                ("panel title", p.panel, None, p.panel_title_ink),
                ("panel row", p.panel, None, p.item_ink),
                ("footer shortcut", p.panel, None, p.hint_ink),
                ("query", p.panel, Some(p.field), p.query_ink),
                ("HUD title", p.card, None, p.title_ink),
                ("HUD label", p.card, None, p.label_ink),
                ("HUD value", p.card, None, p.value_ink),
                ("HUD chip", p.card, Some(p.chip), p.chip_ink),
                ("toast title", p.toast, None, p.title_ink),
                ("toast body", p.toast, None, p.label_ink),
                (
                    "toast sender",
                    p.toast,
                    None,
                    super::super::toast::sender_ink(p.label_ink),
                ),
                ("toast action", p.toast, Some(p.chip), p.chip_ink),
                ("OSD value", p.osd, None, p.osd_ink),
            ];
            for linear in [false, true] {
                for glass_available in [false, true] {
                    let bounds = p.glass.filter(|_| glass_available).map_or([0.0; 2], |g| {
                        [-g.grain * 0.5, g.sheen * 0.55 + g.grain * 0.5]
                    });
                    for backdrop in [[0.0; 3], [1.0; 3]] {
                        for light in bounds {
                            for (label, surface, overlay, ink) in pairs {
                                let fill =
                                    p.readable_surface_fill(surface, linear, glass_available);
                                let mut color = composite_fill(fill, backdrop, linear, light);
                                if let Some(overlay) = overlay {
                                    color = composite_fill(overlay, color, linear, 0.0);
                                }
                                let ink = ink.map(|c| f32::from(c) / 255.0);
                                // Text is premultiplied and composited in the same working domain.
                                let rendered_ink = composite_fill(ink, color, linear, 0.0);
                                let surface_luminance = srgb_luminance(color);
                                let text_luminance = srgb_luminance(rendered_ink);
                                let ratio = (surface_luminance.max(text_luminance) + 0.05)
                                    / (surface_luminance.min(text_luminance) + 0.05);
                                assert!(
                                    ratio >= 4.5,
                                    "{theme:?} {label}: {ratio:.3}:1; linear={linear}, glass={glass_available}, backdrop={backdrop:?}, light={light}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn default_menus_share_the_shell_accent_and_other_themes_keep_custom_accents() {
        let custom = [0.9, 0.2, 0.4, 1.0];
        assert_eq!(GLASS.panel_accent(custom), ShellPalette::LIGHT.accent);
        assert_eq!(GLASS_DARK.panel_accent(custom), ShellPalette::DARK.accent);
        for theme in [
            UiTheme::Aurora,
            UiTheme::Material,
            UiTheme::Nord,
            UiTheme::TokyoNight,
            UiTheme::Paper,
        ] {
            assert_eq!(theme.palette().panel_accent(custom), custom);
        }
    }

    /// The menu's blue pill paints under its existing body ink. Its opacity
    /// must preserve readable text over both extreme wallpapers and in both
    /// compositors' blend domains, including when backdrop glass is unavailable.
    #[test]
    fn default_menu_selection_keeps_rows_and_queries_readable() {
        for theme in [UiTheme::Glass, UiTheme::GlassDark] {
            let p = theme.palette();
            let mut selection = p.panel_accent([0.0; 4]);
            selection[3] = p.selection_alpha;
            for linear in [false, true] {
                for glass_available in [false, true] {
                    let bounds = p.glass.filter(|_| glass_available).map_or([0.0; 2], |g| {
                        [-g.grain * 0.5, g.sheen * 0.55 + g.grain * 0.5]
                    });
                    for backdrop in [[0.0; 3], [1.0; 3]] {
                        for light in bounds {
                            let fill = p.readable_surface_fill(p.panel, linear, glass_available);
                            let color = composite_fill(fill, backdrop, linear, light);
                            let color = composite_fill(selection, color, linear, 0.0);
                            for ink in [p.item_ink, p.query_ink] {
                                let ink = ink.map(|c| f32::from(c) / 255.0);
                                let text = composite_fill(ink, color, linear, 0.0);
                                let (a, b) = (srgb_luminance(color), srgb_luminance(text));
                                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                                assert!(
                                    ratio >= 4.5,
                                    "{theme:?} selection: {ratio:.3}:1; linear={linear}, glass={glass_available}, backdrop={backdrop:?}, light={light}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// The light material only works if its veil is heavy enough that even a
    /// black desktop lands well above the dark ink underneath it. Model the
    /// worst case — backdrop 0, so the surface is exactly the veil — and
    /// require the usual 4.5:1 body-text ratio.
    #[test]
    fn light_glass_holds_its_ink_over_the_darkest_possible_desktop() {
        let glass = UiTheme::Glass.palette();
        let veil = glass.panel;
        assert!(
            veil[0] > 0.9 && veil[1] > 0.9 && veil[2] > 0.9,
            "the light material's veil must be white, got {veil:?}"
        );
        // Measure the actual cool veil over black, including its tint.
        let surface = relative_luminance(worst_case_fill(veil, glass.item_ink));
        let ink = relative_luminance(glass.item_ink);
        let contrast = (surface + 0.05) / (ink + 0.05);
        assert!(
            contrast >= 4.5,
            "light glass over black would leave body text at {contrast:.1}:1"
        );
    }

    /// Both glass variants must carry the optics that distinguish Apple's
    /// material from a plain backdrop blur.
    #[test]
    fn glass_variants_share_the_apple_optics() {
        for theme in [UiTheme::Glass, UiTheme::GlassDark, UiTheme::Aurora] {
            let params = theme
                .palette()
                .glass
                .unwrap_or_else(|| panic!("{theme:?} must carry glass params"));
            assert!(
                params.corner_exponent > 2.0,
                "{theme:?}: a corner exponent of {} is an ordinary circular radius",
                params.corner_exponent
            );
            assert!(
                params.refraction > 0.0 && params.bevel_width > params.rim_width,
                "{theme:?}: the bevel must be wider than the hairline it ends in"
            );
            assert!(params.rim_intensity > 0.0);
            // Solid glass, not a thin film: the frost has to run the deep end
            // of the compositors' six-level chain, or the backdrop stays
            // legible through the sheet and no amount of rim or specular
            // makes it read as a pane.
            assert!(
                (5..=6).contains(&params.blur_levels),
                "{theme:?}: {} Kawase levels is a window frost, not a material",
                params.blur_levels
            );
        }
        // The light sheet lifts what is behind it; the dark ones absorb first.
        assert!(GLASS.glass.unwrap().luminance > 1.0);
        assert!(GLASS_DARK.glass.unwrap().luminance < 1.0);
        assert!(AURORA.glass.unwrap().luminance < 1.0);
    }

    /// The light flat theme carries the same obligation as the light glass:
    /// dark ink over its lightest surface must clear body-text contrast.
    #[test]
    fn paper_holds_its_ink() {
        let paper = UiTheme::Paper.palette();
        let surface = relative_luminance([
            (paper.panel[0] * 255.0) as u8,
            (paper.panel[1] * 255.0) as u8,
            (paper.panel[2] * 255.0) as u8,
            255,
        ]);
        let ink = relative_luminance(paper.item_ink);
        let contrast = (surface + 0.05) / (ink + 0.05);
        assert!(
            contrast >= 4.5,
            "paper would leave body text at {contrast:.1}:1"
        );
    }

    /// The bar tuning is a *scale* of the theme's own optics, not a second
    /// material: the numbers move in the directions the doc comment claims and
    /// nothing else moves at all.
    #[test]
    fn the_status_bar_tuning_scales_the_theme_it_came_from() {
        for theme in [UiTheme::Glass, UiTheme::GlassDark, UiTheme::Aurora] {
            let panel = theme.palette().glass.expect("a glass theme has optics");
            let bar = panel.for_status_bar();

            // Thinner surface, shallower edge: the bevel and the refraction it
            // drags in both shorten, so two bevels cannot meet in the middle of
            // a 30px strip.
            assert!(
                (bar.bevel_width - panel.bevel_width * 0.70).abs() < 1e-6,
                "{theme:?}: bevel {} is not 70% of {}",
                bar.bevel_width,
                panel.bevel_width
            );
            assert!((bar.refraction - panel.refraction * 0.75).abs() < 1e-6);
            assert!(bar.bevel_width < panel.bevel_width);
            assert!(bar.refraction < panel.refraction);

            // Louder edges: on a bar the rim and the specular are most of what
            // the user sees of the material.
            assert!((bar.rim_width - (panel.rim_width + 0.2)).abs() < 1e-6);
            assert!((bar.rim_intensity - panel.rim_intensity * 1.1).abs() < 1e-6);
            assert!((bar.sheen - panel.sheen * 1.15).abs() < 1e-6);

            // The theme's identity passes through untouched.
            assert_eq!(bar.blur_levels, panel.blur_levels);
            assert!((bar.saturation - panel.saturation).abs() < 1e-6);
            assert!((bar.luminance - panel.luminance).abs() < 1e-6);
            assert!((bar.corner_exponent - panel.corner_exponent).abs() < 1e-6);
            assert_eq!(bar.rim_tint, panel.rim_tint);
            assert!((bar.edge_shade - panel.edge_shade).abs() < 1e-6);
            assert!((bar.grain - panel.grain).abs() < 1e-6);

            // And the bevel still ends in a hairline rather than the reverse,
            // which is the same invariant the panels are held to.
            assert!(
                bar.bevel_width > bar.rim_width,
                "{theme:?}: a {}px bevel cannot end in a {}px hairline",
                bar.bevel_width,
                bar.rim_width
            );
        }
    }

    /// The bar is the one frosted surface whose own client also paints a veil,
    /// so the compositor's tint has to stay far below the panels' coverage or
    /// the two stack into a muddy stripe.
    #[test]
    fn the_status_bar_tint_stays_under_the_client_veil() {
        assert!(STATUS_BAR_GLASS_TINT_ALPHA > 0.0);
        for theme in [UiTheme::Glass, UiTheme::GlassDark, UiTheme::Aurora] {
            let palette = theme.palette();
            assert!(
                STATUS_BAR_GLASS_TINT_ALPHA < palette.toast[3] * 0.5,
                "{theme:?}: a bar tint of {STATUS_BAR_GLASS_TINT_ALPHA} is panel coverage, not a hue"
            );
        }
    }

    /// The sheet under the bar must always keep a flat top and bottom edge:
    /// that is what the superellipse eases its corners out into, and a window
    /// radius picked for tall windows routinely reaches the bar's half-height.
    #[test]
    fn the_status_bar_sheet_always_keeps_a_flat_edge_between_its_corners() {
        let glass = UiTheme::Glass.palette();
        for bar_h in [24.0_f32, 28.0, 30.0, 36.0, 40.0, 64.0] {
            for window_radius in [1.0_f32, 8.0, 14.0, 18.0, bar_h * 0.5, bar_h, 400.0] {
                let radius = glass.status_bar_sheet_radius(window_radius, bar_h);
                assert!(
                    radius < bar_h * 0.5,
                    "a {radius}px sheet radius on a {bar_h}px bar leaves no straight edge"
                );
                // Never rounder than the pixmap above it, or the bar's own
                // corner overhangs bare desktop.
                assert!(radius <= window_radius);
            }
        }
    }

    /// A bar tall enough that 45% of its height passes the theme's pill radius
    /// stops growing with the bar and matches the toasts floating beside it.
    #[test]
    fn a_tall_status_bar_takes_the_themes_own_pill_radius() {
        for theme in [UiTheme::Glass, UiTheme::GlassDark, UiTheme::Aurora] {
            let palette = theme.palette();
            let tall = palette.toast_radius / STATUS_BAR_SHEET_RADIUS_HEIGHT_FRACTION + 20.0;
            assert!(
                (palette.status_bar_sheet_radius(400.0, tall) - palette.toast_radius).abs() < 1e-6,
                "{theme:?}: a {tall}px bar must round like its toasts"
            );
            // A short bar is capped by its own height instead, well under the
            // pill radius.
            let short = palette.status_bar_sheet_radius(400.0, 30.0);
            assert!((short - 30.0 * STATUS_BAR_SHEET_RADIUS_HEIGHT_FRACTION).abs() < 1e-6);
            assert!(short < palette.toast_radius);
        }
    }

    #[test]
    fn a_short_chip_cannot_round_past_a_stadium() {
        let glass = UiTheme::Glass.palette();
        assert_eq!(glass.chip_radius_for(40.0), glass.chip_radius);
        assert!(glass.chip_radius_for(8.0) < glass.chip_radius);
        assert_eq!(glass.chip_radius_for(8.0), 4.0);
        assert_eq!(glass.chip_radius_for(0.0), 0.0);
    }

    /// A bar the user already asked to be square, or one whose height the
    /// renderer cannot vouch for, must not gain corners here.
    #[test]
    fn window_glass_matches_the_shell_surface_and_theme() {
        use crate::backend::compositor_common::border_style::{CLOCK_CLEAR, CLOCK_GLASS};
        for palette in [GLASS, GLASS_DARK, AURORA, MATERIAL, PAPER] {
            let window = |name, alpha| palette.window_glass(name, alpha, false, 6., (920., 522.));
            assert!(window(CLOCK_CLEAR, true).is_none());
            assert!(window(CLOCK_GLASS, false).is_none());
            assert!(window("jwm-desktop-clock", true).is_none());
            let clock = window(CLOCK_GLASS, true).unwrap();
            assert!(!clock.bar_frost);
            assert_eq!(clock.tint, [0.; 4]);
            assert_eq!(clock.radius, palette.panel_radius.clamp(18., 36.) * 2.);
            assert_eq!(
                clock.params.bevel_width,
                palette.glass.or(GLASS.glass).unwrap().bevel_width
            );

            for size in [(1200., 30.), (30., 1200.)] {
                let bar = palette.window_glass("bar", true, true, 400., size);
                assert_eq!(bar.is_some(), palette.glass.is_some());
                if let Some(sheet) = bar {
                    assert!(sheet.bar_frost);
                    assert_eq!(
                        sheet.params.bevel_width,
                        palette.glass.unwrap().for_status_bar().bevel_width
                    );
                    assert_eq!(sheet.radius, palette.status_bar_sheet_radius(400., 30.));
                    assert_eq!(sheet.tint[3], STATUS_BAR_GLASS_TINT_ALPHA);
                    assert_eq!(&sheet.tint[..3], &palette.toast[..3]);
                }
            }
        }
    }

    #[test]
    fn the_status_bar_sheet_radius_degrades_safely() {
        let glass = UiTheme::Glass.palette();
        // A shaped or radius-excluded bar reports zero and stays square.
        assert_eq!(glass.status_bar_sheet_radius(0.0, 30.0), 0.0);
        assert_eq!(glass.status_bar_sheet_radius(-4.0, 30.0), 0.0);
        assert_eq!(glass.status_bar_sheet_radius(f32::NAN, 30.0), 0.0);
        // An unmeasurable height only drops the height cap; the theme's pill
        // radius still bounds the sheet.
        assert_eq!(
            glass.status_bar_sheet_radius(400.0, 0.0),
            glass.toast_radius
        );
        assert_eq!(
            glass.status_bar_sheet_radius(400.0, f32::NAN),
            glass.toast_radius
        );
        // A radius smaller than every cap passes through untouched.
        assert!((glass.status_bar_sheet_radius(6.0, 30.0) - 6.0).abs() < 1e-6);
    }

    #[test]
    fn shadow_spread_scales_with_the_theme() {
        assert!((MATERIAL.spread(32.0) - 32.0).abs() < 1e-6);
        assert!(GLASS.spread(32.0) > 32.0);
    }

    #[test]
    fn fade_envelope_only_touches_alpha() {
        let faded = UiPalette::faded([0.1, 0.2, 0.3, 0.8], 0.5);
        assert_eq!(&faded[..3], &[0.1, 0.2, 0.3]);
        assert!((faded[3] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn native_x11_schemes_follow_the_compositor_rings_and_theme_inks() {
        let focused = [0.4, 0.6, 0.9, 1.0];
        let unfocused = [0.3, 0.3, 0.3, 0.6];
        let urgent = [1.0, 0.3, 0.3, 1.0];
        let pip = [0.0, 0.8, 1.0, 0.8];
        let (norm, sel, urg, pip_scheme) =
            native_color_schemes(&MATERIAL, focused, unfocused, urgent, pip);
        assert_eq!(sel.border, opaque_over(focused, MATERIAL.lock_backdrop));
        assert_eq!(norm.border, opaque_over(unfocused, MATERIAL.lock_backdrop));
        assert_eq!(urg.border, opaque_over(urgent, MATERIAL.lock_backdrop));
        assert_eq!(pip_scheme.border, opaque_over(pip, MATERIAL.lock_backdrop));
        assert_ne!(norm.border, native_border_pixel(unfocused));
        assert_ne!(sel.border, norm.border);
        assert_eq!(sel.fg, ink_argb(MATERIAL.item_ink));
        let paper = native_color_schemes(&PAPER, focused, unfocused, urgent, pip);
        assert_ne!(paper.0.fg, sel.fg);
        assert_ne!(paper.0.bg, sel.bg);
    }

    #[test]
    fn native_border_pixel_composites_translucency_over_black() {
        let pixel = native_border_pixel([1.0, 1.0, 1.0, 0.5]);
        let (_, red, green, blue) = pixel.components();
        assert_eq!((red, green, blue), (128, 128, 128));
        assert_eq!(pixel.alpha(), 255);
    }
}

#[cfg(test)]
mod surface_opacity_tests {
    use super::*;
    #[test]
    fn surface_opacity_never_fades_text_or_focus_tokens() {
        let palette = UiTheme::GlassDark.palette();
        let full = palette.semantic_tokens_with_opacity(1.0);
        let lighter = palette.semantic_tokens_with_opacity(0.85);
        assert!(lighter.surface[3] < full.surface[3]);
        assert_eq!(lighter.text, full.text);
        assert_eq!(lighter.muted, full.muted);
        assert_eq!(lighter.focus, full.focus);
        assert_eq!(&lighter.surface[..3], &full.surface[..3]);
    }

    #[test]
    fn switch_track_blend_and_theme_swatches_cover_all_palettes() {
        let accent = [0.08, 0.43, 0.94, 1.0];
        let glass = UiTheme::Glass.palette();
        assert_eq!(glass.switch_track_fill(accent, 0.0), glass.track);
        assert_eq!(
            glass.switch_track_fill(accent, 1.0),
            [accent[0], accent[1], accent[2], 0.78]
        );
        let mid = glass.switch_track_fill(accent, 0.5);
        assert!(mid[2] > glass.track[2] && mid[2] < accent[2]);

        for name in crate::config::KNOWN_UI_THEMES {
            let swatch = UiTheme::from_config(name).palette().swatch_surface();
            assert_eq!(swatch[3], 1.0);
            assert!(
                swatch
                    .iter()
                    .all(|c| c.is_finite() && (0.0..=1.0).contains(c))
            );
        }
        assert!(UiTheme::Glass.palette().swatch_surface()[0] > 0.6);
        assert!(UiTheme::GlassDark.palette().swatch_surface()[0] < 0.4);
        assert!(UiTheme::Paper.palette().swatch_surface()[0] > 0.8);
    }

    #[test]
    fn semantic_tokens_propagate_live_wallpaper_accent_for_adaptive_themes() {
        let custom = [0.92, 0.34, 0.18, 1.0];
        for theme in [
            UiTheme::Aurora,
            UiTheme::Material,
            UiTheme::Nord,
            UiTheme::TokyoNight,
            UiTheme::Paper,
        ] {
            let tokens = theme.palette().semantic_tokens_with_config(1.0, custom);
            assert_eq!(tokens.accent, custom, "{theme:?} should adopt live accent");
            assert_eq!(tokens.focus, custom, "{theme:?} focus should match accent");
        }
        assert_eq!(
            UiTheme::Glass
                .palette()
                .semantic_tokens_with_config(1.0, custom)
                .accent,
            ShellPalette::LIGHT.accent
        );
        assert_eq!(
            UiTheme::GlassDark
                .palette()
                .semantic_tokens_with_config(1.0, custom)
                .accent,
            ShellPalette::DARK.accent
        );
    }
}
