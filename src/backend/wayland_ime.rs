//! Placement and input routing for input-method-v2 candidate popups.
//! A candidate belongs to the focused text client. It never becomes a managed
//! toplevel and a click must not deactivate the text input.
use super::state::JwmWaylandState;
use crate::backend::common_define::WindowId;
use crate::sync_ext::MutexExt;
use smithay::backend::input::{ButtonState, InputTime};
use smithay::desktop::WindowSurfaceType;
use smithay::desktop::utils::{bbox_from_surface_tree, under_from_surface_tree};
use smithay::input::pointer::PointerHandle;
use smithay::reexports::wayland_server::{Resource, Weak, protocol::wl_surface::WlSurface};
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};
use std::collections::HashSet;

/// Both the destination of the composed texture and the global origin of
/// the root surface are needed. A subsurface can have a negative offset.
pub struct ImPopupAnchor {
    pub surface: WlSurface,
    pub parent_window: WindowId,
    pub rect: Rectangle<i32, Logical>,
    pub origin: Point<i32, Logical>,
}

fn place(
    area: Rectangle<i32, Logical>,
    cursor: Point<i32, Logical>,
    line_height: i32,
    bbox: Rectangle<i32, Logical>,
) -> (Rectangle<i32, Logical>, Point<i32, Logical>) {
    // Cursor rectangles come from the client and may be far outside the
    // parent. Clamp the placement, including candidates wider than the app.
    let right = area.loc.x.saturating_add(area.size.w);
    let bottom = area.loc.y.saturating_add(area.size.h);
    let x = cursor.x.saturating_add(bbox.loc.x).clamp(
        area.loc.x,
        right.saturating_sub(bbox.size.w).max(area.loc.x),
    );
    let below = cursor
        .y
        .saturating_add(line_height)
        .saturating_add(bbox.loc.y);
    let y = if below <= bottom.saturating_sub(bbox.size.h) {
        below.max(area.loc.y)
    } else {
        cursor.y.saturating_sub(bbox.size.h).clamp(
            area.loc.y,
            bottom.saturating_sub(bbox.size.h).max(area.loc.y),
        )
    };
    let origin = (x.saturating_sub(bbox.loc.x), y.saturating_sub(bbox.loc.y)).into();
    (Rectangle::new((x, y).into(), bbox.size), origin)
}

impl ImPopupAnchor {
    pub(super) fn new(
        surface: &WlSurface,
        parent_window: WindowId,
        area: Rectangle<i32, Logical>,
        cursor: Point<i32, Logical>,
        line_height: i32,
    ) -> Option<Self> {
        let bbox = bbox_from_surface_tree(surface, (0, 0));
        if bbox.size.is_empty() || area.size.is_empty() {
            return None;
        }
        let (rect, origin) = place(area, cursor, line_height, bbox);
        Some(Self {
            surface: surface.clone(),
            parent_window,
            rect,
            origin,
        })
    }

    pub(crate) fn region(&self, output: Rectangle<i32, Logical>) -> ImePointerRegion {
        ImePointerRegion {
            parent: self.parent_window,
            surface: self.surface.downgrade(),
            origin: self.origin,
            output,
        }
    }
}

pub(crate) struct ImePointerRegion {
    parent: WindowId,
    surface: Weak<WlSurface>,
    origin: Point<i32, Logical>,
    output: Rectangle<i32, Logical>,
}

/// A release can belong to the IME after the pointer has left the candidate.
#[derive(Default)]
pub(crate) struct ImeTarget {
    pub focus: Option<(WlSurface, Point<f64, Logical>)>,
    pub captured: bool,
    pub locked_release: bool,
}

impl ImeTarget {
    /// Smithay owns implicit grabs. A release after a canceled grab or a
    /// lock transition retires that button without targeting another client.
    pub(crate) fn resolve_focus(
        self,
        state: &mut JwmWaylandState,
        pointer: &PointerHandle<JwmWaylandState>,
        ordinary: Option<(WlSurface, Point<f64, Logical>)>,
        release: bool,
        time: InputTime,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        if self.locked_release && pointer.is_grabbed() {
            pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), time);
        }
        if self.captured && release {
            // An IME can commit a candidate and destroy its popup on press.
            // Smithay retires the dead implicit grab at the *next* motion.
            // is_grabbed() alone would deliver the up to the field below.
            let (owner, _) = pointer.grab_start_data()?.focus?;
            if self.locked_release
                || !owner.is_alive()
                || state
                    .im_client_id
                    .as_ref()
                    .is_none_or(|id| !owner.id().same_client_as(id))
            {
                return None;
            }
        }
        self.focus.or(ordinary)
    }
}

impl JwmWaylandState {
    /// Replace only the head that submitted a new frame. A busy second head
    /// still shows its old image. Layout changes retire all the old regions.
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) fn submit_ime_regions(
        &self,
        output: Rectangle<i32, Logical>,
        regions: Vec<ImePointerRegion>,
    ) {
        let mut submitted = self.ime_pointer_regions.lock_safe();
        submitted.retain(|region| region.output != output);
        submitted.extend(regions);
    }

    /// Touch and a new, ungrabbed scroll use the same visible surface as a
    /// pointer press without affecting the set of captured pointer buttons.
    #[cfg(any(feature = "backend-wayland-udev", test))]
    pub(crate) fn contact_focus(
        &self,
        location: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.contact_hit(location).focus
    }

    /// Candidate UI belongs to the IME. A mouse binding must not act on
    /// the application underneath it, even if it owns keyboard focus.
    pub(crate) fn contact_hit(&self, location: Point<f64, Logical>) -> super::state::SeatHit {
        let mut hit = self.seat_hit(location);
        if let Some(focus) = self.ime_focus(location, hit.window) {
            hit.focus = Some(focus);
            hit.window = None;
        }
        hit
    }

    fn ime_focus(
        &self,
        location: Point<f64, Logical>,
        ordinary_hit: Option<WindowId>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let parent = ordinary_hit?;
        if self.im_popups.is_empty()
            || self.active_toplevel != Some(parent)
            || !self.mapped_windows.contains(&parent)
            || self
                .terminal_exit_visual
                .is_some_and(|(win, _)| win == parent)
            || self.popup_grab_toplevel.is_some()
        {
            return None;
        }
        // Only promote the candidate over its own keyboard-focused parent.
        // Recheck the role and parent as a dismissal or focus change can
        // precede the next successful submit.
        let keyboard = self.seat.get_keyboard()?.current_focus()?;
        self.ime_pointer_regions
            .lock_safe()
            .iter()
            .find_map(|region| {
                if region.parent != parent || !region.output.to_f64().contains(location) {
                    return None;
                }
                let root = region.surface.upgrade().ok()?;
                if !self.im_popups.iter().any(|popup| {
                    popup.alive()
                        && popup.wl_surface() == &root
                        && popup.get_parent().is_some_and(|p| p.surface == keyboard)
                }) {
                    return None;
                }
                let (surface, origin) = under_from_surface_tree(
                    &root,
                    location,
                    region.origin,
                    WindowSurfaceType::ALL,
                )?;
                Some((surface, origin.to_f64()))
            })
    }

    pub(crate) fn ime_pointer_target(
        &mut self,
        location: Point<f64, Logical>,
        hit: Option<WindowId>,
        button: Option<(u32, ButtonState)>,
    ) -> ImeTarget {
        if self.im_popups.is_empty() && self.ime_pressed_buttons.is_empty() {
            return ImeTarget::default();
        }
        let locked = self.session_locked || self.point_in_monitor_shade(location);
        let grabbed = self.seat.get_pointer().is_some_and(|p| p.is_grabbed());
        let focus = if locked || grabbed || matches!(button, Some((_, ButtonState::Released))) {
            None
        } else {
            self.ime_focus(location, hit)
        };
        let retain_grab = grabbed && !locked;
        let captured = match button {
            None => focus.is_some() || (retain_grab && !self.ime_pressed_buttons.is_empty()),
            Some((code, edge)) => update_ime_button_capture(
                &mut self.ime_pressed_buttons,
                code,
                edge == ButtonState::Pressed,
                focus.is_some(),
                retain_grab,
            ),
        };
        ImeTarget {
            focus,
            captured,
            locked_release: captured
                && locked
                && matches!(button, Some((_, ButtonState::Released))),
        }
    }
}

fn update_ime_button_capture(
    buttons: &mut HashSet<u32>,
    button: u32,
    pressed: bool,
    start: bool,
    retain_grab: bool,
) -> bool {
    if !pressed {
        return buttons.remove(&button);
    }
    if start || (retain_grab && !buttons.is_empty()) {
        buttons.insert(button);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_placement_accounts_for_subsurfaces_and_oversized_rectangles() {
        let parent = Rectangle::new((100, 60).into(), (300, 180).into());
        let bbox = Rectangle::new((-20, 0).into(), (160, 70).into());
        let (rect, origin) = place(parent, (180, 110).into(), 20, bbox);
        assert_eq!(rect.loc, (160, 130).into());
        assert_eq!(origin, (180, 130).into());
        let (rect, origin) = place(parent, (387, 208).into(), 20, bbox);
        assert_eq!(rect.loc, (240, 138).into());
        assert_eq!(origin, (260, 138).into());
        let bbox = Rectangle::new((0, 0).into(), (420, 220).into());
        let (rect, _) = place(parent, (i32::MAX, i32::MAX).into(), i32::MAX, bbox);
        assert_eq!(rect.loc, parent.loc);
        assert_eq!(rect.size, bbox.size);
    }

    #[test]
    fn candidate_hit_requires_a_submitted_frame_and_current_text_focus() {
        use crate::backend::wayland_udev::image_copy_capture::{
            authority_tests::{App, sized_shm_buffer_file},
            wire_test_client::Server,
        };
        let mut server = Server::new();
        let mut app = App::with_size_color(&mut server, [255; 4], 180, 120);
        let mut ime = server.connect();
        let seat = ime.bind("wl_seat", 7);
        let ime_touch = ime.new_id();
        ime.request(seat, 2, &[ime_touch]);
        let manager = ime.bind("zwp_input_method_manager_v2", 1);
        let input = ime.new_id();
        ime.request(manager, 0, &[seat, input]);
        let seat = app.client.bind("wl_seat", 7);
        let field_touch = app.client.new_id();
        app.client.request(seat, 2, &[field_touch]);
        let keyboard = app.client.new_id();
        app.client.request(seat, 1, &[keyboard]);
        let manager = app.client.bind("zwp_text_input_manager_v3", 1);
        let text = app.client.new_id();
        app.client.request(manager, 1, &[text, seat]);
        server.roundtrip();
        let field = server.state.surface_for_window(app.window).unwrap();
        server.state.set_active_toplevel(Some(app.window));
        server
            .state
            .set_keyboard_focus(Some(field.clone()), SERIAL_COUNTER.next_serial());
        server.roundtrip();
        app.client.request(text, 1, &[]); // enable
        app.client.request(text, 6, &[26, 16, 1, 18]); // cursor rectangle
        app.client.request(text, 7, &[]);
        server.roundtrip();
        assert!(
            ime.events()
                .iter()
                .any(|e| e.sender == input && e.opcode == 0)
        );

        let comp = ime.bind("wl_compositor", 6);
        let root = ime.new_id();
        ime.request(comp, 0, &[root]);
        let role = ime.new_id();
        ime.request(input, 4, &[role, root]);
        let (buf, _file) = sized_shm_buffer_file(&mut server, &mut ime, [255; 4], 160, 60);
        ime.request(root, 8, &[2]); // logical size 80x30
        ime.request(root, 1, &[buf, 0, 0]);
        ime.request(root, 6, &[]);
        server.roundtrip();
        let anchors = server.state.im_popup_positions();
        assert_eq!(anchors.len(), 1);
        let anchor = &anchors[0];
        assert_eq!(
            anchor.rect,
            Rectangle::new((26, 34).into(), (80, 30).into())
        );
        let point = (40., 50.).into();
        let probe = |s: &mut JwmWaylandState| s.ime_pointer_target(point, Some(app.window), None);
        assert!(!probe(&mut server.state).captured);
        assert_eq!(server.state.contact_focus(point).unwrap().0, field);
        let output = Rectangle::new((0, 0).into(), (200, 130).into());
        *server.state.ime_pointer_regions.lock_safe() = vec![anchor.region(output)];
        let hit = probe(&mut server.state);
        assert!(hit.captured);
        let (popup, origin) = hit.focus.unwrap();
        assert_eq!(popup, anchor.surface);
        assert_eq!(origin, (26., 34.).into());
        {
            use smithay::input::touch::{DownEvent, MotionEvent, UpEvent};
            let touch = server.state.seat.get_touch().unwrap();
            let slot = Some(3).into();
            let focus = server.state.contact_focus(point);
            touch.down(
                &mut server.state,
                focus,
                &DownEvent {
                    slot,
                    location: point,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: InputTime::from_millis(1),
                },
            );
            touch.frame(&mut server.state);
            // The same contact retains its target after leaving the popup.
            let location = (125., 92.).into();
            let focus = server.state.contact_focus(location);
            assert_eq!(focus.as_ref().unwrap().0, field);
            touch.motion(
                &mut server.state,
                focus,
                &MotionEvent {
                    slot,
                    location,
                    time: InputTime::from_millis(2),
                },
            );
            touch.up(
                &mut server.state,
                &UpEvent {
                    slot,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: InputTime::from_millis(3),
                },
            );
            touch.frame(&mut server.state);
            server.roundtrip();
            let events: Vec<_> = ime
                .events()
                .into_iter()
                .filter(|e| e.sender == ime_touch)
                .collect();
            assert_eq!(
                events.iter().map(|e| e.opcode).collect::<Vec<_>>(),
                [0, 3, 2, 1, 3]
            );
            assert_eq!(&events[0].args[2..], &[root, 3, 14 * 256, 16 * 256]);
            assert_eq!(&events[2].args[1..], &[3, 99 * 256, 58 * 256]);
            assert!(app.client.events().iter().all(|e| e.sender != field_touch));
            assert!(server.state.ime_pressed_buttons.is_empty());
        }
        assert!(
            !server
                .state
                .ime_pointer_target((106., 50.).into(), Some(app.window), None)
                .captured
        );
        assert!(!server.state.ime_pointer_target(point, None, None).captured);
        server.state.popup_grab_toplevel = Some(app.window);
        assert!(!probe(&mut server.state).captured);
        assert_eq!(server.state.contact_focus(point).unwrap().0, field);
        server.state.popup_grab_toplevel = None;
        server.state.session_locked = true;
        assert!(!probe(&mut server.state).captured);
        assert!(server.state.contact_focus(point).is_none());
        server.state.session_locked = false;
        #[cfg(feature = "backend-wayland-udev")]
        {
            server.state.submit_ime_regions(
                Rectangle::new((200, 0).into(), (120, 90).into()),
                Vec::new(),
            );
            assert!(probe(&mut server.state).captured);
            server.state.submit_ime_regions(output, Vec::new());
            assert!(!probe(&mut server.state).captured);
            server
                .state
                .submit_ime_regions(output, vec![anchor.region(output)]);
        }
        let press = server.state.ime_pointer_target(
            point,
            Some(app.window),
            Some((272, ButtonState::Pressed)),
        );
        assert!(press.captured);
        use smithay::input::pointer::{ButtonEvent, MotionEvent};
        let pointer = server.state.seat.get_pointer().unwrap();
        let time = InputTime::from_millis(3);
        pointer.motion(
            &mut server.state,
            press.focus,
            &MotionEvent {
                serial: SERIAL_COUNTER.next_serial(),
                location: point,
                time,
            },
        );
        pointer.button(
            &mut server.state,
            &ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                button: 272,
                state: ButtonState::Pressed,
                time,
            },
        );
        pointer.frame(&mut server.state);
        assert!(pointer.is_grabbed());
        // A client may destroy the popup on press. Neither a new focus
        // nor the next frame is required to retire the matching release.
        ime.request(role, 0, &[]);
        ime.request(root, 0, &[]);
        server.roundtrip();
        assert!(!anchor.surface.is_alive());
        let up = server.state.ime_pointer_target(
            (140., 90.).into(),
            Some(app.window),
            Some((272, ButtonState::Released)),
        );
        assert!(up.captured);
        assert!(
            up.resolve_focus(
                &mut server.state,
                &pointer,
                Some((field.clone(), (0., 0.).into())),
                true,
                InputTime::from_millis(4)
            )
            .is_none()
        );
        assert_eq!(
            server.state.seat.get_keyboard().unwrap().current_focus(),
            Some(field)
        );
    }

    #[test]
    fn locked_ime_release_retires_the_capture_without_retargeting_it() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;

        let mut server = Server::new();
        server.state.session_locked = true;
        server.state.ime_pressed_buttons.insert(272);
        let mut release = || {
            server.state.ime_pointer_target(
                (10.0, 10.0).into(),
                None,
                Some((272, ButtonState::Released)),
            )
        };
        let captured = release();
        assert!(captured.captured && captured.locked_release);
        assert!(captured.focus.is_none());
        assert!(!release().captured);
        assert!(server.state.ime_pressed_buttons.is_empty());
    }

    #[test]
    fn ime_consumes_only_buttons_covered_by_its_own_grab() {
        let mut buttons = HashSet::new();
        assert!(!update_ime_button_capture(
            &mut buttons,
            272,
            true,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            272,
            true,
            true,
            false
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            273,
            true,
            false,
            false
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            273,
            true,
            false,
            true
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            274,
            false,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            272,
            false,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            273,
            false,
            false,
            false
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            273,
            false,
            false,
            false
        ));
        assert!(buttons.is_empty());
    }
}
