//! Remote Control dialogs share their layout, painted controls and actions.
//! Only the local window system decides how to present and focus a dialog.
use super::RemoteResult;
use crate::backend::compositor_font::{
    fit_ui_text, fit_ui_text_tail, measure_ui_text_width, render_ui_text_to_rgba,
};
use std::borrow::Cow;
use xbar_core::shell_palette::{Color, ShellPalette};
use zeroize::Zeroizing;

/// Logical controls share one grid. Snap both ends of a rectangle to the
/// same grid of buffer pixels so adjacent fills and QR modules meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PaintScale(u32);

impl PaintScale {
    pub(super) const ONE: Self = Self(120);

    #[cfg(any(feature = "remote-wayland", test))]
    pub(super) fn from_120ths(preferred: u32) -> Self {
        // Bound allocation even on a compositor advertising an extreme scale.
        Self(preferred.clamp(120, 480))
    }

    pub(super) fn pixel(self, value: usize) -> usize {
        value.saturating_mul(self.0 as usize).saturating_add(60) / 120
    }

    /// The last logical edge whose rounded pixel is at or before this one.
    /// Divide after accounting for the rounding in `pixel`, so even the
    /// first pixel of a row always selects the row it was painted into.
    pub(super) fn logical(self, pixel: usize) -> usize {
        pixel.saturating_mul(120).saturating_add(59) / self.0 as usize
    }

    pub(super) fn fit(self, available: usize, minimum: usize) -> Self {
        let limit = available.saturating_mul(120).saturating_add(59) / minimum;
        Self((self.0 as usize).min(limit).max(120) as u32)
    }

    fn factor(self) -> f32 {
        self.0 as f32 / 120.
    }

    fn span(self, start: usize, len: usize) -> usize {
        self.pixel(start.saturating_add(len)) - self.pixel(start)
    }
}

/// Shared painted controls for local prompts, the hub and display chooser.
/// Buffers can include an invitation, so clear each one when it is dropped.
pub struct Canvas<'a> {
    pub(super) pixels: Zeroizing<Vec<u8>>,
    pub(super) width: usize,
    pub(super) height: usize,
    scale: PaintScale,
    font: &'a str,
}
impl<'a> Canvas<'a> {
    pub fn new(width: usize, height: usize, color: [f32; 4], font: &'a str) -> Self {
        Self::scaled(width, height, color, font, PaintScale::ONE)
    }

    pub(super) fn scaled(
        width: usize,
        height: usize,
        color: Color,
        font: &'a str,
        scale: PaintScale,
    ) -> Self {
        let rgb = ShellPalette::ink8(color);
        Self {
            pixels: Zeroizing::new(
                [rgb[0], rgb[1], rgb[2]].repeat(scale.pixel(width) * scale.pixel(height)),
            ),
            width,
            height,
            font,
            scale,
        }
    }

    pub(super) fn pixel_size(&self) -> (usize, usize) {
        (self.scale.pixel(self.width), self.scale.pixel(self.height))
    }

    /// The canvas is opaque. Composite translucent interaction colors onto
    /// the actual control surface before converting them to native pixels.
    pub fn wash(mut base: Color, overlay: Option<Color>) -> Color {
        if let Some(color) = overlay {
            for i in 0..3 {
                base[i] += (color[i] - base[i]) * color[3];
            }
        }
        base
    }

    pub fn rect(&mut self, x: usize, y: usize, width: usize, height: usize, color: [f32; 4]) {
        let rgb = ShellPalette::ink8(color);
        let (stride, rows) = self.pixel_size();
        let right = self.scale.pixel(x.saturating_add(width)).min(stride);
        let bottom = self.scale.pixel(y.saturating_add(height)).min(rows);
        for row in self.scale.pixel(y)..bottom {
            for column in self.scale.pixel(x)..right {
                self.pixels[(row * stride + column) * 3..][..3].copy_from_slice(&rgb[..3]);
            }
        }
    }

    pub fn text(
        &mut self,
        x: usize,
        y: usize,
        text: &str,
        size: f32,
        color: [f32; 4],
        max_width: usize,
    ) {
        let (stride, rows) = self.pixel_size();
        let max_width = self.scale.span(x, max_width);
        let (x, y) = (self.scale.pixel(x), self.scale.pixel(y));
        let (pixels, width, height) = render_ui_text_to_rgba(
            text,
            self.font,
            size * self.scale.factor(),
            ShellPalette::ink8(color),
        );
        let width = width as usize;
        for row in 0..(height as usize).min(rows.saturating_sub(y)) {
            for column in 0..width.min(max_width).min(stride.saturating_sub(x)) {
                let source = &pixels[(row * width + column) * 4..][..4];
                let target = &mut self.pixels[((y + row) * stride + x + column) * 3..][..3];
                for channel in 0..3 {
                    target[channel] = ((u32::from(source[channel]) * u32::from(source[3])
                        + u32::from(target[channel]) * (255 - u32::from(source[3])))
                        / 255) as u8;
                }
            }
        }
    }

    /// Choose the most informative complete hint that fits. A partial
    /// filter is misleading because it cannot be typed as shown.
    pub fn hint<'b>(&self, hints: &[&'b str], size: f32, available: usize) -> &'b str {
        hints
            .iter()
            .copied()
            .find(|hint| {
                measure_ui_text_width(hint, self.font, size * self.scale.factor()) as usize
                    <= self.scale.pixel(available)
            })
            .unwrap_or("")
    }

    pub fn title(&mut self, x: usize, y: usize, label: &str, color: Color, available: usize) {
        let f = self.scale.factor();
        let (text, size) = fit_label(
            label,
            None,
            self.font,
            self.scale.span(x, available) as u32,
            [25., 22., 20.].map(|size| size * f),
        );
        self.text(x, y, &text, size / f, color, available);
    }

    /// Fit complete action labels, including key hints, in the configured
    /// font. The caller supplies meaningful shorter wording where available.
    pub fn button_text(
        &mut self,
        bounds: (usize, usize, usize, usize),
        label: &str,
        compact: Option<&str>,
        color: Color,
    ) {
        let (x, y, width, height) = bounds;
        let available = width.saturating_sub(16);
        let f = self.scale.factor();
        let (text, size) = fit_label(
            label,
            compact,
            self.font,
            self.scale.span(x + 10, available) as u32,
            [16., 15., 14.].map(|size| size * f),
        );
        let size = (size / f).round();
        self.text(
            x + 10,
            y + height.saturating_sub(size as usize + 2) / 2,
            &text,
            size,
            color,
            available,
        );
    }

    /// Show the end of a word-based query when the field fills up.
    /// Use the shell's font-aware fitter, leaving the actual query intact.
    pub fn search_text(
        &mut self,
        x: usize,
        y: usize,
        query: &str,
        size: f32,
        color: Color,
        max_width: usize,
    ) {
        let width = max_width.min(self.width.saturating_sub(x));
        let text = fit_ui_text_tail(
            query,
            self.font,
            size * self.scale.factor(),
            self.scale.span(x, width) as u32,
        );
        self.text(x, y, &text, size, color, width);
    }
}

fn fit_label<'a>(
    label: &'a str,
    compact: Option<&'a str>,
    font: &str,
    available: u32,
    sizes: [f32; 3],
) -> (Cow<'a, str>, f32) {
    for text in std::iter::once(label).chain(compact) {
        for size in sizes {
            if measure_ui_text_width(text, font, size) <= available {
                return (Cow::Borrowed(text), size);
            }
        }
    }
    (
        Cow::Owned(fit_ui_text(
            compact.unwrap_or(label),
            font,
            sizes[2],
            available,
        )),
        sizes[2],
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Dialog,
    Secret,
    Waiting,
    Sharing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Redraw,
    Close,
    FocusOut {
        lost: bool,
    },
    Motion(i16, i16),
    Leave,
    Button {
        detail: u8,
        pressed: bool,
        x: i16,
        y: i16,
        time: u32,
    },
    Key {
        base: u32,
        symbol: u32,
        shift: bool,
        control: bool,
    },
}

/// One queue of translated dialog events. A closing connection prompt must
/// reach a cancellation at the back of a full queue while remaining bounded
/// under continuous input.
pub const MAX_DIALOG_EVENTS: usize = 256;

/// The window system supplies the available area in logical coordinates.
/// Only the caller knows how many rows and message lines need to fit.
pub(super) type Layout<'a> = dyn FnMut(u16, u16) -> RemoteResult<(usize, usize)> + 'a;

pub trait Window {
    fn canvas<'a>(&self, width: usize, height: usize, color: Color, font: &'a str) -> Canvas<'a> {
        Canvas::new(width, height, color, font)
    }

    /// Some(0) polls a bounded batch of native events without waiting.
    fn next_event(&mut self, timeout_ms: Option<u16>) -> RemoteResult<Option<Event>>;
    fn draw(&mut self, canvas: &Canvas<'_>) -> RemoteResult<()>;
    fn focus_click(&self, _time: u32) -> RemoteResult<()> {
        Ok(())
    }
    fn focus_invitation(&mut self) -> RemoteResult<()>;
    /// Remove all invitation pixels before allowing a caller to start capture.
    fn status_strip(&mut self, size: (usize, usize)) -> RemoteResult<()>;
    fn dismiss(&mut self) -> RemoteResult<()>;
    fn title(&self, _title: &str) -> RemoteResult<()> {
        Ok(())
    }
}

pub fn open(
    wayland: bool,
    title: &str,
    role: Role,
    mut layout: impl FnMut(u16, u16) -> RemoteResult<(usize, usize)>,
) -> RemoteResult<Box<dyn Window>> {
    #[cfg(feature = "remote-wayland")]
    if wayland {
        return Ok(Box::new(super::wayland_canvas::Surface::open(
            role,
            &mut layout,
        )?));
    }
    #[cfg(not(feature = "remote-wayland"))]
    let _ = wayland;
    Ok(Box::new(super::x11_canvas::Surface::open(
        title,
        role,
        &mut layout,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_fills_share_edges_without_seams_or_row_overflow() {
        assert_eq!(PaintScale::from_120ths(0), PaintScale::ONE);
        assert_eq!(PaintScale::from_120ths(u32::MAX).pixel(100), 400);
        for (preferred, expected) in [
            (120, (7, 5)),
            (150, (9, 6)),
            (180, (11, 8)),
            (240, (14, 10)),
        ] {
            let scale = PaintScale::from_120ths(preferred);
            let mut canvas = Canvas::scaled(7, 5, [0.; 4], "DejaVu Sans", scale);
            assert_eq!(canvas.pixel_size(), expected);
            for row in 0..5 {
                for col in 0..7 {
                    canvas.rect(col, row, 1, 1, [1.; 4]);
                }
            }
            assert!(canvas.pixels.iter().all(|b| *b == 255));
            canvas.rect(6, 4, 20, 20, [0.; 4]);
            let corner = scale.span(6, 1) * scale.span(4, 1);
            assert_eq!(
                canvas.pixels.iter().filter(|&&b| b == 0).count(),
                3 * corner
            );
        }
    }

    #[test]
    fn hidpi_control_text_is_rasterized_at_device_resolution() {
        let font = "DejaVu Sans";
        let mut scaled = Canvas::scaled(172, 42, [0.; 4], font, PaintScale::from_120ths(240));
        let mut reference = Canvas::new(344, 84, [0.; 4], font);
        scaled.text(5, 4, "Stop sharing", 14., [1.; 4], 158);
        reference.text(10, 8, "Stop sharing", 28., [1.; 4], 316);
        assert!(reference.pixels.iter().any(|&b| b > 0));
        assert!(scaled.pixels == reference.pixels);
    }

    #[test]
    fn buttons_keep_complete_key_hints_with_the_configured_font() {
        for font in ["DejaVu Sans", "DejaVu Sans Mono", "DejaVu Serif Bold"] {
            for (label, compact, hint) in [
                ("Receive copies  F3", "Receive F3", "F3"),
                ("Copy both ways F4", "Both ways F4", "F4"),
                ("View only  Ctrl+↵", "View Ctrl+↵", "Ctrl+↵"),
            ] {
                let (text, size) = fit_label(label, Some(compact), font, 124, [16., 15., 14.]);
                assert!(text.ends_with(hint), "{text:?} using {font}");
                assert!(measure_ui_text_width(&text, font, size) <= 124);
                assert_eq!(
                    fit_label(label, Some(compact), font, 400, [16., 15., 14.]),
                    (Cow::Borrowed(label), 16.)
                );
            }
        }
    }

    #[test]
    fn hints_keep_whole_terms_and_titles_use_their_own_scale() {
        let font = "DejaVu Sans Mono";
        let canvas = Canvas::new(320, 240, [0.; 4], font);
        let choices = ["Search via:ssh in:saved", "Search via:ssh", "Search"];
        for text in choices {
            let width = measure_ui_text_width(text, font, 16.) as usize;
            assert_eq!(canvas.hint(&choices, 16., width), text);
            assert_ne!(canvas.hint(&choices, 16., width - 1), text);
        }
        assert_eq!(canvas.hint(&choices, 16., 0), "");
        let (text, size) = fit_label(
            "Share copies both ways?",
            None,
            "DejaVu Sans",
            264,
            [25., 22., 20.],
        );
        assert!(measure_ui_text_width(&text, "DejaVu Sans", size) <= 264);
        assert!(size >= 20.);
    }

    #[test]
    fn compact_buttons_never_clip_half_a_glyph() {
        for width in [0, 1, 12, 45, 74, 90] {
            let (text, size) = fit_label(
                "Continue to the desktop",
                None,
                "DejaVu Sans",
                width,
                [16., 15., 14.],
            );
            assert!(text.is_empty() || text.ends_with('…'));
            assert!(measure_ui_text_width(&text, "DejaVu Sans", size) <= width);
        }
    }
}
