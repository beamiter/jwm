//! Cross-device primary planes. Always keep a working renderer fallback.
//! Framebuffer caching is per wl_buffer, synchronization is per attachment.
use super::super::GlesRenderer;
use super::{COLOR_FORMATS, DrmDeviceFd, GbmBufferFlags, GbmDevice};
use crate::backend::color_policy::{
    PRIMARIES_BT2020, PRIMARIES_NAMED_BT2020, ParametricParams, TF_ST2084_PQ,
};
use smithay::backend::{
    allocator::{
        Buffer, Format, Fourcc, Modifier,
        dmabuf::{AsDmabuf, Dmabuf, DmabufFlags},
        format::get_opaque,
        gbm::GbmBuffer,
    },
    renderer::{sync::Fence, utils::Buffer as ClientBuffer},
};
use std::os::fd::BorrowedFd;

/// An explicit linear image may work even when the driver's modifier
/// query returns an empty list. Never infer this from an implicit import.
pub(in super::super) fn probe_client_formats(
    gbm: &GbmDevice<DrmDeviceFd>,
    renderer: &mut GlesRenderer,
) {
    for code in COLOR_FORMATS {
        let linear = Format {
            code,
            modifier: Modifier::Linear,
        };
        let egl = renderer.egl_context();
        if egl.dmabuf_texture_formats().contains(&linear)
            || !egl.dmabuf_render_formats().contains(&Format {
                code,
                modifier: Modifier::Invalid,
            })
        {
            continue;
        }
        let Ok(bo) = gbm.create_buffer_object(
            64,
            64,
            code,
            GbmBufferFlags::LINEAR | GbmBufferFlags::RENDERING,
        ) else {
            continue;
        };
        if !matches!(bo.modifier(), Modifier::Linear | Modifier::Invalid) {
            continue;
        }
        let Ok(image) = GbmBuffer::from_bo(bo, false).export() else {
            continue;
        };
        if image.num_planes() != 1 {
            continue;
        }
        // LINEAR was required at allocation. A GBM backend without a
        // modifier query may still return INVALID for this private BO.
        let mut builder =
            Dmabuf::builder(image.size(), code, Modifier::Linear, DmabufFlags::empty());
        let Some(fd) = image
            .handles()
            .next()
            .and_then(|fd| fd.try_clone_to_owned().ok())
        else {
            continue;
        };
        builder.add_plane(
            fd,
            image.offsets().next().unwrap(),
            image.strides().next().unwrap(),
        );
        if let Some(sample) = builder.build()
            && renderer.probe_linear_dmabuf(&sample)
        {
            log::info!("[kms] verified explicit linear 2D import for {code:?}");
        }
    }
}

fn valid_layout(image: &Dmabuf) -> bool {
    let format = image.format();
    COLOR_FORMATS.contains(&format.code)
        && format.modifier != Modifier::Invalid
        && image.flags().is_empty()
        && (1..=4).contains(&image.num_planes())
        && image.width() > 0
        && image.height() > 0
        && (format.modifier != Modifier::Linear
            || (image.num_planes() == 1
                && image
                    .width()
                    .checked_mul(4)
                    .is_some_and(|row| image.strides().next().is_some_and(|s| s >= row))))
}

pub(super) fn can_register(image: &Dmabuf) -> bool {
    valid_layout(image) && image.node().is_some()
}

pub(super) fn layout_preserved(client: Format, imported: Format, opaque: bool) -> bool {
    // Smithay requests the opaque view for the primary plane. An AR30
    // source can only count as XR30 if the registered DRM framebuffer
    // actually dropped alpha, including when serving a cached wl_buffer.
    if client.code == Fourcc::Argb2101010 && (!opaque || imported.code != Fourcc::Xrgb2101010) {
        return false;
    }
    (client.code == imported.code || (opaque && get_opaque(client.code) == Some(imported.code)))
        && client.modifier != Modifier::Invalid
        && (client.modifier == imported.modifier
            || (client.modifier == Modifier::Linear && imported.modifier == Modifier::Invalid))
}

/// An output description can itself be attached to a surface. Require
/// agreement on the entire signal, including the declared content bound.
/// A transfer-function match alone would skip tone mapping and gamut work.
pub(in super::super) fn matching_pq_peak(
    source: &ParametricParams,
    target: &ParametricParams,
) -> Option<f32> {
    let peak = target.max_lum?;
    if !(203..=10_000).contains(&peak)
        || target.reference_lum != Some(203)
        || target.max_cll != Some(peak)
        || target.mastering_max_lum != Some(peak)
        || target.mastering_min_lum != target.min_lum
        || target.min_lum.is_none_or(|min| min >= 203 * 10_000)
        || target.mastering_primaries != Some(PRIMARIES_BT2020)
        || target.primaries_named != Some(PRIMARIES_NAMED_BT2020)
        || target.primaries != Some(PRIMARIES_BT2020)
        || target.tf_named != Some(TF_ST2084_PQ)
        || target.tf_power.is_some()
    {
        return None;
    }
    // A parametric creator supplies named *or* explicit primaries. The
    // compositor's own output description carries both. Reject conflicts.
    let mut canonical = source.clone();
    match (source.primaries_named, source.primaries) {
        (Some(PRIMARIES_NAMED_BT2020), None) => canonical.primaries = target.primaries,
        (None, Some(PRIMARIES_BT2020)) => canonical.primaries_named = target.primaries_named,
        _ => {}
    }
    (&canonical == target).then_some(peak as f32)
}

/// POLLIN means all previous writes to that DMA-BUF have finished.
/// Check every plane without blocking other CRTCs, even for cached imports.
fn writers_finished<'a>(planes: impl Iterator<Item = BorrowedFd<'a>>) -> bool {
    use nix::poll::{PollFd, PollFlags, poll};
    let mut fds = [None; 4];
    let mut n = 0;
    for fd in planes {
        if n == fds.len() {
            return false;
        }
        fds[n] = Some(fd);
        n += 1;
    }
    let Some(first) = fds[0] else {
        return false;
    };
    let mut pollfds = fds.map(|fd| PollFd::new(fd.unwrap_or(first), PollFlags::POLLIN));
    let active = &mut pollfds[..n];
    matches!(poll(active, 0u8), Ok(ready) if ready as usize == n)
        && active
            .iter()
            .all(|entry| entry.revents() == Some(PollFlags::POLLIN))
}

pub(in super::super) fn client_blocker(
    buffer: &ClientBuffer,
    image: &Dmabuf,
    size: (i32, i32),
) -> Option<&'static str> {
    if !valid_layout(image) || (image.size().w, image.size().h) != size {
        return Some("secondary scanout requires an explicit full-size RGB layout");
    }
    // Explicitly synchronized clients may have no implicit reservation
    // fence. Never substitute a readable fd for a missing acquire signal.
    let ready = match buffer.acquire_point() {
        Some(point) => point.is_signaled(),
        None => writers_finished(image.handles()),
    };
    (!ready).then_some("secondary scanout is waiting for the producer")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::Write,
        os::{
            fd::{AsFd, OwnedFd},
            unix::net::UnixStream,
        },
    };

    fn image(modifier: Modifier, flags: DmabufFlags, planes: usize, stride: u32) -> Dmabuf {
        let mut builder = Dmabuf::builder((32, 16), Fourcc::Xrgb8888, modifier, flags);
        for _ in 0..planes {
            let fd: OwnedFd = File::open("/dev/null").unwrap().into();
            assert!(builder.add_plane(fd, 0, stride));
        }
        builder.build().unwrap()
    }

    #[test]
    fn pq_primary_requires_the_complete_output_profile() {
        use crate::backend::{color_policy, edid::EdidHdrCapabilities};
        let target = color_policy::params_from_edid(&EdidHdrCapabilities {
            supports_pq: true,
            supports_bt2020: true,
            max_luminance_nits: 800.0,
            min_luminance_nits: 0.01,
            max_frame_average_nits: 400.0,
            supports_hlg: false,
        });
        assert_eq!(matching_pq_peak(&target, &target), Some(800.0));
        let mut source = target.clone();
        source.primaries = None;
        assert_eq!(matching_pq_peak(&source, &target), Some(800.0));
        source = target.clone();
        source.primaries_named = None;
        assert_eq!(matching_pq_peak(&source, &target), Some(800.0));
        for bad in [color_policy::srgb_params(), ParametricParams::default()] {
            assert_eq!(matching_pq_peak(&bad, &target), None);
            assert_eq!(matching_pq_peak(&bad, &bad), None);
        }
        let reject = |mutate: fn(&mut ParametricParams)| {
            let mut changed = target.clone();
            mutate(&mut changed);
            assert_eq!(matching_pq_peak(&changed, &target), None);
        };
        reject(|p| p.tf_named = Some(color_policy::TF_HLG));
        reject(|p| p.tf_power = Some(22_000));
        reject(|p| p.primaries = Some(color_policy::PRIMARIES_BT709));
        reject(|p| p.primaries_named = Some(color_policy::PRIMARIES_NAMED_SRGB));
        reject(|p| p.max_cll = None);
        reject(|p| p.max_lum = Some(1_000));
        reject(|p| p.max_fall = Some(600));
        reject(|p| p.reference_lum = Some(80));
        reject(|p| p.mastering_primaries = None);
        reject(|p| p.mastering_max_lum = Some(1_000));
        reject(|p| p.mastering_min_lum = Some(0));
    }

    #[test]
    fn require_explicit_rgb_layout_before_cross_card_scanout() {
        let plain = DmabufFlags::empty();
        let linear = image(Modifier::Linear, plain, 1, 128);
        assert!(valid_layout(&linear));
        assert!(!can_register(&linear)); // no renderer import hint yet
        assert!(valid_layout(&image(
            Modifier::Generic_16_16_tile,
            plain,
            2,
            256
        )));
        assert!(!valid_layout(&image(Modifier::Invalid, plain, 1, 128)));
        assert!(!valid_layout(&image(Modifier::Linear, plain, 1, 127)));
        assert!(!valid_layout(&image(Modifier::Linear, plain, 2, 128)));
        for flags in [
            DmabufFlags::Y_INVERT,
            DmabufFlags::INTERLACED,
            DmabufFlags::BOTTOM_FIRST,
        ] {
            assert!(!valid_layout(&image(Modifier::Linear, flags, 1, 128)));
        }
    }

    #[test]
    fn import_can_drop_alpha_but_cannot_change_precision_or_hide_tiling() {
        let input = Format {
            code: Fourcc::Argb2101010,
            modifier: Modifier::Generic_16_16_tile,
        };
        let opaque = Format {
            code: Fourcc::Xrgb2101010,
            ..input
        };
        assert!(layout_preserved(input, opaque, true));
        assert!(layout_preserved(opaque, opaque, true));
        assert!(!layout_preserved(input, input, true));
        assert!(!layout_preserved(input, input, false));
        assert!(!layout_preserved(opaque, input, true));
        assert!(!layout_preserved(input, opaque, false));
        assert!(!layout_preserved(
            input,
            Format {
                code: Fourcc::Xrgb8888,
                ..input
            },
            true
        ));
        for modifier in [Modifier::Invalid, Modifier::Linear] {
            assert!(!layout_preserved(
                input,
                Format { modifier, ..opaque },
                true
            ));
        }
        assert!(layout_preserved(
            Format {
                modifier: Modifier::Linear,
                ..input
            },
            Format {
                modifier: Modifier::Invalid,
                ..opaque
            },
            true
        ));
    }

    #[test]
    fn implicit_acquire_checks_all_planes_and_does_not_consume_a_signal() {
        let (a, mut producer_a) = UnixStream::pair().unwrap();
        let (b, mut producer_b) = UnixStream::pair().unwrap();
        let ready = || writers_finished([a.as_fd(), b.as_fd()].into_iter());
        assert!(!writers_finished(std::iter::empty()));
        assert!(!ready());
        producer_a.write_all(&[1]).unwrap();
        assert!(!ready());
        producer_b.write_all(&[2]).unwrap();
        assert!(ready() && ready());
        assert!(writers_finished([a.as_fd(); 4].into_iter()));
        assert!(!writers_finished([a.as_fd(); 5].into_iter()));
        drop(producer_b);
        assert!(!ready());
    }
}
