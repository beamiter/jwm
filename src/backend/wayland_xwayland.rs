//! XWayland for isolated windowed compositor sessions. The backend's child
//! environment owns DISPLAY; the process/host session environment is untouched.
use crate::{
    backend::{error::BackendError, wayland::state::JwmWaylandState},
    child_environment::ChildEnvironment,
};
use smithay::{
    reexports::{calloop::LoopHandle, wayland_server::DisplayHandle},
    xwayland::{X11Wm, XWayland, XWaylandEvent},
};

pub(crate) fn start_nested(
    display: &DisplayHandle,
    loop_handle: LoopHandle<'static, JwmWaylandState>,
    child_environment: ChildEnvironment,
    enabled: bool,
) -> Result<(), BackendError> {
    // An outer DISPLAY is a rendering host, never the nested clients' server.
    child_environment.remove("DISPLAY");
    // Native-only sessions need no X11 socket. Keep the outer display
    // private even when there is no replacement DISPLAY for children.
    if !enabled {
        log::info!("nested XWayland disabled by JWM_NESTED_XWAYLAND=0");
        return Ok(());
    }
    let (xwayland, client) = XWayland::spawn(
        display,
        None,
        std::iter::empty::<(String, String)>(),
        std::iter::empty::<String>(),
        true,
        std::process::Stdio::null(),
        std::process::Stdio::null(),
        |_| {},
    )
    .map_err(|error| BackendError::Message(format!("nested XWayland spawn failed: {error}")))?;
    // The loop owns this source even after Ready disables it. Capturing a
    // strong loop handle here keeps XWayland and its display lock alive.
    loop_handle
        .insert_source(xwayland, move |event, _, state| match event {
            XWaylandEvent::Ready {
                x11_socket,
                display_number,
            } => {
                log::info!("[nested-xwayland] ready on DISPLAY=:{display_number}");
                let display = state.display_handle.clone();
                match X11Wm::start_wm(
                    state.loop_handle.clone(),
                    &display,
                    x11_socket,
                    client.clone(),
                ) {
                    Ok(wm) => {
                        state.publish_xwayland(
                            wm,
                            &child_environment,
                            format!(":{display_number}"),
                        );
                    }
                    Err(error) => {
                        log::error!("nested XWayland WM initialization failed: {error:?}")
                    }
                }
            }
            XWaylandEvent::Error => {
                child_environment.remove("DISPLAY");
                log::error!("nested XWayland exited");
            }
        })
        .map_err(|error| {
            BackendError::Message(format!("nested XWayland event source failed: {error}"))
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::{calloop::EventLoop, wayland_server::Display};

    #[test]
    fn native_only_children_never_inherit_the_outer_x_display() {
        let event_loop = EventLoop::try_new().unwrap();
        let display = Display::<JwmWaylandState>::new().unwrap();
        let environment = ChildEnvironment::for_nested_host();
        environment.set("DISPLAY", ":outer");
        environment.set("WAYLAND_DISPLAY", "private");
        start_nested(
            &display.handle(),
            event_loop.handle(),
            environment.clone(),
            false,
        )
        .unwrap();
        assert!(environment.var_os("DISPLAY").is_none());
        assert_eq!(environment.var("WAYLAND_DISPLAY").unwrap(), "private");
    }

    #[test]
    #[ignore = "requires Xwayland with a private runtime directory"]
    fn xwayland_source_releases_the_event_loop_on_early_exit() {
        let display = Display::<JwmWaylandState>::new().unwrap();
        let event_loop = EventLoop::try_new().unwrap();
        let weak = event_loop.handle().downgrade();
        start_nested(
            &display.handle(),
            event_loop.handle(),
            ChildEnvironment::for_nested_host(),
            true,
        )
        .unwrap();
        // Exiting before Ready must drop the registration and its display
        // lock too. No dispatch or other client connection is needed.
        drop(event_loop);
        assert!(weak.upgrade().is_none());
    }
}
