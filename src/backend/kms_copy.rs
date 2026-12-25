//! Scanout-local fallback for packed 32-bit pixels. Both 8:8:8:8 and
//! 2:10:10:10 formats are copied without any channel conversion.
use super::{DrmDeviceFd, Fourcc, GbmBufferFlags, GbmDevice, RegisteredFramebuffer, copy_rows};
use crate::sync_ext::MutexExt;
use smithay::backend::{
    allocator::{
        Allocator, Buffer, Modifier,
        dumb::{DumbAllocator, DumbBuffer},
        gbm::GbmBuffer,
    },
    renderer::sync::SyncPoint,
};
use smithay::reexports::drm::{buffer::Buffer as DrmBuffer, control::Device as _};
use std::{
    io,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Debug)]
enum Target {
    Gbm(GbmBuffer),
    Dumb(DumbBuffer),
}

impl Target {
    fn with_mapping<T>(
        &mut self,
        drm: &DrmDeviceFd,
        f: impl FnOnce(&mut [u8], usize) -> io::Result<T>,
    ) -> io::Result<T> {
        match self {
            Self::Gbm(bo) => {
                let (w, h) = (bo.width(), bo.height());
                bo.map_mut(0, 0, w, h, |map| {
                    let stride = map.stride() as usize;
                    f(map.buffer_mut(), stride)
                })?
            }
            Self::Dumb(bo) => {
                // The owner and its mutex stay live for the entire mapping.
                let mut handle = *bo.handle();
                let pitch = handle.pitch() as usize;
                let mut map = drm.map_dumb_buffer(&mut handle)?;
                f(&mut map, pitch)
            }
        }
    }
}

#[derive(Debug)]
pub(in super::super) struct CopyFramebuffer {
    // Release the framebuffer before the local GEM allocation.
    pub(super) fb: RegisteredFramebuffer,
    target: Mutex<Target>,
    format: Fourcc,
    size: (u32, u32),
    complete: AtomicBool,
}

impl CopyFramebuffer {
    pub(super) fn new(
        drm: &DrmDeviceFd,
        gbm: Option<&GbmDevice<DrmDeviceFd>>,
        source: &GbmBuffer,
        opaque: bool,
    ) -> io::Result<Self> {
        let (w, h) = (source.width(), source.height());
        let format = Buffer::format(source).code;
        let validate = |len, pitch| super::check_mapping(len, pitch, w as usize, h as usize);
        // Reject unmappable configurations during the swapchain probe.
        // The source is not yet rendered, so only inspect the mapping shape.
        source.map(0, 0, w, h, |map| {
            validate(map.buffer().len(), map.stride() as usize)
        })??;
        let make = |mut target: Target| -> io::Result<Self> {
            target.with_mapping(drm, |bytes, pitch| validate(bytes.len(), pitch))?;
            let fb = match &target {
                Target::Gbm(bo) => RegisteredFramebuffer::linear(drm, bo, opaque)?,
                Target::Dumb(bo) => RegisteredFramebuffer::linear(drm, bo.handle(), opaque)?,
            };
            Ok(Self {
                fb,
                target: Mutex::new(target),
                format,
                size: (w, h),
                complete: AtomicBool::new(false),
            })
        };
        // Some KMS-only devices lack a GBM implementation. Their native
        // dumb buffers use a driver-provided pitch and need no PRIME import.
        if let Some(gbm) = gbm
            && let Ok(bo) = gbm.create_buffer_object(
                w,
                h,
                format,
                GbmBufferFlags::SCANOUT | GbmBufferFlags::LINEAR,
            )
            && bo.plane_count() == 1
            && bo.offset(0) == 0
            && bo.format() == format
            && matches!(bo.modifier(), Modifier::Linear | Modifier::Invalid)
            && let Ok(fb) = make(Target::Gbm(GbmBuffer::from_bo(bo, true)))
        {
            return Ok(fb);
        }
        let bo =
            DumbAllocator::new(drm.clone()).create_buffer(w, h, format, &[Modifier::Linear])?;
        make(Target::Dumb(bo))
    }

    pub(super) fn complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    pub(super) fn finish(&self, source: &GbmBuffer, sync: &SyncPoint) -> io::Result<()> {
        self.complete.store(false, Ordering::Release);
        let (w, h) = self.size;
        if (source.width(), source.height()) != self.size
            || Buffer::format(source).code != self.format
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "scanout copy source changed",
            ));
        }
        sync.wait().map_err(io::Error::other)?;
        source.map(0, 0, w, h, |src| {
            self.target
                .lock_safe()
                .with_mapping(&self.fb.drm, |dst, pitch| {
                    copy_rows(
                        src.buffer(),
                        src.stride() as usize,
                        dst,
                        pitch,
                        w as usize,
                        h as usize,
                    )
                })
        })??;
        // Publish proof only after both mappings, including GBM writeback,
        // have finished. The output checks the matching commit separately.
        self.complete.store(true, Ordering::Release);
        Ok(())
    }
}
