//! Remote Control dialogs share their layout, painted controls and actions.
//! Only the local window system decides how to present and focus a dialog.
use super::RemoteResult;
use crate::backend::compositor_font::{fit_ui_text_tail, render_ui_text_to_rgba};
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
