//! Register either a private PRIME image or a scanout-local copy with ADDFB2.
//! Only the allocator exports these images. Client buffers and local GBM
//! objects can have other GEM handle owners and never enter this path.
use super::{DrmDeviceFd, Fourcc};
use smithay::backend::allocator::{Buffer, Format, Modifier, dmabuf::Dmabuf, format::get_opaque};
use smithay::reexports::drm::{
    buffer::{self, PlanarBuffer},
    control::{Device as _, FbCmd2Flags, framebuffer},
};
use std::io;

#[derive(Debug)]
pub(in super::super) struct RegisteredFramebuffer {
    pub(super) drm: DrmDeviceFd,
    pub(super) handle: framebuffer::Handle,
    pub(super) format: Format,
}

impl Drop for RegisteredFramebuffer {
    fn drop(&mut self) {
        let _ = self.drm.destroy_framebuffer(self.handle);
    }
}

// PRIME_FD_TO_HANDLE de-duplicates imports on the same DRM file. In
// particular several planes may refer to the same GEM object. Release
// each distinct handle once, even on a partial import or failed ADDFB2.
struct Imported<F: Fn(buffer::Handle)> {
    handles: [Option<buffer::Handle>; 4],
    close: F,
}

impl<F: Fn(buffer::Handle)> Drop for Imported<F> {
    fn drop(&mut self) {
        for (i, &handle) in self.handles.iter().enumerate() {
            if let Some(handle) = handle
                && !self.handles[..i].contains(&Some(handle))
            {
                (self.close)(handle);
            }
        }
    }
}

// ADDFB2 preserves the exact pixel format, including XR30 vs AR30.
// Legacy ADDFB can infer a different format from depth and bpp alone.
struct Layout {
    size: (u32, u32),
    format: Format,
    handles: [Option<buffer::Handle>; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
}

impl PlanarBuffer for Layout {
    fn size(&self) -> (u32, u32) {
        self.size
    }
    fn format(&self) -> Fourcc {
        self.format.code
    }
    fn modifier(&self) -> Option<Modifier> {
        (self.format.modifier != Modifier::Invalid).then_some(self.format.modifier)
    }
    fn pitches(&self) -> [u32; 4] {
        self.pitches
    }
    fn offsets(&self) -> [u32; 4] {
        self.offsets
    }
    fn handles(&self) -> [Option<buffer::Handle>; 4] {
        self.handles
    }
}

fn register<T>(
    image: &Dmabuf,
    opaque: bool,
    mut import: impl FnMut(std::os::fd::BorrowedFd<'_>) -> io::Result<buffer::Handle>,
    close: impl Fn(buffer::Handle),
    add: impl FnMut(&dyn PlanarBuffer, FbCmd2Flags) -> io::Result<T>,
) -> io::Result<(T, Format)> {
    if !(1..=4).contains(&image.num_planes()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid DMA-BUF plane count",
        ));
    }
    let mut imported = Imported {
        handles: [None; 4],
        close,
    };
    for (i, fd) in image.handles().enumerate() {
        imported.handles[i] = Some(import(fd)?);
    }
    let mut strides = image.strides();
    let mut offsets = image.offsets();
    let layout = Layout {
        size: (image.width(), image.height()),
        format: image.format(),
        handles: imported.handles,
        pitches: std::array::from_fn(|_| strides.next().unwrap_or(0)),
        offsets: std::array::from_fn(|_| offsets.next().unwrap_or(0)),
    };
    // Drop the temporary imports only after ADDFB2 has pinned the objects.
    add_layout(layout, opaque, add)
}

fn add_layout<T>(
    mut fb: Layout,
    opaque: bool,
    mut add: impl FnMut(&dyn PlanarBuffer, FbCmd2Flags) -> io::Result<T>,
) -> io::Result<(T, Format)> {
    if opaque && let Some(code) = get_opaque(fb.format.code) {
        fb.format.code = code;
    }
    let handle = if fb.modifier().is_some() {
        match add(&fb, FbCmd2Flags::MODIFIERS) {
            Ok(handle) => handle,
            // Older KMS drivers reject the modifiers flag. Only LINEAR
            // can be retried without losing the layout of the image.
            Err(error)
                if fb.format.modifier == Modifier::Linear
                    && matches!(
                        error.kind(),
                        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
                    ) =>
            {
                fb.format.modifier = Modifier::Invalid;
                add(&fb, FbCmd2Flags::empty())?
            }
            Err(error) => return Err(error),
        }
    } else {
        add(&fb, FbCmd2Flags::empty())?
    };
    // ADDFB2 retains the GEM objects independently of their file handles.
    Ok((handle, fb.format))
}

impl RegisteredFramebuffer {
    pub(super) fn linear(
        drm: &DrmDeviceFd,
        image: &impl buffer::Buffer,
        opaque: bool,
    ) -> io::Result<Self> {
        let layout = Layout {
            size: image.size(),
            format: Format {
                code: image.format(),
                modifier: Modifier::Linear,
            },
            handles: [Some(image.handle()), None, None, None],
            pitches: [image.pitch(), 0, 0, 0],
            offsets: [0; 4],
        };
        let (handle, format) = add_layout(layout, opaque, |buffer, flags| {
            drm.add_planar_framebuffer(buffer, flags)
        })?;
        Ok(Self {
            drm: drm.clone(),
            handle,
            format,
        })
    }

    pub(super) fn import(drm: &DrmDeviceFd, image: &Dmabuf, opaque: bool) -> io::Result<Self> {
        let (handle, format) = register(
            image,
            opaque,
            |fd| drm.prime_fd_to_buffer(fd),
            |handle| {
                let _ = drm.close_buffer(handle);
            },
            |buffer, flags| drm.add_planar_framebuffer(buffer, flags),
        )?;
        Ok(Self {
            drm: drm.clone(),
            handle,
            format,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::allocator::dmabuf::DmabufFlags;
    use smithay::reexports::drm::control::from_u32;
    use std::{cell::RefCell, fs::File, os::fd::OwnedFd};

    fn image(modifier: Modifier, planes: u32) -> Dmabuf {
        let mut builder = Dmabuf::builder(
            (320, 240),
            Fourcc::Argb2101010,
            modifier,
            DmabufFlags::empty(),
        );
        for i in 0..planes {
            let fd: OwnedFd = File::open("/dev/null").unwrap().into();
            assert!(builder.add_plane(fd, i * 4096, 1280 + i * 256));
        }
        builder.build().unwrap()
    }

    #[test]
    fn prime_uses_all_planes_and_releases_each_gem_handle_once() {
        let layout = Modifier::Generic_16_16_tile;
        let mut handles = [7, 8, 7].into_iter();
        let closed = RefCell::new(Vec::new());
        let (fb, format) = register(
            &image(layout, 3),
            true,
            |_| Ok(from_u32(handles.next().unwrap()).unwrap()),
            |h| closed.borrow_mut().push(u32::from(h)),
            |fb, flags| {
                assert!(closed.borrow().is_empty());
                assert_eq!(fb.size(), (320, 240));
                assert_eq!(fb.format(), Fourcc::Xrgb2101010);
                assert_eq!(fb.modifier(), Some(layout));
                assert_eq!(flags, FbCmd2Flags::MODIFIERS);
                assert_eq!(
                    fb.handles().map(|h| h.map(u32::from)),
                    [Some(7), Some(8), Some(7), None]
                );
                assert_eq!(fb.pitches(), [1280, 1536, 1792, 0]);
                assert_eq!(fb.offsets(), [0, 4096, 8192, 0]);
                Ok(43)
            },
        )
        .unwrap();
        assert_eq!(fb, 43);
        assert_eq!(format.code, Fourcc::Xrgb2101010);
        assert_eq!(format.modifier, layout);
        assert_eq!(closed.into_inner(), [7, 8]);
    }

    #[test]
    fn prime_releases_partial_imports_and_never_strips_a_tiled_modifier() {
        for fail_at in 0..=3 {
            let closed = RefCell::new(Vec::new());
            let mut imported = 0;
            let mut adds = 0;
            let result: io::Result<((), _)> = register(
                &image(Modifier::Generic_16_16_tile, 3),
                false,
                |_| {
                    if imported == fail_at {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                    imported += 1;
                    Ok(from_u32(imported).unwrap())
                },
                |h| closed.borrow_mut().push(u32::from(h)),
                |fb, flags| {
                    adds += 1;
                    assert_eq!(fb.format(), Fourcc::Argb2101010);
                    assert_eq!(flags, FbCmd2Flags::MODIFIERS);
                    Err(io::ErrorKind::InvalidInput.into())
                },
            );
            assert!(result.is_err());
            assert_eq!(adds, usize::from(fail_at == 3));
            assert_eq!(closed.into_inner(), (1..=fail_at).collect::<Vec<_>>());
        }
    }

    #[test]
    fn prime_linear_retry_preserves_depth_and_reports_the_registered_layout() {
        let mut attempts = vec![];
        let (_, format) = register(
            &image(Modifier::Linear, 1),
            false,
            |_| Ok(from_u32(17).unwrap()),
            |_| {},
            |fb, flags| {
                assert_eq!(fb.format(), Fourcc::Argb2101010);
                assert_eq!(
                    fb.modifier().is_some(),
                    flags.contains(FbCmd2Flags::MODIFIERS)
                );
                attempts.push(fb.modifier());
                if attempts.len() == 1 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(attempts, [Some(Modifier::Linear), None]);
        assert_eq!(format.modifier, Modifier::Invalid);
        assert_eq!(format.code, Fourcc::Argb2101010);
    }
}
