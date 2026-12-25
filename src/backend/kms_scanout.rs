//! Each secondary CRTC negotiates its own swapchain. Try PRIME without
//! allocating or mapping storage on the scanout GPU. Only a rejected
//! configuration may use a scanout-local, same-depth copy.
use super::{DrmDeviceFd, Fourcc, GbmBufferFlags, GbmDevice, NodeFilter};
use crate::backend::api::ScanoutBufferPath;
use smithay::backend::{
    allocator::{
        Allocator, Buffer, Format, Modifier,
        dmabuf::AsDmabuf,
        format::get_opaque,
        gbm::{GbmBuffer, GbmConvertError},
    },
    drm::{
        Framebuffer,
        compositor::{FrameError, RenderFrameError},
        exporter::{ExportBuffer, ExportFramebuffer, gbm::GbmFramebufferExporter},
        gbm::{GbmFramebuffer, framebuffer_from_dmabuf},
    },
    renderer::sync::SyncPoint,
};
use smithay::reexports::drm::control::framebuffer;
use smithay::wayland::dmabuf::get_dmabuf;
use std::io;

#[path = "kms_client.rs"]
mod client;
pub(super) use client::{client_blocker, matching_pq_peak, probe_client_formats};

#[path = "kms_prime.rs"]
mod prime;
use prime::RegisteredFramebuffer;
#[path = "kms_copy.rs"]
mod copy;
use copy::CopyFramebuffer;

pub(super) const COLOR_FORMATS: [Fourcc; 4] = [
    Fourcc::Argb2101010,
    Fourcc::Xrgb2101010,
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
];

/// Synchronization established before queueing a PRIME framebuffer.
/// Only the matching flip can confirm KMS accepted the client's sync_file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrimeSync {
    RenderComplete,
    RenderFence,
    ClientImplicit,
    ClientAcquire,
}

impl PrimeSync {
    pub(super) fn confirmed(
        self,
        matched: bool,
        client_fence: impl FnOnce() -> bool,
    ) -> Option<&'static str> {
        matched.then(|| match self {
            Self::RenderComplete => "render_complete",
            Self::RenderFence => "in_fence_fd",
            Self::ClientImplicit => "client_implicit",
            Self::ClientAcquire if client_fence() => "client_in_fence_fd",
            Self::ClientAcquire => "client_acquire",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RenderRecovery {
    RetryOutput,
    ReprobeSecondary,
    RecoverDrm,
}

/// The local exporter preserves the Smithay error inside io::Error::other.
/// Inspect the original errno so losing DRM master or the device during
/// ADDFB still reaches the session recovery path.
fn local_storage_failure(error: &io::Error) -> bool {
    use smithay::backend::drm::{exporter::gbm::Error as ExportError, gbm::Error as GbmError};
    let cause = match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ExportError>())
    {
        Some(ExportError::Gbm(GbmError::Drm(access))) => &access.source,
        Some(ExportError::Gbm(GbmError::Import(err))) => err,
        Some(ExportError::Dmabuf(_)) => return true,
        None => error,
    };
    super::queue_retry_is_local(cause.raw_os_error()) || cause.kind() == io::ErrorKind::OutOfMemory
}

/// A swapchain belongs to one CRTC even when its GPU drives several heads.
/// Only secondary storage can switch between PRIME and a scanout-local copy.
pub(super) fn render_recovery<R: std::error::Error>(
    cross_device: bool,
    error: &RenderFrameError<io::Error, GbmConvertError, io::Error, R>,
) -> RenderRecovery {
    use RenderFrameError::PrepareFrame;
    use RenderRecovery::*;
    match error {
        PrepareFrame(FrameError::NoFreeSlotsError) => RetryOutput,
        PrepareFrame(FrameError::AsDmabufError(_) | FrameError::NoFramebuffer) => {
            if cross_device {
                ReprobeSecondary
            } else {
                RetryOutput
            }
        }
        PrepareFrame(FrameError::Allocator(err) | FrameError::FramebufferExport(err)) => {
            if cross_device {
                ReprobeSecondary
            } else if local_storage_failure(err) {
                RetryOutput
            } else {
                RecoverDrm
            }
        }
        _ if cross_device => RetryOutput,
        _ => RecoverDrm,
    }
}

#[derive(Debug, Clone)]
pub(super) enum ScanoutAllocator {
    Local(super::GbmAllocator<DrmDeviceFd>),
    Secondary(GbmDevice<DrmDeviceFd>),
}

impl Allocator for ScanoutAllocator {
    type Buffer = GbmBuffer;
    type Error = io::Error;

    fn create_buffer(
        &mut self,
        width: u32,
        height: u32,
        code: Fourcc,
        modifiers: &[Modifier],
    ) -> io::Result<GbmBuffer> {
        let gbm = match self {
            Self::Local(allocator) => {
                return allocator.create_buffer(width, height, code, modifiers);
            }
            Self::Secondary(gbm) => gbm,
        };
        // Pin every slot to the layout that passed this CRTC's KMS test.
        // Never let an implicit driver choice create a foreign tiled image.
        let &[modifier] = modifiers else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected one PRIME layout",
            ));
        };
        if modifier != Modifier::Invalid {
            match gbm.create_buffer_object_with_modifiers(
                width,
                height,
                code,
                std::iter::once(modifier),
            ) {
                Ok(bo) if bo.modifier() == modifier => return Ok(GbmBuffer::from_bo(bo, false)),
                Err(err) if modifier != Modifier::Linear => return Err(err),
                Ok(_) if modifier != Modifier::Linear => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "GBM ignored the requested PRIME layout",
                    ));
                }
                _ => {}
            }
        }
        // The render GPU need not be able to scan out its own linear
        // buffer. Only the destination CRTC is going to display it.
        let flags = GbmBufferFlags::RENDERING | GbmBufferFlags::LINEAR;
        let bo = gbm
            .create_buffer_object(width, height, code, flags | GbmBufferFlags::SCANOUT)
            .or_else(|_| gbm.create_buffer_object(width, height, code, flags))?;
        if !matches!(bo.modifier(), Modifier::Linear | Modifier::Invalid) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "GBM returned a non-linear layout for a linear PRIME buffer",
            ));
        }
        Ok(GbmBuffer::from_bo(bo, true))
    }
}

// The intersection advertised by EGL and KMS does not guarantee PRIME
// import or a successful plane test. Try every explicit layout before
// falling back to forced-linear storage for the same color depth.
fn secondary_layouts(mut layouts: Vec<Modifier>, copy: bool) -> Vec<Vec<Modifier>> {
    if copy {
        layouts.retain(|m| matches!(m, Modifier::Linear | Modifier::Invalid));
    }
    layouts.sort_by_key(|m| match m {
        Modifier::Invalid => 2,
        Modifier::Linear => 1,
        _ => 0,
    });
    layouts.into_iter().map(|layout| vec![layout]).collect()
}

#[derive(Debug, Clone)]
pub(super) enum ScanoutExporter {
    Local(GbmFramebufferExporter<DrmDeviceFd>),
    Prime(Option<GbmDevice<DrmDeviceFd>>),
    Copy(Option<GbmDevice<DrmDeviceFd>>),
}

impl ScanoutExporter {
    pub(super) fn local(gbm: GbmDevice<DrmDeviceFd>, filter: NodeFilter) -> Self {
        Self::Local(GbmFramebufferExporter::new(gbm, filter))
    }
}

#[derive(Debug)]
pub(super) enum ScanoutFramebuffer {
    Local(GbmFramebuffer),
    Prime(RegisteredFramebuffer),
    Client(GbmFramebuffer),
    Copy(Box<CopyFramebuffer>),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Storage {
    pub(super) path: ScanoutBufferPath,
    pub(super) format: Format,
    pub(super) copy_complete: bool,
}

impl Storage {
    pub(super) fn verified_10bit(self, allocated: Fourcc) -> bool {
        let proven = match self.path {
            ScanoutBufferPath::Prime => true,
            ScanoutBufferPath::CpuCopy => {
                self.copy_complete
                    && matches!(self.format.modifier, Modifier::Linear | Modifier::Invalid)
            }
            ScanoutBufferPath::Local => false,
        };
        proven
            && matches!(allocated, Fourcc::Argb2101010 | Fourcc::Xrgb2101010)
            && (self.format.code == allocated || get_opaque(allocated) == Some(self.format.code))
    }

    pub(super) fn fourcc(self) -> String {
        String::from_utf8_lossy(&(self.format.code as u32).to_le_bytes()).into_owned()
    }

    pub(super) fn modifier(self) -> Option<u64> {
        (self.format.modifier != Modifier::Invalid).then(|| self.format.modifier.into())
    }
}

impl ScanoutFramebuffer {
    pub(super) fn storage(&self) -> Storage {
        let path = match self {
            Self::Local(_) => ScanoutBufferPath::Local,
            Self::Prime(_) | Self::Client(_) => ScanoutBufferPath::Prime,
            Self::Copy(_) => ScanoutBufferPath::CpuCopy,
        };
        Storage {
            path,
            format: self.format(),
            copy_complete: matches!(self,Self::Copy(copy) if copy.complete()),
        }
    }
}

impl AsRef<framebuffer::Handle> for ScanoutFramebuffer {
    fn as_ref(&self) -> &framebuffer::Handle {
        match self {
            Self::Local(fb) | Self::Client(fb) => fb.as_ref(),
            Self::Copy(copy) => &copy.fb.handle,
            Self::Prime(fb) => &fb.handle,
        }
    }
}

impl Framebuffer for ScanoutFramebuffer {
    fn format(&self) -> Format {
        match self {
            Self::Local(fb) | Self::Client(fb) => fb.format(),
            Self::Copy(copy) => copy.fb.format,
            Self::Prime(fb) => fb.format,
        }
    }
}

impl ExportFramebuffer<GbmBuffer> for ScanoutExporter {
    type Framebuffer = ScanoutFramebuffer;
    type Error = io::Error;

    fn can_add_framebuffer(&self, buffer: &ExportBuffer<'_, GbmBuffer>) -> bool {
        match self {
            Self::Local(exporter) => exporter.can_add_framebuffer(buffer),
            Self::Prime(gbm) | Self::Copy(gbm) => match buffer {
                ExportBuffer::Allocator(_) => true,
                ExportBuffer::Wayland(buffer) => {
                    gbm.is_some()
                        && get_dmabuf(buffer).is_ok_and(|image| client::can_register(image))
                }
            },
        }
    }

    fn swapchain_modifier_sets(&self, layouts: Vec<Modifier>) -> Vec<Vec<Modifier>> {
        match self {
            Self::Local(_) => vec![layouts],
            Self::Prime(_) => secondary_layouts(layouts, false),
            Self::Copy(_) => secondary_layouts(layouts, true),
        }
    }

    fn swapchain_fallback(&self) -> Option<Self> {
        match self {
            Self::Prime(gbm) => Some(Self::Copy(gbm.clone())),
            _ => None,
        }
    }

    fn add_framebuffer(
        &self,
        drm: &DrmDeviceFd,
        buffer: ExportBuffer<'_, GbmBuffer>,
        use_opaque: bool,
    ) -> io::Result<Option<Self::Framebuffer>> {
        if let (Self::Prime(gbm) | Self::Copy(gbm), ExportBuffer::Wayland(buffer)) = (self, &buffer)
        {
            let Some(gbm) = gbm else { return Ok(None) };
            let Ok(image) = get_dmabuf(buffer) else {
                return Ok(None);
            };
            if !client::can_register(image) {
                return Ok(None);
            }
            // GBM owns the receiver's GEM handles, including aliases with
            // other BOs on this DRM file. Never close a client import via
            // the private swapchain's transient PRIME handle path.
            let fb = framebuffer_from_dmabuf(drm, gbm, image, use_opaque, false)
                .map_err(io::Error::other)?;
            if !client::layout_preserved(image.format(), fb.format(), use_opaque) {
                return Ok(None);
            }
            return Ok(Some(ScanoutFramebuffer::Client(fb)));
        }
        let gbm = match self {
            Self::Local(exporter) => {
                return exporter
                    .add_framebuffer(drm, buffer, use_opaque)
                    .map(|fb| fb.map(ScanoutFramebuffer::Local))
                    .map_err(io::Error::other);
            }
            Self::Prime(_) => {
                let ExportBuffer::Allocator(source) = buffer else {
                    return Ok(None);
                };
                let image = source.export().map_err(io::Error::other)?;
                return RegisteredFramebuffer::import(drm, &image, use_opaque)
                    .map(|fb| Some(ScanoutFramebuffer::Prime(fb)));
            }
            Self::Copy(gbm) => gbm,
        };
        let ExportBuffer::Allocator(source) = buffer else {
            return Ok(None);
        };
        let format = source.format();
        if !COLOR_FORMATS.contains(&format.code)
            || !matches!(format.modifier, Modifier::Linear | Modifier::Invalid)
        {
            return Ok(None);
        }
        CopyFramebuffer::new(drm, gbm.as_ref(), source, use_opaque)
            .map(|copy| Some(ScanoutFramebuffer::Copy(Box::new(copy))))
    }

    fn finish_frame(
        &self,
        source: &GbmBuffer,
        fb: &Self::Framebuffer,
        sync: &SyncPoint,
    ) -> io::Result<SyncPoint> {
        match fb {
            ScanoutFramebuffer::Copy(copy) => {
                copy.finish(source, sync)?;
                // The source fence has signaled. It cannot order writes
                // to a separate destination BO on the receiving GPU.
                Ok(SyncPoint::signaled())
            }
            _ => Ok(sync.clone()),
        }
    }
}

fn check_mapping(len: usize, pitch: usize, width: usize, height: usize) -> io::Result<usize> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid cross-device scanout mapping",
        )
    };
    let bytes = width.checked_mul(4).ok_or_else(invalid)?;
    if bytes == 0 || height == 0 || pitch < bytes || len / pitch < height {
        return Err(invalid());
    }
    Ok(bytes)
}

fn copy_rows(
    src: &[u8],
    src_pitch: usize,
    dst: &mut [u8],
    dst_pitch: usize,
    width: usize,
    height: usize,
) -> io::Result<()> {
    let bytes = check_mapping(src.len(), src_pitch, width, height)?;
    check_mapping(dst.len(), dst_pitch, width, height)?;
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
    use super::*;

    #[test]
    fn prime_sync_only_reports_a_client_fence_on_its_own_completed_flip() {
        for (sync, label) in [
            (PrimeSync::RenderComplete, "render_complete"),
            (PrimeSync::RenderFence, "in_fence_fd"),
            (PrimeSync::ClientImplicit, "client_implicit"),
            (PrimeSync::ClientAcquire, "client_acquire"),
        ] {
            assert_eq!(sync.confirmed(false, || panic!("unmatched frame")), None);
            assert_eq!(sync.confirmed(true, || false), Some(label));
            if sync != PrimeSync::ClientAcquire {
                assert_eq!(
                    sync.confirmed(true, || panic!("unrelated fence")),
                    Some(label)
                );
            }
        }
        // A retry without the fence must not inherit the last attachment's result.
        for accepted in [true, false, true] {
            let label = if accepted {
                "client_in_fence_fd"
            } else {
                "client_acquire"
            };
            assert_eq!(
                PrimeSync::ClientAcquire.confirmed(true, || accepted),
                Some(label)
            );
        }
    }

    #[test]
    fn render_errors_isolate_swapchain_failures_but_preserve_drm_recovery() {
        use RenderFrameError::PrepareFrame;
        use RenderRecovery::*;
        use smithay::backend::drm::{
            DrmError, exporter::gbm::Error as ExportError, gbm::Error as GbmError,
        };
        type Failure = RenderFrameError<io::Error, GbmConvertError, io::Error, io::Error>;
        let recovery = |secondary, error: &Failure| render_recovery(secondary, error);
        let wrapped = |errno| {
            PrepareFrame(FrameError::FramebufferExport(io::Error::other(
                ExportError::Gbm(GbmError::Import(io::Error::from_raw_os_error(errno))),
            )))
        };
        for error in [
            PrepareFrame(FrameError::Allocator(io::Error::from_raw_os_error(
                libc::ENOMEM,
            ))),
            PrepareFrame(FrameError::FramebufferExport(io::Error::from_raw_os_error(
                libc::ENOSPC,
            ))),
            wrapped(libc::EINVAL),
            PrepareFrame(FrameError::AsDmabufError(
                GbmConvertError::UnsupportedBuffer,
            )),
            PrepareFrame(FrameError::NoFramebuffer),
        ] {
            assert_eq!(recovery(false, &error), RetryOutput);
            assert_eq!(recovery(true, &error), ReprobeSecondary);
        }
        for errno in [
            libc::EPERM,
            libc::EACCES,
            libc::ENODEV,
            libc::ENXIO,
            libc::EIO,
        ] {
            assert_eq!(recovery(false, &wrapped(errno)), RecoverDrm);
            assert_eq!(recovery(true, &wrapped(errno)), ReprobeSecondary);
        }
        for error in [
            PrepareFrame(FrameError::DrmError(DrmError::DeviceInactive)),
            RenderFrameError::RenderFrame(smithay::backend::renderer::damage::Error::Rendering(
                io::Error::other("context lost"),
            )),
        ] {
            assert_eq!(recovery(false, &error), RecoverDrm);
            assert_eq!(recovery(true, &error), RetryOutput);
        }
        for secondary in [false, true] {
            assert_eq!(
                recovery(secondary, &PrepareFrame(FrameError::NoFreeSlotsError)),
                RetryOutput
            );
        }
    }

    #[test]
    fn explicit_prime_layouts_get_independent_trials_before_linear_and_copy() {
        use Modifier::{Generic_16_16_tile, Invalid, Linear};
        let shared = vec![Invalid, Linear, Generic_16_16_tile];
        assert_eq!(
            secondary_layouts(shared.clone(), false),
            [vec![Generic_16_16_tile], vec![Linear], vec![Invalid]]
        );
        assert_eq!(
            secondary_layouts(shared, true),
            [vec![Linear], vec![Invalid]]
        );
        assert!(secondary_layouts(vec![Generic_16_16_tile], true).is_empty());
        assert_eq!(
            &COLOR_FORMATS[..2],
            &[Fourcc::Argb2101010, Fourcc::Xrgb2101010]
        );
    }

    #[test]
    fn hdr_proof_tracks_the_committed_prime_format_and_channel_order() {
        use Fourcc::{Argb2101010, Xbgr2101010, Xrgb8888, Xrgb2101010};
        use ScanoutBufferPath::{CpuCopy, Local, Prime};
        let storage = |path, code| Storage {
            path,
            copy_complete: false,
            format: Format {
                code,
                modifier: Modifier::Linear,
            },
        };
        let opaque = storage(Prime, Xrgb2101010);
        assert_eq!(opaque.fourcc(), "XR30");
        assert_eq!(opaque.modifier(), Some(0));
        assert!(opaque.verified_10bit(Argb2101010));
        assert!(opaque.verified_10bit(Xrgb2101010));
        assert!(!opaque.verified_10bit(Xrgb8888));
        assert!(!storage(Prime, Xrgb8888).verified_10bit(Xrgb8888));
        assert!(!storage(Prime, Xbgr2101010).verified_10bit(Argb2101010));
        for path in [Local, CpuCopy] {
            assert!(!storage(path, Xrgb2101010).verified_10bit(Xrgb2101010));
        }
        let mut copy = storage(CpuCopy, Xrgb2101010);
        copy.copy_complete = true;
        assert!(copy.verified_10bit(Argb2101010));
        assert!(!copy.verified_10bit(Xrgb8888));
        copy.format.modifier = Modifier::Generic_16_16_tile;
        assert!(!copy.verified_10bit(Argb2101010));
        let mut implicit = storage(Prime, Argb2101010);
        implicit.format.modifier = Modifier::Invalid;
        assert!(implicit.verified_10bit(Argb2101010));
        assert_eq!(implicit.modifier(), None);
    }

    #[test]
    fn kms_only_devices_still_offer_a_bounded_copy_fallback() {
        let preferred = ScanoutExporter::Prime(None);
        let fallback = preferred.swapchain_fallback().unwrap();
        assert!(matches!(fallback, ScanoutExporter::Copy(None)));
        assert!(fallback.swapchain_fallback().is_none());
    }

    #[test]
    fn ten_bit_copy_preserves_every_channel_and_alpha_bit() {
        let pixels = (0..1024u32)
            .flat_map(|v| {
                ((v % 4) << 30 | v << 20 | (1023 - v) << 10 | ((v * 17) & 1023)).to_le_bytes()
            })
            .collect::<Vec<_>>();
        let mut dst = vec![0x55; 2176 * 2];
        copy_rows(&pixels, 2048, &mut dst, 2176, 512, 2).unwrap();
        assert_eq!(&dst[..2048], &pixels[..2048]);
        assert_eq!(&dst[2176..2176 + 2048], &pixels[2048..]);
        assert_eq!(&dst[2048..2176], &[0x55; 128]);
    }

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
