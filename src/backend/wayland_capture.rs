//! Bounded screenshots of the actual windowed Wayland compositor frame.
use crate::backend::compositor_common::{
    capture,
    screenshot::{self, ScreenshotQueue, ScreenshotRequest},
};
use crate::backend::wayland::nested::Host;
use smithay::backend::{
    allocator::Fourcc,
    renderer::{
        ExportMem, TextureMapping,
        gles::{GlesRenderer, GlesTarget},
    },
};
use smithay::utils::Rectangle;

// Keep both hosts' CompositorMedia implementations together. Missing region
// support tells the capture planner to retry with the entire desktop.
macro_rules! screenshot_methods {
    () => {
        fn take_screenshot_to_file(
            &mut self,
            path: &std::path::Path,
        ) -> Result<bool, BackendError> {
            self.screenshot_requests
                .request_full(path.to_path_buf().into())
                .map_err(|error| BackendError::Message(error.to_string()))?;
            self.needs_render = true;
            Ok(true)
        }

        fn take_screenshot_region_to_file(
            &mut self,
            path: &std::path::Path,
            x: i32,
            y: i32,
            width: u32,
            height: u32,
        ) -> Result<bool, BackendError> {
            self.screenshot_requests
                .request_region(path.to_path_buf().into(), x, y, width, height)
                .map_err(|error| BackendError::Message(error.to_string()))?;
            self.needs_render = true;
            Ok(true)
        }

        fn take_screenshot_to_memory(
            &mut self,
            target: screenshot::ScreenshotMemorySender,
        ) -> Result<bool, BackendError> {
            self.screenshot_requests
                .request_full(screenshot::ScreenshotDestination::Memory(target))
                .map_err(|error| BackendError::Message(error.to_string()))?;
            self.needs_render = true;
            Ok(true)
        }

        fn take_screenshot_region_to_memory(
            &mut self,
            target: screenshot::ScreenshotMemorySender,
            x: i32,
            y: i32,
            width: u32,
            height: u32,
        ) -> Result<bool, BackendError> {
            self.screenshot_requests
                .request_region(
                    screenshot::ScreenshotDestination::Memory(target),
                    x,
                    y,
                    width,
                    height,
                )
                .map_err(|error| BackendError::Message(error.to_string()))?;
            self.needs_render = true;
            Ok(true)
        }
    };
}
pub(crate) use screenshot_methods;

pub(crate) fn drain(
    renderer: &mut GlesRenderer,
    framebuffer: &GlesTarget<'_>,
    requests: &mut ScreenshotQueue,
    width: u32,
    height: u32,
    host: Host,
) {
    for request in requests.take_all() {
        let (path, permit, region) = match request {
            ScreenshotRequest::Full { path, permit } => (path, permit, None),
            ScreenshotRequest::Region {
                path,
                permit,
                x,
                y,
                width: w,
                height: h,
            } => {
                let Some(region) = capture::clip_region(width, height, x, y, w, h) else {
                    continue;
                };
                (path, permit, Some(region))
            }
        };
        if path.is_cancelled() {
            continue;
        }
        let result = (|| -> Result<(Vec<u8>, u32, u32), Box<dyn std::error::Error>> {
            capture::rgba_capture_len(width, height)?;
            let mapping = renderer.copy_framebuffer(
                framebuffer,
                Rectangle::from_size((width as i32, height as i32).into()),
                Fourcc::Abgr8888,
            )?;
            capture_pixels(
                renderer.map_texture(&mapping)?,
                width,
                height,
                host,
                mapping.flipped(),
                region,
            )
            .map_err(Into::into)
        })();
        match result {
            Ok((pixels, width, height)) => {
                if let Err(error) =
                    screenshot::spawn_screenshot_worker("jwm-nested-shot", permit, move || {
                        if let Err(error) =
                            screenshot::save_screenshot_owned(path, pixels, width, height)
                        {
                            log::error!("nested Wayland screenshot PNG failed: {error}");
                        }
                    })
                {
                    log::error!("nested Wayland screenshot worker failed: {error}");
                }
            }
            Err(error) => log::error!("nested Wayland compositor readback failed: {error:#}"),
        }
    }
}

/// Normalize the host framebuffer before applying top-left capture coordinates.
/// X11's normal output transform already puts its first screen row first in
/// the GLES mapping. Winit's Flipped180 EGL surface needs the mapping flip.
fn capture_pixels(
    source: &[u8],
    width: u32,
    height: u32,
    host: Host,
    mapping_flipped: bool,
    region: Option<capture::CaptureRegion>,
) -> std::io::Result<(Vec<u8>, u32, u32)> {
    let mut pixels = capture::copy_rgba_capture(source, width, height)?;
    if matches!(host, Host::Winit) && mapping_flipped {
        capture::flip_rgba_vertical(&mut pixels, width, height);
    }
    if let Some(region) = region {
        // Callers obtain the region from clip_region before starting readback.
        let mut cropped = capture::allocate_rgba_capture(region.width, region.height)?;
        let row = region.width as usize * 4;
        for y in 0..region.height as usize {
            let source = ((region.y as usize + y) * width as usize + region.x as usize) * 4;
            cropped[y * row..(y + 1) * row].copy_from_slice(&pixels[source..source + row]);
        }
        Ok((cropped, region.width, region.height))
    } else {
        Ok((pixels, width, height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::CompositorMedia;
    use crate::backend::error::BackendError;
    use screenshot::ScreenshotDestination;

    // Exercise the same media methods without constructing a window or GL context.
    struct CaptureHost {
        screenshot_requests: ScreenshotQueue,
        needs_render: bool,
    }

    impl CompositorMedia for CaptureHost {
        screenshot_methods!();
    }

    fn pixel(x: u8, y: u8) -> [u8; 4] {
        [x + 1, y + 11, x * 5 + y + 31, 255]
    }

    fn screen() -> Vec<u8> {
        (0..5)
            .flat_map(|y| (0..3).flat_map(move |x| pixel(x, y)))
            .collect()
    }

    fn readback(host: Host) -> Vec<u8> {
        let mut source = screen();
        if matches!(host, Host::Winit) {
            // The two real host projections have opposite readback order.
            source = source.chunks_exact(12).rev().flatten().copied().collect();
        }
        source
    }

    #[test]
    fn nested_screenshot_memory_and_file_queue_the_same_region() {
        let mut host = CaptureHost {
            screenshot_requests: ScreenshotQueue::isolated_for_test(),
            needs_render: false,
        };
        let file = std::path::Path::new("region.png");
        assert!(
            host.take_screenshot_region_to_file(file, -2, 5, 37, 19)
                .unwrap()
        );
        assert!(host.needs_render);
        host.needs_render = false;
        let (sender, _receiver, cancellation) = screenshot::screenshot_memory_channel();
        assert!(
            host.take_screenshot_region_to_memory(sender, -2, 5, 37, 19)
                .unwrap()
        );
        assert!(host.needs_render);

        let mut requests = host.screenshot_requests.take_all();
        assert_eq!(requests.len(), 2);
        let mut next = || {
            let Some(ScreenshotRequest::Region {
                path,
                x,
                y,
                width,
                height,
                ..
            }) = requests.pop_front()
            else {
                panic!("a selected region must not fall back to the full desktop");
            };
            assert_eq!((x, y, width, height), (-2, 5, 37, 19));
            path
        };
        assert!(matches!(next(), ScreenshotDestination::File(path) if path == file));
        let memory = next();
        assert!(matches!(memory, ScreenshotDestination::Memory(_)));
        assert!(!memory.is_cancelled());
        cancellation.cancel();
        assert!(memory.is_cancelled());
    }

    #[test]
    fn nested_screenshot_memory_delivers_only_selected_pixels() {
        for projection in [Host::X11, Host::Winit] {
            let mut host = CaptureHost {
                screenshot_requests: ScreenshotQueue::isolated_for_test(),
                needs_render: false,
            };
            let (sender, receiver, _) = screenshot::screenshot_memory_channel();
            assert!(
                host.take_screenshot_region_to_memory(sender, 1, 3, 2, 1)
                    .unwrap()
            );
            let Some(ScreenshotRequest::Region {
                path: target @ ScreenshotDestination::Memory(_),
                x,
                y,
                width,
                height,
                ..
            }) = host.screenshot_requests.take_all().pop_front()
            else {
                panic!("expected an in-memory region");
            };
            let region = capture::clip_region(3, 5, x, y, width, height).unwrap();
            let (pixels, width, height) =
                capture_pixels(&readback(projection), 3, 5, projection, true, Some(region))
                    .unwrap();
            screenshot::save_screenshot_owned(target, pixels, width, height).unwrap();
            let png = receiver.recv_timeout(std::time::Duration::ZERO).unwrap();
            let image = image::load_from_memory(&png).unwrap().to_rgba8();
            assert_eq!(image.dimensions(), (2, 1));
            assert_eq!(image.get_pixel(0, 0).0, pixel(1, 3));
            assert_eq!(image.get_pixel(1, 0).0, pixel(2, 3));
        }
    }

    #[test]
    fn nested_screenshot_orientation_preserves_asymmetric_screen_coordinates() {
        for host in [Host::X11, Host::Winit] {
            let (pixels, width, height) =
                capture_pixels(&readback(host), 3, 5, host, true, None).unwrap();
            assert_eq!((width, height), (3, 5));
            assert_eq!(pixels, screen());
            assert_eq!(&pixels[..4], &pixel(0, 0));
            assert_eq!(&pixels[56..60], &pixel(2, 4));
        }
        // Preserve the existing winit path when a mapping is already upright.
        assert_eq!(
            capture_pixels(&screen(), 3, 5, Host::Winit, false, None)
                .unwrap()
                .0,
            screen()
        );
    }

    #[test]
    fn nested_screenshot_regions_use_screen_coordinates_after_orientation() {
        for host in [Host::X11, Host::Winit] {
            for (x, y, width, height, expected_width, expected_height, coordinates) in [
                (-1, -1, 3, 3, 2, 2, vec![(0, 0), (1, 0), (0, 1), (1, 1)]),
                (1, 3, 20, 20, 2, 2, vec![(1, 3), (2, 3), (1, 4), (2, 4)]),
                (0, 4, 3, 1, 3, 1, vec![(0, 4), (1, 4), (2, 4)]),
                (
                    2,
                    0,
                    1,
                    5,
                    1,
                    5,
                    vec![(2, 0), (2, 1), (2, 2), (2, 3), (2, 4)],
                ),
                (0, 2, 3, 1, 3, 1, vec![(0, 2), (1, 2), (2, 2)]),
            ] {
                let region = capture::clip_region(3, 5, x, y, width, height).unwrap();
                let (pixels, width, height) =
                    capture_pixels(&readback(host), 3, 5, host, true, Some(region)).unwrap();
                assert_eq!((width, height), (expected_width, expected_height));
                let expected: Vec<_> = coordinates
                    .into_iter()
                    .flat_map(|(x, y)| pixel(x, y))
                    .collect();
                assert_eq!(pixels, expected, "capture at ({x}, {y})");
            }
        }
    }
}
