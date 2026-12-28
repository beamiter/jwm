//! Remote Control dialogs share their layout, painted controls and actions.
//! Only the local window system decides how to present and focus a dialog.
use super::RemoteResult;
use crate::backend::compositor_font::{
    fit_ui_text, fit_ui_text_tail, measure_ui_text_width, render_ui_text_to_rgba,
};
use std::borrow::Cow;
use xbar_core::shell_palette::{Color, ShellPalette};
use zeroize::Zeroizing;

/// Shared painted controls for local prompts, the hub and display chooser.
/// Buffers can include an invitation, so clear each one when it is dropped.
pub struct Canvas<'a> {
    pub(super) pixels: Zeroizing<Vec<u8>>,
    pub(super) width: usize,
    pub(super) height: usize,
    font: &'a str,
}
impl<'a> Canvas<'a> {
    pub fn new(width: usize, height: usize, color: [f32; 4], font: &'a str) -> Self {
        let rgb = ShellPalette::ink8(color);
        Self {
            pixels: Zeroizing::new([rgb[0], rgb[1], rgb[2]].repeat(width * height)),
            width,
            height,
            font,
        }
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
        for row in y..(y + height).min(self.height) {
            for column in x..(x + width).min(self.width) {
                self.pixels[(row * self.width + column) * 3..][..3].copy_from_slice(&rgb[..3]);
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
        let (pixels, width, height) =
            render_ui_text_to_rgba(text, self.font, size, ShellPalette::ink8(color));
        let width = width as usize;
        for row in 0..(height as usize).min(self.height.saturating_sub(y)) {
            for column in 0..width.min(max_width).min(self.width.saturating_sub(x)) {
                let source = &pixels[(row * width + column) * 4..][..4];
                let target = &mut self.pixels[((y + row) * self.width + x + column) * 3..][..3];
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
            .find(|hint| measure_ui_text_width(hint, self.font, size) as usize <= available)
            .unwrap_or("")
    }

    pub fn title(&mut self, x: usize, y: usize, label: &str, color: Color, available: usize) {
        let (text, size) = fit_label(label, None, self.font, available as u32, [25., 22., 20.]);
        self.text(x, y, &text, size, color, available);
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
        let (text, size) = fit_label(label, compact, self.font, available as u32, [16., 15., 14.]);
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
        let text = fit_ui_text_tail(query, self.font, size, width as u32);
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

/// The window system supplies the available area in logical coordinates.
/// Only the caller knows how many rows and message lines need to fit.
pub(super) type Layout<'a> = dyn FnMut(u16, u16) -> RemoteResult<(usize, usize)> + 'a;

pub trait Window {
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
