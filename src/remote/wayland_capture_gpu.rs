//! Same-device DMA-BUF capture for an explicitly selected Wayland window.
use super::*;
use crate::remote::{
    gpu_host_video::{CaptureDevice, Frame},
    wayland_dma_capture::{Buffer, Gpu},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
impl WaylandCapture {
    pub(in crate::remote) fn probe_gpu_capture(
        &mut self,
        path: &Path,
        fps: u16,
    ) -> RemoteResult<CaptureDevice> {
        if self.state.resize_follow
            || self.state.popups
            || self.state.interactive_popup.enabled
            || self.state.text.enabled
            || self.state.control.enabled
            || self.state.keyboard.enabled
            || self.state.pointer.enabled
        {
            return Err("Wayland DMA-BUF capture requires a fixed read-only window source".into());
        }

        let path = self.state.gpu.activate(&self.state.formats, path)?;
        let result = self
            .frame_gpu()
            .and_then(|frame| Gpu::preflight(path, fps, frame));
        if result.is_err() {
            self.prepare_gpu_fallback();
        }
        result
    }

    pub(in crate::remote) fn prepare_gpu_fallback(&mut self) {
        self.state.gpu.deactivate();
    }

    pub(in crate::remote) fn frame_gpu(&mut self) -> RemoteResult<Option<Frame>> {
        self.state.check()?;
        if self.state.session_stopped {
            return Ok(None);
        }
        let source = self
            .state
            .size
            .filter(|_| self.state.constraints_done)
            .ok_or("Wayland GPU capture constraints are incomplete")?;
        let encoded = frame_dimensions(
            source.0,
            source.1,
            self.max_width,
            self.max_height,
            self.limits,
        );

        let frame =
            self.state
                .gpu
                .allocate(&self.state.formats, source, source, encoded, self.epoch)?;
        let deadline = Instant::now() + PROTOCOL_TIMEOUT;
        self.state
            .gpu
            .start_import(&self.queue.handle(), &frame.pixels)?;
        let wait = self.drive_until(deadline, |s| s.gpu.answered() || s.session_stopped);
        let buffer = self.state.gpu.finish_import(wait)?;
        self.capture_gpu_buffer(&buffer, source, deadline)?;
        self.sync_until(deadline)?;
        if self.state.session_stopped {
            return Ok(None);
        }
        if self.state.size != Some(source)
            || !self.state.constraints_done
            || frame.geometry_epoch != self.epoch
        {
            return Err("Wayland DMA-BUF frame lost its capture geometry".into());
        }

        Ok(Some(frame))
    }

    fn capture_gpu_buffer(
        &mut self,
        buffer: &Buffer,
        size: (u16, u16),
        deadline: Instant,
    ) -> RemoteResult<()> {
        if self.inflight.is_some() || self.retained_frame.is_some() {
            return Err("Wayland capture already owns a frame".into());
        }
        self.state.frame_serial = self
            .state
            .frame_serial
            .checked_add(1)
            .ok_or_else(|| invalid("Wayland frame sequence exhausted"))?;
        self.state.frame_failed = false;
        self.state.frame_ready = false;
        self.state.normal_transform = false;
        self.state.capturing_gpu = true;
        let frame = self
            .session
            .as_ref()
            .unwrap()
            .create_frame(&self.queue.handle(), self.state.frame_serial);
        frame.attach_buffer(&buffer.0);
        frame.damage_buffer(0, 0, i32::from(size.0), i32::from(size.1));
        frame.capture();
        self.inflight = Some(frame);
        let wait = self.drive_until(deadline, |state| {
            state.frame_ready || state.frame_failed || state.session_stopped
        });
        self.state.capturing_gpu = false;
        self.inflight.take().unwrap().destroy();
        wait?;
        if !self.state.frame_ready && !self.state.session_stopped {
            return Err("Wayland compositor failed the DMA-BUF capture".into());
        }
        Ok(())
    }
}

impl AsMut<Gpu> for State {
    fn as_mut(&mut self) -> &mut Gpu {
        &mut self.gpu
    }
}
wayland_client::delegate_noop!(State: ignore ZwpLinuxDmabufV1);
wayland_client::delegate_dispatch!(State: [ZwpLinuxBufferParamsV1: ()] => Gpu);
