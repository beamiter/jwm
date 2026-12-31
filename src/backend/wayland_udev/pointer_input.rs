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
    let (mut location, wm_target, owned) = {
        let s = shared.lock_safe();
        let (x, y) = proposed(&s);
        let target = s.button_routes.shortcut_target();
        (
            Point::<f64, Logical>::from(project_pointer_to_outputs(s.enabled_outputs(), x, y)),
            target,
            !state.session_locked && (s.modal_pointer() || target.is_some()),
        )
    };
    let pointer = state.seat.get_pointer();
    if !owned {
        if let Some(pointer) = &pointer {
            location = state.constrain_pointer_location(state.pointer_location, location, pointer);
        }
        state.update_popup_grab_for_pointer(location, None);
    }
    state.pointer_location = location;
    let output = {
        let mut s = shared.lock_safe();
        s.pointer_x = location.x;
        s.pointer_y = location.y;
        output_at(s.enabled_outputs(), location.x, location.y)
    };
    let under = state.seat_hit(location);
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
        if !owned && let Some(relative) = relative {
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

#[derive(Clone, Copy)]
pub(super) enum ButtonSource<'a> {
    Local(&'a str),
    Desktop,
}

pub(super) fn button(
    state: &mut JwmWaylandState,
    shared: &Arc<Mutex<SharedState>>,
    toast_swallowed: &mut HashSet<u32>,
    source: ButtonSource<'_>,
    code: u32,
    edge: ButtonState,
    time: InputTime,
) -> Option<BackendEvent> {
    let pressed = edge == ButtonState::Pressed;
    if pressed || matches!(source, ButtonSource::Desktop) {
        state.cancel_popup_click();
    }
    let device = match source {
        ButtonSource::Local(name) => name,
        ButtonSource::Desktop => desktop_input::DEVICE,
    };
    let detail = pointer_button_detail(code);
    let (x, y, output, mods, modal, scroll_capture, on_toast_card) = {
        let s = shared.lock_safe();
        let (x, y) = (s.pointer_x, s.pointer_y);
        (
            x,
            y,
            output_at(s.enabled_outputs(), x, y),
            s.mods_state,
            s.modal_pointer() && !state.session_locked,
            s.scroll_capture_active,
            !state.session_locked && press_hits_toast(&s.toast_rects, x, y),
        )
    };
    let location = (x, y).into();
    let on_toast = swallow_toast_button(toast_swallowed, code, detail, pressed, on_toast_card);
    if !modal && !on_toast {
        state.update_popup_grab_for_pointer(location, Some(edge));
    }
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
            let event = ButtonEvent {
                serial: SCOUNTER.next_serial(),
                time,
                button: code,
                state: edge,
            };
            match source {
                ButtonSource::Local(name) => {
                    state.local_pointer_button(pointer, &event, Some(name))
                }
                ButtonSource::Desktop => pointer.button(state, &event),
            }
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
    let hidden = wm_button_hidden_by_popup(popup_hit, modal || on_toast || claimed);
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
        seat: u32,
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
                seat,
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
            self.edge_from(ButtonSource::Local("event5"), code, edge)
        }

        fn edge_from(
            &mut self,
            source: ButtonSource<'_>,
            code: u32,
            edge: ButtonState,
        ) -> Option<BackendEvent> {
            reconcile_button_routes(&mut self.server.state, &self.shared);
            button(
                &mut self.server.state,
                &self.shared,
                &mut self.toast,
                source,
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

        fn button_serial(
            &mut self,
            source: ButtonSource<'_>,
            code: u32,
            state: ButtonState,
        ) -> u32 {
            self.edge_from(source, code, state);
            self.server.roundtrip();
            self.app
                .client
                .events()
                .into_iter()
                .find(|e| {
                    e.sender == self.pointer
                        && e.opcode == 3
                        && e.args[2] == code
                        && e.args[3] == u32::from(state == Pressed)
                })
                .expect("button reached the app")
                .args[0]
        }

        // Send a real xdg_popup.grab and the first commit at which Smithay
        // processes it. A denied request must get popup_done on the wire.
        fn request_popup(&mut self, serial: u32, expected: bool) {
            let client = &mut self.app.client;
            let compositor = client.bind("wl_compositor", 6);
            let shell = client.bind("xdg_wm_base", 6);
            let positioner = client.new_id();
            client.request(shell, 1, &[positioner]);
            client.request(positioner, 1, &[40, 40]);
            client.request(positioner, 2, &[0, 0, 40, 40]);
            let surface = client.new_id();
            client.request(compositor, 0, &[surface]);
            let xdg = client.new_id();
            client.request(shell, 2, &[xdg, surface]);
            let popup = client.new_id();
            client.request(xdg, 2, &[popup, self.app.xdg, positioner]);
            client.request(popup, 1, &[self.seat, serial]);
            client.request(surface, 6, &[]);
            self.server.roundtrip();
            let events = client.events();
            assert!(!events.iter().any(|e| e.sender == 1 && e.opcode == 0));
            assert_eq!(
                events.iter().any(|e| e.sender == popup && e.opcode == 1),
                !expected
            );
            assert_eq!(
                self.server.state.popup_grab_toplevel,
                expected.then_some(self.app.window)
            );
            assert_eq!(
                self.server.state.seat.get_keyboard().unwrap().is_grabbed(),
                expected
            );
            client.request(popup, 0, &[]);
            client.request(xdg, 0, &[]);
            client.request(surface, 0, &[]);
            client.request(positioner, 0, &[]);
            self.server.roundtrip();
            assert!(
                !client
                    .events()
                    .iter()
                    .any(|e| e.sender == 1 && e.opcode == 0)
            );
        }

        fn lock_pointer(&mut self, lifetime: u32) -> u32 {
            let manager = self.app.client.bind("zwp_pointer_constraints_v1", 1);
            let locked = self.app.client.new_id();
            self.app.client.request(
                manager,
                1,
                &[locked, self.app.surface, self.pointer, 0, lifetime],
            );
            locked
        }

        fn lock_events(&mut self, locked: u32) -> Vec<u16> {
            self.server.roundtrip();
            self.app
                .client
                .events()
                .into_iter()
                .filter(|e| e.sender == locked)
                .map(|e| e.opcode)
                .collect()
        }
    }

    #[test]
    fn popup_click_on_release_is_one_use_and_does_not_recreate_a_pointer_grab() {
        for code in [272, 273] {
            let mut seat = Seat::new();
            seat.server.state.focus_policy_window(Some(seat.app.window));
            let device = ButtonSource::Local("event5");
            let down = seat.button_serial(device, code, Pressed);
            let up = seat.button_serial(device, code, Released);
            let pointer = seat.server.state.seat.get_pointer().unwrap();
            assert!(!pointer.has_grab(down.into()));
            seat.request_popup(down, true);
            assert!(!pointer.is_grabbed());
            seat.request_popup(down, false);
            seat.request_popup(up, false);
        }
    }

    #[test]
    fn popup_click_cannot_reuse_press_time_grabs_or_interrupted_input() {
        let local = ButtonSource::Local("event5");
        for code in [272, 273] {
            for case in [
                "held",
                "focus",
                "drag",
                "intervening",
                "desktop",
                "mixed",
                "chord",
                "epoch",
                "overlay",
                "hidden",
            ] {
                let mut seat = Seat::new();
                seat.server.state.focus_policy_window(Some(seat.app.window));
                let device = if case == "desktop" {
                    ButtonSource::Desktop
                } else {
                    local
                };
                let down = seat.button_serial(device, code, Pressed);
                match case {
                    "held" => seat.request_popup(down, true),
                    "chord" => {
                        let other = if code == 272 { 273 } else { 272 };
                        seat.button_serial(device, other, Pressed);
                        seat.button_serial(device, other, Released);
                    }
                    "drag" => {
                        seat.move_to(45., 35.);
                        seat.move_to(10., 10.);
                    }
                    _ => {}
                }
                let release = if case == "mixed" {
                    ButtonSource::Local("event6")
                } else {
                    device
                };
                seat.button_serial(release, code, Released);
                match case {
                    "focus" => {
                        seat.server.state.focus_policy_window(None);
                        seat.server.state.focus_policy_window(Some(seat.app.window));
                    }
                    "intervening" => {
                        seat.button_serial(local, 272, Pressed);
                        seat.button_serial(local, 272, Released);
                    }
                    "epoch" => seat.server.state.reset_vt_keyboard_delivery(false),
                    "hidden" => {
                        for mapped in [false, true] {
                            seat.server
                                .state
                                .set_manager_window_mapped(seat.app.window, mapped);
                        }
                    }
                    "overlay" => {
                        for active in [true, false] {
                            seat.shared.lock_safe().system_ui_grab_active = active;
                            reconcile_button_routes(&mut seat.server.state, &seat.shared);
                        }
                    }
                    _ => {}
                }
                seat.request_popup(down, false);
            }
        }
    }

    #[test]
    fn completed_middle_and_side_clicks_do_not_start_menus() {
        for code in [274, 275, 276] {
            let mut seat = Seat::new();
            seat.server.state.focus_policy_window(Some(seat.app.window));
            let device = ButtonSource::Local("event5");
            let down = seat.button_serial(device, code, Pressed);
            seat.button_serial(device, code, Released);
            seat.request_popup(down, false);
        }
    }

    #[test]
    fn modal_click_over_a_real_popup_reaches_policy_without_dismissing_the_menu() {
        use crate::backend::wayland_udev::image_copy_capture::popup_tests::Popup;
        let mut seat = Seat::new();
        let popup = Popup::new(
            &mut seat.server,
            &mut seat.app.client,
            seat.app.xdg,
            (5, 5, 60, 40),
            [0, 255, 0, 255],
        );
        seat.move_to(12., 12.);
        let pointer = seat.server.state.seat.get_pointer().unwrap();
        let surface = pointer.current_focus().unwrap();
        assert_eq!(surface.id().protocol_id(), popup.surface);
        // Without a WM grab even a configured client binding belongs to the popup.
        assert!(seat.edge(272, Pressed, Mods::ALT).is_none());
        assert!(seat.edge(272, Released, Mods::NONE).is_none());
        assert_eq!(seat.buttons(), [(272, 1), (272, 0)]);

        seat.server.state.popup_grab_toplevel = Some(seat.app.window);
        seat.shared.lock_safe().screenshot_grab_active = true;
        reconcile_button_routes(&mut seat.server.state, &seat.shared);
        assert!(pointer.current_focus().is_none());
        assert!(matches!(
            seat.edge(272, Pressed, Mods::NONE),
            Some(BackendEvent::ButtonPress { detail: 1, .. })
        ));
        assert!(matches!(
            seat.edge(272, Released, Mods::NONE),
            Some(BackendEvent::ButtonRelease { detail: 1, .. })
        ));
        seat.move_to(140., 110.);
        seat.edge(272, Pressed, Mods::NONE);
        seat.edge(272, Released, Mods::NONE);
        assert_eq!(seat.server.state.popup_grab_toplevel, Some(seat.app.window));
        seat.move_to(12., 12.);
        assert!(seat.buttons().is_empty());
        seat.shared.lock_safe().screenshot_grab_active = false;
        reconcile_button_routes(&mut seat.server.state, &seat.shared);
        assert_eq!(pointer.current_focus(), Some(surface));
        assert!(seat.buttons().is_empty());
    }

    #[test]
    fn persistent_pointer_lock_yields_to_an_overlay_then_resumes_on_stationary_return() {
        for lifetime in [1, 2] {
            let mut seat = Seat::new();
            seat.server.state.set_active_toplevel(Some(seat.app.window));
            let locked = seat.lock_pointer(lifetime);
            assert_eq!(seat.lock_events(locked), [0]);
            seat.move_to(50., 50.);
            assert_eq!(seat.server.state.pointer_location, (10., 10.).into());

            seat.shared.lock_safe().system_ui_grab_active = true;
            reconcile_button_routes(&mut seat.server.state, &seat.shared);
            assert_eq!(seat.lock_events(locked), [1]);
            seat.move_to(60., 60.);
            assert_eq!(seat.server.state.pointer_location, (60., 60.).into());
            seat.shared.lock_safe().system_ui_grab_active = false;
            reconcile_button_routes(&mut seat.server.state, &seat.shared);
            if lifetime == 2 {
                assert_eq!(seat.lock_events(locked), [0]);
                seat.move_to(80., 80.);
                assert_eq!(seat.server.state.pointer_location, (60., 60.).into());
            } else {
                assert!(seat.lock_events(locked).is_empty());
                seat.move_to(80., 80.);
                assert_eq!(seat.server.state.pointer_location, (80., 80.).into());
            }
        }
    }

    #[test]
    fn keyboard_focus_change_releases_the_pointer_without_requiring_a_leave() {
        for lifetime in [1, 2] {
            let mut seat = Seat::new();
            let pointer = seat.server.state.seat.get_pointer().unwrap();
            let enter = pointer.last_enter().unwrap();
            seat.server.state.set_active_toplevel(None);
            let locked = seat.lock_pointer(lifetime);
            assert!(seat.lock_events(locked).is_empty());
            seat.server.state.set_active_toplevel(Some(seat.app.window));
            assert_eq!(seat.lock_events(locked), [0]);
            seat.server.state.set_active_toplevel(None);
            assert_eq!(seat.lock_events(locked), [1]);
            if lifetime == 2 {
                // A late hint from the inactive surface cannot warp the mouse.
                seat.app.client.request(locked, 1, &[45 << 8, 33 << 8]);
                seat.app.client.request(seat.app.surface, 6, &[]);
                seat.server.roundtrip();
                assert!(seat.server.state.pending_pointer_warp.is_none());
                assert_eq!(seat.server.state.pointer_location, (10., 10.).into());
            }
            seat.move_to(40., 40.);
            assert_eq!(seat.server.state.pointer_location, (40., 40.).into());
            seat.server.state.set_active_toplevel(Some(seat.app.window));
            assert_eq!(pointer.last_enter(), Some(enter));
            if lifetime == 2 {
                assert_eq!(seat.lock_events(locked), [0]);
            } else {
                assert!(seat.lock_events(locked).is_empty());
            }
        }
    }

    #[test]
    fn vt_pause_preserves_the_enter_serial_and_hidden_cursor_of_a_stationary_client() {
        use smithay::input::pointer::CursorImageStatus;
        let mut seat = Seat::new();
        let pointer = seat.server.state.seat.get_pointer().unwrap();
        let serial = pointer.last_enter().unwrap();
        seat.app
            .client
            .request(seat.pointer, 0, &[serial.into(), 0, 0, 0]);
        seat.server.roundtrip();
        assert!(matches!(
            seat.server.state.pointer_image,
            CursorImageStatus::Hidden
        ));
        vt::pause_input(&mut seat.server.state, &seat.shared);
        assert!(pointer.current_focus().is_some());
        seat.shared.lock_safe().session_active = true;
        reconcile_button_routes(&mut seat.server.state, &seat.shared);
        assert_eq!(pointer.last_enter(), Some(serial));
        assert!(matches!(
            seat.server.state.pointer_image,
            CursorImageStatus::Hidden
        ));
    }

    #[test]
    fn confinement_tests_the_surface_and_optional_region_without_reentering_its_lock() {
        for bounded in [true, false] {
            let mut seat = Seat::new();
            seat.server.state.set_active_toplevel(Some(seat.app.window));
            let manager = seat.app.client.bind("zwp_pointer_constraints_v1", 1);
            let region = if bounded {
                let compositor = seat.app.client.bind("wl_compositor", 6);
                let id = seat.app.client.new_id();
                seat.app.client.request(compositor, 1, &[id]);
                seat.app.client.request(id, 1, &[20, 20, 50, 50]);
                id
            } else {
                0
            };
            let confined = seat.app.client.new_id();
            seat.app.client.request(
                manager,
                2,
                &[confined, seat.app.surface, seat.pointer, region, 2],
            );
            let activated = |seat: &mut Seat| {
                seat.server.roundtrip();
                seat.app
                    .client
                    .events()
                    .iter()
                    .any(|e| e.sender == confined && e.opcode == 0)
            };
            assert_eq!(activated(&mut seat), !bounded);
            seat.move_to(30., 30.);
            assert_eq!(activated(&mut seat), bounded);
            seat.move_to(69.9, 69.9);
            assert_eq!(seat.server.state.pointer_location, (69.9, 69.9).into());
            seat.move_to(70., 70.);
            let allowed = if bounded { 69.9 } else { 70. };
            assert_eq!(
                seat.server.state.pointer_location,
                (allowed, allowed).into()
            );
            seat.move_to(930., 700.);
            assert_eq!(
                seat.server.state.pointer_location,
                (allowed, allowed).into()
            );
        }
    }

    #[test]
    fn a_panel_balances_an_existing_click_before_leave_and_returns_hover_only() {
        let mut seat = Seat::new();
        let pointer = seat.server.state.seat.get_pointer().unwrap();
        let original = pointer.current_focus().unwrap();
        seat.edge(272, Pressed, Mods::NONE);
        assert_eq!(seat.buttons(), [(272, 1)]);
        seat.shared.lock_safe().system_ui_grab_active = true;
        reconcile_button_routes(&mut seat.server.state, &seat.shared);
        assert_eq!(seat.buttons(), [(272, 0)]);
        assert!(!pointer.is_grabbed() && pointer.current_focus().is_none());
        seat.shared.lock_safe().system_ui_grab_active = false;
        reconcile_button_routes(&mut seat.server.state, &seat.shared);
        assert_eq!(pointer.current_focus(), Some(original));
        seat.edge(272, Released, Mods::NONE);
        assert!(seat.buttons().is_empty());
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
    fn overview_pointer_crosses_mixed_scale_outputs_without_client_button_leaks() {
        use super::super::udev_backend_selection_tests::test_output;
        let mut seat = Seat::new();
        let mut left = test_output(OutputId(1), "DP-1");
        left.scale = 1.25;
        let mut right = test_output(OutputId(2), "DP-2");
        right.x = left.width;
        right.scale = 1.5;
        seat.shared.lock_safe().outputs = vec![left, right];
        let input = UdevInputOps {
            shared: seat.shared.clone(),
        };
        assert!(input.grab_pointer(1, None).unwrap());
        seat.shared.lock_safe().overview_active = true;
        seat.move_to(1919.75, 800.25);
        assert!(matches!(seat.edge(272, Pressed, Mods::NONE),
            Some(BackendEvent::ButtonPress { root_x, root_y, detail: 1, .. })
                if (root_x, root_y) == (1919.75, 800.25)));
        for (x, id) in [(1920., 2), (2090.125, 2), (1919.875, 1)] {
            assert!(matches!(seat.move_to(x, 800.25),
                BackendEvent::MotionNotify {
                    root_x, root_y, target: HitTarget::Background { output: Some(output) }, ..
                } if (root_x, root_y) == (x, 800.25) && output == OutputId(id)));
        }
        assert!(matches!(seat.edge(272, Released, Mods::NONE),
            Some(BackendEvent::ButtonRelease { root_x, root_y, detail: 1, .. })
                if (root_x, root_y) == (1919.875, 800.25)));
        assert!(seat.buttons().is_empty());
        input.ungrab_pointer().unwrap();
        seat.shared.lock_safe().overview_active = false;
        seat.move_to(10., 10.);
        seat.edge(272, Pressed, Mods::NONE);
        seat.edge(272, Released, Mods::NONE);
        assert_eq!(seat.buttons(), [(272, 1), (272, 0)]);
    }

    #[test]
    fn a_chord_leaves_scroll_alone_and_the_prism_owns_clicks_and_both_axes() {
        let mut seat = Seat::new();
        let input = UdevInputOps {
            shared: seat.shared.clone(),
        };
        let mode = |seat: &Seat| scroll_mode(&seat.server.state, &seat.shared.lock_safe());
        seat.shared.lock_safe().set_keyboard_grab(true);
        assert_eq!(mode(&seat), ScrollMode::Client);
        assert!(input.grab_pointer(1, None).unwrap());
        seat.shared.lock_safe().overview_active = true;
        assert_eq!(mode(&seat), ScrollMode::SystemUi);
        seat.edge(272, Pressed, Mods::NONE);
        input.ungrab_pointer().unwrap();
        seat.shared.lock_safe().overview_active = false;
        seat.edge(272, Released, Mods::NONE);
        assert!(seat.buttons().is_empty());
        assert_eq!(mode(&seat), ScrollMode::Client);
        seat.edge(272, Pressed, Mods::NONE);
        seat.edge(272, Released, Mods::NONE);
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
