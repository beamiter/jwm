//! GTK uses the press serial for button-up actions and context menus.
//! The release can reach us before its grab request. Keep one
//! completed local click for that root popup only. This never reinstates
//! a pointer grab or participates in move, resize, drag or touch handling.
use super::{Instant, JwmWaylandState, Logical, ObjectId, Point, Serial, WindowId, WlSurface};
use smithay::{
    backend::input::ButtonState,
    input::pointer::{ButtonEvent, ClickGrab, PointerHandle},
    reexports::wayland_server::Resource,
};
use std::time::Duration;

const PRIMARY: u32 = 0x110;
const SECONDARY: u32 = 0x111;
const MAX_PRESS: Duration = Duration::from_secs(5);
const AFTER_RELEASE: Duration = Duration::from_millis(250);

#[derive(PartialEq)]
struct Recipient {
    window: WindowId,
    surface: ObjectId,
    pointer: ObjectId,
    enter: Serial,
}

pub(super) struct PopupClick {
    recipient: Recipient,
    button: u32,
    device: Option<Box<str>>,
    position: Point<f64, Logical>,
    serial: Serial,
    pressed: Instant,
    released: Option<Instant>,
}

fn implicit_click(pointer: &PointerHandle<JwmWaylandState>, serial: Serial) -> bool {
    pointer.with_grab(|s, grab| s == serial && grab.is::<ClickGrab<JwmWaylandState>>())
        == Some(true)
}

fn recent_click(pressed: Instant, released: Option<Instant>, now: Instant) -> bool {
    released.is_some_and(|up| now.duration_since(up) <= AFTER_RELEASE)
        && now.duration_since(pressed) <= MAX_PRESS
}

impl JwmWaylandState {
    pub(crate) fn cancel_popup_click(&mut self) {
        self.popup_click = None;
    }

    pub(super) fn cancel_unmapped_click(&mut self, window: WindowId) {
        self.popup_click
            .take_if(|click| click.recipient.window == window);
    }

    pub(crate) fn track_popup_click_motion(&mut self, position: Point<f64, Logical>) {
        // Allow small hand tremors but never a drag out and back.
        if let Some(click) = &self.popup_click {
            let delta = position - click.position;
            if delta.x.abs() > 4.0 || delta.y.abs() > 4.0 {
                self.cancel_popup_click();
            }
        }
    }

    fn popup_click_recipient(&self, pointer: &PointerHandle<Self>) -> Option<Recipient> {
        let keyboard = self.seat.get_keyboard()?;
        let surface = pointer.current_focus()?;
        let window = self.surface_to_window.get(&surface.id())?;
        if self.session_locked
            || !self.monitor_shades.is_empty()
            || self.popup_grab_toplevel.is_some()
            || self
                .active_popup_grab
                .as_ref()
                .is_some_and(|grab| !grab.has_ended())
            || !self.mapped_windows.contains(window)
            || self.toplevels.get(window)?.wl_surface() != &surface
            || keyboard.is_grabbed()
            || keyboard.current_focus().as_ref() != Some(&surface)
        {
            return None;
        }
        Some(Recipient {
            window: *window,
            surface: surface.id(),
            pointer: pointer.client_pointers(&surface.client()?).next()?.id(),
            enter: pointer.last_enter()?,
        })
    }

    /// Only the physical libinput and host window paths call this. Forced
    /// releases and desktop control keep using the ordinary pointer method.
    pub(crate) fn local_pointer_button(
        &mut self,
        pointer: &PointerHandle<Self>,
        event: &ButtonEvent,
        device: Option<&str>,
    ) {
        let previous = self.popup_click.take();
        let pressed = event.state == ButtonState::Pressed;
        let start = pressed
            && matches!(event.button, PRIMARY | SECONDARY)
            && !pointer.is_grabbed()
            && !pointer.has_pressed_buttons();
        let finish = previous.filter(|click| {
            !pressed
                && event.button == click.button
                && click.released.is_none()
                && device == click.device.as_deref()
                && implicit_click(pointer, click.serial)
        });
        pointer.button(self, event);
        if start
            && implicit_click(pointer, event.serial)
            && let Some(recipient) = self.popup_click_recipient(pointer)
        {
            self.popup_click = Some(PopupClick {
                recipient,
                button: event.button,
                device: device.map(Into::into),
                position: pointer.current_location(),
                serial: event.serial,
                pressed: Instant::now(),
                released: None,
            });
        } else if let Some(mut click) = finish
            && !pointer.is_grabbed()
            && !pointer.has_pressed_buttons()
            && self.popup_click_recipient(pointer).as_ref() == Some(&click.recipient)
        {
            click.released = Some(Instant::now());
            self.popup_click = Some(click);
        }
    }

    pub(super) fn take_popup_click(
        &mut self,
        root: &WlSurface,
        serial: Serial,
        now: Instant,
    ) -> bool {
        let Some(click) = self
            .popup_click
            .take_if(|click| click.serial == serial && click.recipient.surface == root.id())
        else {
            return false;
        };
        recent_click(click.pressed, click.released, now)
            && self.seat.get_pointer().is_some_and(|pointer| {
                !pointer.is_grabbed()
                    && !pointer.has_pressed_buttons()
                    && self.popup_click_recipient(&pointer).as_ref() == Some(&click.recipient)
                    && self
                        .seat_hit(pointer.current_location())
                        .focus
                        .is_some_and(|(surface, _)| &surface == root)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_click_needs_both_edges_within_their_original_deadlines() {
        let down = Instant::now();
        let up = down + Duration::from_millis(100);
        let late = Duration::from_nanos(1);
        assert!(!recent_click(down, None, up));
        assert!(recent_click(down, Some(up), up + AFTER_RELEASE));
        assert!(!recent_click(down, Some(up), up + AFTER_RELEASE + late));
        let end = down + MAX_PRESS;
        assert!(recent_click(down, Some(end), end));
        assert!(!recent_click(down, Some(end), end + late));
    }
}
