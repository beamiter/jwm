//! Each secondary CRTC negotiates its own swapchain. Try PRIME without
//! allocating or mapping storage on the scanout GPU. Only a rejected
//! configuration may use scanout-local, 8-bit CPU copies.
use super::{DrmDeviceFd, Fourcc, GbmBufferFlags, GbmDevice, NodeFilter};
use crate::backend::api::ScanoutBufferPath;
use crate::sync_ext::MutexExt;
use smithay::backend::{
    allocator::{
        Allocator, Buffer, Format, Modifier, dmabuf::AsDmabuf, format::get_opaque, gbm::GbmBuffer,
    },
    drm::{
        Framebuffer,
        exporter::{ExportBuffer, ExportFramebuffer, gbm::GbmFramebufferExporter},
        gbm::{GbmFramebuffer, framebuffer_from_bo},
    },
    renderer::sync::SyncPoint,
};
use smithay::reexports::drm::control::framebuffer;
use std::{io, sync::Mutex};

#[path = "kms_prime.rs"]
mod prime;
use prime::PrimeFramebuffer;

pub(super) const COLOR_FORMATS: [Fourcc; 4] = [
    Fourcc::Argb2101010,
    Fourcc::Xrgb2101010,
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
];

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
        let bo = gbm.create_buffer_object(
            width,
            height,
            code,
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT | GbmBufferFlags::LINEAR,
        )?;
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
    Copy(GbmDevice<DrmDeviceFd>),
}

impl ScanoutExporter {
    pub(super) fn local(gbm: GbmDevice<DrmDeviceFd>, filter: NodeFilter) -> Self {
        Self::Local(GbmFramebufferExporter::new(gbm, filter))
    }
}

#[derive(Debug)]
pub(super) enum ScanoutFramebuffer {
    Local(GbmFramebuffer),
    Prime(PrimeFramebuffer),
    Copy {
        // Release the framebuffer before dropping its backing storage.
        fb: GbmFramebuffer,
        local: Mutex<GbmBuffer>,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Storage {
    pub(super) path: ScanoutBufferPath,
    pub(super) format: Format,
}

impl Storage {
    pub(super) fn verified_prime_10bit(self, allocated: Fourcc) -> bool {
        self.path == ScanoutBufferPath::Prime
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
            Self::Prime(_) => ScanoutBufferPath::Prime,
            Self::Copy { .. } => ScanoutBufferPath::CpuCopy,
        };
        Storage {
            path,
            format: self.format(),
        }
    }
}

impl AsRef<framebuffer::Handle> for ScanoutFramebuffer {
    fn as_ref(&self) -> &framebuffer::Handle {
        match self {
            Self::Local(fb) | Self::Copy { fb, .. } => fb.as_ref(),
            Self::Prime(fb) => &fb.handle,
        }
    }
}

impl Framebuffer for ScanoutFramebuffer {
    fn format(&self) -> Format {
        match self {
            Self::Local(fb) | Self::Copy { fb, .. } => fb.format(),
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
            _ => matches!(buffer, ExportBuffer::Allocator(_)),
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
            Self::Prime(Some(gbm)) => Some(Self::Copy(gbm.clone())),
            _ => None,
        }
    }

    fn add_framebuffer(
        &self,
        drm: &DrmDeviceFd,
        buffer: ExportBuffer<'_, GbmBuffer>,
        use_opaque: bool,
    ) -> io::Result<Option<Self::Framebuffer>> {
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
                return PrimeFramebuffer::new(drm, &image, use_opaque)
                    .map(|fb| Some(ScanoutFramebuffer::Prime(fb)));
            }
            Self::Copy(gbm) => gbm,
        };
        let ExportBuffer::Allocator(source) = buffer else {
            return Ok(None);
        };
        let format = source.format().code;
        if !matches!(format, Fourcc::Argb8888 | Fourcc::Xrgb8888) {
            return Ok(None);
        }
        let bo = gbm.create_buffer_object(
            source.width(),
            source.height(),
            format,
            GbmBufferFlags::SCANOUT | GbmBufferFlags::LINEAR,
        )?;
        let local = GbmBuffer::from_bo(bo, true);
        let fb = framebuffer_from_bo(drm, &local, use_opaque).map_err(io::Error::other)?;
        Ok(Some(ScanoutFramebuffer::Copy {
            fb,
            local: Mutex::new(local),
        }))
    }

    fn finish_frame(
        &self,
        source: &GbmBuffer,
        fb: &Self::Framebuffer,
        sync: &SyncPoint,
    ) -> io::Result<()> {
        let ScanoutFramebuffer::Copy { local, .. } = fb else {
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
    use super::*;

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
            format: Format {
                code,
                modifier: Modifier::Linear,
            },
        };
        let opaque = storage(Prime, Xrgb2101010);
        assert_eq!(opaque.fourcc(), "XR30");
        assert_eq!(opaque.modifier(), Some(0));
        assert!(opaque.verified_prime_10bit(Argb2101010));
        assert!(opaque.verified_prime_10bit(Xrgb2101010));
        assert!(!opaque.verified_prime_10bit(Xrgb8888));
        assert!(!storage(Prime, Xrgb8888).verified_prime_10bit(Xrgb8888));
        assert!(!storage(Prime, Xbgr2101010).verified_prime_10bit(Argb2101010));
        for path in [Local, CpuCopy] {
            assert!(!storage(path, Xrgb2101010).verified_prime_10bit(Xrgb2101010));
        }
        let mut implicit = storage(Prime, Argb2101010);
        implicit.format.modifier = Modifier::Invalid;
        assert!(implicit.verified_prime_10bit(Argb2101010));
        assert_eq!(implicit.modifier(), None);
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
