//! Separate window grants from desktop capture, including all fallback paths.
use super::resumable_control::{LeaseBudget, Negotiated};
use super::source_session::SourceId;
use super::x11_capture::{
    CaptureArea, CaptureImageRecycler, CaptureMode, CaptureOutcome, CursorSample, X11Capture,
    X11CaptureMetrics,
};
use super::{
    RemoteResult, messages::FrameLimits, window_capture::WindowCapture, x11_input::InputArea,
};
use std::time::{Duration, Instant};

pub(super) enum HostCapture {
    Desktop(Box<X11Capture>),
    #[cfg(feature = "remote-wayland")]
    WaylandDesktop(Box<super::wayland_desktop::Desktop>),
    Window(Box<WindowCapture>),
    #[cfg(feature = "remote-wayland")]
    Wayland(Box<super::wayland_capture::WaylandCapture>),
}

impl HostCapture {
    pub(super) fn input(
        &self,
        display: Option<&str>,
    ) -> RemoteResult<super::x11_input::DesktopInput> {
        match self {
            Self::Desktop(_) => super::x11_input::DesktopInput::x11(display),
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.input(),
            _ => Err("desktop input requires an explicit desktop grant".into()),
        }
    }

    pub(super) fn monitors(&self, display: Option<&str>) -> Vec<super::x11_capture::ActiveMonitor> {
        match self {
            Self::Desktop(_) => super::x11_capture::active_monitors(display).unwrap_or_default(),
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.monitors().to_vec(),
            _ => Vec::new(),
        }
    }

    pub(super) fn enable_control(
        &mut self,
        scroll_enabled: bool,
        horizontal_enabled: bool,
        gestures: bool,
    ) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.enable_control(scroll_enabled, horizontal_enabled, gestures);
        }
        let _ = (scroll_enabled, horizontal_enabled, gestures);
        Err(std::io::Error::other("native control unavailable").into())
    }
    pub(super) fn enable_resumable_control(
        &mut self,
        permission: Negotiated,
        budget: LeaseBudget,
    ) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.enable_resumable_control(permission, budget);
        }
        let _ = (permission, budget);
        Err(std::io::Error::other("native resumable control unavailable").into())
    }
    /// Approval description only. Never use this getter to restart its budget.
    pub(super) fn control_permission(&self) -> Option<&Negotiated> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.control_permission();
        }
        None
    }
    /// Saved negotiation start and current tightened cap, not an ACK timestamp.
    pub(super) fn control_budget_bounds(&self) -> Option<(Instant, Instant)> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.control_budget_bounds();
        }
        None
    }
    pub(super) fn control_transition(
        &mut self,
        epoch: u64,
        sequence: u64,
        generation: u64,
        resume_serial: Option<u64>,
    ) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.control_transition(epoch, sequence, generation, resume_serial);
        }
        let _ = (epoch, sequence, generation, resume_serial);
        Err(std::io::Error::other("native resumable control unavailable").into())
    }
    pub(super) fn arm_control(&mut self, digest: [u8; 32]) -> RemoteResult<u64> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.arm_control(digest);
        }
        {
            let _ = digest;
            Err(std::io::Error::other("native control unavailable").into())
        }
    }
    pub(super) fn control_action(
        &mut self,
        action: &super::wayland_control_wire::ControlAction,
        serial: Option<u64>,
    ) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.control_action(action, serial);
        }
        {
            let _ = (action, serial);
            Err(std::io::Error::other("native control unavailable").into())
        }
    }
    pub(super) fn control_revoked(&self) -> bool {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.control_revoked();
        }
        true
    }
    pub(super) fn control_frame(&self) -> Option<(u64, std::time::Instant)> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.control_frame();
        }
        None
    }
    pub(super) fn revoke_control(&mut self) -> () {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.revoke_control();
        }
        ()
    }
    pub(super) fn confirm_control_released(&mut self) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.confirm_control_released();
        }
        Err("native control cleanup requires a Wayland source".into())
    }
    pub(super) fn discard_control_frame(&mut self) -> () {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.discard_control_frame();
        }
        ()
    }

    pub(super) fn enable_horizontal_scroll(&mut self) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.enable_horizontal_scroll();
        }
        Err(std::io::Error::other("native horizontal scroll unavailable").into())
    }
    pub(super) fn enable_scroll(&mut self) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.enable_scroll();
        }
        Err(std::io::Error::other("native scroll unavailable").into())
    }
    pub(super) fn enable_pointer(&mut self) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.enable_pointer();
        }
        Err(std::io::Error::other("native pointer unavailable").into())
    }
    pub(super) fn grant_pointer(&mut self) -> RemoteResult<u64> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.grant_pointer();
        }
        Err(std::io::Error::other("native pointer unavailable").into())
    }
    pub(super) fn pointer_revoked(&self) -> bool {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.pointer_revoked();
        }
        true
    }
    pub(super) fn pointer_frame(&self) -> Option<(u64, std::time::Instant)> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.pointer_frame();
        }
        None
    }
    pub(super) fn pointer_action(
        &mut self,
        action: &super::wayland_pointer_wire::PointerAction,
        serial: u64,
    ) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.pointer_action(action, serial);
        }
        {
            let _ = (action, serial);
            Err(std::io::Error::other("native pointer unavailable").into())
        }
    }
    pub(super) fn revoke_pointer(&mut self) {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            c.revoke_pointer();
        }
    }
    pub(super) fn discard_pointer_frame(&mut self) {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            c.discard_pointer_frame();
        }
    }
    pub(super) fn finish_text(&mut self) {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            c.finish_text();
        }
    }
    pub(super) fn enable_text(&mut self) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.enable_text();
        }
        Err(std::io::Error::other("text requires native Wayland source").into())
    }
    pub(super) fn text_frame(&self) -> Option<(u64, std::time::Instant)> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.text_frame();
        }
        None
    }
    pub(super) fn text_commit(
        &mut self,
        text: &super::wayland_text_wire::ExplicitText,
        serial: u64,
    ) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.text_commit(text, serial);
        }
        let _ = (text, serial);
        Err(std::io::Error::other("text requires native Wayland source").into())
    }
    pub(super) fn keyboard_proof_serial(&self) -> Option<u64> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.keyboard_proof_serial();
        }
        None
    }
    pub(super) fn enable_keyboard(&mut self) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.enable_keyboard();
        }
        Err(std::io::Error::other("keyboard lease requires a native Wayland source").into())
    }
    pub(super) fn arm_keyboard(&mut self, digest: [u8; 32]) -> RemoteResult<u64> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.arm_keyboard(digest);
        }
        let _ = digest;
        Err(std::io::Error::other("native keyboard lease unavailable").into())
    }
    pub(super) fn keyboard_key(
        &mut self,
        key: &super::wayland_keyboard_wire::Key,
    ) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.keyboard_key(key);
        }
        let _ = key;
        Err(std::io::Error::other("native keyboard lease unavailable").into())
    }
    pub(super) fn revoke_keyboard(&mut self) {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            c.revoke_keyboard();
        }
    }
    pub(super) fn keyboard_revoked(&self) -> bool {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(c) = self {
            return c.keyboard_revoked();
        }
        true
    }

    pub(super) fn disable_native_resize(&mut self) {
        if let Self::Window(c) = self {
            c.disable_native_resize();
        }
    }
    pub(super) fn request_native_resize(
        &mut self,
        expected: (u16, u16),
        target: (u16, u16),
    ) -> RemoteResult<(u16, u16)> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(_) => Err("native resize requires a single window".into()),
            Self::Window(c) => c.request_native_resize(expected, target),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => Err(std::io::Error::other("Wayland source is read-only").into()),
            Self::Desktop(_) => {
                Err(std::io::Error::other("native resize requires a window grant").into())
            }
        }
    }

    pub(super) fn frame(&mut self) -> RemoteResult<CaptureOutcome> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.frame(),
            Self::Desktop(c) => c.frame(),
            Self::Window(c) => c.frame(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(c) => c.frame(),
        }
    }
    pub(super) fn enable_capture_metrics(&mut self) {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.measure = true,
            Self::Desktop(capture) => capture.enable_capture_metrics(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(capture) => capture.enable_capture_metrics(),
            Self::Window(_) => {}
        }
    }

    #[cfg(feature = "remote-h264")]
    pub(super) fn probe_gpu_capture(
        &mut self,
        node: &std::path::Path,
        fps: u16,
    ) -> RemoteResult<super::gpu_host_video::CaptureDevice> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.probe_gpu_capture(node, fps),
            Self::Desktop(capture) => capture
                .probe_gpu_capture(node, fps)
                .map(super::gpu_host_video::CaptureDevice::vpp),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(capture) => capture.probe_gpu_capture(node, fps),
            Self::Window(_) => Err("this capture source does not support GPU export".into()),
        }
    }

    #[cfg(feature = "remote-h264")]
    pub(super) fn frame_gpu(&mut self) -> RemoteResult<Option<super::gpu_host_video::Frame>> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.frame_gpu(),
            Self::Desktop(capture) => capture.frame_gpu(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(capture) => capture.frame_gpu(),
            Self::Window(_) => Err("this capture source does not support GPU export".into()),
        }
    }

    #[cfg(feature = "remote-h264")]
    pub(super) fn prepare_cpu_fallback(&mut self) {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.prepare_gpu_fallback(),
            Self::Desktop(capture) => capture.prepare_cpu_fallback(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(capture) => capture.prepare_gpu_fallback(),
            Self::Window(_) => {}
        }
    }

    #[cfg(feature = "remote-wayland")]
    pub(super) fn take_wayland_capture_observation(
        &mut self,
    ) -> Option<super::wayland_capture::CaptureObservation> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.observation.take(),
            Self::Wayland(capture) => capture.take_capture_observation(),
            _ => None,
        }
    }

    pub(super) fn take_x11_capture_metrics(&mut self) -> Option<X11CaptureMetrics> {
        match self {
            Self::Desktop(capture) => capture.take_capture_metrics(),
            _ => None,
        }
    }

    pub(super) fn frame_with_control_visual(&mut self) -> RemoteResult<CaptureOutcome> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(c) => c.frame_with_control_visual(),
            _ => Err(std::io::Error::other("native control visual capture unavailable").into()),
        }
    }
    pub(super) fn frame_with_pointer_visual(&mut self) -> RemoteResult<CaptureOutcome> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(c) => c.frame_with_pointer_visual(true),
            _ => Err(std::io::Error::other("pointer visual repair requires native Wayland").into()),
        }
    }
    pub(super) fn set_frame_limits(&mut self, limits: FrameLimits) -> bool {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.set_frame_limits(limits),
            Self::Desktop(c) => c.set_frame_limits(limits),
            Self::Window(c) => c.set_frame_limits(limits),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(c) => c.set_frame_limits(limits),
        }
    }
    pub(super) fn set_encoded_bounds(&mut self, width: u16, height: u16) -> bool {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.set_encoded_bounds(width, height),
            Self::Desktop(c) => c.set_encoded_bounds(width, height),
            Self::Window(c) => c.set_encoded_bounds(width, height),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(c) => c.set_encoded_bounds(width, height),
        }
    }
    pub(super) fn geometry_epoch(&self) -> u64 {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.geometry_epoch(),
            Self::Desktop(c) => c.geometry_epoch(),
            Self::Window(c) => c.geometry_epoch(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(c) => c.geometry_epoch(),
        }
    }
    pub(super) fn image_recycler(&self) -> CaptureImageRecycler {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.recycler.clone(),
            Self::Desktop(c) => c.image_recycler(),
            Self::Window(c) => c.image_recycler(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(c) => c.image_recycler(),
        }
    }
    pub(super) fn wait_for_activity_with_wake(
        &mut self,
        timeout: Duration,
        wake: Option<std::os::fd::BorrowedFd<'_>>,
    ) -> RemoteResult<bool> {
        #[cfg(not(feature = "remote-wayland"))]
        let _ = wake;

        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.wait_for_activity_with_wake(timeout, wake),
            Self::Desktop(c) => c.wait_for_activity(timeout),
            Self::Window(c) => c.wait_for_activity(timeout),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(c) => c.wait_for_activity_with_wake(timeout, wake),
        }
    }
    pub(super) fn mode(&self) -> CaptureMode {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => {
                let mut mode = CaptureMode::WAYLAND
                    | CaptureMode::DESKTOP_OUTPUT
                    | CaptureMode::SHM
                    | CaptureMode::GEOMETRY_EVENTS;
                mode.set(CaptureMode::DAMAGE, c.watches_changes());
                mode.set(CaptureMode::CURSOR_EVENTS, c.cursor_plane_enabled());
                mode
            }
            Self::Desktop(c) => c.mode(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => {
                CaptureMode::WAYLAND | CaptureMode::SHM | CaptureMode::GEOMETRY_EVENTS
            }
            Self::Window(_) => {
                CaptureMode::WINDOW | CaptureMode::GEOMETRY_EVENTS | CaptureMode::COMPOSITOR_EVENTS
            }
        }
    }
    pub(super) fn input_area(&self) -> InputArea {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.input_area(),
            Self::Desktop(c) => c.input_area(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => InputArea {
                origin: (0, 0),
                size: Some((0, 0)),
            },
            Self::Window(_) => InputArea {
                origin: (0, 0),
                size: Some((0, 0)),
            },
        }
    }
    pub(super) fn enable_cursor_plane(&mut self) -> RemoteResult<bool> {
        Ok(match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.enable_cursor_plane()?,
            Self::Desktop(c) => c.enable_cursor_plane(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => false,
            Self::Window(_) => false,
        })
    }
    pub(super) fn cursor_plane_enabled(&self) -> bool {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.cursor_plane_enabled(),
            Self::Desktop(c) => c.cursor_plane_enabled(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => false,
            Self::Window(_) => false,
        }
    }
    pub(super) fn poll_cursor_plane(&mut self) -> RemoteResult<Option<CursorSample>> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.poll_cursor_plane(),
            Self::Desktop(c) => c.poll_cursor_plane(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => Ok(None),
            Self::Window(_) => Ok(None),
        }
    }

    pub(super) fn cursor_capture_scope(&self) -> Option<super::x11_capture::CursorCaptureScope> {
        match self {
            Self::Desktop(c) if c.cursor_plane_enabled() => Some(c.cursor_capture_scope()),
            _ => None,
        }
    }

    pub(super) fn enable_region_readback(&mut self) {
        if let Self::Desktop(capture) = self {
            capture.enable_region_readback();
        }
    }
    pub(super) fn switch_area(&mut self, area: CaptureArea) -> RemoteResult<()> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::WaylandDesktop(c) => c.switch_area(area),
            Self::Desktop(c) => c.switch_area(area),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => {
                Err(std::io::Error::other("Wayland instance cannot switch sources").into())
            }
            Self::Window(_) => Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "window instance grants cannot switch sources",
            )
            .into()),
        }
    }

    pub(super) fn wayland_grant_count(&self) -> Option<usize> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(capture) = self {
            return Some(capture.grant_count());
        }
        None
    }

    pub(super) fn switch_wayland_source(&mut self, target: SourceId) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let Self::Wayland(capture) = self {
            return capture.switch_grant(target);
        }
        let _ = target;
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "native Wayland capture is unavailable",
        )
        .into())
    }
}
