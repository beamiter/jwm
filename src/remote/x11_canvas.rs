//! CPU-painted native controls shared by the X11 connection hub and viewer.
use super::RemoteResult;
use crate::backend::compositor_font::{fit_ui_text_tail, render_ui_text_to_rgba};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{Gcontext, Window};
use x11rb::rust_connection::RustConnection;
use xbar_core::shell_palette::{Color, ShellPalette};

pub struct Canvas<'a> {
    pixels: Vec<u8>,
    width: usize,
    height: usize,
    font: &'a str,
}
impl<'a> Canvas<'a> {
    pub fn new(width: usize, height: usize, color: [f32; 4], font: &'a str) -> Self {
        let rgb = ShellPalette::ink8(color);
        Self {
            pixels: [rgb[0], rgb[1], rgb[2]].repeat(width * height),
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

    pub fn upload(
        &self,
        conn: &RustConnection,
        window: Window,
        gc: Gcontext,
        depth: u8,
        masks: [u32; 3],
    ) -> RemoteResult<()> {
        let mut image =
            Image::allocate_native(self.width as u16, self.height as u16, depth, conn.setup())?;
        let (pixels, _) = self.pixels.as_chunks::<3>();
        for (index, pixel) in pixels.iter().enumerate() {
            let color = masks.iter().zip(pixel).fold(0, |color, (mask, channel)| {
                let shift = mask.trailing_zeros();
                let max = mask >> shift;
                color | ((u32::from(*channel) * max / 255) << shift)
            });
            image.put_pixel(
                (index % self.width) as u16,
                (index / self.width) as u16,
                color,
            );
        }
        for cookie in image.put(conn, window, gc, 0, 0)? {
            cookie.check()?;
        }
        Ok(())
    }
}
