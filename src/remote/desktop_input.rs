//! Desktop transport selection after authentication. The X11 and Wayland
//! transports validate the same logical buttons, coordinates and key edges.
use super::*;
use crate::remote::{RemoteResult, clipboard_sync::ClipboardInbox, x11_keymap::KeymapTable};
#[cfg(feature = "remote-wayland")]
use crate::{
    remote::{wayland_desktop, x11_capture::ActiveMonitor},
    remote_desktop_protocol::client::jwm_remote_desktop_v1::JwmRemoteDesktopV1,
};

pub(in crate::remote) enum DesktopInput {
    X11(Box<InputInjector>),
    #[cfg(feature = "remote-wayland")]
    Wayland(Box<WaylandInput>),
}

impl DesktopInput {
    pub(in crate::remote) fn x11(display: Option<&str>) -> RemoteResult<Self> {
        Ok(Self::X11(Box::new(InputInjector::connect(display)?)))
    }

    #[cfg(feature = "remote-wayland")]
    pub(in crate::remote) fn wayland(
        conn: wayland_client::Connection,
        desktop: JwmRemoteDesktopV1,
        keymap: KeymapTable,
        monitors: Vec<ActiveMonitor>,
    ) -> Self {
        Self::Wayland(Box::new(WaylandInput {
            conn,
            desktop,
            keymap,
            monitors,
            pressed: PressedState::default(),
        }))
    }

    pub(in crate::remote) fn keymap(&self) -> RemoteResult<KeymapTable> {
        match self {
            Self::X11(x) => x.keymap(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(w) => Ok(w.keymap.clone()),
        }
    }

    pub(in crate::remote) fn take_keymap_change(&mut self) -> Result<bool, InputError> {
        match self {
            Self::X11(x) => x.take_keymap_change(),
            // The compositor revokes the entire share before processing an
            // event with a changed map, including a temporary keyboard map.
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => Ok(false),
        }
    }

    pub(in crate::remote) fn has_pressed(&self) -> bool {
        match self {
            Self::X11(x) => x.has_pressed(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(w) => !w.pressed.held.is_empty(),
        }
    }

    fn primary_held(&self) -> bool {
        match self {
            Self::X11(x) => x.primary_held(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(w) => w.pressed.primary_button().is_some(),
        }
    }

    pub(in crate::remote) fn drop_outside(
        &mut self,
        area: InputArea,
        token: u32,
        clipboard: &ClipboardInbox,
    ) -> Result<(), InputError> {
        if !self.primary_held() {
            return Ok(());
        }
        let events = [InputEvent::DropOutside { token }];
        match self {
            Self::X11(x) => {
                x.sync()?;
                // Keep the XDND catcher until the physical release is flushed.
                let _catcher = clipboard.catch_release(token);
                x.inject_batch(&events, area)
            }
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(w) => w.batch(&events, area, Some((clipboard, token))),
        }
    }

    pub(in crate::remote) fn inject_batch(
        &mut self,
        events: &[InputEvent],
        area: InputArea,
    ) -> Result<(), InputError> {
        match self {
            Self::X11(x) => x.inject_batch(events, area),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(w) => w.batch(events, area, None),
        }
    }

    pub(in crate::remote) fn release_all(&mut self) -> Result<(), InputError> {
        match self {
            Self::X11(x) => x.release_all(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(w) => w.release(),
        }
    }
}

#[cfg(feature = "remote-wayland")]
pub(in crate::remote) struct WaylandInput {
    conn: wayland_client::Connection,
    desktop: JwmRemoteDesktopV1,
    keymap: KeymapTable,
    monitors: Vec<ActiveMonitor>,
    pressed: PressedState,
}

#[cfg(feature = "remote-wayland")]
impl WaylandInput {
    fn flush(&self) -> Result<(), InputError> {
        self.conn
            .flush()
            .map_err(|err| InputError::Wayland(std::io::Error::other(err)))
    }

    fn batch(
        &mut self,
        events: &[InputEvent],
        area: InputArea,
        drag: Option<(&ClipboardInbox, u32)>,
    ) -> Result<(), InputError> {
        let (prepared, next, uncertain) = prepare_batch(
            events,
            &self.pressed,
            9,
            255,
            &[1, 2, 3, 4, 5, 6, 7, 8, 9],
            area,
        )?;
        let desktop = &self.desktop;
        let conn = &self.conn;
        let monitors = &self.monitors;
        execute_prepared_batch(
            &mut self.pressed,
            prepared,
            next,
            uncertain,
            |request| {
                let detail = u32::from(request.detail);
                match request.type_ {
                    KEY_PRESS_EVENT | KEY_RELEASE_EVENT => {
                        desktop.key(detail, u32::from(request.type_ == KEY_PRESS_EVENT))
                    }
                    BUTTON_RELEASE_EVENT
                        if detail == 1
                            && drag.is_some_and(|(clipboard, token)| {
                                clipboard.release_native_drag(desktop, token)
                            }) => {}
                    BUTTON_PRESS_EVENT | BUTTON_RELEASE_EVENT => {
                        desktop.button(detail, u32::from(request.type_ == BUTTON_PRESS_EVENT))
                    }
                    MOTION_NOTIFY_EVENT => {
                        let (x, y) = wayland_desktop::project(
                            monitors,
                            area,
                            request.root_x,
                            request.root_y,
                        )
                        .ok_or_else(|| {
                            InputError::Wayland(std::io::Error::other(
                                "no authorized output for motion",
                            ))
                        })?;
                        desktop.motion(x, y);
                    }
                    _ => unreachable!("validated desktop input"),
                }
                Ok(())
            },
            || {
                conn.flush()
                    .map_err(|err| InputError::Wayland(std::io::Error::other(err)))
            },
        )
    }

    fn release(&mut self) -> Result<(), InputError> {
        if !self.pressed.held.is_empty() {
            self.desktop.release_all();
            self.flush()?;
            self.pressed = PressedState::default();
        }
        Ok(())
    }
}

#[cfg(feature = "remote-wayland")]
impl Drop for WaylandInput {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
