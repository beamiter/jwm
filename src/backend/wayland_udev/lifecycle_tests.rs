use super::{JwmClientState, JwmWaylandState};
use crate::backend::api::{
    BackendEvent, EwmhSourceIndication, Geometry, MaximizeAxes, NetWmAction, NetWmState,
    PropertyKind, WindowType,
};
use crate::backend::common_define::WindowId;
use smithay::reexports::calloop::{EventLoop, channel};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::Display;
use smithay::reexports::x11rb::connection::Connection;
use smithay::reexports::x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureWindowAux, ConnectionExt,
    CreateWindowAux, EventMask, WindowClass,
};
use smithay::reexports::x11rb::rust_connection::RustConnection;
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationToken, XdgActivationTokenData,
};
use smithay::xwayland::{X11Wm, XWayland};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn intern(conn: &RustConnection, name: &[u8]) -> Atom {
    conn.intern_atom(false, name)
        .expect("intern atom request")
        .reply()
        .expect("intern atom reply")
        .atom
}

fn pump_xwm(
    event_loop: &mut EventLoop<'static, JwmWaylandState>,
    state: &mut JwmWaylandState,
    until: impl Fn(&JwmWaylandState) -> bool,
) {
    let deadline = Instant::now() + std::time::Duration::from_secs(3);
    while !until(state) && Instant::now() < deadline {
        event_loop
            .dispatch(std::time::Duration::from_millis(10), state)
            .expect("dispatch XWM events");
    }
    assert!(until(state), "timed out waiting for XWM state");
}

fn headless_state() -> (JwmWaylandState, Arc<Mutex<VecDeque<BackendEvent>>>) {
    let event_loop: EventLoop<'static, JwmWaylandState> =
        EventLoop::try_new().expect("create test event loop");
    let display = Display::<JwmWaylandState>::new().expect("create test display");
    let pending_events = Arc::new(Mutex::new(VecDeque::new()));
    let (flush_tx, _flush_rx) = channel::channel();
    let (state, socket_name) = JwmWaylandState::init(
        &display.handle(),
        event_loop.handle(),
        pending_events.clone(),
        flush_tx,
        Arc::new(AtomicBool::new(false)),
        "test-seat".to_owned(),
        false,
        false,
    )
    .expect("initialize headless Wayland state");
    assert!(socket_name.is_none());
    (state, pending_events)
}

fn wire_message(sender: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
    let size = 8 + payload.len();
    assert_eq!(size % 4, 0);
    let mut message = Vec::with_capacity(size);
    message.extend_from_slice(&sender.to_ne_bytes());
    message.extend_from_slice(&(((size as u32) << 16) | u32::from(opcode)).to_ne_bytes());
    message.extend_from_slice(payload);
    message
}

fn wire_u32(value: u32) -> [u8; 4] {
    value.to_ne_bytes()
}

fn wire_string(value: &str) -> Vec<u8> {
    let len = value.len() + 1;
    let mut encoded = Vec::with_capacity(4 + (len + 3) / 4 * 4);
    encoded.extend_from_slice(&(len as u32).to_ne_bytes());
    encoded.extend_from_slice(value.as_bytes());
    encoded.push(0);
    encoded.resize((encoded.len() + 3) & !3, 0);
    encoded
}

fn wire_bind(registry_name: u32, object_id: u32, interface: &str, version: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&registry_name.to_ne_bytes());
    payload.extend_from_slice(&wire_string(interface));
    payload.extend_from_slice(&version.to_ne_bytes());
    payload.extend_from_slice(&object_id.to_ne_bytes());
    wire_message(2, 0, &payload)
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().expect("wire u32"))
}

fn discover_globals(peer: &mut UnixStream) -> Vec<(u32, String, u32)> {
    let mut bytes = Vec::new();
    peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .expect("set wire read timeout");
    loop {
        let mut chunk = [0u8; 8192];
        let read = peer.read(&mut chunk).expect("read registry events");
        assert!(read > 0, "Wayland server closed during registry discovery");
        bytes.extend_from_slice(&chunk[..read]);

        let mut offset = 0;
        let mut done = false;
        while bytes.len().saturating_sub(offset) >= 8 {
            let sender = read_u32(&bytes, offset);
            let header = read_u32(&bytes, offset + 4);
            let size = (header >> 16) as usize;
            let opcode = header as u16;
            if size < 8 || bytes.len() - offset < size {
                break;
            }
            if sender == 3 && opcode == 0 {
                done = true;
            }
            offset += size;
        }
        if done {
            break;
        }
    }

    let mut globals = Vec::new();
    let mut offset = 0;
    while bytes.len().saturating_sub(offset) >= 8 {
        let sender = read_u32(&bytes, offset);
        let header = read_u32(&bytes, offset + 4);
        let size = (header >> 16) as usize;
        let opcode = header as u16;
        assert!(size >= 8 && offset + size <= bytes.len());
        if sender == 2 && opcode == 0 {
            let payload = offset + 8;
            let name = read_u32(&bytes, payload);
            let string_len = read_u32(&bytes, payload + 4) as usize;
            assert!(string_len > 0);
            let string_start = payload + 8;
            let interface = std::str::from_utf8(
                &bytes[string_start..string_start + string_len.saturating_sub(1)],
            )
            .expect("registry interface is UTF-8")
            .to_owned();
            let padded_len = (string_len + 3) & !3;
            let version = read_u32(&bytes, string_start + padded_len);
            globals.push((name, interface, version));
        }
        offset += size;
    }
    globals
}

/// Wire events up to and including `wl_callback.done` of `callback_id`, as
/// (sender, opcode, payload). The caller has already sent
/// `wl_display.sync(callback_id)`, dispatched it and flushed the clients, so
/// the marker is on the socket and a read never waits on the server.
fn read_frames_until_callback(peer: &mut UnixStream, callback_id: u32) -> Vec<(u32, u16, Vec<u8>)> {
    peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .expect("set wire read timeout");
    let mut bytes = Vec::new();
    let mut frames = Vec::new();
    let mut offset = 0;
    loop {
        let mut chunk = [0u8; 8192];
        let read = peer.read(&mut chunk).expect("read Wayland events");
        assert!(read > 0, "Wayland server closed before the sync callback");
        bytes.extend_from_slice(&chunk[..read]);

        while bytes.len().saturating_sub(offset) >= 8 {
            let sender = read_u32(&bytes, offset);
            let header = read_u32(&bytes, offset + 4);
            let size = (header >> 16) as usize;
            let opcode = header as u16;
            assert!(size >= 8, "malformed Wayland event header");
            if bytes.len() - offset < size {
                break;
            }
            frames.push((sender, opcode, bytes[offset + 8..offset + size].to_vec()));
            offset += size;
            if sender == callback_id && opcode == 0 {
                return frames;
            }
        }
    }
}

/// Decoded `xdg_toplevel.configure` events (opcode 0) sent to `toplevel_id`:
/// width, height and the states array.
fn toplevel_configures(
    frames: &[(u32, u16, Vec<u8>)],
    toplevel_id: u32,
) -> Vec<(i32, i32, Vec<u32>)> {
    frames
        .iter()
        .filter(|(sender, opcode, _)| *sender == toplevel_id && *opcode == 0)
        .map(|(_, _, payload)| {
            let width = read_u32(payload, 0) as i32;
            let height = read_u32(payload, 4) as i32;
            let states_len = read_u32(payload, 8) as usize;
            let states = payload[12..12 + states_len]
                .chunks_exact(4)
                .map(|state| u32::from_ne_bytes(state.try_into().expect("wire state u32")))
                .collect();
            (width, height, states)
        })
        .collect()
}

/// `xdg_toplevel.state.maximized` on the wire.
const XDG_STATE_MAXIMIZED: u32 = 1;
/// `xdg_toplevel.state.tiled_*` edge hints on the wire.
const XDG_STATE_TILED_LEFT: u32 = 5;
const XDG_STATE_TILED_RIGHT: u32 = 6;
const XDG_STATE_TILED_TOP: u32 = 7;
const XDG_STATE_TILED_BOTTOM: u32 = 8;
/// Object id the xdg wire fixture gives its `xdg_toplevel`.
const WIRE_TOPLEVEL: u32 = 8;

/// A raw Wayland client with one xdg_toplevel (object 8) that has not yet
/// received its initial configure. Fields drop in the order the inline
/// fixture of `xdg_toplevel_wire_requests_reach_shared_window_policy` drops
/// its locals: the client first, the event loop last.
struct XdgWireFixture {
    peer: UnixStream,
    state: JwmWaylandState,
    pending_events: Arc<Mutex<VecDeque<BackendEvent>>>,
    display: Display<JwmWaylandState>,
    // Keeps the per-toplevel initial-configure timer armed but never
    // dispatched, so no fallback configure lands in a count.
    _event_loop: EventLoop<'static, JwmWaylandState>,
    window: WindowId,
    next_callback: u32,
}

impl XdgWireFixture {
    fn new(seat_name: &str) -> Self {
        Self::with_xdg_version(seat_name, 6)
    }

    fn with_xdg_version(seat_name: &str, version: u32) -> Self {
        let event_loop: EventLoop<'static, JwmWaylandState> =
            EventLoop::try_new().expect("create test event loop");
        let mut display = Display::<JwmWaylandState>::new().expect("create test display");
        let mut display_handle = display.handle();
        let pending_events = Arc::new(Mutex::new(VecDeque::new()));
        let (flush_tx, _flush_rx) = channel::channel();
        let (mut state, socket_name) = JwmWaylandState::init(
            &display_handle,
            event_loop.handle(),
            pending_events.clone(),
            flush_tx,
            Arc::new(AtomicBool::new(false)),
            seat_name.to_owned(),
            false,
            false,
        )
        .expect("initialize wire-test Wayland state");
        assert!(socket_name.is_none());

        let (server, mut peer) = UnixStream::pair().expect("create Wayland socket pair");
        display_handle
            .insert_client(server, Arc::new(JwmClientState::default()))
            .expect("insert raw Wayland client");

        // wl_display.get_registry(new_id=2), then sync(new_id=3) as the
        // discovery end marker.
        let mut discovery = wire_message(1, 1, &wire_u32(2));
        discovery.extend_from_slice(&wire_message(1, 0, &wire_u32(3)));
        peer.write_all(&discovery).expect("send registry request");
        display
            .dispatch_clients(&mut state)
            .expect("dispatch registry request");
        display.flush_clients().expect("flush registry events");
        let globals = discover_globals(&mut peer);
        let global = |wanted: &str| {
            globals
                .iter()
                .find_map(|(name, interface, version)| {
                    (interface == wanted).then_some((*name, *version))
                })
                .unwrap_or_else(|| panic!("{wanted} global"))
        };
        let (compositor_name, compositor_version) = global("wl_compositor");
        let (xdg_name, xdg_version) = global("xdg_wm_base");

        let mut requests = wire_bind(
            compositor_name,
            4,
            "wl_compositor",
            compositor_version.min(6),
        );
        requests.extend_from_slice(&wire_bind(
            xdg_name,
            5,
            "xdg_wm_base",
            xdg_version.min(version),
        ));
        // wl_compositor.create_surface(6)
        requests.extend_from_slice(&wire_message(4, 0, &wire_u32(6)));
        // xdg_wm_base.get_xdg_surface(new_id=7, wl_surface=6)
        let mut get_xdg_surface = Vec::new();
        get_xdg_surface.extend_from_slice(&wire_u32(7));
        get_xdg_surface.extend_from_slice(&wire_u32(6));
        requests.extend_from_slice(&wire_message(5, 2, &get_xdg_surface));
        // xdg_surface.get_toplevel(new_id=8)
        requests.extend_from_slice(&wire_message(7, 1, &wire_u32(WIRE_TOPLEVEL)));
        peer.write_all(&requests)
            .expect("send xdg toplevel requests");
        display
            .dispatch_clients(&mut state)
            .expect("dispatch xdg toplevel requests");

        let window = pending_events
            .lock()
            .expect("pending event lock")
            .drain(..)
            .find_map(|event| match event {
                BackendEvent::WindowCreated(window) => Some(window),
                _ => None,
            })
            .expect("xdg_toplevel creation reaches the backend");

        Self {
            peer,
            state,
            pending_events,
            display,
            _event_loop: event_loop,
            window,
            next_callback: 9,
        }
    }

    /// Send raw xdg_toplevel requests and dispatch them.
    fn send_toplevel_requests(&mut self, opcodes: &[u16]) {
        let mut requests = Vec::new();
        for opcode in opcodes {
            requests.extend_from_slice(&wire_message(WIRE_TOPLEVEL, *opcode, &[]));
        }
        self.peer
            .write_all(&requests)
            .expect("send xdg toplevel requests");
        self.display
            .dispatch_clients(&mut self.state)
            .expect("dispatch xdg toplevel requests");
    }

    /// Every `xdg_toplevel.configure` the client received since the last
    /// call, delimited by a fresh `wl_display.sync` round trip.
    fn configures_since_last_sync(&mut self) -> Vec<(i32, i32, Vec<u32>)> {
        toplevel_configures(&self.frames_since_last_sync(), WIRE_TOPLEVEL)
    }

    fn frames_since_last_sync(&mut self) -> Vec<(u32, u16, Vec<u8>)> {
        let callback = self.next_callback;
        self.next_callback += 1;
        self.peer
            .write_all(&wire_message(1, 0, &wire_u32(callback)))
            .expect("send wl_display.sync");
        self.display
            .dispatch_clients(&mut self.state)
            .expect("dispatch wl_display.sync");
        self.display.flush_clients().expect("flush Wayland events");
        read_frames_until_callback(&mut self.peer, callback)
    }

    fn stage_size(&self, width: i32, height: i32) {
        self.state
            .toplevels
            .get(&self.window)
            .expect("wire toplevel stays live")
            .with_pending_state(|pending| pending.size = Some((width, height).into()));
    }
}

#[cfg(feature = "backend-wayland-udev")]
#[test]
fn native_popup_rule_identity_comes_from_the_surface_peer() {
    let f = XdgWireFixture::new("popup-class");
    let surface = f.state.surface_for_window(f.window).unwrap();
    let executable = std::env::current_exe().unwrap();
    assert_eq!(
        f.state.input_method_class(&surface).as_deref(),
        executable.file_name().unwrap().to_str()
    );
}

#[test]
fn xdg_close_requests_one_graceful_event_and_only_disconnects_on_force() {
    use crate::backend::api::CloseResult;
    let mut fixture = XdgWireFixture::new("xdg-close");
    let win = fixture.window;
    assert_eq!(
        fixture.state.close_policy_window(win, false).unwrap(),
        CloseResult::Graceful
    );
    let frames = fixture.frames_since_last_sync();
    assert_eq!(
        frames
            .iter()
            .filter(|(id, op, data)| (*id, *op) == (WIRE_TOPLEVEL, 1) && data.is_empty())
            .count(),
        1
    );
    assert!(fixture.state.toplevels[&win].alive());
    assert_eq!(
        fixture.state.close_policy_window(win, true).unwrap(),
        CloseResult::Forced
    );
    fixture
        .display
        .dispatch_clients(&mut fixture.state)
        .unwrap();
    assert!(fixture.state.close_policy_window(win, false).is_err());
}

#[test]
fn xdg_window_capabilities_follow_policy_and_coalesce_with_size() {
    use crate::backend::api::AllowedAction;

    fn assert_capabilities(fixture: &mut XdgWireFixture, expected: &[u32]) {
        let frames = fixture.frames_since_last_sync();
        let mut messages = frames
            .iter()
            .filter(|(id, op, _)| (*id, *op) == (WIRE_TOPLEVEL, 3));
        let (_, _, payload) = messages.next().expect("xdg_toplevel.wm_capabilities");
        assert!(messages.next().is_none());
        let len = read_u32(payload, 0) as usize;
        let mut actual: Vec<_> = payload[4..4 + len]
            .chunks_exact(4)
            .map(|word| read_u32(word, 0))
            .collect();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        assert_eq!(toplevel_configures(&frames, WIRE_TOPLEVEL).len(), 1);
    }

    let mut f = XdgWireFixture::new("xdg-capabilities");
    let window = f.window;
    let fixed = [AllowedAction::Minimize, AllowedAction::Fullscreen];
    let resizable = [
        AllowedAction::Minimize,
        AllowedAction::Fullscreen,
        AllowedAction::MaximizeHorz,
        AllowedAction::MaximizeVert,
    ];
    f.state.set_client_allowed_actions(window, &fixed).unwrap();
    assert!(f.configures_since_last_sync().is_empty());
    f.stage_size(430, 260);
    assert!(f.state.send_toplevel_configure(window, false));
    // Maximize=2, fullscreen=3 and minimize=4. WindowMenu is unsupported.
    assert_capabilities(&mut f, &[3, 4]);
    f.state
        .set_client_allowed_actions(window, &resizable)
        .unwrap();
    assert_capabilities(&mut f, &[2, 3, 4]);
    f.state
        .set_client_allowed_actions(window, &resizable)
        .unwrap();
    assert!(f.configures_since_last_sync().is_empty());
    f.send_toplevel_requests(&[9]); // set_maximized
    f.state.set_client_allowed_actions(window, &fixed).unwrap();
    assert!(f.configures_since_last_sync().is_empty());
    assert!(f.state.flush_owed_xdg_state_replies());
    assert_capabilities(&mut f, &[3, 4]);
}

#[test]
fn xdg_ping_matches_the_original_window_and_only_the_correct_serial() {
    let mut fixture = XdgWireFixture::new("xdg-ping");
    let win = fixture.window;
    assert!(fixture.state.ping_client(win, 100).unwrap());
    assert!(!fixture.state.ping_client(win, 101).unwrap());
    let callback = fixture.next_callback;
    fixture
        .peer
        .write_all(&wire_message(1, 0, &wire_u32(callback)))
        .unwrap();
    fixture
        .display
        .dispatch_clients(&mut fixture.state)
        .unwrap();
    fixture.display.flush_clients().unwrap();
    let serials = read_frames_until_callback(&mut fixture.peer, callback)
        .into_iter()
        .filter(|(sender, opcode, _)| (*sender, *opcode) == (5, 0))
        .map(|(_, _, payload)| read_u32(&payload, 0))
        .collect::<Vec<_>>();
    let [serial] = serials.as_slice() else {
        panic!("expected one xdg_wm_base.ping: {serials:?}")
    };
    for (reply, expected) in [(serial.wrapping_add(1), 0), (*serial, 1)] {
        fixture
            .peer
            .write_all(&wire_message(5, 3, &wire_u32(reply)))
            .unwrap();
        fixture
            .display
            .dispatch_clients(&mut fixture.state)
            .unwrap();
        assert_eq!(
            fixture
                .pending_events
                .lock()
                .unwrap()
                .iter()
                .filter(
                    |event| matches!(event, BackendEvent::PingResponse { window } if *window == win)
                )
                .count(),
            expected
        );
    }
    assert!(fixture.state.pending_xdg_pings.is_empty());
    assert!(fixture.state.ping_client(win, 102).unwrap());
}

#[test]
fn policy_stacking_is_relative_mapped_and_does_not_resize_clients() {
    use crate::backend::api::{StackMode, WindowChanges};
    let mut fixture = XdgWireFixture::new("stack");
    let win = fixture.window;
    let below = WindowId::from_raw(900);
    let neighbor = WindowId::from_raw(901);
    let distant = WindowId::from_raw(902);
    let retired = WindowId::from_raw(903);
    let state = &mut fixture.state;
    state.window_stack = vec![below, neighbor, win, distant];
    for id in [below, neighbor, win, distant] {
        state.mapped_windows.insert(id);
        state.window_geometry.insert(
            id,
            Geometry {
                x: if id == distant { 400 } else { 4 },
                y: 4,
                w: 100,
                h: 70,
                border: 2,
            },
        );
    }
    let apply = |state: &mut JwmWaylandState, sibling, mode| {
        state
            .apply_policy_changes(
                win,
                WindowChanges {
                    stack_mode: Some(mode),
                    sibling,
                    ..Default::default()
                },
                true,
            )
            .unwrap();
    };
    apply(state, Some(below), StackMode::Above);
    assert_eq!(state.window_stack, [below, win, neighbor, distant]);
    apply(state, Some(retired), StackMode::Below);
    apply(state, Some(distant), StackMode::TopIf);
    assert_eq!(state.window_stack, [below, win, neighbor, distant]);
    state.mapped_windows.remove(&neighbor);
    apply(state, None, StackMode::TopIf);
    assert_eq!(state.window_stack, [below, win, neighbor, distant]);
    state.mapped_windows.insert(neighbor);
    apply(state, None, StackMode::TopIf);
    assert_eq!(state.window_stack, [below, neighbor, distant, win]);
    apply(state, Some(neighbor), StackMode::BottomIf);
    assert_eq!(state.window_stack, [win, below, neighbor, distant]);
    apply(state, None, StackMode::Opposite);
    assert_eq!(state.window_stack, [below, neighbor, distant, win]);
    apply(state, Some(neighbor), StackMode::Below);
    assert_eq!(state.window_stack, [below, win, neighbor, distant]);
    state
        .restack_policy_windows(&[neighbor, retired, win, neighbor])
        .unwrap();
    assert_eq!(state.window_stack, [below, distant, win, neighbor]);
    assert!(fixture.configures_since_last_sync().is_empty());
}

#[test]
fn xdg_size_constraints_change_only_on_commit_and_can_be_cleared() {
    let mut fixture = XdgWireFixture::new("size-hints");
    let win = fixture.window;
    let limits = |width: u32, height: u32| {
        let size = [wire_u32(width), wire_u32(height)].concat();
        // xdg_toplevel.set_max_size, set_min_size
        [
            wire_message(WIRE_TOPLEVEL, 7, &size),
            wire_message(WIRE_TOPLEVEL, 8, &size),
        ]
        .concat()
    };
    let commit = wire_message(6, 6, &[]);
    let mut dispatch = |bytes: &[u8], expected_notifications: usize| {
        fixture.peer.write_all(bytes).unwrap();
        fixture
            .display
            .dispatch_clients(&mut fixture.state)
            .unwrap();
        let changed = fixture.pending_events.lock().unwrap().drain(..).filter(|event|
            matches!(event, BackendEvent::PropertyChanged { window, kind: PropertyKind::SizeHints } if *window == win)
        ).count();
        assert_eq!(changed, expected_notifications);
        fixture.state.client_normal_hints(win)
    };
    assert!(dispatch(&limits(430, 260), 0).is_none());
    let fixed = dispatch(&commit, 1).unwrap();
    assert_eq!(
        (fixed.min_w, fixed.min_h, fixed.max_w, fixed.max_h),
        (430, 260, 430, 260)
    );
    assert_eq!(dispatch(&commit, 0).unwrap().min_w, 430);
    assert_eq!(dispatch(&limits(0, 0), 0).unwrap().max_h, 260);
    assert!(dispatch(&commit, 1).is_none());
    assert!(dispatch(&commit, 0).is_none());
}

#[test]
fn xdg_toplevel_wire_requests_reach_shared_window_policy() {
    let event_loop: EventLoop<'static, JwmWaylandState> =
        EventLoop::try_new().expect("create test event loop");
    let mut display = Display::<JwmWaylandState>::new().expect("create test display");
    let mut display_handle = display.handle();
    let pending_events = Arc::new(Mutex::new(VecDeque::new()));
    let (flush_tx, _flush_rx) = channel::channel();
    let (mut state, socket_name) = JwmWaylandState::init(
        &display_handle,
        event_loop.handle(),
        pending_events.clone(),
        flush_tx,
        Arc::new(AtomicBool::new(false)),
        "wire-test-seat".to_owned(),
        false,
        false,
    )
    .expect("initialize wire-test Wayland state");
    assert!(socket_name.is_none());

    let (server, mut peer) = UnixStream::pair().expect("create Wayland socket pair");
    display_handle
        .insert_client(server, Arc::new(JwmClientState::default()))
        .expect("insert raw Wayland client");

    // wl_display.get_registry(new_id=2), followed by sync(new_id=3) so the
    // callback.done event provides a deterministic end marker for discovery.
    let mut discovery = wire_message(1, 1, &wire_u32(2));
    discovery.extend_from_slice(&wire_message(1, 0, &wire_u32(3)));
    peer.write_all(&discovery).expect("send registry request");
    display
        .dispatch_clients(&mut state)
        .expect("dispatch registry request");
    display.flush_clients().expect("flush registry events");
    let globals = discover_globals(&mut peer);

    let (compositor_name, compositor_version) = globals
        .iter()
        .find_map(|(name, interface, version)| {
            (interface == "wl_compositor").then_some((*name, *version))
        })
        .expect("wl_compositor global");
    let (xdg_name, xdg_version) = globals
        .iter()
        .find_map(|(name, interface, version)| {
            (interface == "xdg_wm_base").then_some((*name, *version))
        })
        .expect("xdg_wm_base global");

    let mut requests = wire_bind(
        compositor_name,
        4,
        "wl_compositor",
        compositor_version.min(6),
    );
    requests.extend_from_slice(&wire_bind(xdg_name, 5, "xdg_wm_base", xdg_version.min(6)));
    // wl_compositor.create_surface(6)
    requests.extend_from_slice(&wire_message(4, 0, &wire_u32(6)));
    // xdg_wm_base.get_xdg_surface(new_id=7, wl_surface=6)
    let mut get_xdg_surface = Vec::new();
    get_xdg_surface.extend_from_slice(&wire_u32(7));
    get_xdg_surface.extend_from_slice(&wire_u32(6));
    requests.extend_from_slice(&wire_message(5, 2, &get_xdg_surface));
    // xdg_surface.get_toplevel(new_id=8)
    requests.extend_from_slice(&wire_message(7, 1, &wire_u32(8)));
    // xdg_toplevel.set_fullscreen(output=null), unset_fullscreen, set_minimized.
    requests.extend_from_slice(&wire_message(8, 11, &wire_u32(0)));
    requests.extend_from_slice(&wire_message(8, 12, &[]));
    requests.extend_from_slice(&wire_message(8, 13, &[]));

    peer.write_all(&requests)
        .expect("send xdg toplevel requests");
    display
        .dispatch_clients(&mut state)
        .expect("dispatch xdg toplevel requests");

    let events = pending_events.lock().expect("pending event lock");
    let window = events
        .iter()
        .find_map(|event| match event {
            BackendEvent::WindowCreated(window) => Some(*window),
            _ => None,
        })
        .expect("xdg_toplevel creation reaches the backend");
    let requests = events
        .iter()
        .filter_map(|event| match event {
            BackendEvent::WindowStateRequest {
                window: event_window,
                action,
                state,
            } if *event_window == window => Some((*action, *state)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        requests,
        [
            (NetWmAction::Add, NetWmState::Fullscreen),
            (NetWmAction::Remove, NetWmState::Fullscreen),
            (NetWmAction::Add, NetWmState::Hidden),
        ]
    );
    assert_eq!(
        state.window_is_fullscreen.get(&window),
        Some(&false),
        "protocol callbacks must leave confirmation to shared policy"
    );
    drop(events);

    let surface = state
        .toplevels
        .get(&window)
        .expect("wire-created toplevel remains live")
        .wl_surface()
        .clone();
    let previously_active = WindowId::from_raw(900);
    state.active_toplevel = Some(previously_active);
    XdgActivationHandler::request_activation(
        &mut state,
        XdgActivationToken::from("fresh-token".to_owned()),
        XdgActivationTokenData {
            app_id: Some("fresh.app".to_owned()),
            ..XdgActivationTokenData::default()
        },
        surface.clone(),
    );
    assert_eq!(state.active_toplevel, Some(previously_active));
    assert_eq!(
        state
            .window_activation_app_id
            .get(&window)
            .map(String::as_str),
        Some("fresh.app")
    );
    let events = pending_events.lock().expect("pending event lock");
    assert!(matches!(
        events.back(),
        Some(BackendEvent::ActiveWindowMessage { window: active }) if *active == window
    ));
    let event_count = events.len();
    drop(events);

    XdgActivationHandler::request_activation(
        &mut state,
        XdgActivationToken::from("expired-token".to_owned()),
        XdgActivationTokenData {
            app_id: Some("expired.app".to_owned()),
            timestamp: Instant::now() - std::time::Duration::from_secs(11),
            ..XdgActivationTokenData::default()
        },
        surface,
    );
    assert_eq!(state.active_toplevel, Some(previously_active));
    assert_eq!(
        state
            .window_activation_app_id
            .get(&window)
            .map(String::as_str),
        Some("fresh.app"),
        "an expired token must not replace activation metadata"
    );
    assert_eq!(
        pending_events.lock().expect("pending event lock").len(),
        event_count,
        "an expired token must not request activation"
    );
}

fn toplevel_pending_is_maximized(state: &JwmWaylandState, window: WindowId) -> bool {
    state
        .toplevels
        .get(&window)
        .expect("wire toplevel stays live")
        .with_pending_state(|pending| pending.states.contains(xdg_toplevel::State::Maximized))
}

#[test]
fn xdg_maximize_wire_requests_enter_shared_policy_and_owe_exactly_one_reply() {
    let mut fixture = XdgWireFixture::new("maximize-wire-seat");
    let window = fixture.window;

    // xdg_toplevel.set_maximized (9) and unset_maximized (10).
    fixture.send_toplevel_requests(&[9, 10]);

    let events = fixture
        .pending_events
        .lock()
        .expect("pending event lock")
        .drain(..)
        .collect::<Vec<_>>();
    let maximize_requests = events
        .iter()
        .filter_map(|event| match event {
            BackendEvent::WindowMaximizeRequest {
                window: event_window,
                action,
                axes,
                source: _,
            } if *event_window == window => Some((*action, *axes)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        maximize_requests,
        [
            (NetWmAction::Add, MaximizeAxes::BOTH),
            (NetWmAction::Remove, MaximizeAxes::BOTH),
        ]
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            BackendEvent::WindowStateRequest {
                state: NetWmState::MaximizedVert | NetWmState::MaximizedHorz,
                ..
            }
        )),
        "xdg maximize must not arrive as per-axis state requests"
    );
    assert!(
        !fixture.state.window_maximized.contains_key(&window),
        "protocol callbacks must leave confirmation to shared policy"
    );
    assert!(!toplevel_pending_is_maximized(&fixture.state, window));
    assert!(fixture.state.xdg_state_reply_owed.contains(&window));

    // Policy dropped both requests: the post-drain backstop pays the reply
    // exactly once.
    assert!(fixture.state.flush_owed_xdg_state_replies());
    assert!(!fixture.state.flush_owed_xdg_state_replies());
    let configures = fixture.configures_since_last_sync();
    assert_eq!(
        configures.len(),
        1,
        "one reply for the owed requests: {configures:?}"
    );
    assert!(!configures[0].2.contains(&XDG_STATE_MAXIMIZED));
}

#[test]
fn wayland_fullscreen_updates_xdg_state_immediately_and_clears_tile_edges() {
    const XDG_STATE_FULLSCREEN: u32 = 2;
    let mut fixture = XdgWireFixture::new("fullscreen-test");
    let win = fixture.window;
    fixture.stage_size(800, 600);
    fixture.state.toplevels[&win].with_pending_state(|pending| {
        JwmWaylandState::set_toplevel_tiled_state(pending, true);
    });
    fixture.state.set_window_fullscreen(win, true);
    assert!(fixture.state.window_is_fullscreen[&win]);
    assert!(
        fixture
            .state
            .has_window_net_state(win, NetWmState::Fullscreen)
    );
    let replies = fixture.configures_since_last_sync();
    assert_eq!(replies.len(), 1);
    let states = &replies[0].2;
    assert!(states.contains(&XDG_STATE_FULLSCREEN));
    for edge in [
        XDG_STATE_TILED_LEFT,
        XDG_STATE_TILED_RIGHT,
        XDG_STATE_TILED_TOP,
        XDG_STATE_TILED_BOTTOM,
    ] {
        assert!(!states.contains(&edge));
    }
    fixture
        .state
        .set_window_net_state(win, NetWmState::Fullscreen, false)
        .unwrap();
    assert!(!fixture.state.window_is_fullscreen[&win]);
    let replies = fixture.configures_since_last_sync();
    assert_eq!(replies.len(), 1);
    assert!(!replies[0].2.contains(&XDG_STATE_FULLSCREEN));
}

#[test]
fn xdg_minimize_publishes_iconic_state_and_suspends_only_v6_clients() {
    const SUSPENDED: u32 = 9;
    for version in [5, 6] {
        let mut fixture = XdgWireFixture::with_xdg_version("xdg-minimize", version);
        let win = fixture.window;
        let hidden = NetWmState::Hidden;
        fixture.stage_size(800, 600);
        fixture
            .state
            .set_window_net_state(win, hidden, true)
            .unwrap();
        assert!(fixture.state.has_window_net_state(win, hidden));
        assert!(fixture.configures_since_last_sync().is_empty());
        assert!(fixture.state.send_toplevel_configure(win, false));
        let replies = fixture.configures_since_last_sync();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].2.contains(&SUSPENDED), version >= 6);

        // A combined ICCCM/EWMH transaction writes Hidden twice.
        for on in [false, true] {
            for _ in 0..2 {
                fixture.state.set_window_net_state(win, hidden, on).unwrap();
            }
            assert_eq!(fixture.state.has_window_net_state(win, hidden), on);
            let replies = fixture.configures_since_last_sync();
            assert_eq!(replies.len(), usize::from(version >= 6));
            if version >= 6 {
                assert_eq!(replies[0].2.contains(&SUSPENDED), on);
            }
        }
    }
}

#[cfg(feature = "backend-wayland-nested")]
#[test]
fn wayland_iconic_state_tracks_policy_minimization_independently_of_tag_visibility() {
    use crate::backend::api::{ICCCM_ICONIC_STATE, ICCCM_NORMAL_STATE, PropertyOps};
    use crate::backend::wayland::nested::NestedState;

    let mut fixture = XdgWireFixture::new("xdg-iconic");
    let win = fixture.window;
    fixture.state.set_manager_window_mapped(win, false);
    let state = NestedState::new(fixture.state);
    let ops = state.ops();
    assert_eq!(
        ops.get_wm_state(win).unwrap(),
        i64::from(ICCCM_NORMAL_STATE)
    );
    ops.set_wm_state(win, i64::from(ICCCM_ICONIC_STATE))
        .unwrap();
    assert!(ops.has_net_wm_state_flag(win, NetWmState::Hidden).unwrap());
    assert_eq!(
        ops.get_wm_state(win).unwrap(),
        i64::from(ICCCM_ICONIC_STATE)
    );
    ops.set_net_wm_state_flag(win, NetWmState::Hidden, false)
        .unwrap();
    assert_eq!(
        ops.get_wm_state(win).unwrap(),
        i64::from(ICCCM_NORMAL_STATE)
    );
}

#[test]
fn wayland_clipboard_receipts_reject_oversized_offers_without_replacing_selection() {
    use crate::backend::clipboard_offer::{
        CapturedClipboard, ClipboardOffer, ClipboardReceiptStatus, MAX_IMAGE_HISTORY_BYTES,
        MAX_TEXT_BYTES,
    };
    let mut fixture = XdgWireFixture::new("clipboard-test");
    let state = &mut fixture.state;
    let text = "a".repeat(MAX_TEXT_BYTES);
    let receipt = state.offer_clipboard_with_receipt(CapturedClipboard::Text(text));
    assert_eq!(receipt.status(), ClipboardReceiptStatus::Owned);
    let receipt =
        state.offer_clipboard_with_receipt(CapturedClipboard::Text("b".repeat(MAX_TEXT_BYTES + 1)));
    assert_eq!(receipt.status(), ClipboardReceiptStatus::Failed);
    assert!(
        matches!(&state.clipboard_offered, Some(ClipboardOffer::Text(text)) if text.len() == MAX_TEXT_BYTES && text.starts_with('a'))
    );

    let receipt = state
        .offer_clipboard_with_receipt(CapturedClipboard::Png(vec![7; MAX_IMAGE_HISTORY_BYTES]));
    assert_eq!(receipt.status(), ClipboardReceiptStatus::Owned);
    let receipt = state.offer_clipboard_with_receipt(CapturedClipboard::Png(vec![
        0;
        MAX_IMAGE_HISTORY_BYTES
            + 1
    ]));
    assert_eq!(receipt.status(), ClipboardReceiptStatus::Failed);
    assert!(
        matches!(&state.clipboard_offered, Some(ClipboardOffer::Png(bytes)) if bytes.len() == MAX_IMAGE_HISTORY_BYTES && bytes[0] == 7)
    );
}

#[cfg(feature = "backend-wayland-nested")]
#[test]
fn nested_window_ops_publish_the_client_pid_and_configure_maximize_on_the_wire() {
    use crate::backend::api::{PropertyOps, WindowOps};
    use crate::backend::wayland::nested::NestedState;

    let mut fixture = XdgWireFixture::new("nested-configure");
    let win = fixture.window;
    fixture.send_toplevel_requests(&[9]); // xdg_toplevel.set_maximized
    let state = NestedState::new(fixture.state);
    let ops = state.ops();
    assert_eq!(ops.get_window_pid(win), Some(std::process::id()));
    ops.set_maximized_state(win, MaximizeAxes::BOTH).unwrap();
    ops.configure(win, 0, 0, 1280, 690, 0).unwrap();
    // Unlike KMS, a repeated nested configure must resend even an unchanged size.
    ops.configure(win, 0, 0, 1280, 690, 0).unwrap();
    fixture.state = state.into_inner();
    assert!(!fixture.state.flush_owed_xdg_state_replies());
    let replies = fixture.configures_since_last_sync();
    assert_eq!(replies.len(), 2, "{replies:?}");
    for (width, height, states) in replies {
        assert_eq!((width, height), (1280, 690));
        assert!(states.contains(&XDG_STATE_MAXIMIZED));
    }
}

#[cfg(feature = "backend-wayland-nested")]
#[test]
fn nested_animation_translations_do_not_force_client_repaints() {
    use crate::backend::api::{Geometry, WindowOps};
    use crate::backend::wayland::nested::NestedState;

    let mut fixture = XdgWireFixture::new("nested-animation");
    let win = fixture.window;
    let state = NestedState::new(fixture.state);
    let mut frame = Geometry {
        x: 0,
        y: 0,
        w: 640,
        h: 480,
        border: 3,
    };
    for step in 0..60 {
        frame.x = -step;
        frame.y = step;
        state.ops().configure_animation_frame(win, frame).unwrap();
    }
    let placed = state.borrow().window_geometry[&win];
    assert_eq!((placed.x, placed.y), (-56, 62));
    frame.w = 800;
    state.ops().configure_animation_frame(win, frame).unwrap();
    fixture.state = state.into_inner();
    let replies = fixture.configures_since_last_sync();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!((replies[0].0, replies[0].1), (640, 480));
    assert_eq!((replies[1].0, replies[1].1), (800, 480));

    // Refusing a maximize still owes a configure even without a size change.
    fixture.send_toplevel_requests(&[9]);
    let state = NestedState::new(fixture.state);
    state.ops().configure_animation_frame(win, frame).unwrap();
    fixture.state = state.into_inner();
    assert!(!fixture.state.flush_owed_xdg_state_replies());
    let replies = fixture.configures_since_last_sync();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert!(!replies[0].2.contains(&XDG_STATE_MAXIMIZED));
}

#[cfg(feature = "backend-wayland-nested")]
#[test]
fn nested_frames_follow_theme_replacement_without_resizing_the_client() {
    use crate::backend::api::{ColorAllocator, WindowOps};
    use crate::backend::common_define::{ArgbColor, ColorScheme, SchemeType};
    use crate::backend::wayland::nested::NestedState;

    let mut fixture = XdgWireFixture::new("nested-border");
    let win = fixture.window;
    let mut state = NestedState::new(fixture.state);
    state.ops().configure(win, -80, 9, 640, 480, 3).unwrap();
    for (width, ink, expected) in [
        (3, ArgbColor::from_rgb(204, 51, 153), [0.8, 0.2, 0.6, 1.0]),
        (1, ArgbColor::from_rgb(51, 204, 102), [0.2, 0.8, 0.4, 1.0]),
    ] {
        let colors = &mut state.get_mut().native_colors;
        colors.free_all_theme_pixels().unwrap();
        assert!(colors.get_border_pixel_of(SchemeType::Sel).is_err());
        colors.set_scheme(SchemeType::Sel, ColorScheme::new(ink, ink, ink));
        colors.allocate_schemes_pixels().unwrap();
        let pixel = colors.get_border_pixel_of(SchemeType::Sel).unwrap();
        for changed in [true, false] {
            state.get_mut().needs_redraw = false;
            state.ops().set_decoration_style(win, width, pixel).unwrap();
            assert_eq!(state.borrow().needs_redraw, changed);
            assert_eq!(state.borrow().window_border_color[&win], expected);
            let geo = state.ops().get_geometry(win).unwrap();
            assert_eq!((geo.x, geo.y, geo.border), (-80, 9, width));
        }
    }
    fixture.state = state.into_inner();
    let replies = fixture.configures_since_last_sync();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!((replies[0].0, replies[0].1), (640, 480));
}

#[cfg(feature = "backend-wayland-nested")]
#[test]
fn nested_window_ops_round_trip_borders_and_partial_changes() {
    use crate::backend::api::{WindowChanges, WindowOps};
    use crate::backend::wayland::nested::NestedState;

    let state = NestedState::new(headless_state().0);
    let ops = state.ops();
    let win = WindowId::from_raw(22);
    ops.configure(win, -80, 9, 640, 480, 3).unwrap();
    ops.map_window(win).unwrap();
    assert!(ops.get_window_attributes(win).unwrap().map_state_viewable);
    let geo = state.borrow().window_geometry[&win];
    assert_eq!((geo.x, geo.y), (-77, 12));
    ops.set_position(win, 23, -45).unwrap();
    ops.apply_window_changes(
        win,
        WindowChanges {
            width: Some(321),
            border_width: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let geo = ops.get_geometry(win).unwrap();
    assert_eq!(
        (geo.x, geo.y, geo.w, geo.h, geo.border),
        (23, -45, 321, 480, 1)
    );
    let geo = state.borrow().window_geometry[&win];
    assert_eq!((geo.x, geo.y), (24, -44));
    ops.unmap_window(win).unwrap();
    assert!(!ops.get_window_attributes(win).unwrap().map_state_viewable);
}

#[cfg(feature = "backend-wayland-nested")]
#[test]
fn nested_window_properties_distinguish_shell_layers_from_apps() {
    use crate::backend::api::{LayerSurfaceInfo, PropertyOps};
    use crate::backend::wayland::nested::NestedState;

    let mut state = NestedState::new(headless_state().0);
    let win = WindowId::from_raw(22);
    assert_eq!(state.ops().get_title(win), "Wayland Window");
    assert_eq!(state.ops().get_class(win), (String::new(), String::new()));
    state.get_mut().window_app_id.insert(win, String::new());
    assert_eq!(state.ops().get_class(win), (String::new(), String::new()));
    state.get_mut().window_app_id.insert(win, "app".into());
    assert_eq!(state.ops().get_class(win), ("app".into(), "app".into()));
    state
        .get_mut()
        .window_app_id
        .insert(win, "jwm-shell-side".into());
    state.get_mut().window_title.insert(win, String::new());
    assert_eq!(state.ops().get_title(win), "jwm-shell-side");
    assert_eq!(state.ops().get_window_types(win), [WindowType::Normal]);
    state
        .get_mut()
        .window_layer_info
        .insert(win, LayerSurfaceInfo::default());
    assert_eq!(state.ops().get_window_types(win), [WindowType::Dock]);
    state.get_mut().window_app_id.insert(win, "example".into());
    assert_eq!(state.ops().get_window_types(win), [WindowType::Normal]);
    state.get_mut().window_title.insert(win, "Title".into());
    assert_eq!(state.ops().get_title(win), "Title");
    state
        .get_mut()
        .window_layer_info
        .get_mut(&win)
        .unwrap()
        .exclusive_zone = -1;
    assert_eq!(state.ops().get_window_types(win), [WindowType::Dock]);
}

#[test]
fn xdg_maximized_state_rides_the_policy_configure_and_refusals_still_reply() {
    let mut fixture = XdgWireFixture::new("maximize-reply-seat");
    let window = fixture.window;

    // 1. Manage: the initial configure.
    fixture.stage_size(800, 600);
    assert!(fixture.state.send_toplevel_configure(window, false));
    let configures = fixture.configures_since_last_sync();
    assert_eq!(configures.len(), 1, "{configures:?}");
    assert_eq!((configures[0].0, configures[0].1), (800, 600));
    assert!(!configures[0].2.contains(&XDG_STATE_MAXIMIZED));

    // 2. set_maximized is owed, not answered by the callback.
    fixture.send_toplevel_requests(&[9]);
    assert!(fixture.state.xdg_state_reply_owed.contains(&window));
    assert!(
        fixture.configures_since_last_sync().is_empty(),
        "the callback must not announce state before policy decides"
    );

    // 3. Policy accepts: state and size ride one configure. Stage Tiled*
    //    first so we prove Maximized clears the edge hints in the same send.
    fixture
        .state
        .toplevels
        .get(&window)
        .expect("toplevel")
        .with_pending_state(|s| {
            JwmWaylandState::set_toplevel_tiled_state(s, true);
        });
    fixture
        .state
        .set_window_maximized(window, MaximizeAxes::BOTH)
        .expect("publish accepted maximize");
    fixture.stage_size(1280, 690);
    assert!(fixture.state.send_toplevel_configure(window, false));
    let configures = fixture.configures_since_last_sync();
    assert_eq!(configures.len(), 1, "{configures:?}");
    assert_eq!((configures[0].0, configures[0].1), (1280, 690));
    assert!(configures[0].2.contains(&XDG_STATE_MAXIMIZED));
    for (name, state) in [
        ("TiledLeft", XDG_STATE_TILED_LEFT),
        ("TiledRight", XDG_STATE_TILED_RIGHT),
        ("TiledTop", XDG_STATE_TILED_TOP),
        ("TiledBottom", XDG_STATE_TILED_BOTTOM),
    ] {
        assert!(
            !configures[0].2.contains(&state),
            "Maximized configure must not advertise {name}: {configures:?}"
        );
    }
    assert!(fixture.state.xdg_state_reply_owed.is_empty());
    assert_eq!(
        fixture.state.window_maximized.get(&window),
        Some(&MaximizeAxes::BOTH)
    );
    assert!(
        !fixture.state.should_advertise_tiled(window),
        "configure/focus paths must keep Tiled* off while dual-axis maximized"
    );

    // 4. unset_maximized accepted: one configure with the restore size.
    fixture.send_toplevel_requests(&[10]);
    fixture
        .state
        .set_window_maximized(window, MaximizeAxes::NONE)
        .expect("publish accepted unmaximize");
    fixture.stage_size(800, 600);
    assert!(fixture.state.send_toplevel_configure(window, false));
    let configures = fixture.configures_since_last_sync();
    assert_eq!(configures.len(), 1, "{configures:?}");
    assert_eq!((configures[0].0, configures[0].1), (800, 600));
    assert!(!configures[0].2.contains(&XDG_STATE_MAXIMIZED));
    assert!(!fixture.state.window_maximized.contains_key(&window));

    // 5. set_maximized refused: the repair republish stages nothing new, yet
    //    the owed reply still repeats the current state once.
    fixture.send_toplevel_requests(&[9]);
    fixture
        .state
        .set_window_maximized(window, MaximizeAxes::NONE)
        .expect("republish current state");
    assert!(fixture.state.send_toplevel_configure(window, false));
    let configures = fixture.configures_since_last_sync();
    assert_eq!(configures.len(), 1, "{configures:?}");
    assert_eq!((configures[0].0, configures[0].1), (800, 600));
    assert!(!configures[0].2.contains(&XDG_STATE_MAXIMIZED));
    assert!(fixture.state.xdg_state_reply_owed.is_empty());

    // 6. Nothing owed and nothing staged: udev sends nothing.
    assert!(!fixture.state.send_toplevel_configure(window, false));
    assert!(fixture.configures_since_last_sync().is_empty());
}

fn connect_xwm(
    xvfb: &crate::backend::clipboard_offer::IsolatedXvfb,
    display: &Display<JwmWaylandState>,
    event_loop: &EventLoop<'static, JwmWaylandState>,
    state: &mut JwmWaylandState,
) -> (XWayland, RustConnection, usize) {
    use std::os::unix::fs::MetadataExt as _;
    let display_number = xvfb.name().trim_start_matches(':').parse::<u32>().unwrap();
    let path = format!("/tmp/.X11-unix/X{display_number}");
    let socket_id = || {
        let meta = std::fs::symlink_metadata(&path).expect("isolated server socket");
        (meta.dev(), meta.ino())
    };
    let before = socket_id();
    let xwm_socket = UnixStream::connect(&path).expect("connect XWM to isolated Xvfb");

    let display_handle = display.handle();
    // `X11Wm::start_wm` requires the Wayland client created by
    // `XWayland::spawn`: Smithay reads its private `XWaylandClientData` to
    // obtain compositor state and attach the XWM id.  A generic test client
    // reaches an unconditional unwrap inside Smithay before any X11 event is
    // handled.  Keep this helper instance alive for the lifetime of the XWM;
    // the X11 side under test remains the isolated Xvfb connection above.
    let spawn = |number: Option<u32>| {
        XWayland::spawn(
            &display_handle,
            number,
            std::iter::empty::<(String, String)>(),
            std::iter::empty::<String>(),
            false,
            Stdio::null(),
            Stdio::null(),
            |_| {},
        )
    };
    // Xvfb -displayfd can run without a lockfile. Exercise the collision
    // even if automatic allocation happens to find a lower free number.
    assert!(spawn(Some(display_number)).is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse));
    let (_xwayland_client_owner, xwayland_client) =
        spawn(None).expect("create Smithay XWayland client data for XWM fixture");
    assert_eq!(
        socket_id(),
        before,
        "XWayland replaced the live Xvfb socket"
    );
    state.publish_xwayland(
        X11Wm::start_wm(
            event_loop.handle(),
            &display_handle,
            xwm_socket,
            xwayland_client,
        )
        .expect("start XWM on isolated Xvfb"),
        &crate::child_environment::ChildEnvironment::default(),
        xvfb.name().to_owned(),
    );

    let (conn, screen_num) =
        smithay::reexports::x11rb::connect(Some(xvfb.name())).expect("connect X11 test client");
    (_xwayland_client_owner, conn, screen_num)
}

#[test]
fn xwm_history_reads_external_copies_without_taking_the_selection() {
    use crate::backend::clipboard_offer::{CapturedClipboard, IsolatedXvfb};
    use smithay::reexports::x11rb::{
        protocol::{
            Event,
            xproto::{PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent},
        },
        wrapper::ConnectionExt as _,
    };
    use std::time::Duration;

    let xvfb = IsolatedXvfb::acquire();
    let mut fixture = XdgWireFixture::new("xwm-clipboard");
    let state = &mut fixture.state;
    let event_loop = &mut fixture._event_loop;
    let (_xwm, conn, screen) = connect_xwm(&xvfb, &fixture.display, event_loop, state);
    let notifier = crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap();
    state.clipboard_notifier = Some(notifier.clone());
    let owner = conn.generate_id().unwrap();
    conn.create_window(
        0,
        owner,
        conn.setup().roots[screen].root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap()
    .check()
    .unwrap();
    let clipboard = intern(&conn, b"CLIPBOARD");
    let targets = intern(&conn, b"TARGETS");
    let utf8 = intern(&conn, b"UTF8_STRING");
    let latin1 = u32::from(AtomEnum::STRING);
    let png = intern(&conn, b"image/png");
    let secret = intern(&conn, b"x-kde-passwordManagerHint");
    let mut image = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(2, 2)
        .write_to(&mut image, image::ImageFormat::Png)
        .unwrap();
    let image = image.into_inner();

    for (formats, payload, expected) in [
        (vec![utf8, secret], &b""[..], None),
        (
            vec![utf8, png],
            "窗口".as_bytes(),
            Some(CapturedClipboard::Text("窗口".into())),
        ),
        (
            vec![latin1],
            &b"caf\xe9"[..],
            Some(CapturedClipboard::Text("café".into())),
        ),
        (
            vec![png],
            &image[..],
            Some(CapturedClipboard::Png(image.clone())),
        ),
    ] {
        let generation = state.clipboard_capture_generation;
        conn.set_selection_owner(owner, clipboard, 0u32)
            .unwrap()
            .check()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut readers = Vec::new();
        let mut transfers = 0;
        loop {
            assert!(
                Instant::now() < deadline,
                "no clipboard result for {formats:?}"
            );
            event_loop
                .dispatch(Duration::from_millis(2), state)
                .unwrap();
            while let Some(event) = conn.poll_for_event().unwrap() {
                let Event::SelectionRequest(request) = event else {
                    continue;
                };
                assert_eq!(request.selection, clipboard);
                if request.target == targets {
                    readers.push(request.requestor);
                    conn.change_property32(
                        PropMode::REPLACE,
                        request.requestor,
                        request.property,
                        AtomEnum::ATOM,
                        &formats,
                    )
                    .unwrap();
                } else {
                    assert!(expected.is_some(), "secret-marked copy was read");
                    assert_eq!(request.target, formats[0]);
                    transfers += 1;
                    conn.change_property8(
                        PropMode::REPLACE,
                        request.requestor,
                        request.property,
                        request.target,
                        payload,
                    )
                    .unwrap();
                }
                conn.send_event(
                    false,
                    request.requestor,
                    EventMask::NO_EVENT,
                    SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: request.time,
                        requestor: request.requestor,
                        selection: request.selection,
                        target: request.target,
                        property: request.property,
                    },
                )
                .unwrap();
                conn.flush().unwrap();
            }
            if notifier.drain().unwrap() > 0
                || (expected.is_none() && state.clipboard_capture_generation > generation)
            {
                assert_eq!(
                    state.drain_clipboard_captured().as_slice(),
                    expected.as_slice()
                );
                break;
            }
        }
        assert_eq!(transfers, usize::from(expected.is_some()));
        assert_eq!(readers.len(), 1 + transfers);
        if transfers == 1 {
            assert_ne!(readers[0], readers[1], "history needs its own requestor");
        }
        assert_eq!(
            conn.get_selection_owner(clipboard)
                .unwrap()
                .reply()
                .unwrap()
                .owner,
            owner
        );
    }
    // JWM's own selection goes back through the XWM proxy without a new capture.
    state.offer_clipboard_text("chosen");
    pump_xwm(event_loop, state, |s| {
        s.published_xwm()
            .unwrap()
            .external_clipboard_owner()
            .is_none()
    });
    assert!(state.drain_clipboard_captured().is_empty());
}

#[test]
fn delayed_xwayland_association_follows_only_the_current_keyboard_target() {
    use smithay::reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface};

    let xvfb = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let mut fixture = XdgWireFixture::new("xwm-focus");
    let display = &mut fixture.display;
    let event_loop = &mut fixture._event_loop;
    let state = &mut fixture.state;
    let (_owner, conn, screen_num) = connect_xwm(&xvfb, display, event_loop, state);
    let screen = &conn.setup().roots[screen_num];
    let xid = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        xid,
        screen.root,
        10,
        10,
        120,
        60,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap();
    use smithay::reexports::x11rb::{protocol::xproto::PropMode, wrapper::ConnectionExt as _};
    let protocols = intern(&conn, b"WM_PROTOCOLS");
    let ping = intern(&conn, b"_NET_WM_PING");
    let take_focus = intern(&conn, b"WM_TAKE_FOCUS");
    conn.change_property32(
        PropMode::REPLACE,
        xid,
        protocols,
        AtomEnum::ATOM,
        &[take_focus, ping],
    )
    .unwrap();
    conn.map_window(xid).unwrap();
    conn.flush().unwrap();
    pump_xwm(event_loop, state, |s| {
        s.x11_surface_to_window.contains_key(&xid)
    });
    let win = state.x11_surface_to_window[&xid];
    assert!(state.x11_supports_take_focus(win));
    let status = state.xwayland_status();
    assert!(status.wm_ready);
    assert_eq!(status.display.as_deref(), Some(xvfb.name()));
    assert_eq!(status.mapped_window_count, 1);
    assert_eq!(status.associated_surface_count, 0);
    assert_eq!(status.pending_association_count, 1);
    assert!(!state.x11_supports_take_focus(fixture.window));
    let keyboard = state.seat.get_keyboard().unwrap();
    let native = state.surface_for_window(fixture.window).unwrap();
    // A spare, unroled surface on this display stands in for XWayland's
    // surface. The XWM connection is real, so observe SetInputFocus on Xvfb.
    fixture
        .peer
        .write_all(&wire_message(4, 0, &wire_u32(9)))
        .unwrap();
    display.dispatch_clients(state).unwrap();
    let surface: WlSurface = native
        .client()
        .unwrap()
        .object_from_protocol_id(&display.handle(), 9)
        .unwrap();

    state.focus_policy_window(Some(fixture.window));
    assert_eq!(keyboard.current_focus(), Some(native.clone()));
    state.focus_policy_window(Some(win));
    state.set_active_toplevel(Some(win));
    assert!(keyboard.current_focus().is_none());
    assert_eq!(state.pending_x11_keyboard_focus, Some(win));
    state.focus_policy_window(Some(fixture.window));
    state.set_active_toplevel(Some(fixture.window));
    state.finish_x11_keyboard_association(win, &surface);
    assert_eq!(keyboard.current_focus(), Some(native));
    assert_eq!(state.pending_x11_keyboard_focus, None);

    state.focus_policy_window(Some(win));
    state.set_active_toplevel(Some(win));
    state.set_manager_window_mapped(win, false);
    state.finish_x11_keyboard_association(win, &surface);
    assert!(keyboard.current_focus().is_none());
    state.set_manager_window_mapped(win, true);
    state.focus_policy_window(Some(win));
    state.surface_to_window.insert(surface.id(), win);
    state.x11_wl_surfaces.insert(win, surface.clone());
    state.finish_x11_keyboard_association(win, &surface);
    assert_eq!(state.xwayland_status().associated_surface_count, 1);
    assert_eq!(state.xwayland_status().pending_association_count, 0);
    assert_eq!(keyboard.current_focus(), Some(surface.clone()));
    assert_eq!(state.pending_x11_keyboard_focus, None);
    assert!(state.x11_surfaces[&win].is_activated());
    let focused = || conn.get_input_focus().unwrap().reply().unwrap().focus;
    pump_xwm(event_loop, state, |_| focused() == xid);
    let took_focus = std::cell::Cell::new(false);
    pump_xwm(event_loop, state, |_| {
        while let Some(event) = conn.poll_for_event().unwrap() {
            if let smithay::reexports::x11rb::protocol::Event::ClientMessage(msg) = event
                && msg.window == xid
                && msg.type_ == protocols
                && msg.data.as_data32()[0] == take_focus
            {
                took_focus.set(true);
            }
        }
        took_focus.get()
    });
    state.focus_policy_window(None);
    assert!(!state.x11_surfaces[&win].is_activated());
    assert!(keyboard.current_focus().is_none());
    pump_xwm(event_loop, state, |_| focused() != xid);

    assert!(state.ping_client(win, 123).unwrap());
    assert!(!state.ping_client(win, 124).unwrap());
    let pinged = std::cell::Cell::new(false);
    pump_xwm(event_loop, state, |_| {
        while let Some(event) = conn.poll_for_event().unwrap() {
            if let smithay::reexports::x11rb::protocol::Event::ClientMessage(msg) = event
                && msg.window == xid
                && msg.type_ == protocols
                && msg.data.as_data32() == [ping, 123, xid, 0, 0]
            {
                pinged.set(true);
            }
        }
        pinged.get()
    });
    conn.send_event(
        false,
        screen.root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ClientMessageEvent::new(32, screen.root, protocols, [ping, 123, xid, 0, 0]),
    )
    .unwrap();
    conn.flush().unwrap();
    pump_xwm(event_loop, state, |_| {
        fixture
            .pending_events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, BackendEvent::PingResponse { window } if *window == win))
    });

    // With an existing association a move should change the frame's X root
    // coordinates immediately, without resizing the client.
    state.window_geometry.get_mut(&win).unwrap().border = 3;
    state.position_window(win, 120, 90);
    pump_xwm(event_loop, state, |_| {
        let pos = conn
            .translate_coordinates(xid, screen.root, 0, 0)
            .unwrap()
            .reply()
            .unwrap();
        (pos.dst_x, pos.dst_y) == (123, 93)
    });
    state.focus_policy_window(Some(win));
    assert_eq!(keyboard.current_focus(), Some(surface));
    pump_xwm(event_loop, state, |_| focused() == xid);
    state.set_manager_window_mapped(win, false);
    assert!(keyboard.current_focus().is_none());
    pump_xwm(event_loop, state, |_| focused() != xid);

    conn.delete_property(xid, protocols).unwrap();
    conn.flush().unwrap();
    pump_xwm(event_loop, state, |s| !s.x11_supports_take_focus(win));
    assert!(!state.ping_client(win, 125).unwrap());

    let id = state.x11_wm.as_ref().unwrap().id();
    let env = state.x11_environment.clone().unwrap();
    for _ in 0..2 {
        smithay::xwayland::xwm::XwmHandler::disconnected(state, id);
    }
    let status = state.xwayland_status();
    assert!(!status.wm_ready);
    assert_eq!(status.display, None);
    assert_eq!(env.var_os("DISPLAY"), None);
    assert_eq!(status.mapped_window_count, 0);
    assert!(state.surface_for_window(fixture.window).is_some());
    assert_eq!(
        state
            .pending_events
            .lock()
            .unwrap()
            .iter()
            .filter(
                |event| matches!(event, BackendEvent::WindowDestroyed(window) if *window == win)
            )
            .count(),
        1,
    );
}

#[test]
fn xwm_pager_sees_the_latest_desktop_and_requests_only_valid_tags() {
    let xvfb = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let mut fixture = XdgWireFixture::new("xwm-pager");
    let state = &mut fixture.state;
    let event_loop = &mut fixture._event_loop;
    state.set_xwm_desktop(0, 1, &["old"]).unwrap();
    state.set_xwm_desktop(2, 3, &["一", "two", ""]).unwrap();
    state.set_xwm_workarea(&[(-8, 28, 1200, 800); 3]).unwrap();
    let (_owner, conn, screen_num) = connect_xwm(&xvfb, &fixture.display, event_loop, state);
    let root = conn.setup().roots[screen_num].root;
    let atom = |name: &str| intern(&conn, name.as_bytes());
    let read = |name: &str, kind: AtomEnum| {
        conn.get_property(false, root, atom(name), kind, 0, 128)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
    };
    let cardinals = |name: &str| read(name, AtomEnum::CARDINAL);
    let names = || {
        conn.get_property(
            false,
            root,
            atom("_NET_DESKTOP_NAMES"),
            atom("UTF8_STRING"),
            0,
            128,
        )
        .unwrap()
        .reply()
        .unwrap()
        .value
    };
    pump_xwm(event_loop, state, |_| {
        cardinals("_NET_WORKAREA").len() == 12
    });
    let supported = read("_NET_SUPPORTED", AtomEnum::ATOM);
    for name in [
        "_NET_CURRENT_DESKTOP",
        "_NET_NUMBER_OF_DESKTOPS",
        "_NET_DESKTOP_NAMES",
        "_NET_DESKTOP_VIEWPORT",
        "_NET_WORKAREA",
    ] {
        assert!(supported.contains(&atom(name)), "missing {name}");
    }
    assert_eq!(cardinals("_NET_NUMBER_OF_DESKTOPS"), [3]);
    assert_eq!(cardinals("_NET_CURRENT_DESKTOP"), [2]);
    assert_eq!(cardinals("_NET_DESKTOP_VIEWPORT"), [0; 6]);
    assert_eq!(
        cardinals("_NET_WORKAREA"),
        [(-8i32) as u32, 28, 1200, 800].repeat(3)
    );
    assert_eq!(names(), "一\0two\0\0".as_bytes());

    state.set_xwm_desktop(0, 2, &["A", "B"]).unwrap();
    state.set_xwm_workarea(&[(0, 0, 800, 600); 2]).unwrap();
    pump_xwm(event_loop, state, |_| cardinals("_NET_WORKAREA").len() == 8);
    assert_eq!(cardinals("_NET_WORKAREA"), [0, 0, 800, 600].repeat(2));
    assert_eq!(cardinals("_NET_NUMBER_OF_DESKTOPS"), [2]);
    assert_eq!(cardinals("_NET_CURRENT_DESKTOP"), [0]);
    assert_eq!(cardinals("_NET_DESKTOP_VIEWPORT"), [0; 4]);
    assert_eq!(names(), b"A\0B\0");

    // Send the valid request last as a barrier on this connection.
    let request = atom("_NET_CURRENT_DESKTOP");
    for (format, target, index) in [
        (32, root, 2),
        (32, root, u32::MAX),
        (8, root, 0),
        (32, conn.generate_id().unwrap(), 0),
        (32, root, 1),
    ] {
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ClientMessageEvent::new(format, target, request, [index, 0, 0, 0, 0]),
        )
        .unwrap();
    }
    conn.flush().unwrap();
    let activations = || {
        fixture
            .pending_events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| {
                if let BackendEvent::WorkspaceActivate { monitor, tag_mask } = event {
                    Some((*monitor, *tag_mask))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    pump_xwm(event_loop, state, |_| activations().contains(&(None, 2)));
    assert_eq!(activations(), [(None, 2)]);
    // Only WM policy commits the actual desktop change.
    assert_eq!(cardinals("_NET_CURRENT_DESKTOP"), [0]);
}

fn create_test_x11_window(conn: &RustConnection, screen_num: usize) -> u32 {
    let screen = &conn.setup().roots[screen_num];
    let xid = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        xid,
        screen.root,
        0,
        0,
        120,
        48,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap();
    xid
}

fn map_test_x11_window(
    conn: &RustConnection,
    screen_num: usize,
    event_loop: &mut EventLoop<'static, JwmWaylandState>,
    state: &mut JwmWaylandState,
) -> (u32, WindowId) {
    let xid = create_test_x11_window(conn, screen_num);
    conn.map_window(xid).unwrap();
    conn.flush().unwrap();
    pump_xwm(event_loop, state, |s| {
        s.x11_surface_to_window.contains_key(&xid)
    });
    (xid, state.x11_surface_to_window[&xid])
}

#[test]
fn xwm_keeps_root_positions_and_separates_bounding_and_input_shapes() {
    use smithay::reexports::x11rb::{
        NONE,
        protocol::{
            shape::{ConnectionExt as _, SK, SO},
            xproto::{ClipOrdering, PropMode, Rectangle},
        },
        wrapper::ConnectionExt as _,
    };

    let xvfb = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let mut fixture = XdgWireFixture::new("xwm-shape");
    let state = &mut fixture.state;
    let event_loop = &mut fixture._event_loop;
    let (_owner, conn, screen_num) = connect_xwm(&xvfb, &fixture.display, event_loop, state);
    let screen = &conn.setup().roots[screen_num];
    let left = Rectangle {
        x: 0,
        y: 0,
        width: 40,
        height: 80,
    };
    let right = Rectangle { x: 80, ..left };
    for override_redirect in [false, true] {
        let xid = conn.generate_id().unwrap();
        conn.create_window(
            screen.root_depth,
            xid,
            screen.root,
            240,
            100,
            120,
            80,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(u32::from(override_redirect)),
        )
        .unwrap();
        conn.change_property32(
            PropMode::REPLACE,
            xid,
            intern(&conn, b"_GTK_FRAME_EXTENTS"),
            AtomEnum::CARDINAL,
            &[3, 3, 5, 4],
        )
        .unwrap();
        let set = |kind, region: &[Rectangle]| {
            conn.shape_rectangles(SO::SET, kind, ClipOrdering::UNSORTED, xid, 0, 0, region)
                .unwrap()
                .check()
                .unwrap();
        };
        let reset = |kind| {
            conn.shape_mask(SO::SET, kind, xid, 0, 0, NONE)
                .unwrap()
                .check()
                .unwrap();
        };
        set(SK::BOUNDING, &[left, right]);
        set(SK::INPUT, &[left]);
        conn.map_window(xid).unwrap();
        conn.flush().unwrap();
        pump_xwm(event_loop, state, |s| {
            s.x11_surface_to_window.contains_key(&xid)
        });
        let win = state.x11_surface_to_window[&xid];
        let geo = state.window_geometry[&win];
        assert_eq!((geo.x, geo.y, geo.w, geo.h), (240, 100, 120, 80));
        assert!(state.bounding_shape(win).is_some());
        let frame = state.x11_surfaces[&win].mapped_window_id();
        assert_eq!(frame.is_none(), override_redirect);
        // XWayland repeats hit-testing in X11. A rectangular parent would
        // steal clicks even if the compositor picked the correct surface.
        let frame_input_is = |expected: &[Rectangle]| {
            let coords = |r: &Rectangle| (r.x, r.y, r.width, r.height);
            frame.is_none_or(|frame| {
                conn.shape_get_rectangles(frame, SK::INPUT)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .rectangles
                    .iter()
                    .map(coords)
                    .eq(expected.iter().map(coords))
            })
        };
        pump_xwm(event_loop, state, |_| frame_input_is(&[left]));
        let accepts = |s: &JwmWaylandState, x| s.shape_accepts_input(win, (x, 30.0).into());
        assert!(accepts(state, 39.99));
        assert!(!accepts(state, 40.0));
        assert!(!accepts(state, 80.0));
        assert!(state.window_covers_point(win, 80, 30), "input-only hole");
        assert!(!state.window_covers_point(win, 60, 30), "bounding hole");
        reset(SK::INPUT);
        pump_xwm(event_loop, state, |s| {
            accepts(s, 80.0) && frame_input_is(&[left, right])
        });
        assert!(!accepts(state, 60.0), "bounding hole survives input reset");
        set(SK::BOUNDING, &[]);
        pump_xwm(event_loop, state, |s| {
            s.bounding_shape(win).is_some_and(|m| m.is_empty())
        });
        assert!(!accepts(state, 15.0));
        assert!(!state.window_covers_point(win, 15, 30));
        reset(SK::BOUNDING);
        pump_xwm(event_loop, state, |s| s.bounding_shape(win).is_none());
        assert!(accepts(state, 60.0));
        assert!(state.window_covers_point(win, 60, 30));
        set(SK::INPUT, &[right]);
        pump_xwm(event_loop, state, |s| {
            !accepts(s, 15.0) && frame_input_is(&[right])
        });
        assert!(
            state.bounding_shape(win).is_none(),
            "input changes never crop pixels"
        );
        conn.destroy_window(xid).unwrap();
        conn.flush().unwrap();
        pump_xwm(event_loop, state, |s| {
            !s.x11_surface_to_window.contains_key(&xid)
        });
        assert!(!state.x11_shapes.contains_key(&win));
    }
}

#[cfg(feature = "backend-wayland-udev")]
#[test]
fn xwm_frame_feedback_uses_the_owned_display_and_visible_surface() {
    use crate::backend::wayland_udev::xwayland_feedback::XWaylandFeedback;
    use crate::backend::x11_frame_sync::monotonic_micros;
    use smithay::reexports::{
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
        x11rb::{
            protocol::{
                Event,
                sync::{self, ConnectionExt as _},
                xproto::PropMode,
            },
            wrapper::ConnectionExt as _,
        },
    };
    use std::time::Duration;

    let xvfb = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let mut fixture = XdgWireFixture::new("xwm-frame-feedback");
    let state = &mut fixture.state;
    let event_loop = &mut fixture._event_loop;
    let (_owner, conn, screen) = connect_xwm(&xvfb, &fixture.display, event_loop, state);
    let root = conn.setup().roots[screen].root;
    let drawn = intern(&conn, b"_NET_WM_FRAME_DRAWN");
    let timings = intern(&conn, b"_NET_WM_FRAME_TIMINGS");
    let advertised = || {
        conn.get_property(
            false,
            root,
            intern(&conn, b"_NET_SUPPORTED"),
            AtomEnum::ATOM,
            0,
            4096,
        )
        .unwrap()
        .reply()
        .unwrap()
        .value32()
        .unwrap()
        .collect::<Vec<_>>()
    };
    let original = advertised();
    assert!(!original.contains(&drawn) && !original.contains(&timings));
    state.x11_feedback = XWaylandFeedback::start(
        state.published_xwm().unwrap(),
        xvfb.name().trim_start_matches(':').parse().unwrap(),
        event_loop.get_signal(),
    );
    let supported = advertised();
    assert!(supported.contains(&drawn) && supported.contains(&timings));
    conn.sync_initialize(3, 1).unwrap().reply().unwrap();
    let xid = create_test_x11_window(&conn, screen);
    let counters = [conn.generate_id().unwrap(), conn.generate_id().unwrap()];
    for counter in counters {
        conn.sync_create_counter(counter, sync::Int64 { hi: 1, lo: 2 })
            .unwrap()
            .check()
            .unwrap();
    }
    conn.change_property32(
        PropMode::REPLACE,
        xid,
        intern(&conn, b"WM_PROTOCOLS"),
        AtomEnum::ATOM,
        &[intern(&conn, b"_NET_WM_SYNC_REQUEST")],
    )
    .unwrap();
    conn.change_property32(
        PropMode::REPLACE,
        xid,
        intern(&conn, b"_NET_WM_SYNC_REQUEST_COUNTER"),
        AtomEnum::CARDINAL,
        &counters,
    )
    .unwrap();
    // Advertise the resources before mapping. A property change after
    // mapping deliberately retires a watch, even for identical XIDs.
    conn.map_window(xid).unwrap();
    conn.flush().unwrap();
    let observed = |s: &JwmWaylandState| {
        let snapshot = s.x11_feedback.as_ref()?.sample()?;
        Some(snapshot.frames.get(&xid)?.counter)
    };
    pump_xwm(event_loop, state, |s| {
        observed(s) == Some((1_u64 << 32) + 2)
    });
    let win = state.x11_surface_to_window[&xid];
    assert_eq!(state.xwm_properties(win).sync_counter(), Some(counters[0]));
    for (lo, expected) in [(3, None), (4, Some((1_u64 << 32) + 4))] {
        conn.sync_set_counter(counters[1], sync::Int64 { hi: 1, lo })
            .unwrap()
            .check()
            .unwrap();
        pump_xwm(event_loop, state, |s| observed(s) == expected);
    }
    let ready = state.x11_feedback.as_ref().unwrap().sample().unwrap();
    let visible =
        |state: &JwmWaylandState| XWaylandFeedback::direct_frames(state, &ready, |_| true);
    assert!(visible(state).is_empty(), "unassociated X11 window");

    // Give the client a real Wayland resource for the same association
    // used by the legacy XWayland path.
    fixture
        .peer
        .write_all(&wire_message(4, 0, &wire_u32(9)))
        .unwrap();
    fixture.display.dispatch_clients(state).unwrap();
    let surface: WlSurface = state
        .surface_for_window(fixture.window)
        .unwrap()
        .client()
        .unwrap()
        .object_from_protocol_id(&fixture.display.handle(), 9)
        .unwrap();
    state.surface_to_window.insert(surface.id(), win);
    state.x11_wl_surfaces.insert(win, surface.clone());
    assert!(XWaylandFeedback::direct_frames(state, &ready, |_| false).is_empty());
    state.session_locked = true;
    assert!(visible(state).is_empty(), "session lock");
    state.session_locked = false;
    state.x11_surfaces[&win].set_hidden(true).unwrap();
    assert!(visible(state).is_empty(), "minimized");
    state.x11_surfaces[&win].set_hidden(false).unwrap();
    let frames = XWaylandFeedback::direct_frames(state, &ready, |root| root == &surface);
    assert_eq!(frames, [ready.frames[&xid]]);
    let before = monotonic_micros();
    state
        .x11_feedback
        .as_ref()
        .unwrap()
        .queued(frames, Duration::from_micros(before));
    let mut messages = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while messages.len() < 2 && Instant::now() < deadline {
        while let Some(event) = conn.poll_for_event().unwrap() {
            if let Event::ClientMessage(msg) = event
                && msg.window == xid
                && [drawn, timings].contains(&msg.type_)
            {
                messages.push((msg.type_, msg.data.as_data32()));
            }
        }
        event_loop
            .dispatch(Duration::from_millis(5), state)
            .unwrap();
    }
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[0],
        (drawn, [4, 1, before as u32, (before >> 32) as u32, 0])
    );
    assert_eq!(messages[1].0, timings);
    assert_eq!(&messages[1].1[..2], &[4, 1]);
    pump_xwm(event_loop, state, |s| {
        s.x11_feedback.as_ref().unwrap().sample().is_none()
    });
    assert!(!state.x11_feedback.as_ref().unwrap().needs_redraw(state));
    state.x11_feedback.take();
    pump_xwm(event_loop, state, |_| advertised() == original);
}

#[test]
fn xwm_iconic_frame_keeps_one_managed_client_across_restore_and_withdrawal() {
    use smithay::reexports::x11rb::protocol::xproto::{MapState, PropMode};
    use smithay::reexports::x11rb::wrapper::ConnectionExt as _;

    let xvfb = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let mut fixture = XdgWireFixture::new("xwm-iconic");
    let state = &mut fixture.state;
    let event_loop = &mut fixture._event_loop;
    let (_owner, conn, screen) = connect_xwm(&xvfb, &fixture.display, event_loop, state);
    let root = conn.setup().roots[screen].root;
    let (xid, win) = map_test_x11_window(&conn, screen, event_loop, state);
    let surface = state.x11_surfaces[&win].clone();
    let property = |window, name: &[u8]| {
        let reply = conn
            .get_property(false, window, intern(&conn, name), AtomEnum::ANY, 0, 32)
            .unwrap()
            .reply()
            .unwrap();
        reply.value32().into_iter().flatten().collect::<Vec<_>>()
    };
    let map_state = || {
        conn.get_window_attributes(xid)
            .unwrap()
            .reply()
            .unwrap()
            .map_state
    };
    pump_xwm(event_loop, state, |_| {
        property(root, b"_NET_CLIENT_LIST") == [xid]
    });
    assert!(!surface.set_frame_iconified(true).unwrap(), "normal client");
    for title in ["restore-one", "restore-two"] {
        surface.set_hidden(true).unwrap();
        assert!(surface.set_frame_iconified(true).unwrap());
        assert_eq!(map_state(), MapState::UNVIEWABLE);
        assert_eq!(property(xid, b"WM_STATE"), [3, 0]);
        assert!(property(xid, b"_NET_WM_STATE").contains(&intern(&conn, b"_NET_WM_STATE_HIDDEN")));
        assert_eq!(state.xwayland_status().pending_association_count, 0);
        surface.set_hidden(false).unwrap();
        assert!(surface.set_frame_iconified(false).unwrap());
        assert_eq!(map_state(), MapState::VIEWABLE);
        assert_eq!(property(xid, b"WM_STATE"), [1, 0]);
        // Fence the frame's MapNotify with a later client property.
        conn.change_property8(
            PropMode::REPLACE,
            xid,
            intern(&conn, b"_NET_WM_NAME"),
            intern(&conn, b"UTF8_STRING"),
            title.as_bytes(),
        )
        .unwrap();
        conn.flush().unwrap();
        pump_xwm(event_loop, state, |s| {
            s.window_title.get(&win).is_some_and(|v| v == title)
        });
        assert_eq!(state.x11_surface_to_window[&xid], win);
        assert_eq!(property(root, b"_NET_CLIENT_LIST"), [xid]);
        assert_eq!(property(root, b"_NET_CLIENT_LIST_STACKING"), [xid]);
    }
    surface.set_hidden(true).unwrap();
    assert!(surface.set_frame_iconified(true).unwrap());
    conn.unmap_window(xid).unwrap().check().unwrap();
    // The client's connection can observe withdrawal before the X server
    // has processed the root-property writes from the WM connection.
    pump_xwm(event_loop, state, |s| {
        !s.x11_surfaces.contains_key(&win)
            && property(root, b"_NET_CLIENT_LIST").is_empty()
            && property(root, b"_NET_CLIENT_LIST_STACKING").is_empty()
    });
    assert!(!surface.is_frame_iconified());
}

#[test]
fn xwm_close_checks_the_live_protocols_and_targets_only_the_owning_x_client() {
    use crate::backend::api::CloseResult;
    use smithay::reexports::x11rb::{
        protocol::{Event, xproto::PropMode},
        wrapper::ConnectionExt as _,
    };

    let xvfb = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let mut fixture = XdgWireFixture::new("xwm-close");
    let state = &mut fixture.state;
    let event_loop = &mut fixture._event_loop;
    let (_owner, other, screen) = connect_xwm(&xvfb, &fixture.display, event_loop, state);
    let (other_xid, other_win) = map_test_x11_window(&other, screen, event_loop, state);
    let protocols = intern(&other, b"WM_PROTOCOLS");
    let delete = intern(&other, b"WM_DELETE_WINDOW");
    for force in [false, true] {
        let (client, screen) = smithay::reexports::x11rb::connect(Some(xvfb.name())).unwrap();
        let (xid, win) = map_test_x11_window(&client, screen, event_loop, state);
        let set_protocols = |values: &[u32]| {
            client
                .change_property32(PropMode::REPLACE, xid, protocols, AtomEnum::ATOM, values)
                .unwrap()
                .check()
                .unwrap();
        };
        // No dispatch in between. The cached protocol set is stale.
        set_protocols(&[delete]);
        assert_eq!(
            state.close_policy_window(win, false).unwrap(),
            CloseResult::Graceful
        );
        client.get_input_focus().unwrap().reply().unwrap();
        let mut requests = 0;
        while let Some(event) = client.poll_for_event().unwrap() {
            if let Event::ClientMessage(message) = event
                && message.window == xid
                && message.type_ == protocols
            {
                assert_eq!(message.data.as_data32(), [delete, 0, 0, 0, 0]);
                requests += 1;
            }
        }
        assert_eq!(requests, 1);
        if !force {
            let mut truncated = vec![protocols; 1024];
            truncated.push(delete);
            set_protocols(&truncated);
            assert!(state.close_policy_window(win, false).is_err());
            set_protocols(&[]);
        }
        assert_eq!(
            state.close_policy_window(win, force).unwrap(),
            CloseResult::Forced
        );
        pump_xwm(event_loop, state, |s| {
            !s.x11_surface_to_window.contains_key(&xid)
        });
        assert!(state.close_policy_window(win, false).is_err());
        assert_eq!(
            state.x11_surface_to_window.get(&other_xid),
            Some(&other_win)
        );
        other.get_geometry(other_xid).unwrap().reply().unwrap();
        assert!(state.toplevels[&fixture.window].alive());
    }
}

#[test]
fn xwm_panel_metadata_and_taskbar_close_round_trip_on_the_x_wire() {
    use crate::backend::api::AllowedAction;
    use smithay::reexports::x11rb::protocol::xproto::PropMode;
    use smithay::reexports::x11rb::wrapper::ConnectionExt as _;

    let xvfb = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let mut fixture = XdgWireFixture::new("xwm-metadata");
    let state = &mut fixture.state;
    let event_loop = &mut fixture._event_loop;
    let (_owner, conn, screen_num) = connect_xwm(&xvfb, &fixture.display, event_loop, state);
    let screen = &conn.setup().roots[screen_num];
    let (xid, win) = map_test_x11_window(&conn, screen_num, event_loop, state);
    let atom = |name: &str| intern(&conn, name.as_bytes());
    let read = |window: u32, property: &str, kind: AtomEnum| {
        let reply = conn
            .get_property(false, window, atom(property), kind, 0, 1024)
            .unwrap()
            .reply()
            .unwrap();
        reply.value32().into_iter().flatten().collect::<Vec<_>>()
    };
    let support = read(screen.root, "_NET_SUPPORTED", AtomEnum::ATOM);
    assert!(support.contains(&atom("_NET_CLOSE_WINDOW")));
    assert!(support.contains(&atom("_NET_WM_STRUT_PARTIAL")));
    // Native clients have no X11 properties or XIDs, even with similar
    // internal window numbers.
    assert!(state.xwm_properties(fixture.window).strut().is_none());

    let partial = [0, 0, 48, 0, 0, 0, 0, 0, 101, 220, 0, 0];
    fixture.pending_events.lock().unwrap().clear();
    let props = state.xwm_properties(win);
    props.frame_extents([1, 2, 3, 4]).unwrap();
    props
        .allowed_actions(&[
            AllowedAction::Move,
            AllowedAction::MaximizeVert,
            AllowedAction::Close,
        ])
        .unwrap();
    props.client_info(4, 1).unwrap();
    props.set_dock().unwrap();
    props.set_strut(Some(&partial)).unwrap();
    pump_xwm(event_loop, state, |s| {
        s.client_window_types(win) == [WindowType::Dock]
            && fixture.pending_events.lock().unwrap().iter().any(|event|
                matches!(event, BackendEvent::PropertyChanged { window, kind: PropertyKind::Strut } if *window == win))
    });
    assert_eq!(
        read(xid, "_NET_FRAME_EXTENTS", AtomEnum::CARDINAL),
        [1, 2, 3, 4]
    );
    assert_eq!(read(xid, "_NET_CLIENT_INFO", AtomEnum::CARDINAL), [4, 1]);
    assert_eq!(
        read(xid, "_NET_WM_ALLOWED_ACTIONS", AtomEnum::ATOM),
        [
            atom("_NET_WM_ACTION_MOVE"),
            atom("_NET_WM_ACTION_MAXIMIZE_VERT"),
            atom("_NET_WM_ACTION_CLOSE")
        ]
    );
    assert_eq!(read(xid, "_NET_WM_STRUT", AtomEnum::CARDINAL), partial[..4]);
    let edges = state.xwm_properties(win).strut().unwrap();
    assert_eq!(
        (edges.top, edges.top_start_x, edges.top_end_x),
        (48, 101, 220)
    );
    // Removing the partial property falls back to the original four edges.
    conn.delete_property(xid, atom("_NET_WM_STRUT_PARTIAL"))
        .unwrap();
    conn.get_input_focus().unwrap().reply().unwrap();
    let legacy = state.xwm_properties(win).strut().unwrap();
    assert_eq!(
        (legacy.top, legacy.top_start_x, legacy.top_end_x),
        (48, 0, 0)
    );
    state.xwm_properties(win).set_strut(None).unwrap();
    assert!(state.xwm_properties(win).strut().is_none());

    fixture.pending_events.lock().unwrap().clear();
    for (name, values) in [
        ("_NET_WM_ICON", &[1, 1, 0xff123456][..]),
        ("_NET_WM_USER_TIME", &[777]),
        ("_NET_WM_BYPASS_COMPOSITOR", &[2]),
        ("_NET_WM_OPAQUE_REGION", &[(-2i32) as u32, 1, 40, 25]),
    ] {
        conn.change_property32(
            PropMode::REPLACE,
            xid,
            atom(name),
            AtomEnum::CARDINAL,
            values,
        )
        .unwrap();
    }
    conn.send_event(
        false,
        screen.root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ClientMessageEvent::new(32, xid, atom("_NET_CLOSE_WINDOW"), [123, 2, 0, 0, 0]),
    )
    .unwrap();
    conn.flush().unwrap();
    pump_xwm(event_loop, state, |_| {
        let events = fixture.pending_events.lock().unwrap();
        [PropertyKind::NetWmIcon, PropertyKind::UserTime, PropertyKind::BypassCompositor, PropertyKind::OpaqueRegion]
            .iter().all(|expected| events.iter().any(|e| matches!(e, BackendEvent::PropertyChanged {window, kind} if *window == win && kind == expected)))
            && events.iter().any(|e| matches!(e, BackendEvent::CloseWindowRequest {window} if *window == win))
    });
    let props = state.xwm_properties(win);
    assert_eq!(props.icons().unwrap()[0].data, [0x12, 0x34, 0x56, 0xff]);
    assert_eq!(props.user_time(), Some(777));
    assert_eq!(props.bypass_compositor(), Some(2));
    assert_eq!(props.opaque_region(), Some(vec![(-2, 1, 40, 25)]));
    // CARDINAL type and bounded complete replies are mandatory.
    conn.change_property32(
        PropMode::REPLACE,
        xid,
        atom("_NET_WM_USER_TIME"),
        AtomEnum::CARDINAL,
        &[1, 2],
    )
    .unwrap();
    conn.change_property32(
        PropMode::REPLACE,
        xid,
        atom("_NET_WM_ICON"),
        AtomEnum::ATOM,
        &[1, 1, 0xff123456],
    )
    .unwrap();
    conn.get_input_focus().unwrap().reply().unwrap();
    assert_eq!(props.user_time(), None);
    assert!(props.icons().is_none());
}

#[test]
fn xwm_above_below_requests_write_real_properties_and_raise_real_windows() {
    let xvfb = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
    let mut event_loop: EventLoop<'static, JwmWaylandState> =
        EventLoop::try_new().expect("create XWM test event loop");
    let display = Display::<JwmWaylandState>::new().expect("create XWM test Wayland display");
    let display_handle = display.handle();
    let pending_events = Arc::new(Mutex::new(VecDeque::new()));
    let (flush_tx, _flush_rx) = channel::channel();
    let (mut state, socket_name) = JwmWaylandState::init(
        &display_handle,
        event_loop.handle(),
        pending_events.clone(),
        flush_tx,
        Arc::new(AtomicBool::new(false)),
        "xwm-test-seat".to_owned(),
        false,
        false,
    )
    .expect("initialize XWM test state");
    assert!(socket_name.is_none());

    let (_owner, conn, screen_num) = connect_xwm(&xvfb, &display, &event_loop, &mut state);
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let net_wm_state = intern(&conn, b"_NET_WM_STATE");
    let above = intern(&conn, b"_NET_WM_STATE_ABOVE");
    let below = intern(&conn, b"_NET_WM_STATE_BELOW");
    let sticky = intern(&conn, b"_NET_WM_STATE_STICKY");
    let attention = intern(&conn, b"_NET_WM_STATE_DEMANDS_ATTENTION");
    let taskbar = intern(&conn, b"_NET_WM_STATE_SKIP_TASKBAR");
    let pager = intern(&conn, b"_NET_WM_STATE_SKIP_PAGER");

    let first = conn.generate_id().expect("allocate first window");
    let second = conn.generate_id().expect("allocate second window");
    for (window, x) in [(first, 10), (second, 80)] {
        conn.create_window(
            screen.root_depth,
            window,
            root,
            x,
            10,
            60,
            40,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .expect("create X11 test window");
        if window == second {
            use smithay::reexports::x11rb::properties::{AspectRatio, WmSizeHints};
            use smithay::reexports::x11rb::protocol::xproto::PropMode;
            use smithay::reexports::x11rb::wrapper::ConnectionExt as _;
            conn.change_property8(
                PropMode::REPLACE,
                second,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"inspector\0Example\0",
            )
            .unwrap();
            conn.change_property32(
                PropMode::REPLACE,
                second,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[first],
            )
            .unwrap();
            conn.change_property32(
                PropMode::REPLACE,
                second,
                intern(&conn, b"_NET_WM_WINDOW_TYPE"),
                AtomEnum::ATOM,
                &[
                    intern(&conn, b"_NET_WM_WINDOW_TYPE_DIALOG"),
                    intern(&conn, b"_NET_WM_WINDOW_TYPE_NORMAL"),
                ],
            )
            .unwrap();
            let motif = intern(&conn, b"_MOTIF_WM_HINTS");
            conn.change_property32(PropMode::REPLACE, second, motif, motif, &[2, 0, 0, 0, 0])
                .unwrap();
            conn.change_property32(
                PropMode::REPLACE,
                second,
                intern(&conn, b"_GTK_FRAME_EXTENTS"),
                AtomEnum::CARDINAL,
                &[0, 0, 0, 0],
            )
            .unwrap();
            let mut size = WmSizeHints::new();
            size.min_size = Some((34, 29));
            size.size_increment = Some((7, 9));
            size.max_size = Some((900, 600));
            size.aspect = Some((AspectRatio::new(4, 3), AspectRatio::new(16, 9)));
            size.set_normal_hints(&conn, second).unwrap();
        }
        conn.map_window(window).expect("map X11 test window");
    }
    conn.flush().expect("flush X11 window creation");
    pump_xwm(&mut event_loop, &mut state, |state| {
        state.x11_surface_to_window.contains_key(&first)
            && state.x11_surface_to_window.contains_key(&second)
    });
    let first_win = state.x11_surface_to_window[&first];
    let second_win = state.x11_surface_to_window[&second];
    assert_eq!(
        state.window_class(second_win),
        ("inspector".into(), "Example".into())
    );
    assert_eq!(state.transient_parent(second_win), Some(first_win));
    assert_eq!(
        state.client_window_types(second_win),
        [WindowType::Dialog, WindowType::Normal]
    );
    let motif = state.client_motif_hints(second_win).unwrap();
    assert_eq!((motif.flags, motif.decorations), (2, 0));
    assert_eq!(state.client_gtk_frame_extents(second_win), Some([0; 4]));
    assert_eq!(state.client_gtk_frame_extents(first_win), None);
    let hints = state.client_normal_hints(second_win).unwrap();
    assert_eq!(
        (hints.min_w, hints.min_h, hints.base_w, hints.base_h),
        (34, 29, 34, 29)
    );
    assert_eq!(
        (hints.inc_w, hints.inc_h, hints.max_w, hints.max_h),
        (7, 9, 900, 600)
    );
    assert_eq!(
        (hints.min_aspect, hints.max_aspect),
        (4.0 / 3.0, 16.0 / 9.0)
    );
    pending_events.lock().unwrap().clear();
    {
        use smithay::reexports::x11rb::protocol::xproto::PropMode;
        use smithay::reexports::x11rb::wrapper::ConnectionExt as _;
        // Retain unrecognized and inactive WM_HINTS words when clearing urgency.
        let mut hints = [257u32, 0, 1, 2, 3, 4, 5, 6, 7, 42];
        conn.change_property32(
            PropMode::REPLACE,
            second,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &hints,
        )
        .unwrap();
        conn.delete_property(second, AtomEnum::WM_NORMAL_HINTS.into())
            .unwrap();
        conn.delete_property(second, AtomEnum::WM_TRANSIENT_FOR.into())
            .unwrap();
        conn.delete_property(second, intern(&conn, b"_MOTIF_WM_HINTS"))
            .unwrap();
        conn.delete_property(second, intern(&conn, b"_GTK_FRAME_EXTENTS"))
            .unwrap();
        conn.delete_property(second, intern(&conn, b"_NET_WM_WINDOW_TYPE"))
            .unwrap();
        conn.flush().unwrap();
        pump_xwm(&mut event_loop, &mut state, |_| {
            let events = pending_events.lock().unwrap();
            [PropertyKind::Urgency, PropertyKind::WindowType, PropertyKind::SizeHints, PropertyKind::TransientFor, PropertyKind::GtkFrameExtents]
                .into_iter().all(|wanted| events.iter().any(|event| matches!(event, BackendEvent::PropertyChanged{window,kind} if *window == second_win && *kind == wanted)))
        });
        assert!(state.client_normal_hints(second_win).is_none());
        assert!(state.transient_parent(second_win).is_none());
        assert!(state.client_gtk_frame_extents(second_win).is_none());
        assert!(state.client_window_types(second_win).is_empty());
        assert!(state.client_motif_hints(second_win).is_none());
        let wm = state.client_wm_hints(second_win).unwrap();
        assert!(wm.urgent);
        assert_eq!(wm.input, Some(false));
        state.set_client_urgent(second_win, false).unwrap();
        // Focus clears ICCCM and EWMH attention synchronously. Its second
        // read must not see a stale ICCCM flag while PropertyNotify is queued.
        assert!(!state.client_wm_hints(second_win).unwrap().urgent);
        hints[0] = 1;
        pump_xwm(&mut event_loop, &mut state, |_| {
            let reply = conn
                .get_property(false, second, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, 0, 20)
                .unwrap()
                .reply()
                .unwrap();
            reply.value32().unwrap().collect::<Vec<_>>() == hints
        });
        conn.delete_property(second, AtomEnum::WM_HINTS.into())
            .unwrap();
        conn.flush().unwrap();
        pump_xwm(&mut event_loop, &mut state, |state| {
            state.client_wm_hints(second_win).is_none()
        });
    }
    pending_events.lock().expect("pending event lock").clear();

    // The property changes above arrive through a different X connection.
    // A late PropertyNotify can wake the loop before the ClientMessage.
    // Wait for a policy request, then check its order, contents and count.
    let take_requests = |event_loop: &mut EventLoop<'static, JwmWaylandState>,
                         state: &mut JwmWaylandState| {
        pump_xwm(event_loop, state, |_| {
            pending_events.lock().unwrap().iter().any(|event| {
                matches!(
                    event,
                    BackendEvent::WindowStateRequest { .. }
                        | BackendEvent::WindowMaximizeRequest { .. }
                )
            })
        });
        pending_events
            .lock()
            .unwrap()
            .drain(..)
            .filter(|event| !matches!(event, BackendEvent::PropertyChanged { .. }))
            .collect::<Vec<_>>()
    };

    for (action, atom, expected_action, expected_state) in [
        (1, above, NetWmAction::Add, NetWmState::Above),
        (0, above, NetWmAction::Remove, NetWmState::Above),
        (1, below, NetWmAction::Add, NetWmState::Below),
        (0, below, NetWmAction::Remove, NetWmState::Below),
        (1, sticky, NetWmAction::Add, NetWmState::Sticky),
        (
            2,
            attention,
            NetWmAction::Toggle,
            NetWmState::DemandsAttention,
        ),
        (0, taskbar, NetWmAction::Remove, NetWmState::SkipTaskbar),
        (1, pager, NetWmAction::Add, NetWmState::SkipPager),
    ] {
        let event = ClientMessageEvent::new(
            32,
            first,
            net_wm_state,
            ClientMessageData::from([action, atom, 0, 1, 0]),
        );
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .expect("send _NET_WM_STATE request");
        conn.flush().expect("flush _NET_WM_STATE request");
        let actual = take_requests(&mut event_loop, &mut state);
        assert!(
            matches!(
                actual.as_slice(),
                [BackendEvent::WindowStateRequest { window, action, state: flag }]
                    if *window == first_win && *action == expected_action && *flag == expected_state
            ),
            "unexpected state events: {actual:?}"
        );
    }

    let read_state_atoms = || {
        let reply = conn
            .get_property(false, first, net_wm_state, AtomEnum::ATOM, 0, u32::MAX)
            .expect("query _NET_WM_STATE")
            .reply()
            .expect("read _NET_WM_STATE");
        // The observer can reach Xvfb before Smithay's first write. A missing
        // property has format zero and cannot confirm either addition or removal.
        if reply.type_ == Atom::from(AtomEnum::NONE) {
            return None;
        }
        assert_eq!(reply.type_, Atom::from(AtomEnum::ATOM));
        Some(
            reply
                .value32()
                .expect("32-bit state atoms")
                .collect::<Vec<_>>(),
        )
    };
    for (flag, atom) in [
        (NetWmState::Above, above),
        (NetWmState::Below, below),
        (NetWmState::Sticky, sticky),
        (NetWmState::DemandsAttention, attention),
        (NetWmState::SkipTaskbar, taskbar),
        (NetWmState::SkipPager, pager),
    ] {
        state
            .set_x11_net_state(first_win, flag, true)
            .expect("write X11 state property");
        assert!(state.has_x11_net_state(first_win, flag));
        // Smithay writes and flushes its own X connection. A round trip on
        // this separate observer connection does not order the server's
        // handling of that write. Wait for the real property, not a delay.
        pump_xwm(&mut event_loop, &mut state, |_| {
            read_state_atoms().is_some_and(|atoms| atoms.contains(&atom))
        });
        assert!(read_state_atoms().expect("published state").contains(&atom));

        state
            .set_x11_net_state(first_win, flag, false)
            .expect("remove X11 state property");
        assert!(!state.has_x11_net_state(first_win, flag));
        pump_xwm(&mut event_loop, &mut state, |_| {
            read_state_atoms().is_some_and(|atoms| !atoms.contains(&atom))
        });
        assert!(!read_state_atoms().expect("published state").contains(&atom));
    }

    let first_frame = state.x11_surfaces[&first_win]
        .mapped_window_id()
        .unwrap_or(first);
    let second_frame = state.x11_surfaces[&second_win]
        .mapped_window_id()
        .unwrap_or(second);
    state
        .raise_window(first_win)
        .expect("raise first X11 window");
    pump_xwm(&mut event_loop, &mut state, |_| {
        let children = conn
            .query_tree(root)
            .expect("query root tree while awaiting raise")
            .reply()
            .expect("read root tree while awaiting raise")
            .children;
        let first_pos = children.iter().position(|window| *window == first_frame);
        let second_pos = children.iter().position(|window| *window == second_frame);
        matches!((first_pos, second_pos), (Some(first), Some(second)) if first > second)
    });
    let children = conn
        .query_tree(root)
        .expect("query root tree")
        .reply()
        .expect("read root tree")
        .children;
    let first_pos = children
        .iter()
        .position(|window| *window == first_frame)
        .expect("first frame in root tree");
    let second_pos = children
        .iter()
        .position(|window| *window == second_frame)
        .expect("second frame in root tree");
    assert!(
        first_pos > second_pos,
        "raised window must be above its peer"
    );
    assert_eq!(state.window_stack.last(), Some(&first_win));

    // Put the second window just above the first. Verify the real X frame
    // stack, _NET_CLIENT_LIST_STACKING and the Wayland hit-test order.
    {
        use crate::backend::api::{StackMode, WindowChanges};
        use crate::backend::common_define::ConfigWindowBits;
        use smithay::xwayland::xwm::Reorder;
        for xid in [first, first_frame] {
            let mut changes = WindowChanges::default();
            let mask = state.set_xwayland_reorder(second_win, Reorder::Above(xid), &mut changes);
            assert_eq!(
                mask,
                (ConfigWindowBits::SIBLING | ConfigWindowBits::STACK_MODE).bits()
            );
            assert_eq!(changes.sibling, Some(first_win));
            assert_eq!(changes.stack_mode, Some(StackMode::Above));
            state
                .apply_policy_changes(second_win, changes, false)
                .unwrap();
        }
        for xid in [second, second_frame, u32::MAX] {
            let mut changes = WindowChanges::default();
            assert_eq!(
                state.set_xwayland_reorder(second_win, Reorder::Below(xid), &mut changes),
                0
            );
            assert!(changes.stack_mode.is_none() && changes.sibling.is_none());
        }
    }
    let stacking_atom = intern(&conn, b"_NET_CLIENT_LIST_STACKING");
    let order_matches = |lo, hi, lo_frame, hi_frame| {
        let tree = conn.query_tree(root).unwrap().reply().unwrap().children;
        let list = conn
            .get_property(false, root, stacking_atom, AtomEnum::WINDOW, 0, 8)
            .unwrap()
            .reply()
            .unwrap();
        let list = list.value32().unwrap().collect::<Vec<_>>();
        tree.iter().position(|&id| id == lo_frame).unwrap()
            < tree.iter().position(|&id| id == hi_frame).unwrap()
            && list == [lo, hi]
    };
    pump_xwm(&mut event_loop, &mut state, |s| {
        s.window_stack.last() == Some(&second_win)
            && order_matches(first, second, first_frame, second_frame)
    });
    state
        .restack_policy_windows(&[second_win, first_win])
        .unwrap();
    pump_xwm(&mut event_loop, &mut state, |s| {
        s.window_stack.last() == Some(&first_win)
            && order_matches(second, first, second_frame, first_frame)
    });

    // Maximize round trip: the paired atoms become one shared request, the
    // accepted state is written back as real atoms, and a maximized window's
    // own resize request is answered with JWM's geometry.
    let maximized_horz = intern(&conn, b"_NET_WM_STATE_MAXIMIZED_HORZ");
    let maximized_vert = intern(&conn, b"_NET_WM_STATE_MAXIMIZED_VERT");
    pending_events.lock().unwrap().clear();
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ClientMessageEvent::new(
            32,
            first,
            net_wm_state,
            ClientMessageData::from([2, sticky, maximized_vert, 2, 0]),
        ),
    )
    .unwrap();
    conn.flush().unwrap();
    pump_xwm(&mut event_loop, &mut state, |_| {
        pending_events.lock().unwrap().len() >= 2
    });
    let mixed = pending_events.lock().unwrap().drain(..).collect::<Vec<_>>();
    assert!(
        matches!(mixed.as_slice(), [
        BackendEvent::WindowStateRequest { window, action: NetWmAction::Toggle, state: NetWmState::Sticky },
        BackendEvent::WindowMaximizeRequest { window: target, action: NetWmAction::Toggle, axes: MaximizeAxes::VERT, source: EwmhSourceIndication::Pager }
    ] if *window == first_win && *target == first_win),
        "{mixed:?}"
    );
    for (axes, expected, absent) in [
        (MaximizeAxes::VERT, maximized_vert, maximized_horz),
        (MaximizeAxes::HORZ, maximized_horz, maximized_vert),
    ] {
        state.set_window_maximized(first_win, axes).unwrap();
        pump_xwm(&mut event_loop, &mut state, |_| {
            read_state_atoms()
                .is_some_and(|atoms| atoms.contains(&expected) && !atoms.contains(&absent))
        });
        assert_eq!(
            state.has_x11_net_state(first_win, NetWmState::MaximizedVert),
            axes.vert
        );
        assert_eq!(
            state.has_x11_net_state(first_win, NetWmState::MaximizedHorz),
            axes.horz
        );
    }
    state
        .set_window_maximized(first_win, MaximizeAxes::NONE)
        .unwrap();
    let send_maximize_message = |action: u32| {
        let event = ClientMessageEvent::new(
            32,
            first,
            net_wm_state,
            ClientMessageData::from([action, maximized_horz, maximized_vert, 1, 0]),
        );
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .expect("send paired maximize request");
        conn.flush().expect("flush paired maximize request");
    };
    pending_events.lock().expect("pending event lock").clear();
    send_maximize_message(1);
    let actual = take_requests(&mut event_loop, &mut state);
    assert!(
        matches!(
            actual.as_slice(),
            [BackendEvent::WindowMaximizeRequest { window, action: NetWmAction::Add, axes, source: _ }]
                if *window == first_win && *axes == MaximizeAxes::BOTH
        ),
        "unexpected maximize events: {actual:?}"
    );

    state
        .set_window_maximized(first_win, MaximizeAxes::BOTH)
        .expect("publish XWayland maximize");
    assert!(state.x11_surfaces[&first_win].is_maximized());
    pump_xwm(&mut event_loop, &mut state, |_| {
        read_state_atoms()
            .is_some_and(|atoms| atoms.contains(&maximized_horz) && atoms.contains(&maximized_vert))
    });
    let atoms = read_state_atoms().expect("published maximize state");
    assert!(atoms.contains(&maximized_horz) && atoms.contains(&maximized_vert));

    // `Geometry` has no `PartialEq`; compare its fields.
    let geometry_of = |state: &JwmWaylandState| {
        let g = state.window_geometry[&first_win];
        (g.x, g.y, g.w, g.h, g.border)
    };
    let geometry_before = geometry_of(&state);
    conn.configure_window(first, &ConfigureWindowAux::new().width(200).height(150))
        .expect("send client resize request");
    // The unmaximize message doubles as an ordering marker: the XWM sees the
    // ConfigureRequest before it.
    send_maximize_message(0);
    let events = take_requests(&mut event_loop, &mut state);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, BackendEvent::WindowConfigured { .. })),
        "a maximized window's resize request must not reach policy: {events:?}"
    );
    assert_eq!(geometry_of(&state), geometry_before);
    assert!(matches!(
        events.as_slice(),
        [BackendEvent::WindowMaximizeRequest { window, action: NetWmAction::Remove, axes, source: _ }]
            if *window == first_win && *axes == MaximizeAxes::BOTH
    ));
}

#[test]
fn remove_wayland_window_closes_foreign_handle_and_clears_owned_state() {
    let (mut state, pending_events) = headless_state();
    let removed = WindowId::from_raw(41);
    let surviving = WindowId::from_raw(42);

    let removed_handle = state
        .foreign_toplevel_list_state
        .new_toplevel_with_identifier::<JwmWaylandState>("removed", "test", "jwm-test-41");
    let surviving_handle = state
        .foreign_toplevel_list_state
        .new_toplevel_with_identifier::<JwmWaylandState>("surviving", "test", "jwm-test-42");
    state
        .foreign_toplevel_handles
        .insert(removed, removed_handle.clone());
    state
        .foreign_toplevel_handles
        .insert(surviving, surviving_handle.clone());

    for win in [removed, surviving] {
        state.pending_initial_configure.insert(win);
        state
            .pending_size_reconfigure
            .insert(win, ((640, 480), Instant::now()));
        state.window_geometry.insert(
            win,
            Geometry {
                x: 1,
                y: 2,
                w: 640,
                h: 480,
                border: 3,
            },
        );
        state.window_stack.push(win);
        state.mapped_windows.insert(win);
        state.window_title.insert(win, format!("window-{win:?}"));
        state.window_app_id.insert(win, "test.app".to_owned());
        state
            .window_activation_app_id
            .insert(win, "activation.app".to_owned());
        state.window_is_fullscreen.insert(win, true);
        state.window_maximized.insert(win, MaximizeAxes::BOTH);
        state.xdg_state_reply_owed.insert(win);
        state
            .window_type_overrides
            .insert(win, vec![WindowType::Dialog]);
        state.window_border_color.insert(win, [1.0, 0.5, 0.0, 1.0]);
    }

    state.remove_wayland_window(removed);

    assert!(removed_handle.is_closed());
    assert!(!surviving_handle.is_closed());
    assert!(!state.foreign_toplevel_handles.contains_key(&removed));
    assert!(state.foreign_toplevel_handles.contains_key(&surviving));
    assert!(!state.pending_initial_configure.contains(&removed));
    assert!(!state.pending_size_reconfigure.contains_key(&removed));
    assert!(!state.window_geometry.contains_key(&removed));
    assert!(!state.window_stack.contains(&removed));
    assert!(!state.mapped_windows.contains(&removed));
    assert!(!state.window_title.contains_key(&removed));
    assert!(!state.window_app_id.contains_key(&removed));
    assert!(!state.window_activation_app_id.contains_key(&removed));
    assert!(!state.window_is_fullscreen.contains_key(&removed));
    assert!(!state.window_maximized.contains_key(&removed));
    assert!(!state.xdg_state_reply_owed.contains(&removed));
    assert!(!state.window_type_overrides.contains_key(&removed));
    assert!(!state.window_border_color.contains_key(&removed));

    assert!(state.pending_initial_configure.contains(&surviving));
    assert!(state.pending_size_reconfigure.contains_key(&surviving));
    assert!(state.window_geometry.contains_key(&surviving));
    assert!(state.window_stack.contains(&surviving));
    assert!(state.mapped_windows.contains(&surviving));
    assert!(state.window_title.contains_key(&surviving));
    assert!(state.window_app_id.contains_key(&surviving));
    assert!(state.window_activation_app_id.contains_key(&surviving));
    assert!(state.window_is_fullscreen.contains_key(&surviving));
    assert!(state.window_maximized.contains_key(&surviving));
    assert!(state.xdg_state_reply_owed.contains(&surviving));
    assert!(state.window_type_overrides.contains_key(&surviving));
    assert!(state.window_border_color.contains_key(&surviving));

    assert_eq!(state.compositor_dead_windows, vec![removed.raw()]);
    let events = pending_events.lock().expect("pending event lock");
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events.front(),
        Some(BackendEvent::WindowDestroyed(win)) if *win == removed
    ));
}

#[test]
fn x11_mode_and_activation_requests_reuse_shared_policy_events() {
    let (mut state, pending_events) = headless_state();
    let win = WindowId::from_raw(51);
    state.x11_surface_to_window.insert(0x1234, win);

    state.request_x11_minimized(0x1234, true);
    state.request_x11_minimized(0x1234, false);
    state.request_x11_state(0x1234, NetWmState::Fullscreen, true);
    state.request_x11_state(0x1234, NetWmState::Fullscreen, false);
    state.request_x11_activation(0x1234);
    state.request_x11_minimized(0x9999, true);
    state.request_x11_state(0x9999, NetWmState::Fullscreen, true);
    state.request_x11_activation(0x9999);

    let events = pending_events.lock().expect("pending event lock");
    assert_eq!(events.len(), 5, "an unknown X11 id must not emit an event");
    assert!(matches!(
        events.get(0),
        Some(BackendEvent::WindowStateRequest {
            window,
            action: NetWmAction::Add,
            state: NetWmState::Hidden,
        }) if *window == win
    ));
    assert!(matches!(
        events.get(1),
        Some(BackendEvent::WindowStateRequest {
            window,
            action: NetWmAction::Remove,
            state: NetWmState::Hidden,
        }) if *window == win
    ));
    assert!(matches!(
        events.get(2),
        Some(BackendEvent::WindowStateRequest {
            window,
            action: NetWmAction::Add,
            state: NetWmState::Fullscreen,
        }) if *window == win
    ));
    assert!(matches!(
        events.get(3),
        Some(BackendEvent::WindowStateRequest {
            window,
            action: NetWmAction::Remove,
            state: NetWmState::Fullscreen,
        }) if *window == win
    ));
    assert!(matches!(
        events.get(4),
        Some(BackendEvent::ActiveWindowMessage { window }) if *window == win
    ));
}

#[test]
fn manager_hidden_window_stays_gated_until_explicit_restore() {
    let (mut state, _pending_events) = headless_state();
    let win = WindowId::from_raw(61);

    state.set_manager_window_mapped(win, false);
    assert!(!state.mapped_windows.contains(&win));
    assert!(!state.manager_allows_surface_map(win));
    assert!(
        state.take_window_mapping(win),
        "a real unmap must still acknowledge a manager-hidden window"
    );

    state.set_manager_window_mapped(win, false);
    state.set_manager_window_mapped(win, true);
    assert!(state.mapped_windows.contains(&win));
    assert!(state.manager_allows_surface_map(win));
}

#[test]
fn x11_maximize_callbacks_reuse_the_shared_maximize_request() {
    let (mut state, pending_events) = headless_state();
    let win = WindowId::from_raw(71);
    state.x11_surface_to_window.insert(0x1234, win);

    state.request_x11_maximize(0x1234, true);
    state.request_x11_maximize(0x1234, false);
    state.request_x11_maximize(0x9999, true);

    let events = pending_events
        .lock()
        .expect("pending event lock")
        .drain(..)
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 2, "an unknown X11 id must not emit an event");
    assert!(matches!(
        events[0],
        BackendEvent::WindowMaximizeRequest { window, action: NetWmAction::Add, axes, source: _ }
            if window == win && axes == MaximizeAxes::BOTH
    ));
    assert!(matches!(
        events[1],
        BackendEvent::WindowMaximizeRequest { window, action: NetWmAction::Remove, axes, source: _ }
            if window == win && axes == MaximizeAxes::BOTH
    ));
    assert!(
        state.xdg_state_reply_owed.is_empty(),
        "XWayland has no xdg configure to owe"
    );

    state
        .set_window_maximized(win, MaximizeAxes::BOTH)
        .expect("publishing without surfaces only updates the cache");
    assert_eq!(state.window_maximized.get(&win), Some(&MaximizeAxes::BOTH));
    assert!(state.has_window_net_state(win, NetWmState::MaximizedVert));
    assert!(state.has_window_net_state(win, NetWmState::MaximizedHorz));
    assert!(!state.has_x11_net_state(win, NetWmState::MaximizedVert));
}

#[test]
fn per_axis_net_state_writes_merge_through_the_maximize_cache() {
    let (mut state, _pending_events) = headless_state();
    let win = WindowId::from_raw(81);

    for (flag, on, expected) in [
        (NetWmState::MaximizedVert, true, Some(MaximizeAxes::VERT)),
        (NetWmState::MaximizedHorz, true, Some(MaximizeAxes::BOTH)),
        (NetWmState::MaximizedVert, false, Some(MaximizeAxes::HORZ)),
        (NetWmState::MaximizedHorz, false, None),
    ] {
        state
            .set_window_net_state(win, flag, on)
            .expect("per-axis maximize write");
        assert_eq!(
            state.window_maximized.get(&win).copied(),
            expected,
            "after {flag:?} = {on}"
        );
        assert_eq!(state.has_window_net_state(win, flag), on);
    }

    state.window_maximized.insert(win, MaximizeAxes::VERT);
    state
        .set_window_net_state(win, NetWmState::Above, true)
        .expect("non-maximize write");
    assert_eq!(
        state.window_maximized.get(&win),
        Some(&MaximizeAxes::VERT),
        "other atoms must leave the maximize cache alone"
    );
}

// Udev completes protocol bookkeeping inline. Both nested hosts do it in
// finish_dispatch, even on frames that skip the optional policy update.
fn after_wayland_event_drain() -> [(&'static str, &'static str); 3] {
    let nested = production(include_str!("../wayland_nested/updates.rs"))
        .split_once("fn finish_dispatch(")
        .expect("shared nested dispatch")
        .1
        .split_once("\n}")
        .expect("end of shared nested dispatch")
        .0;
    [
        ("wayland_udev", include_str!("backend.rs")),
        ("wayland_x11", include_str!("../wayland_x11/backend.rs")),
        ("wayland_winit", include_str!("../wayland_winit/backend.rs")),
    ]
    .map(|(name, source)| {
        let run = production(source)
            .split_once("fn run(&mut self, handler: &mut dyn EventHandler)")
            .unwrap_or_else(|| panic!("{name}: Backend::run"))
            .1
            .split_once("\n    }")
            .expect("end of Backend::run")
            .0;
        let after = run
            .rsplit_once("handler.handle_event(self, ev)?")
            .unwrap_or_else(|| panic!("{name}: the run loop drains pending events"))
            .1;
        if name == "wayland_udev" {
            return (name, after);
        }
        let before_update = after
            .split_once("updates.run_if_due(")
            .unwrap_or_else(|| panic!("{name}: nested policy update"))
            .0;
        assert!(
            before_update.contains("nested::finish_dispatch(self.state.get_mut(), &self.scene)"),
            "{name}: complete every dispatch after draining events and before policy maintenance"
        );
        (name, nested)
    })
}

#[test]
fn every_wayland_run_loop_flushes_owed_xdg_state_replies() {
    let configure_send = format!("{}(", "send_toplevel_configure");
    for (name, after) in after_wayland_event_drain() {
        assert!(
            after.contains("flush_owed_xdg_state_replies()"),
            "{name}: pay owed xdg replies after policy saw the queued requests"
        );
    }

    // Both hosts must go through the shared size/state transaction.
    for (name, source) in [
        ("udev", include_str!("backend.rs")),
        ("nested", include_str!("../wayland_nested/window.rs")),
    ] {
        let configure = source
            .split_once("impl WindowOps for ")
            .unwrap()
            .1
            .split_once("fn configure(")
            .unwrap()
            .1
            .split_once("\n    fn ")
            .unwrap()
            .0;
        assert!(
            configure.contains("configure_policy_window("),
            "{name}: WindowOps::configure must use the shared transaction"
        );
    }
    let transaction = include_str!("state.rs")
        .split_once("fn configure_policy_window(")
        .unwrap()
        .1
        .split_once("\n    }")
        .unwrap()
        .0;
    assert!(
        transaction.contains(&configure_send),
        "the transaction must send pending xdg state"
    );
}

/// The interfaces a fresh client is advertised by a state initialized the
/// way a backend with (`true`) or without (`false`) the DRM/KMS output
/// pipeline initializes it.
fn advertised_interfaces(drm_output_pipeline: bool) -> Vec<String> {
    let event_loop: EventLoop<'static, JwmWaylandState> =
        EventLoop::try_new().expect("create test event loop");
    let mut display = Display::<JwmWaylandState>::new().expect("create test display");
    let (flush_tx, _flush_rx) = channel::channel();
    let (mut state, _) = JwmWaylandState::init(
        &display.handle(),
        event_loop.handle(),
        Arc::new(Mutex::new(VecDeque::new())),
        flush_tx,
        Arc::new(AtomicBool::new(false)),
        "globals-test-seat".to_owned(),
        false,
        drm_output_pipeline,
    )
    .expect("initialize headless Wayland state");
    let (server, mut peer) = UnixStream::pair().expect("create Wayland socket pair");
    display
        .handle()
        .insert_client(server, Arc::new(JwmClientState::default()))
        .expect("insert raw Wayland client");
    // wl_display.get_registry(new_id=2), then sync(new_id=3) as the end marker.
    let mut discovery = wire_message(1, 1, &wire_u32(2));
    discovery.extend_from_slice(&wire_message(1, 0, &wire_u32(3)));
    peer.write_all(&discovery).expect("send registry request");
    display
        .dispatch_clients(&mut state)
        .expect("dispatch registry request");
    display.flush_clients().expect("flush registry events");
    discover_globals(&mut peer)
        .into_iter()
        .map(|(_, interface, _)| interface)
        .collect()
}

#[test]
fn output_control_is_advertised_only_with_a_kms_pipeline() {
    let nested = advertised_interfaces(false);
    let kms = advertised_interfaces(true);
    let config = crate::config::CONFIG.load();
    let behavior = config.behavior();
    for (interface, enabled) in [
        (
            "zwlr_output_manager_v1",
            behavior.wayland_enable_output_management,
        ),
        (
            "zwlr_output_power_manager_v1",
            behavior.wayland_enable_output_power,
        ),
    ] {
        assert!(
            !nested.iter().any(|candidate| candidate == interface),
            "the nested backend cannot service {interface}"
        );
        if enabled {
            assert!(
                kms.iter().any(|candidate| candidate == interface),
                "the DRM/KMS backend advertises {interface} when enabled"
            );
        }
    }
}

/// `source` with everything from its first `#[cfg(test)]` on removed, so a
/// pin cannot be satisfied by a test's own needle.
fn production(source: &str) -> &str {
    source
        .split_once("#[cfg(test)]")
        .map_or(source, |(code, _)| code)
}

#[test]
fn every_wayland_run_loop_syncs_foreign_toplevel_outputs() {
    for (name, after) in after_wayland_event_drain() {
        assert!(
            after.contains("sync_foreign_toplevel_outputs()"),
            "{name}: taskbar handles must follow windows to their outputs"
        );
    }
}

#[test]
fn every_wayland_backend_confirms_session_locks_from_presented_frames() {
    let note = format!("{}(", "note_locked_frame_presented");
    // The DRM path confirms from the page flip of a locked frame.
    let kms = production(include_str!("../udev_kms.rs"));
    let notifier = production(include_str!("../kms_cards.rs"))
        .split_once("DrmEvent::VBlank(crtc) =>")
        .expect("DRM notifier callback")
        .1;
    let notifier = notifier
        .split_once("DrmEvent::Error")
        .map_or(notifier, |(arm, _)| arm);
    assert!(
        notifier.contains("take_presented_locked_frames()") && notifier.contains(&note),
        "the vblank handler must report presented locked frames"
    );
    assert!(
        kms.contains("(output.card, output.crtc) == (card, crtc)"),
        "one GPU cannot confirm another GPU's lock frame"
    );
    assert!(
        kms.contains("frame_pending_lock_epoch.take()")
            && kms.contains("state.session_locked.then_some(state.session_lock_epoch)"),
        "a queued frame must remember whether it was rendered locked"
    );
    // The nested paths confirm once the host took the frame.
    for (name, source, submit) in [
        (
            "wayland_x11",
            include_str!("../wayland_x11/backend.rs"),
            "self.x11_surface.submit()",
        ),
        (
            "wayland_winit",
            include_str!("../wayland_winit/backend.rs"),
            "self.winit_backend.submit(",
        ),
    ] {
        let render = production(source)
            .split_once("fn render_if_needed(&mut self)")
            .unwrap_or_else(|| panic!("{name}: render_if_needed"))
            .1;
        let render = render
            .split_once("\n    pub fn new(")
            .map_or(render, |(body, _)| body);
        let submit_at = render
            .find(submit)
            .unwrap_or_else(|| panic!("{name}: the frame is submitted"));
        let note_at = render
            .find(&note)
            .unwrap_or_else(|| panic!("{name}: a presented locked frame confirms the lock"));
        assert!(
            submit_at < note_at,
            "{name}: only a submitted frame can confirm the lock"
        );
        assert!(
            render.contains("self.lock_shield_id.clone()"),
            "{name}: a locked frame draws the opaque shield"
        );
    }
}

#[test]
fn managed_xwayland_windows_reach_foreign_toplevel_managers() {
    let source = super::production_state_source();
    let xwm = source
        .split_once("impl XwmHandler for JwmWaylandState")
        .expect("XwmHandler impl")
        .1;
    let body = |name: &str| {
        let start = xwm
            .split_once(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("XwmHandler::{name}"))
            .1;
        start
            .split_once("\n    fn ")
            .map_or(start, |(body, _)| body)
    };
    assert!(
        body("map_window_request").contains("announce_new_toplevel("),
        "a managed X11 window must be announced to taskbars"
    );
    assert!(
        !body("mapped_override_redirect_window").contains("announce_new_toplevel("),
        "override-redirect menus and tooltips are not toplevels"
    );
    for name in ["unmapped_window", "destroyed_window"] {
        assert!(
            body(name).contains("ftm.remove_window(win_id)"),
            "{name} must send `closed` for the X11 window"
        );
    }
    let property = body("property_notify");
    assert!(property.contains("ftm.update_title(") && property.contains("ftm.update_app_id("));
}

#[test]
fn every_wayland_property_ops_has_get_window_pid() {
    let method = format!("fn {}(", "get_window_pid");
    let helper = format!(".{}(win)", "get_window_pid");
    for (name, source, implementation) in [
        (
            "wayland_udev",
            include_str!("backend.rs"),
            "WaylandPropertyOps",
        ),
        (
            "nested",
            include_str!("../wayland_nested/window.rs"),
            "PolicyOps",
        ),
    ] {
        let ops = production(source)
            .split_once(&format!("impl PropertyOps for {implementation}"))
            .unwrap_or_else(|| panic!("{name}: PropertyOps impl"))
            .1;
        let body = ops
            .split_once(&method)
            .unwrap_or_else(|| panic!("{name}: {implementation} must override get_window_pid"))
            .1;
        let body = body.split_once("\n    fn ").map_or(body, |(body, _)| body);
        assert!(
            body.contains(&helper),
            "{name}: get_window_pid must ask JwmWaylandState"
        );
    }
    let state = super::production_state_source();
    assert!(
        state.contains("fn get_window_pid(&self, win: WindowId)")
            && state.contains("x11.pid()")
            && state.contains("get_credentials("),
        "shared helper must cover XWayland _NET_WM_PID and xdg peer credentials"
    );
}

#[test]
fn every_wayland_backend_publishes_monitors_to_workspace_managers() {
    let sync_call = format!(".{}(monitors)", "sync_workspace_monitors");
    for (name, source) in [
        ("wayland_udev", include_str!("backend.rs")),
        ("wayland_x11", include_str!("../wayland_x11/backend.rs")),
        ("wayland_winit", include_str!("../wayland_winit/backend.rs")),
    ] {
        let set_monitors = production(source)
            .split_once("fn compositor_set_monitors(")
            .unwrap_or_else(|| panic!("{name}: compositor_set_monitors"))
            .1;
        let body = set_monitors
            .split_once("\n    fn ")
            .map_or(set_monitors, |(body, _)| body);
        assert!(
            body.contains(&sync_call),
            "{name}: taskbars must follow monitor and tag changes"
        );
    }
}

#[test]
fn status_bar_layer_receives_pointer_on_offset_outputs() {
    use crate::backend::wayland_udev::image_copy_capture::wire_test_client::{Server, test_output};
    use smithay::output::Scale;
    use std::os::fd::AsRawFd;

    for (x, y, scale) in [
        (0, 0, Scale::Integer(1)),
        (1920, 0, Scale::Integer(1)),
        (-800, 120, Scale::Integer(2)),
        (0, -600, Scale::Integer(1)),
        (240, -300, Scale::Fractional(1.25)),
    ] {
        let mut server = Server::new();
        let output = test_output("bar-output");
        output.change_current_state(None, None, Some(scale), Some((x, y).into()));
        let scale = scale.fractional_scale();
        if (x, y) != (0, 0) {
            server.state.outputs.push(test_output("primary"));
        }
        server.state.outputs.push(output);
        // With no explicit wl_output, a pointer in the far corner of
        // this 64x48 head must still choose it at fractional and 2x scale.
        server.state.pointer_location = (f64::from(x + 58), f64::from(y + 38)).into();
        let mut client = server.connect();
        let compositor = client.bind("wl_compositor", 4);
        let shell = client.bind("zwlr_layer_shell_v1", 1);
        let shm = client.bind("wl_shm", 1);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let layer = client.new_id();
        // get_layer_surface(surface, output=null, layer=top, namespace="bar")
        client.request(
            shell,
            0,
            &[layer, surface, 0, 2, 4, u32::from_ne_bytes(*b"bar\0")],
        );
        client.request(layer, 0, &[20, 8]); // set_size
        client.request(layer, 1, &[5]); // anchor top + left
        client.request(layer, 3, &[3, 0, 0, 5]); // margin top/right/bottom/left
        client.request(surface, 6, &[]); // initial commit
        server.roundtrip();
        let serial = client
            .events()
            .into_iter()
            .find(|event| event.sender == layer && event.opcode == 0)
            .expect("layer configure")
            .args[0];
        client.request(layer, 6, &[serial]); // ack_configure

        let fd = nix::sys::memfd::memfd_create(c"bar-hit-test", nix::sys::memfd::MFdFlags::empty())
            .unwrap();
        nix::unistd::ftruncate(&fd, 20 * 8 * 4).unwrap();
        let pool = client.new_id();
        client.request_with_fd_args(shm, 0, &[pool, 20 * 8 * 4], fd.as_raw_fd());
        let buffer = client.new_id();
        client.request(pool, 0, &[buffer, 0, 20, 8, 20 * 4, 0]);
        client.request(surface, 1, &[buffer, 0, 0]); // attach
        client.request(surface, 6, &[]);
        // The fd transfer splits the socket stream; dispatch again to
        // consume the attach/commit requests after the pool creation.
        server.roundtrip();
        server.roundtrip();
        assert!(
            !client
                .events()
                .iter()
                .any(|event| event.sender == 1 && event.opcode == 0),
            "Wayland protocol error"
        );

        let (&window, (bar_surface, _)) = server
            .state
            .layer_surfaces
            .iter()
            .next()
            .expect("mapped bar");
        let geometry = server.state.window_geometry[&window];
        assert_eq!((geometry.x, geometry.y), (x + 5, y + 3));
        assert_eq!((geometry.w, geometry.h), (20, 8));
        // Layer configure and margins remain logical. The pointer travels
        // in upright pixels, including past the old 32 px edge at 2x.
        let left = f64::from(x) + (5.0 * scale).round();
        let top = f64::from(y) + (3.0 * scale).round();
        for (u, v) in [(2.5, 2.5), (17.5, 6.5)] {
            let point = (left + u * scale, top + v * scale).into();
            let (_, hit, origin) = server.state.surface_under(point).unwrap_or_else(|| {
                panic!("missing layer at {point:?} scale={scale} geometry={geometry:?}")
            });
            assert_eq!(&hit, bar_surface);
            let local = point - origin;
            assert_eq!((local.x, local.y), (u, v));
        }
        for miss in [
            (left - 1.0, top),
            (left + 20.0 * scale, top),
            (left, top + 8.0 * scale),
        ] {
            assert!(server.state.surface_under(miss.into()).is_none());
        }
    }
}

#[test]
fn monitor_lock_shades_hide_clients_from_input_routing() {
    use crate::backend::api::MonitorShade;
    use crate::backend::wayland_udev::image_copy_capture::wire_test_client::{Server, test_output};
    use std::os::fd::AsRawFd;

    let mut server = Server::new();
    server.state.outputs.push(test_output("shaded"));
    server.state.pointer_location = (1.0, 1.0).into();
    let mut client = server.connect();
    let compositor = client.bind("wl_compositor", 4);
    let shell = client.bind("zwlr_layer_shell_v1", 1);
    let shm = client.bind("wl_shm", 1);
    let surface = client.new_id();
    client.request(compositor, 0, &[surface]);
    let layer = client.new_id();
    // get_layer_surface(surface, output=null, layer=top, namespace="bar")
    client.request(
        shell,
        0,
        &[layer, surface, 0, 2, 4, u32::from_ne_bytes(*b"bar\0")],
    );
    client.request(layer, 0, &[20, 8]); // set_size
    client.request(layer, 1, &[5]); // anchor top + left
    client.request(surface, 6, &[]); // initial commit
    server.roundtrip();
    let serial = client
        .events()
        .into_iter()
        .find(|event| event.sender == layer && event.opcode == 0)
        .expect("layer configure")
        .args[0];
    client.request(layer, 6, &[serial]); // ack_configure
    let fd = nix::sys::memfd::memfd_create(c"shade-hit-test", nix::sys::memfd::MFdFlags::empty())
        .unwrap();
    nix::unistd::ftruncate(&fd, 20 * 8 * 4).unwrap();
    let pool = client.new_id();
    client.request_with_fd_args(shm, 0, &[pool, 20 * 8 * 4], fd.as_raw_fd());
    let buffer = client.new_id();
    client.request(pool, 0, &[buffer, 0, 20, 8, 20 * 4, 0]);
    client.request(surface, 1, &[buffer, 0, 0]); // attach
    client.request(surface, 6, &[]);
    server.roundtrip();
    server.roundtrip();

    let bar_surface = server
        .state
        .layer_surfaces
        .values()
        .next()
        .expect("mapped bar")
        .0
        .clone();
    let point = (5.0, 4.0).into();
    let hit = |server: &Server| server.state.surface_under(point).map(|(_, hit, _)| hit);
    assert_eq!(hit(&server).as_ref(), Some(&bar_surface));

    // Give the client hover focus, then shade its output under the resting
    // pointer: the hidden client must lose the pointer at once, because a
    // wheel event does not move the pointer and would otherwise scroll it.
    let pointer = server.state.seat.get_pointer().expect("seat pointer");
    let focus = server
        .state
        .surface_under(point)
        .map(|(_, hit, origin)| (hit, origin));
    pointer.motion(
        &mut server.state,
        focus,
        &smithay::input::pointer::MotionEvent {
            location: point,
            serial: smithay::utils::SERIAL_COUNTER.next_serial(),
            time: smithay::backend::input::InputTime::from_millis(0),
        },
    );
    pointer.frame(&mut server.state);
    server.state.pointer_location = point;
    assert_eq!(pointer.current_focus().as_ref(), Some(&bar_surface));

    let shade = MonitorShade::new(1, 0, 0, 64, 48).unwrap();
    server.state.set_monitor_shades(&[shade]);
    assert_eq!(hit(&server), None, "nothing under a shade receives presses");
    assert!(server.state.popup_surface_under(point).is_none());
    assert!(server.state.hit_test(point).is_none());
    assert_eq!(
        pointer.current_focus(),
        None,
        "hover focus left the hidden client"
    );

    // A shade elsewhere leaves this output's clients reachable, and lifting
    // the shade restores them.
    let elsewhere = MonitorShade::new(2, 64, 0, 64, 48).unwrap();
    server.state.set_monitor_shades(&[elsewhere]);
    assert_eq!(hit(&server).as_ref(), Some(&bar_surface));
    server.state.set_monitor_shades(&[shade]);
    assert_eq!(hit(&server), None);
    server.state.set_monitor_shades(&[]);
    assert_eq!(hit(&server).as_ref(), Some(&bar_surface));
}

#[cfg(feature = "backend-wayland-nested")]
#[test]
fn nested_exit_geometry_is_visual_only_and_retired_with_owner() {
    let (mut state, _) = headless_state();
    let term = WindowId::from_raw(1001);
    let other = WindowId::from_raw(1002);
    let dock = WindowId::from_raw(1003);
    state.window_stack = vec![term, dock, other];
    state.mapped_windows.extend([term, dock, other]);
    state
        .window_type_overrides
        .insert(dock, vec![WindowType::Dock]);
    state.window_geometry.insert(
        term,
        Geometry {
            x: -2000,
            y: 20,
            w: 400,
            h: 300,
            border: 2,
        },
    );
    let visual = Geometry {
        x: 100,
        y: -40,
        w: 400,
        h: 300,
        border: 2,
    };
    state.set_nested_terminal_exit(Some((term, visual)));
    assert_eq!(state.window_geometry[&term].x, -2000);
    assert_eq!(state.nested_drawing_geometry(term).unwrap().x, 100);
    assert_eq!(state.nested_drawing_order(), vec![dock, term, other]);
    assert_eq!(state.window_stack, vec![term, dock, other]);
    state.session_locked = true;
    assert_eq!(state.nested_drawing_geometry(term).unwrap().x, -2000);
    assert_eq!(state.nested_drawing_order(), vec![other, dock, term]);
    state.session_locked = false;
    state.set_nested_terminal_exit(None);
    assert_eq!(state.nested_drawing_geometry(term).unwrap().x, -2000);
    state.set_nested_terminal_exit(Some((term, visual)));
    state.retire_window_geometry(term);
    assert!(state.terminal_exit_visual.is_none());
    assert!(state.nested_drawing_geometry(term).is_none());
}
