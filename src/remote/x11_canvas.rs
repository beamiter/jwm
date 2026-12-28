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
        let (width, height) = self.pixel_size();
        let mut image =
            Image::allocate_native(width.try_into()?, height.try_into()?, depth, conn.setup())?;
        self.write_pixels(&mut image, masks);
        for cookie in image.put(conn, window, gc, 0, 0)? {
            cookie.check()?;
        }
        Ok(())
    }

    fn write_pixels(&self, image: &mut Image<'_>, masks: [u32; 3]) {
        if masks == [0x00ff_0000, 0x0000_ff00, 0x0000_00ff]
            && super::x11_viewer::is_bgrx32_image(image)
        {
            jwm_remote_pixels::rgb_to_bgrx(&self.pixels, image.data_mut());
            return;
        }

        let width = usize::from(image.width());
        let (pixels, _) = self.pixels.as_chunks::<3>();
        for (index, pixel) in pixels.iter().enumerate() {
            let color = masks.iter().zip(pixel).fold(0, |color, (mask, channel)| {
                let shift = mask.trailing_zeros();
                let max = mask >> shift;
                color | ((u32::from(*channel) * max / 255) << shift)
            });
            image.put_pixel((index % width) as u16, (index / width) as u16, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::image::{BitsPerPixel, ImageOrder, ScanlinePad};

    #[test]
    fn dialog_upload_keeps_channel_order_and_native_padding() {
        let mut canvas = Canvas::new(3, 2, [0.; 4], "");
        canvas.pixels[0..3].copy_from_slice(&[0x12, 0x34, 0x56]);
        canvas.pixels[15..18].copy_from_slice(&[0xff, 0, 0xff]);
        let standard = [0xff0000, 0xff00, 0xff];
        for (order, masks, first) in [
            (ImageOrder::LsbFirst, standard, 0x123456),
            (ImageOrder::MsbFirst, standard, 0x123456),
            (ImageOrder::LsbFirst, [0xff, 0xff00, 0xff0000], 0x563412),
        ] {
            let mut image = Image::allocate(3, 2, ScanlinePad::Pad32, 24, BitsPerPixel::B32, order);
            canvas.write_pixels(&mut image, masks);
            assert_eq!(image.get_pixel(0, 0), first);
            assert_eq!(image.get_pixel(0, 1), 0);
            assert_eq!(image.get_pixel(2, 1), 0xff00ff);
            assert!(
                image
                    .data()
                    .chunks_exact(4)
                    .all(|pixel| { pixel[if order == ImageOrder::LsbFirst { 3 } else { 0 }] == 0 })
            );
        }
        let mut rgb565 = Image::allocate(
            3,
            2,
            ScanlinePad::Pad32,
            16,
            BitsPerPixel::B16,
            ImageOrder::LsbFirst,
        );
        canvas.write_pixels(&mut rgb565, [0xf800, 0x07e0, 0x1f]);
        assert_eq!(rgb565.get_pixel(0, 0), (2 << 11) | (12 << 5) | 10);
        assert_eq!(rgb565.get_pixel(2, 1), 0xf81f);
    }
}
