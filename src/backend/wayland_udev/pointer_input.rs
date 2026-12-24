//! Translate libinput pointer edges before Smithay can start an implicit
//! client grab. X11 resolves the same ownership with passive button grabs.
use super::*;
use crate::backend::wayland_scroll;
use smithay::backend::input::{ButtonState, InputTime};

#[derive(Debug)]
pub(super) struct ShortcutGrab {
    window: WindowId,
    button: u32,
    device: String,
}

impl ButtonRoutes {
    pub(super) fn shortcut_target(&self) -> Option<WindowId> {
        self.shortcut.as_ref().map(|grab| grab.window)
    }

    pub(super) fn remove_device(&mut self, device: &str) {
        if let Some(grab) = &self.shortcut
            && grab.device == device
        {
            // libinput can drop the release on unplug. Drop the physical bit
            // too, so policy's drag watchdog can retire the interaction.
            self.buttons.remove(&grab.button);
            self.shortcut = None;
        }
    }
}

pub(super) fn motion(
    state: &mut JwmWaylandState,
    shared: &Mutex<SharedState>,
    time: InputTime,
    proposed: impl FnOnce(&SharedState) -> (f64, f64),
    relative: Option<RelativeMotionEvent>,
) -> Option<BackendEvent> {
    let mut location: Point<f64, Logical> = {
        let s = shared.lock_safe();
        let (x, y) = proposed(&s);
        project_pointer_to_outputs(s.enabled_outputs(), x, y).into()
    };
    let pointer = state.seat.get_pointer();
    if let Some(pointer) = &pointer {
        location = state.constrain_pointer_location(state.pointer_location, location, pointer);
    }
    state.pointer_location = location;
    let (output, wm_target, modal) = {
        let mut s = shared.lock_safe();
        s.pointer_x = location.x;
        s.pointer_y = location.y;
        (
            output_at(s.enabled_outputs(), location.x, location.y),
            s.button_routes.shortcut_target(),
            (s.screenshot_grab_active || s.system_ui_grab_active || s.pair_divider_held)
                && !state.session_locked,
        )
    };

    state.update_popup_grab_for_pointer(location, None);
    let under = state.seat_hit(location);
    let owned = modal || wm_target.is_some();
    let ime = if owned {
        Default::default()
    } else {
        state.ime_pointer_target(location, under.window, None)
    };
    if let Some(pointer) = pointer {
        let focus = if owned {
            None
        } else {
            ime.focus.or(under.focus)
        };
        if let Some(relative) = relative {
            pointer.relative_motion(state, focus.clone(), &relative);
        }
        wayland_scroll::motion(
            &pointer,
            state,
            focus,
            &MotionEvent {
                location,
                serial: SCOUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(state);
    }
    (!ime.captured).then_some(BackendEvent::MotionNotify {
        target: wm_target
            .or(under.window)
            .map_or(HitTarget::Background { output }, HitTarget::Surface),
        root_x: location.x,
        root_y: location.y,
        time: time.millis(),
    })
}

pub(super) fn button(
    state: &mut JwmWaylandState,
    shared: &Arc<Mutex<SharedState>>,
    toast_swallowed: &mut HashSet<u32>,
    device: &str,
    code: u32,
    edge: ButtonState,
    time: InputTime,
) -> Option<BackendEvent> {
    let pressed = edge == ButtonState::Pressed;
    let detail = pointer_button_detail(code);
    let (x, y, output, mods, modal, scroll_capture, on_toast_card) = {
        let s = shared.lock_safe();
        let (x, y) = (s.pointer_x, s.pointer_y);
        (
            x,
            y,
            output_at(s.enabled_outputs(), x, y),
            s.mods_state,
            (s.screenshot_grab_active || s.system_ui_grab_active || s.pair_divider_held)
                && !state.session_locked,
            s.scroll_capture_active,
            !state.session_locked && press_hits_toast(&s.toast_rects, x, y),
        )
    };
    let location = (x, y).into();
    let on_toast = swallow_toast_button(toast_swallowed, code, detail, pressed, on_toast_card);
    state.update_popup_grab_for_pointer(location, Some(edge));
    let under = state.seat_hit(location);
    let popup_hit = under.popup_parent.is_some();
    let popup_active = state.popup_grab_toplevel.is_some() || popup_hit;
    let pointer = state.seat.get_pointer();
    let busy = pointer.as_ref().is_some_and(|p| p.is_grabbed());

    // Match the binding once on press. Releasing Alt, reloading configuration,
    // or crossing another client cannot transfer a drag to that client.
    let candidate = under.window.filter(|win| {
        pressed
            && !state.session_locked
            && !modal
            // Long screenshots release the pointer to the sampled page.
            // Wayland has no X11 ReplayPointer to undo a claimed press.
            && !scroll_capture
            && !on_toast
            && !popup_active
            && !busy
            && !state.layer_surfaces.contains_key(win)
            && !state
                .x11_surfaces
                .get(win)
                .is_some_and(|x| x.is_override_redirect())
            && CONFIG.load().claims_client_button(detail, mods)
            && !state
                .ime_pointer_target(location, Some(*win), None)
                .captured
    });
    let (on_divider, wm_target, deliver, skip_wm) = {
        let mut s = shared.lock_safe();
        let on_divider = divider_button_route(
            &mut s,
            code,
            pressed,
            state.session_locked,
            busy,
            popup_active,
        );
        let routes = &mut s.button_routes;
        let skip_wm = routes.skip_wm_release.remove(&code) && !pressed;
        if let Some(grab) = &routes.shortcut {
            if grab.button != code {
                // A secondary click must not start another command or finish
                // the original drag. Keep its release out even after the drag.
                if pressed {
                    routes.skip_wm_release.insert(code);
                }
                routes.button(code, pressed, false);
                return None;
            }
            if grab.device != device {
                return None;
            }
            if pressed {
                // A missing release cannot claim the next physical sequence.
                routes.shortcut = None;
                routes.buttons.remove(&code);
            }
        }
        if !on_divider
            && !routes.modal
            && !routes.buttons.values().any(|&delivered| delivered)
            && let Some(window) = candidate
        {
            routes.shortcut = Some(ShortcutGrab {
                window,
                button: code,
                device: device.to_owned(),
            });
        }
        let wm_target = routes.shortcut_target();
        let deliver = routes.button(
            code,
            pressed,
            !modal && !on_toast && !on_divider && wm_target.is_none(),
        );
        if !pressed {
            routes.shortcut = None;
        }
        (on_divider, wm_target, deliver, skip_wm)
    };
    reconcile_button_routes(state, shared);
    let claimed = on_divider || wm_target.is_some();
    if claimed && let Some(pointer) = &pointer {
        // A stationary pointer also needs a fresh enter after the grab.
        // Restore hover only, never send a release without a client press.
        let focus = if !pressed && wm_target.is_some() {
            state.contact_focus(location)
        } else {
            None
        };
        wayland_scroll::motion(
            pointer,
            state,
            focus,
            &MotionEvent {
                location,
                serial: SCOUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(state);
    }

    if deliver {
        let ime = state.ime_pointer_target(location, under.window, Some((code, edge)));
        let captured = ime.captured;
        if let Some(pointer) = &pointer {
            let focus = ime.resolve_focus(state, pointer, under.focus, !pressed, time);
            wayland_scroll::motion(
                pointer,
                state,
                focus,
                &MotionEvent {
                    location,
                    serial: SCOUNTER.next_serial(),
                    time,
                },
            );
            pointer.button(
                state,
                &ButtonEvent {
                    serial: SCOUNTER.next_serial(),
                    time,
                    button: code,
                    state: edge,
                },
            );
            pointer.frame(state);
        }
        // A second press in an existing client drag still goes to that
        // client, but cannot arm a simultaneous WM move or resize.
        if pressed && (captured || busy || popup_hit) {
            shared
                .lock_safe()
                .button_routes
                .skip_wm_release
                .insert(code);
            return None;
        }
        if captured {
            return None;
        }
        if pressed {
            state.focus_pointer_target(location, SCOUNTER.next_serial(), true);
        }
    }
    if skip_wm {
        return None;
    }

    let target = wm_target
        .or(under.window)
        .map_or(HitTarget::Background { output }, HitTarget::Surface);
    let hidden = wm_button_hidden_by_popup(popup_hit, on_toast || claimed);
    if std::env::var("JWM_DEBUG_BUTTONS").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        log::info!(
            "[udev:btn] button_code={code} edge={edge:?} detail={detail} mods_state=0x{mods:x} x={x:.1} y={y:.1} target={target:?} client={deliver} popup={hidden}"
        );
    }
    if hidden {
        return None;
    }
    Some(if pressed {
        BackendEvent::ButtonPress {
            target,
            state: mods,
            detail,
            time: time.millis(),
            root_x: x,
            root_y: y,
        }
    } else {
        BackendEvent::ButtonRelease {
            target,
            detail,
            time: time.millis(),
            root_x: x,
            root_y: y,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::scroll::ScrollMode;
    use crate::backend::wayland_udev::image_copy_capture::{
        authority_tests::App, wire_test_client::Server,
    };
    use ButtonState::{Pressed, Released};

    struct Seat {
        server: Server,
        shared: Arc<Mutex<SharedState>>,
        app: App,
        pointer: u32,
        toast: HashSet<u32>,
    }

    impl Seat {
        fn new() -> Self {
            let mut server = Server::new();
            let mut app = App::new(&mut server);
            let seat = app.client.bind("wl_seat", 7);
            let pointer = app.client.new_id();
            app.client.request(seat, 0, &[pointer]);
            server.roundtrip();
            let mut fixture = Self {
                server,
                shared: Default::default(),
                app,
                pointer,
                toast: Default::default(),
            };
            fixture.move_to(10., 10.);
            assert!(
                fixture
                    .server
                    .state
                    .seat
                    .get_pointer()
                    .unwrap()
                    .current_focus()
                    .is_some()
            );
            fixture.buttons();
            fixture
        }

        fn edge(&mut self, code: u32, edge: ButtonState, mods: Mods) -> Option<BackendEvent> {
            self.shared.lock_safe().mods_state = mods.bits();
            reconcile_button_routes(&mut self.server.state, &self.shared);
            button(
                &mut self.server.state,
                &self.shared,
                &mut self.toast,
                "event5",
                code,
                edge,
                InputTime::from_millis(51),
            )
        }

        fn move_to(&mut self, x: f64, y: f64) -> BackendEvent {
            motion(
                &mut self.server.state,
                &self.shared,
                InputTime::from_millis(50),
                |_| (x, y),
                None,
            )
            .unwrap()
        }

        fn buttons(&mut self) -> Vec<(u32, u32)> {
            self.server.roundtrip();
            self.app
                .client
                .events()
                .into_iter()
                .filter(|e| e.sender == self.pointer && e.opcode == 3)
                .map(|e| (e.args[2], e.args[3]))
                .collect()
        }
    }

    #[test]
    fn configured_shortcuts_keep_original_target_across_modifier_and_pointer_changes() {
        let mut seat = Seat::new();
        let win = seat.app.window;
        let pointer = seat.server.state.seat.get_pointer().unwrap();
        for (code, expected_detail) in [(272, 1), (273, 3), (274, 2)] {
            seat.move_to(10., 10.);
            let mods = Mods::ALT | Mods::CAPS | Mods::NUMLOCK;
            assert!(matches!(seat.edge(code, Pressed, mods),
                Some(BackendEvent::ButtonPress { target:HitTarget::Surface(w), detail, state, .. })
                    if w == win && detail == expected_detail && state == mods.bits()
            ));
            assert!(!pointer.has_pressed_buttons() && !pointer.is_grabbed());
            assert_eq!(
                scroll_mode(&seat.server.state, &seat.shared.lock_safe()),
                ScrollMode::Suspended
            );
            assert_eq!(
                seat.shared.lock_safe().button_routes.pressed_mask(),
                pointer_button_mask(code)
            );
            assert!(matches!(seat.move_to(1200.,700.),
                BackendEvent::MotionNotify {target:HitTarget::Surface(w), ..} if w == win
            ));
            assert!(matches!(seat.edge(code, Released, Mods::NONE),
                Some(BackendEvent::ButtonRelease {target:HitTarget::Surface(w), ..}) if w == win
            ));
            assert_eq!(
                scroll_mode(&seat.server.state, &seat.shared.lock_safe()),
                ScrollMode::Client
            );
            assert_eq!(seat.shared.lock_safe().button_routes.pressed_mask(), 0);
            assert!(seat.buttons().is_empty());
        }
        seat.move_to(10., 10.);
        seat.edge(272, Pressed, Mods::ALT | Mods::SHIFT);
        assert!(pointer.is_grabbed());
        seat.edge(272, Released, Mods::ALT);
        assert_eq!(seat.buttons(), [(272, 1), (272, 0)]);
    }

    #[test]
    fn long_screenshot_releases_bound_buttons_and_wheel_only_after_first_sample() {
        let mut seat = Seat::new();
        {
            let mut shared = seat.shared.lock_safe();
            shared.scroll_capture_active = true;
            shared.screenshot_grab_active = true;
            assert_eq!(
                scroll_mode(&seat.server.state, &shared),
                ScrollMode::Capture
            );
        }
        seat.edge(272, Pressed, Mods::ALT);
        seat.edge(272, Released, Mods::NONE);
        assert!(seat.buttons().is_empty());

        seat.shared.lock_safe().screenshot_grab_active = false;
        assert_eq!(
            scroll_mode(&seat.server.state, &seat.shared.lock_safe()),
            ScrollMode::Passthrough
        );
        seat.edge(272, Pressed, Mods::ALT);
        assert!(seat.shared.lock_safe().button_routes.shortcut.is_none());
        seat.edge(272, Released, Mods::NONE);
        assert_eq!(seat.buttons(), [(272, 1), (272, 0)]);

        seat.shared.lock_safe().scroll_capture_active = false;
        seat.edge(272, Pressed, Mods::ALT);
        seat.edge(272, Released, Mods::NONE);
        assert!(seat.buttons().is_empty());
    }

    #[test]
    fn stationary_shortcut_release_restores_hover_without_a_client_click() {
        let mut seat = Seat::new();
        let pointer = seat.server.state.seat.get_pointer().unwrap();
        let original = pointer.current_focus().unwrap();
        seat.edge(274, Pressed, Mods::ALT);
        assert!(pointer.current_focus().is_none());
        seat.edge(274, Released, Mods::NONE);
        assert_eq!(pointer.current_focus(), Some(original));
        assert!(seat.buttons().is_empty());

        // Pressing Alt after an ordinary client click does not turn the
        // release into a WM action or steal the matching physical up.
        seat.edge(272, Pressed, Mods::NONE);
        seat.edge(272, Released, Mods::ALT);
        assert!(seat.shared.lock_safe().button_routes.shortcut.is_none());
        assert_eq!(seat.buttons(), [(272, 1), (272, 0)]);
    }

    #[test]
    fn secondary_buttons_cannot_steal_a_wm_or_client_drag() {
        let mut seat = Seat::new();
        seat.edge(272, Pressed, Mods::ALT);
        assert!(seat.edge(273, Pressed, Mods::ALT).is_none());
        assert!(seat.edge(272, Released, Mods::NONE).is_some());
        assert!(seat.edge(273, Released, Mods::NONE).is_none());
        assert!(seat.buttons().is_empty());
        seat.edge(272, Pressed, Mods::NONE);
        assert!(seat.edge(273, Pressed, Mods::ALT).is_none());
        assert!(seat.edge(273, Released, Mods::NONE).is_none());
        assert!(seat.server.state.seat.get_pointer().unwrap().is_grabbed());
        seat.edge(272, Released, Mods::NONE);
        assert_eq!(seat.buttons(), [(272, 1), (273, 1), (273, 0), (272, 0)]);
    }

    #[test]
    fn shortcut_takeover_and_unplug_retire_holds_without_orphan_client_releases() {
        let mut seat = Seat::new();
        seat.edge(272, Pressed, Mods::ALT);
        {
            let mut shared = seat.shared.lock_safe();
            shared.button_routes.remove_device("event4");
            assert_eq!(
                shared.button_routes.shortcut_target(),
                Some(seat.app.window)
            );
            shared.button_routes.remove_device("event5");
            assert_eq!(shared.button_routes.pressed_mask(), 0);
            assert_eq!(shared.button_routes.shortcut_target(), None);
        }
        seat.edge(273, Pressed, Mods::ALT);
        seat.shared.lock_safe().system_ui_grab_active = true;
        reconcile_button_routes(&mut seat.server.state, &seat.shared);
        assert_eq!(
            seat.shared.lock_safe().button_routes.shortcut_target(),
            None
        );
        seat.shared.lock_safe().system_ui_grab_active = false;
        seat.edge(273, Released, Mods::NONE);
        assert!(seat.buttons().is_empty());
        seat.edge(272, Pressed, Mods::NONE);
        seat.edge(272, Released, Mods::NONE);
        assert_eq!(seat.buttons(), [(272, 1), (272, 0)]);
    }
}
