//! Read-only X11 presentation evidence for Eva. A live GL context alone does
//! not prove that a host window is mapped or that DPMS permits scanout.
use x11rb::{
    connection::RequestConnection,
    protocol::{
        dpms, randr,
        xproto::{self, ConnectionExt as _},
    },
    rust_connection::RustConnection,
};

pub(crate) struct EvaX11OutputProbe {
    connection: Option<RustConnection>,
    dpms_extension: Option<bool>,
}
impl EvaX11OutputProbe {
    pub(crate) fn new() -> Self {
        Self::for_display(None)
    }
    fn for_display(display: Option<&str>) -> Self {
        let connection = xbar_core::x11_connection::connect(display)
            .ok()
            .map(|(connection, _)| connection);
        let dpms_extension = connection.as_ref().and_then(|connection| {
            connection
                .extension_information(dpms::X11_EXTENSION_NAME)
                .ok()
                .map(|extension| extension.is_some())
        });
        Self {
            connection,
            dpms_extension,
        }
    }
    pub(crate) fn visible(&self, window: Option<u32>) -> bool {
        let Some(connection) = self.connection.as_ref() else {
            return false;
        };
        let capable = match self.dpms_extension {
            Some(false) => Some(false),
            Some(true) => dpms::capable(connection)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| reply.capable),
            None => None,
        };
        let power = if capable == Some(true) {
            dpms::info(connection)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| (reply.state, reply.power_level))
        } else {
            None
        };
        if !power_visible(capable, power) {
            return false;
        }
        window.is_none_or(|window| host_window_visible(connection, window).unwrap_or(false))
    }
}

// An independent display check for every request. Pair the host queries
// before waiting for either reply, then do the same for its root. Never
// retain the previous mapping, position or active monitors between calls.
fn host_window_visible(connection: &RustConnection, window: u32) -> Option<bool> {
    let attributes = connection.get_window_attributes(window).ok()?;
    let geometry = connection.get_geometry(window).ok()?;
    if attributes.reply().ok()?.map_state != xproto::MapState::VIEWABLE {
        return Some(false);
    }
    let geometry = geometry.reply().ok()?;
    let position = connection
        .translate_coordinates(window, geometry.root, 0, 0)
        .ok()?;
    let (root, monitors) = match connection
        .extension_information(randr::X11_EXTENSION_NAME)
        .ok()?
    {
        None => (Some(connection.get_geometry(geometry.root).ok()?), None),
        Some(_) => (
            None,
            randr::get_monitors(connection, geometry.root, true).ok(),
        ),
    };
    let position = position.reply().ok()?;
    let rect = [
        position.dst_x as f32,
        position.dst_y as f32,
        geometry.width as f32,
        geometry.height as f32,
    ];
    let visible = |output| {
        crate::backend::compositor_common::eva_overlay::eva_viewport_on_output(rect, output)
    };
    if let Some(root) = root {
        let root = root.reply().ok()?;
        return Some(visible([0.0, 0.0, root.width as f32, root.height as f32]));
    }
    if let Some(monitors) = monitors.and_then(|cookie| cookie.reply().ok()) {
        return Some(
            monitors
                .monitors
                .iter()
                .any(|o| visible([o.x as f32, o.y as f32, o.width as f32, o.height as f32])),
        );
    }
    // RandR before 1.5 has no GetMonitors. Check active CRTCs as before.
    let resources = randr::get_screen_resources_current(connection, geometry.root)
        .ok()?
        .reply()
        .ok()?;
    Some(resources.crtcs.iter().any(|crtc| {
        randr::get_crtc_info(connection, *crtc, resources.config_timestamp)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|crtc| {
                crtc.mode != 0
                    && visible([
                        crtc.x as f32,
                        crtc.y as f32,
                        crtc.width as f32,
                        crtc.height as f32,
                    ])
            })
    }))
}

fn power_visible(capable: Option<bool>, reply: Option<(bool, dpms::DPMSMode)>) -> bool {
    match capable {
        Some(false) => true,
        Some(true) => reply.is_some_and(|(enabled, level)| !enabled || level == dpms::DPMSMode::ON),
        None => false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(
        feature = "backend-x11rb",
        feature = "backend-xcb",
        feature = "wayland-backends"
    ))]
    use x11rb::connection::Connection;
    #[test]
    fn eva_dpms_off_and_unknown_are_not_presentation_evidence() {
        assert!(power_visible(Some(false), None));
        assert!(!power_visible(None, None));
        assert!(!power_visible(Some(true), None));
        assert!(power_visible(Some(true), Some((true, dpms::DPMSMode::ON))));
        for level in [
            dpms::DPMSMode::STANDBY,
            dpms::DPMSMode::SUSPEND,
            dpms::DPMSMode::OFF,
        ] {
            assert!(!power_visible(Some(true), Some((true, level))));
            assert!(power_visible(Some(true), Some((false, level))));
        }
    }
    #[cfg(any(
        feature = "backend-x11rb",
        feature = "backend-xcb",
        feature = "wayland-backends"
    ))]
    #[test]
    fn eva_native_x11_hidden_and_destroyed_hosts_never_authorize_capture() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (connection, screen) = x11rb::connect(Some(x11.name())).unwrap();
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                0,
                window,
                connection.setup().roots[screen].root,
                0,
                0,
                64,
                64,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                0,
                &xproto::CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        let probe = EvaX11OutputProbe::for_display(Some(x11.name()));
        assert!(!probe.visible(Some(window)));
        connection.map_window(window).unwrap().check().unwrap();
        connection.get_input_focus().unwrap().reply().unwrap();
        assert!(probe.visible(Some(window)));
        connection
            .configure_window(window, &xproto::ConfigureWindowAux::new().x(30000).y(30000))
            .unwrap()
            .check()
            .unwrap();
        connection.get_input_focus().unwrap().reply().unwrap();
        assert!(
            !probe.visible(Some(window)),
            "mapped but offscreen host cannot display the microphone indicator"
        );
        connection
            .configure_window(window, &xproto::ConfigureWindowAux::new().x(0).y(0))
            .unwrap()
            .check()
            .unwrap();
        connection.get_input_focus().unwrap().reply().unwrap();
        assert!(probe.visible(Some(window)));
        connection.unmap_window(window).unwrap().check().unwrap();
        connection.get_input_focus().unwrap().reply().unwrap();
        assert!(!probe.visible(Some(window)));
        // A hidden host drops its geometry cookie. Its reply must not be
        // mistaken for a later one on the same probe connection.
        connection.map_window(window).unwrap().check().unwrap();
        for (x, visible) in [(0, true), (-2, false), (0, true)] {
            connection
                .configure_window(window, &xproto::ConfigureWindowAux::new().x(x))
                .unwrap()
                .check()
                .unwrap();
            assert_eq!(probe.visible(Some(window)), visible);
        }
        connection.destroy_window(window).unwrap().check().unwrap();
        connection.get_input_focus().unwrap().reply().unwrap();
        assert!(!probe.visible(Some(window)));
        assert!(!probe.visible(Some(window)));
        assert!(probe.visible(Some(connection.setup().roots[screen].root)));
    }
}
