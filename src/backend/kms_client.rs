//! Cross-device primary planes. Always keep a working renderer fallback.
//! Framebuffer caching is per wl_buffer, synchronization is per attachment.
use super::super::GlesRenderer;
use super::{COLOR_FORMATS, DrmDeviceFd, GbmBufferFlags, GbmDevice};
use smithay::backend::{
    allocator::{
        Buffer, Format, Modifier,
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
    (client.code == imported.code || (opaque && get_opaque(client.code) == Some(imported.code)))
        && client.modifier != Modifier::Invalid
        && (client.modifier == imported.modifier
            || (client.modifier == Modifier::Linear && imported.modifier == Modifier::Invalid))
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
    use smithay::backend::allocator::Fourcc;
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
