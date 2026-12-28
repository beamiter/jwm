//! Present the shared CPU canvas on X11. Keep the existing public import.
mod window;
use super::RemoteResult;
pub use super::canvas::Canvas;
pub(super) use window::Surface;
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{Gcontext, Window};
use x11rb::rust_connection::RustConnection;

impl Canvas<'_> {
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
