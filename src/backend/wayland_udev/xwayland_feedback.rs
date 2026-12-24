//! XSync counters describe X11 client readiness. Bind an observation to
//! the current XWayland surface *before* importing it. A successful DRM
//! queue can acknowledge participating clients, never a hidden thumbnail,
//! an older desktop texture or a failed import. This is separate from the
//! page-flip receipts used by wp_presentation.
use super::{compositor::WaylandCompositor, state::JwmWaylandState};
use crate::backend::{
    common_define::WindowId,
    x11_frame_sync::{Frame, FrameSync, Server, Snapshot, monotonic_micros},
};
use smithay::{
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    xwayland::X11Wm,
};
use std::{cell::RefCell, sync::Arc, time::Duration};

pub(crate) struct XWaylandFeedback {
    // KMS reads a shared scene. Only the render thread calls these methods.
    worker: RefCell<FrameSync>,
    desktop: Option<Desktop>,
}

struct Desktop {
    generation: u64,
    serial: u64,
    draws: Vec<Draw>,
}

struct Draw {
    frame: Frame,
    window: WindowId,
    surface: WlSurface,
    epoch: Option<u64>,
}

fn live_surface(state: &JwmWaylandState, window: WindowId, xid: u32) -> Option<WlSurface> {
    if state.session_locked
        || !state.mapped_windows.contains(&window)
        || state
            .bounding_shape(window)
            .is_some_and(|mask| mask.is_empty())
    {
        return None;
    }
    let client = state.x11_surfaces.get(&window)?;
    if client.window_id() != xid
        || client.is_override_redirect()
        || client.is_hidden()
        || client.is_frame_iconified()
    {
        return None;
    }
    let surface = state.surface_for_window(window)?;
    (state.surface_to_window.get(&surface.id()) == Some(&window)
        && !state.surface_is_behind_monitor_shade(&surface))
    .then_some(surface)
}

impl XWaylandFeedback {
    pub(crate) fn start(wm: &X11Wm, number: u32, signal: calloop::LoopSignal) -> Option<Self> {
        let (root, owner) = wm.compositor_selection_authority();
        let worker = FrameSync::start(Server::XWayland(number), root, owner, Vec::new())?;
        worker.set_loop_signal(signal);
        Some(Self {
            worker: RefCell::new(worker),
            desktop: None,
        })
    }

    pub(crate) fn track(&mut self, xid: u32) {
        self.worker.get_mut().track(xid);
    }

    pub(crate) fn forget(&mut self, xid: u32) {
        self.worker.get_mut().forget(xid);
        if let Some(desktop) = &mut self.desktop {
            desktop.draws.retain(|draw| draw.frame.window != xid);
        }
    }

    pub(crate) fn needs_redraw(&self, state: &JwmWaylandState) -> bool {
        let mut worker = self.worker.borrow_mut();
        // Observe empty/odd revisions too. Do not turn a completed feedback
        // round trip into a perpetual redraw request.
        worker.pending()
            && worker.take_snapshot().frames.keys().any(|&xid| {
                state
                    .x11_surface_to_window
                    .get(&xid)
                    .and_then(|&window| live_surface(state, window, xid))
                    .is_some()
            })
    }

    pub(crate) fn sample(&self) -> Option<Arc<Snapshot>> {
        self.worker.borrow().ready_snapshot()
    }

    pub(crate) fn begin_desktop(&mut self) -> Option<Arc<Snapshot>> {
        self.desktop = None;
        self.sample()
    }

    pub(crate) fn finish_desktop(
        state: &mut JwmWaylandState,
        snapshot: &Snapshot,
        compositor: &WaylandCompositor,
        imports: impl Iterator<Item = (u64, u32)>,
    ) {
        let Some(serial) = compositor.output_content_serial() else {
            return;
        };
        let draws = imports
            .filter_map(|(id, texture)| {
                let window = WindowId::from_raw(id);
                let xid = state.x11_surfaces.get(&window)?.window_id();
                let frame = *snapshot.frames.get(&xid)?;
                let surface = live_surface(state, window, xid)?;
                compositor.drew_xwayland_texture(id, texture).then(|| Draw {
                    frame,
                    window,
                    surface,
                    epoch: state.surface_commit_epoch(window),
                })
            })
            .collect();
        if let Some(feedback) = &mut state.x11_feedback {
            feedback.desktop = Some(Desktop {
                generation: compositor.output_texture_generation(),
                serial,
                draws,
            });
        }
    }

    pub(crate) fn composited_frames(
        &self,
        state: &JwmWaylandState,
        compositor: &WaylandCompositor,
        roots: &[WlSurface],
    ) -> Vec<Frame> {
        let Some(desktop) = &self.desktop else {
            return Vec::new();
        };
        if compositor.output_texture_generation() != desktop.generation
            || compositor.output_content_serial() != Some(desktop.serial)
        {
            return Vec::new();
        }
        // A later output (or just a cursor update) may reuse the desktop
        // after the worker already acknowledged this draw.
        let Some(current) = self.sample() else {
            return Vec::new();
        };
        desktop
            .draws
            .iter()
            .filter(|draw| {
                current.frames.get(&draw.frame.window) == Some(&draw.frame)
                    && roots.contains(&draw.surface)
                    && state.surface_commit_epoch(draw.window) == draw.epoch
                    && live_surface(state, draw.window, draw.frame.window).as_ref()
                        == Some(&draw.surface)
            })
            .map(|draw| draw.frame)
            .collect()
    }

    // The effects-disabled and direct-scanout paths render surface elements
    // themselves. Their visibility is known from this very render result.
    pub(crate) fn direct_frames(
        state: &JwmWaylandState,
        snapshot: &Snapshot,
        visible: impl Fn(&WlSurface) -> bool,
    ) -> Vec<Frame> {
        snapshot
            .frames
            .values()
            .filter_map(|&frame| {
                let window = *state.x11_surface_to_window.get(&frame.window)?;
                let surface = live_surface(state, window, frame.window)?;
                visible(&surface).then_some(frame)
            })
            .collect()
    }

    pub(crate) fn queued(&self, frames: Vec<Frame>, drawn: Duration) {
        if !frames.is_empty() {
            let submitted = monotonic_micros();
            let drawn = u64::try_from(drawn.as_micros()).unwrap_or_default();
            self.worker.borrow_mut().swapped(frames, drawn, submitted);
        }
    }
}
