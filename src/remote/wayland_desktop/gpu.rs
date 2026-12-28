//! GPU export is confined to a fixed, full output. Composite layouts
//! and regions stay on the normal crop path, including on fallback.
use super::super::{Desktop, PROTOCOL_TIMEOUT, Plan, Rect, RemoteResult};
use super::{Gpu, State};
use crate::remote::{
    gpu_host_video::{CaptureDevice, Frame},
    x11_capture::{ActiveMonitor, CaptureArea},
};
use std::{path::Path, time::Instant};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

fn direct_output(plans: &[Plan], monitors: &[ActiveMonitor]) -> Option<usize> {
    let [plan] = plans else { return None };
    let &[i] = plan.monitors.as_slice() else {
        return None;
    };
    (matches!(plan.area, CaptureArea::Root | CaptureArea::Monitor(_))
        && plan.rect == Rect::monitor(monitors.get(i)?))
    .then_some(i)
}

impl Desktop {
    fn gpu_output(&self) -> RemoteResult<(usize, (u16, u16))> {
        let i = direct_output(&self.plans, self.monitors())
            .ok_or("Wayland GPU capture requires one fixed full output")?;
        let output = &self.wire.state.outputs[i];
        let size = output
            .size
            .filter(|_| output.session.is_some() && output.done)
            .ok_or("Wayland GPU capture constraints are incomplete")?;
        Ok((i, size))
    }

    pub(in crate::remote) fn probe_gpu_capture(
        &mut self,
        path: &Path,
        fps: u16,
    ) -> RemoteResult<CaptureDevice> {
        let (i, _) = self.gpu_output()?;
        let state = &mut self.wire.state;
        let path = state.gpu.activate(&state.outputs[i].formats, path)?;
        self.last_readback = None;
        let result = self
            .frame_gpu()
            .and_then(|frame| Gpu::preflight(path, fps, frame));
        // The encoder's private probe is never a presented first frame.
        self.last_readback = None;
        if result.is_err() {
            self.prepare_gpu_fallback();
        }
        result
    }

    pub(in crate::remote) fn prepare_gpu_fallback(&mut self) {
        self.wire.state.gpu.deactivate();
        self.last_readback = None;
    }

    pub(in crate::remote) fn frame_gpu(&mut self) -> RemoteResult<Option<Frame>> {
        let (i, visible) = self.gpu_output()?;
        let source = self.plans[0].rect.size();
        let Some(encoded) = self.next_dimensions()? else {
            return Ok(None);
        };
        let deadline = Instant::now() + PROTOCOL_TIMEOUT;
        let wire = &mut self.wire;
        wire.state.check()?;
        let frame = wire.state.gpu.allocate(
            &wire.state.outputs[i].formats,
            visible,
            source,
            encoded,
            self.epoch,
        )?;
        wire.state
            .gpu
            .start_import(&wire.queue.handle(), &frame.pixels)?;
        let wait = wire.wait(deadline, |state| state.gpu.answered());
        let target = wire.state.gpu.finish_import(wait)?;
        wire.capture(&[i], Some(&target.0), deadline)?;
        // As in SHM, process local revocation and layout changes that raced
        // the capture before allowing the frame into the encoding mailbox.
        wire.sync(deadline)?;
        self.last_readback = Some((self.epoch, Instant::now()));
        Ok(Some(frame))
    }
}

impl AsMut<Gpu> for State {
    fn as_mut(&mut self) -> &mut Gpu {
        &mut self.gpu
    }
}
wayland_client::delegate_noop!(State: ignore ZwpLinuxDmabufV1);
wayland_client::delegate_dispatch!(State: [ZwpLinuxBufferParamsV1: ()] => Gpu);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::x11_capture::CaptureRegion;

    #[test]
    fn direct_capture_never_expands_a_region_or_a_switchable_grant() {
        let monitor = |name: &str, left| ActiveMonitor {
            name: name.into(),
            size: (640, 480),
            origin: (left, 0),
            primary: left == 0,
        };
        let screens = [monitor("Right", 0), monitor("Left", -640)];
        let plan = |area| Plan::new(area, &screens).unwrap();
        let left = || plan(CaptureArea::Monitor("Left".into()));
        assert_eq!(direct_output(&[left()], &screens), Some(1));
        let root = Plan::new(CaptureArea::Root, &screens[1..]).unwrap();
        assert_eq!(direct_output(&[root], &screens[1..]), Some(0));
        assert_eq!(direct_output(&[plan(CaptureArea::Root)], &screens), None);
        let right = plan(CaptureArea::Monitor("Right".into()));
        assert_eq!(direct_output(&[left(), right], &screens), None);
        for width in [320, 640, 960] {
            let region = plan(CaptureArea::Region(CaptureRegion {
                x: -640,
                y: 0,
                width,
                height: 480,
            }));
            assert_eq!(direct_output(&[region], &screens), None);
        }
    }
}
