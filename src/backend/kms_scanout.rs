//! A swapchain image belongs to the render GPU. Prefer PRIME import on a
//! second card. If it cannot import the image, pair this specific slot with
//! a scanout-local buffer that lives until its framebuffer is released.
use super::{DrmDeviceFd, Fourcc, GbmBufferFlags, GbmDevice, NodeFilter};
use crate::sync_ext::MutexExt;
use smithay::backend::{
    allocator::{Buffer, Format, gbm::GbmBuffer},
    drm::{
        Framebuffer,
        exporter::{ExportBuffer, ExportFramebuffer, gbm::GbmFramebufferExporter},
        gbm::{GbmFramebuffer, framebuffer_from_bo},
    },
    renderer::sync::SyncPoint,
};
use smithay::reexports::drm::control::framebuffer;
use std::{cell::Cell, io, rc::Rc, sync::Mutex};

#[derive(Debug, Clone)]
pub(super) struct ScanoutExporter {
    direct: GbmFramebufferExporter<DrmDeviceFd>,
    secondary: Option<GbmDevice<DrmDeviceFd>>,
    copying: Rc<Cell<bool>>,
}

impl ScanoutExporter {
    pub(super) fn path(&self) -> crate::backend::api::ScanoutBufferPath {
        use crate::backend::api::ScanoutBufferPath;
        if self.secondary.is_none() {
            ScanoutBufferPath::Local
        } else if self.copying.get() {
            ScanoutBufferPath::CpuCopy
        } else {
            ScanoutBufferPath::Prime
        }
    }

    pub(super) fn local(gbm: GbmDevice<DrmDeviceFd>, filter: NodeFilter) -> Self {
        Self {
            direct: GbmFramebufferExporter::new(gbm, filter),
            secondary: None,
            copying: Rc::default(),
        }
    }

    pub(super) fn secondary(gbm: GbmDevice<DrmDeviceFd>) -> Self {
        Self {
            secondary: Some(gbm.clone()),
            ..Self::local(gbm, NodeFilter::None)
        }
    }
}

#[derive(Debug)]
pub(super) struct ScanoutFramebuffer {
    // DRM must release the framebuffer before dropping its backing storage.
    fb: GbmFramebuffer,
    local: Option<Mutex<GbmBuffer>>,
}

impl AsRef<framebuffer::Handle> for ScanoutFramebuffer {
    fn as_ref(&self) -> &framebuffer::Handle {
        self.fb.as_ref()
    }
}

impl Framebuffer for ScanoutFramebuffer {
    fn format(&self) -> Format {
        self.fb.format()
    }
}

impl ExportFramebuffer<GbmBuffer> for ScanoutExporter {
    type Framebuffer = ScanoutFramebuffer;
    type Error = io::Error;

    fn can_add_framebuffer(&self, buffer: &ExportBuffer<'_, GbmBuffer>) -> bool {
        self.direct.can_add_framebuffer(buffer)
    }

    fn add_framebuffer(
        &self,
        drm: &DrmDeviceFd,
        buffer: ExportBuffer<'_, GbmBuffer>,
        use_opaque: bool,
    ) -> io::Result<Option<Self::Framebuffer>> {
        let direct = |buffer| {
            self.direct
                .add_framebuffer(drm, buffer, use_opaque)
                .map(|fb| fb.map(|fb| ScanoutFramebuffer { fb, local: None }))
                .map_err(io::Error::other)
        };
        let (Some(gbm), ExportBuffer::Allocator(source)) = (&self.secondary, &buffer) else {
            return direct(buffer);
        };
        let format = source.format().code;
        if !matches!(format, Fourcc::Argb8888 | Fourcc::Xrgb8888) {
            return direct(buffer);
        }
        if !self.copying.get() {
            match direct(ExportBuffer::Allocator(source)) {
                Ok(fb) => return Ok(fb),
                Err(error) => {
                    log::info!(
                        "[kms] secondary PRIME import failed, copying into local scanout buffers: {error}"
                    );
                    self.copying.set(true);
                }
            }
        }
        let bo = gbm.create_buffer_object(
            source.width(),
            source.height(),
            format,
            GbmBufferFlags::SCANOUT | GbmBufferFlags::LINEAR,
        )?;
        let local = GbmBuffer::from_bo(bo, true);
        let fb = framebuffer_from_bo(drm, &local, use_opaque).map_err(io::Error::other)?;
        Ok(Some(ScanoutFramebuffer {
            fb,
            local: Some(Mutex::new(local)),
        }))
    }

    fn finish_frame(
        &self,
        source: &GbmBuffer,
        fb: &Self::Framebuffer,
        sync: &SyncPoint,
    ) -> io::Result<()> {
        let Some(local) = &fb.local else {
            return Ok(());
        };
        // Map only after the producer fence. GBM handles cache maintenance
        // and gives the two mappings independent pitches.
        sync.wait().map_err(io::Error::other)?;
        let (w, h) = (source.width(), source.height());
        source.map(0, 0, w, h, |src| {
            local.lock_safe().map_mut(0, 0, w, h, |dst| {
                let stride = dst.stride() as usize;
                copy_rows(
                    src.buffer(),
                    src.stride() as usize,
                    dst.buffer_mut(),
                    stride,
                    w as usize,
                    h as usize,
                )
            })?
        })?
    }
}

fn copy_rows(
    src: &[u8],
    src_pitch: usize,
    dst: &mut [u8],
    dst_pitch: usize,
    width: usize,
    height: usize,
) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid cross-device scanout mapping",
        )
    };
    let bytes = width.checked_mul(4).ok_or_else(invalid)?;
    if bytes == 0
        || height == 0
        || src_pitch < bytes
        || dst_pitch < bytes
        || src.len() / src_pitch < height
        || dst.len() / dst_pitch < height
    {
        return Err(invalid());
    }
    for (from, to) in src
        .chunks_exact(src_pitch)
        .zip(dst.chunks_exact_mut(dst_pitch))
        .take(height)
    {
        to[..bytes].copy_from_slice(&from[..bytes]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::copy_rows;

    #[test]
    fn scanout_copy_respects_both_pitches_and_ignores_padding() {
        let src = [1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99];
        let mut dst = [0; 16];
        copy_rows(&src, 6, &mut dst, 8, 1, 2).unwrap();
        assert_eq!(dst, [1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0]);
    }

    #[test]
    fn malformed_mappings_cannot_partially_overwrite_a_frame() {
        for (a, b, w, h) in [
            (4, 4, 1, 3),
            (0, 4, 1, 2),
            (4, 3, 1, 2),
            (3, 4, 1, 2),
            (4, 4, usize::MAX, 1),
        ] {
            let mut dst = [0; 8];
            assert!(copy_rows(&[7; 8], a, &mut dst, b, w, h).is_err());
            assert_eq!(dst, [0; 8]);
        }
    }
}
