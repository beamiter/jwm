//! A nested compositor exposes a single output for its host window.

use super::SharedState;
use crate::backend::api::{BackendEvent, OutputIdentity, OutputInfo, OutputOps, ScreenInfo};
use crate::backend::common_define::OutputId;
use crate::backend::wayland::state::JwmWaylandState;
use crate::sync_ext::MutexExt;
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::utils::{Rectangle, Transform};
use std::sync::Mutex;

const REFRESH_MHZ: i32 = 60_000;

#[derive(Clone, Copy)]
pub(crate) enum Host {
    Winit,
    X11,
}

impl Host {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Winit => "winit",
            Self::X11 => "x11",
        }
    }

    pub(crate) fn create_output<H>(
        self,
        state: &mut JwmWaylandState,
        shared: &Mutex<SharedState<H>>,
        size: (i32, i32),
    ) -> Output {
        let output = Output::new(
            self.name().to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "JWM".into(),
                model: match self {
                    Self::Winit => "Winit",
                    Self::X11 => "X11",
                }
                .into(),
                serial_number: "Unknown".into(),
            },
        );
        output.create_global::<JwmWaylandState>(&state.display_handle);
        self.apply_mode(state, &output, size);
        state.outputs = vec![output.clone()];
        self.publish(state, shared, &output, size);
        output
    }

    pub(crate) fn resize_output<H>(
        self,
        state: &mut JwmWaylandState,
        shared: &Mutex<SharedState<H>>,
        output: &Output,
        size: (i32, i32),
    ) {
        if let Some(old) = output.current_mode() {
            output.delete_mode(old);
        }
        self.apply_mode(state, output, size);
        // Lock surfaces also follow resizes after the previous mode was removed.
        state.refresh_output_dependent_state();
        self.publish(state, shared, output, size);
    }

    fn apply_mode(self, state: &mut JwmWaylandState, output: &Output, size: (i32, i32)) {
        let mode = Mode {
            size: size.into(),
            refresh: REFRESH_MHZ,
        };
        // Smithay renders winit's OpenGL surface with inverted coordinates.
        let transform = match self {
            Self::Winit => Some(Transform::Flipped180),
            Self::X11 => None,
        };
        output.change_current_state(Some(mode), transform, None, Some((0, 0).into()));
        output.set_preferred(mode);
        state.output_rects.clear();
        state.output_rects.push(Rectangle::from_size(size.into()));
        state.needs_redraw = true;
    }

    fn publish<H>(
        self,
        state: &JwmWaylandState,
        shared: &Mutex<SharedState<H>>,
        output: &Output,
        (width, height): (i32, i32),
    ) {
        // Match wl_output's scale, independent of host toolkit DPI.
        let scale = match self {
            Self::Winit => output.current_scale().fractional_scale() as f32,
            Self::X11 => 1.0,
        };
        let snapshot = NestedOutput {
            host: self,
            width,
            height,
            scale,
        };
        let first = shared.lock_safe().output.replace(snapshot).is_none();
        let info = snapshot.info();
        let mut events = state.pending_events.lock_safe();
        events.push_back(if first {
            BackendEvent::OutputAdded(info)
        } else {
            BackendEvent::OutputChanged(info)
        });
        events.push_back(BackendEvent::ScreenLayoutChanged);
    }
}

/// Keep the pointer hot path independent of strings and EDID metadata.
/// Only events and enumeration need an owned OutputInfo.
#[derive(Clone, Copy)]
pub(super) struct NestedOutput {
    host: Host,
    pub(super) width: i32,
    pub(super) height: i32,
    scale: f32,
}

impl NestedOutput {
    pub(super) const ID: OutputId = OutputId(0);

    fn info(self) -> OutputInfo {
        OutputInfo {
            // There is no hotplug list. The one window keeps ID 0 across resizes.
            id: Self::ID,
            name: self.host.name().into(),
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
            scale: self.scale,
            refresh_rate: REFRESH_MHZ as u32,
            transform: 0,
            hdr_capable: true,
            hdr_metadata: None,
            identity: OutputIdentity::connector_only(self.host.name()),
            physical_width_mm: 0,
            physical_height_mm: 0,
            preferred_width: 0,
            preferred_height: 0,
            preferred_refresh_mhz: 0,
        }
    }
}

impl<H> SharedState<H> {
    pub(super) fn output_at(&self, x: i32, y: i32) -> Option<OutputId> {
        let o = self.output?;
        (x >= 0 && y >= 0 && x < o.width && y < o.height).then_some(NestedOutput::ID)
    }
}

impl<H: Send> OutputOps for Mutex<SharedState<H>> {
    fn enumerate_outputs(&self) -> Vec<OutputInfo> {
        let snapshot = self.lock_safe().output;
        snapshot.map_or_else(Vec::new, |o| vec![o.info()])
    }

    fn screen_info(&self) -> ScreenInfo {
        let shared = self.lock_safe();
        let (w, h) = shared
            .output
            .as_ref()
            .map_or((0, 0), |o| (o.width, o.height));
        ScreenInfo {
            width: if w > 0 { w } else { 1280 },
            height: if h > 0 { h } else { 720 },
        }
    }

    fn output_at(&self, x: i32, y: i32) -> Option<OutputId> {
        self.lock_safe().output_at(x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
    use smithay::output::Scale;

    #[test]
    fn one_output_keeps_its_identity_and_event_order_across_resizes() {
        for (host, name, scale) in [(Host::X11, "x11", 1.0), (Host::Winit, "winit", 1.25)] {
            let shared = Mutex::new(SharedState::new(()));
            let mut server = Server::new();
            assert!(shared.enumerate_outputs().is_empty());
            assert_eq!(shared.output_at(0, 0), None);
            let fallback = shared.screen_info();
            assert_eq!((fallback.width, fallback.height), (1280, 720));
            let output = host.create_output(&mut server.state, &shared, (800, 600));
            assert_eq!(output.name(), name);
            assert_eq!(
                output.current_transform(),
                match host {
                    Host::Winit => Transform::Flipped180,
                    Host::X11 => Transform::Normal,
                }
            );
            output.change_current_state(None, None, Some(Scale::Fractional(1.25)), None);
            server.state.needs_redraw = false;
            host.resize_output(&mut server.state, &shared, &output, (1024, 768));
            assert!(server.state.needs_redraw);
            assert_eq!(
                server.state.output_rects,
                [Rectangle::from_size((1024, 768).into())]
            );
            let current = output.current_mode().unwrap();
            assert_eq!(output.modes(), [current]);
            assert_eq!(output.preferred_mode(), Some(current));
            assert_eq!(current.refresh, 60_000);
            let mut events = server.backend_events.lock_safe();
            let [
                BackendEvent::OutputAdded(initial),
                BackendEvent::ScreenLayoutChanged,
                BackendEvent::OutputChanged(changed),
                BackendEvent::ScreenLayoutChanged,
            ] = events.make_contiguous()
            else {
                panic!("expected add and resize, each followed by a layout change")
            };
            assert_eq!(initial.id, OutputId(0));
            assert_eq!(initial.scale, 1.0);
            assert_eq!(initial.id, changed.id);
            assert_eq!(initial.name, name);
            assert_eq!(changed.name, name);
            assert_eq!(changed.scale, scale);
            assert_eq!((initial.width, initial.height), (800, 600));
            assert_eq!((changed.width, changed.height), (1024, 768));
            let screen = shared.screen_info();
            assert_eq!((screen.width, screen.height), (1024, 768));
            assert_eq!(shared.enumerate_outputs().len(), 1);
            assert_eq!(shared.output_at(1023, 767), Some(initial.id));
            assert_eq!(shared.output_at(1024, 767), None);
            assert_eq!(shared.output_at(1023, 768), None);
            assert_eq!(shared.output_at(-1, 0), None);
        }
    }
}
