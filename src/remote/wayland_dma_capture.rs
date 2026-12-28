//! Same-device linear DMA-BUF imports shared by Wayland capture sessions.
//! A source chooses its own authorization, extent, and capture lifetime.
use super::{
    RemoteResult,
    gpu_host_video::{Encoder, Frame, Pixels},
    gpu_import::XRGB8888,
    gpu_present::same_drm_device,
    h264_wire::{h264_padded_dimensions, hardware_has_idr},
    messages::FrameCodec,
};
use gbm::{BufferObjectFlags, Device, Format, Modifier};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self as params, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{wl_buffer, wl_registry::WlRegistry},
};

#[derive(Default)]
pub(super) struct Formats {
    compositor_device: Option<u64>,
    xrgb_linear: bool,
}

impl Formats {
    pub(super) fn clear_constraints(&mut self) {
        self.compositor_device = None;
        self.xrgb_linear = false;
    }

    pub(super) fn read_device(&mut self, bytes: &[u8]) {
        self.compositor_device = bytes
            .try_into()
            .ok()
            .map(u64::from_ne_bytes)
            .filter(|dev| *dev != 0);
    }

    pub(super) fn read_format(&mut self, format: u32, modifiers: &[u8]) {
        if format == XRGB8888 && modifiers.len() % 8 == 0 {
            self.xrgb_linear |= modifiers.chunks_exact(8).any(|modifier| modifier == [0; 8]);
        }
    }

    fn matches_device(&self, device: &File) -> RemoteResult<()> {
        let id = device.metadata()?.rdev();
        if !self.xrgb_linear
            || !self
                .compositor_device
                .is_some_and(|expected| same_drm_device(expected, id))
        {
            return Err(
                "Wayland capture requires same-device linear XRGB8888 DMA-BUF constraints".into(),
            );
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Gpu {
    manager: Option<(u32, ZwpLinuxDmabufV1)>,
    device: Option<Device<File>>,
    request: Option<ZwpLinuxBufferParamsV1>,
    imported: Option<Result<Buffer, ()>>,
}

pub(super) struct Buffer(pub(super) wl_buffer::WlBuffer);
impl Drop for Buffer {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

impl Gpu {
    pub(super) fn bind<D: Dispatch<ZwpLinuxDmabufV1, ()> + 'static>(
        &mut self,
        registry: &WlRegistry,
        name: u32,
        version: u32,
        qh: &QueueHandle<D>,
    ) {
        if version >= 3
            && self.manager.is_none()
            && std::env::var_os("JWM_REMOTE_GPU_CAPTURE").is_some()
        {
            self.manager = Some((name, registry.bind(name, 3, qh, ())));
        }
    }
    pub(super) fn remove_global(&mut self, name: u32) {
        if self.manager.as_ref().is_some_and(|(id, _)| *id == name) {
            if let Some((_, manager)) = self.manager.take() {
                manager.destroy();
            }
        }
    }

    pub(super) fn activate(&mut self, formats: &Formats, path: &Path) -> RemoteResult<PathBuf> {
        if self.manager.is_none() {
            return Err("Wayland DMA-BUF global unavailable".into());
        }
        let path = path.canonicalize()?;
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        if !file.metadata()?.file_type().is_char_device()
            || !path
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"renderD"))
        {
            return Err("Wayland GPU capture requires a DRM render node".into());
        }
        formats.matches_device(&file)?;
        self.device = Some(Device::new(file)?);

        Ok(path)
    }

    pub(super) fn deactivate(&mut self) {
        self.device = None;
    }

    pub(super) fn preflight(
        path: PathBuf,
        fps: u16,
        frame: Option<Frame>,
    ) -> RemoteResult<PathBuf> {
        // Discard the real authorized frame and private IDR before transport starts.
        let frame = frame.ok_or("Wayland source ended during GPU preflight")?;
        let mut encoder = Encoder::new(&path, frame.encoded, fps)?;
        let mut packet = Vec::new();
        encoder.encode(&frame.pixels, 0, true, &mut packet)?;
        if !hardware_has_idr(FrameCodec::H264, &packet) {
            return Err("Wayland VA-API capture preflight did not produce an IDR".into());
        }
        Ok(path)
    }

    pub(super) fn allocate(
        &self,
        formats: &Formats,
        source: (u16, u16),
        encoded: (u16, u16),
        geometry_epoch: u64,
    ) -> RemoteResult<Frame> {
        if self.manager.is_none() {
            return Err("Wayland DMA-BUF global unavailable".into());
        }
        let device = self
            .device
            .as_ref()
            .ok_or("Wayland GPU capture is inactive")?;
        formats.matches_device(device)?;
        let encoded = (encoded.0 & !1, encoded.1 & !1);
        h264_padded_dimensions(encoded.0, encoded.1)?;

        // The encoder and capture thread may overlap. A new allocation for
        // each captured frame prevents writes into an outstanding import.
        // Align the linear VA-API import storage so the driver processes the
        // final partial block. Wayland and VPP keep the authorized extent.
        let align = |v: u16| {
            v.checked_next_multiple_of(16)
                .ok_or("Wayland DMA-BUF extent overflow")
        };
        let storage = (align(source.0)?, align(source.1)?);
        let output = device.create_buffer_object::<()>(
            u32::from(storage.0),
            u32::from(storage.1),
            Format::Xrgb8888,
            BufferObjectFlags::LINEAR | BufferObjectFlags::RENDERING,
        )?;
        if output.modifier() != Modifier::Linear || output.plane_count() != 1 {
            return Err("GBM returned an incompatible Wayland capture layout".into());
        }
        let pixels = Pixels::from_xrgb(
            File::from(output.fd()?),
            source,
            storage,
            output.stride(),
            output.offset(0),
            0,
        )?;

        Ok(Frame {
            pixels,
            source,
            encoded,
            geometry_epoch,
        })
    }

    pub(super) fn start_import<D: Dispatch<ZwpLinuxBufferParamsV1, ()> + 'static>(
        &mut self,
        qh: &QueueHandle<D>,
        frame: &Frame,
    ) -> RemoteResult<()> {
        if self.request.is_some() {
            return Err("Wayland GPU import already pending".into());
        }
        let request = self
            .manager
            .as_ref()
            .ok_or("Wayland DMA-BUF global unavailable")?
            .1
            .create_params(qh, ());
        let (fd, offset, pitch) = frame.pixels.wayland_plane();
        request.add(fd, 0, offset, pitch, 0, 0);
        request.create(
            frame.source.0.into(),
            frame.source.1.into(),
            XRGB8888,
            params::Flags::empty(),
        );
        self.request = Some(request);
        Ok(())
    }
    pub(super) fn answered(&self) -> bool {
        self.imported.is_some()
    }

    pub(super) fn finish_import(&mut self, wait: RemoteResult<()>) -> RemoteResult<Buffer> {
        let imported = self.imported.take().and_then(Result::ok);
        if let Some(request) = self.request.take() {
            request.destroy();
        }
        wait?;
        imported.ok_or_else(|| "Wayland compositor rejected the linear capture buffer".into())
    }
}

impl<D> Dispatch<ZwpLinuxBufferParamsV1, (), D> for Gpu
where
    D: Dispatch<ZwpLinuxBufferParamsV1, ()>
        + Dispatch<wl_buffer::WlBuffer, ()>
        + AsMut<Gpu>
        + 'static,
{
    wayland_client::event_created_child!(D, ZwpLinuxBufferParamsV1, [0 => (wl_buffer::WlBuffer, ())]);
    fn event(
        state: &mut D,
        request: &ZwpLinuxBufferParamsV1,
        event: params::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        let gpu = state.as_mut();
        match event {
            params::Event::Created { buffer } => {
                if gpu.request.as_ref() == Some(request) && gpu.imported.is_none() {
                    gpu.imported = Some(Ok(Buffer(buffer)));
                } else {
                    buffer.destroy();
                }
            }
            params::Event::Failed if gpu.request.as_ref() == Some(request) => {
                gpu.imported = Some(Err(()));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_xrgb_requires_one_complete_constraint_batch() {
        let mut formats = Formats::default();
        formats.read_device(&12u64.to_ne_bytes());
        formats.read_format(XRGB8888 + 1, &[0; 8]);
        formats.read_format(XRGB8888, &[0; 9]);
        formats.read_format(XRGB8888, &1u64.to_ne_bytes());
        assert!(!formats.xrgb_linear);
        formats.read_format(XRGB8888, &[0; 8]);
        assert!(formats.xrgb_linear);
        assert_eq!(formats.compositor_device, Some(12));
        formats.clear_constraints();
        assert!(!formats.xrgb_linear);
        assert_eq!(formats.compositor_device, None);
        formats.read_device(&[0; 8]);
        assert_eq!(formats.compositor_device, None);
        formats.read_device(&[1; 4]);
        assert_eq!(formats.compositor_device, None);
    }
}
