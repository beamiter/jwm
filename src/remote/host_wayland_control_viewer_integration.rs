//! Owned native control viewer -> authenticated TCP -> one original surface.
//! Both Wayland displays and every input resource belong to this fixture.
//! Presentation feedback is emitted only after production GL pixel readback;
//! this is not a physical input, DRM page-flip or external desktop assertion.
use super::*;
use crate::backend::wayland_udev::{
    image_copy_capture::wire_test_client::Client, remote_control, remote_keyboard, remote_pointer,
};
use crate::remote::{
    client::{ClientOptions, run_client},
    connect_toggle::{ConnectToggle, ControlState},
    engine::WaylandInputState,
    host,
    viewer_backend::{ViewerBackend, with_wayland_control_observer, with_wayland_test_stream},
    wayland_capture::WaylandCapture,
    wayland_viewer::{with_wayland_control_frame_observer, with_wayland_control_scroll_observer},
    window_size::WindowSize,
};
use smithay::backend::renderer::utils::CommitCounter;
use smithay::reexports::{
    wayland_protocols::xdg::shell::server::xdg_toplevel::State as TopState,
    wayland_server::protocol::{
        wl_keyboard::{KeyState, WlKeyboard},
        wl_pointer::{Axis, AxisSource, ButtonState, WlPointer},
    },
};
use smithay::{backend::input::InputTime, input::pointer::MotionEvent, utils::SERIAL_COUNTER};
use std::{
    fs::File,
    io::Write,
    os::fd::AsRawFd,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
const KEY: [u8; 32] = [0x79; 32];
const SW: u32 = 200;
const SH: u32 = 150;
const VW: u32 = 400;
const VH: u32 = 300;
struct Stop(Arc<AtomicBool>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
fn options(scroll: bool, horizontal_scroll: bool) -> host::HostOptions {
    host::HostOptions {
        max_control_duration: Default::default(),
        frame_limits: Default::default(),
        listen: "127.0.0.1:0".into(),
        key: crate::remote::key::KeySource::Bytes(KEY.to_vec()),
        display: None,
        wayland_select: true,
        wayland_popups: false,
        wayland_resize_follow: false,
        wayland_display: None,
        fps: 30,
        jpeg_quality: 90,
        jpeg_quality_floor: 90,
        fixed_jpeg_quality: true,
        max_width: 0,
        capture_source: Default::default(),
        capture_area: crate::remote::x11_capture::CaptureArea::Root,
        shared_sources: Vec::new(),
        scaling: Default::default(),
        allow_lan: false,
        allow_input: false,
        allow_window_resize: false,
        allow_wayland_keyboard: false,
        allow_wayland_pointer: false,
        allow_wayland_scroll: scroll,
        allow_wayland_horizontal_scroll: horizontal_scroll,
        allow_wayland_popup_pointer: false,
        allow_wayland_control: true,
        allow_wayland_gestures: false,
        allow_resumable_control: false,
        allow_wayland_text: false,
        allow_static_lossless: false,
        scroll_copy: false,
        allow_clipboard: false,
        clipboard_mode: Default::default(),
        clipboard_direction: Default::default(),
        clipboard_file_limit: 0,
        once: true,
        stats_json: false,
    }
}
fn bind_inputs(server: &mut Server, app: &mut App, version: u32) -> (u32, u32) {
    let seat = app.client.bind("wl_seat", version);
    let pointer = app.client.new_id();
    app.client.request(seat, 0, &[pointer]);
    let keyboard = app.client.new_id();
    app.client.request(seat, 1, &[keyboard]);
    server.roundtrip();
    server.roundtrip();
    app.client.events();
    (pointer, keyboard)
}
fn focus(server: &mut Server, app: &App) {
    let surface = server.state.surface_for_window(app.window).unwrap();
    server
        .state
        .set_keyboard_focus(Some(surface.clone()), SERIAL_COUNTER.next_serial());
    let pointer = server.state.seat.get_pointer().unwrap();
    pointer.motion(
        &mut server.state,
        Some((surface, (0.0, 0.0).into())),
        &MotionEvent {
            location: (5.0, 5.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: InputTime::now(),
        },
    );
    pointer.frame(&mut server.state);
    server.roundtrip();
    server.roundtrip();
}
/// Use the same complete canonical map on both owned compositors, not whatever
/// happens to be installed/configured on a developer's current desktop.
fn install_keymaps(native: &mut Server, local: &mut Server) -> u32 {
    let context = xkbcommon::xkb::Context::new(xkbcommon::xkb::CONTEXT_NO_FLAGS);
    let keymap = xkbcommon::xkb::Keymap::new_from_names(
        &context,
        "",
        "",
        "us",
        "",
        None,
        xkbcommon::xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .unwrap();
    let mask = 1u32
        .checked_shl(keymap.mod_get_index(xkbcommon::xkb::MOD_NAME_SHIFT))
        .unwrap();
    let map = keymap.get_as_string(xkbcommon::xkb::KEYMAP_FORMAT_TEXT_V1);
    for server in [native, local] {
        server
            .state
            .seat
            .get_keyboard()
            .unwrap()
            .set_keymap_from_string(&mut server.state, map.clone())
            .unwrap();
    }
    mask
}
#[derive(Default, Debug)]
struct Recipient {
    pointer_actions: Vec<(u16, Vec<u32>)>,
    pointer_wire: Vec<(u16, Vec<u32>)>,
    keys: Vec<(u32, u32)>,
    keyboard_wire: Vec<(u16, Vec<u32>)>,
}
impl Recipient {
    fn collect(&mut self, app: &mut App, pointer: u32, keyboard: u32) {
        for event in app.client.events() {
            assert!(
                !(event.sender == 1 && event.opcode == 0),
                "owned wl_display error"
            );
            if event.sender == pointer {
                if matches!(event.opcode, 2..=4) {
                    self.pointer_actions
                        .push((event.opcode, event.args.clone()));
                }
                self.pointer_wire.push((event.opcode, event.args));
            } else if event.sender == keyboard && matches!(event.opcode, 1..=4) {
                if event.opcode == 3 {
                    assert_eq!(event.args.len(), 4);
                    self.keys.push((event.args[2], event.args[3]));
                }
                self.keyboard_wire.push((event.opcode, event.args));
            }
        }
    }
    fn assert_no_input(&self) {
        self.assert_no_input_for("unselected");
    }
    fn assert_no_input_for(&self, recipient: &str) {
        assert!(
            self.pointer_wire.is_empty(),
            "{recipient} pointer received {self:?}"
        );
        assert!(
            self.keyboard_wire.is_empty(),
            "{recipient} keyboard received {self:?}"
        );
    }
}
fn shm(s: &mut Server, c: &mut Client, color: [u8; 4], w: u32, h: u32) -> (u32, File) {
    let shm = c.bind("wl_shm", 1);
    let fd = nix::sys::memfd::memfd_create(
        c"owned-control-pixels",
        nix::sys::memfd::MFdFlags::MFD_CLOEXEC,
    )
    .unwrap();
    nix::unistd::ftruncate(&fd, i64::from(w * h * 4)).unwrap();
    let mut file = File::from(fd);
    file.write_all(&color.repeat((w * h) as usize)).unwrap();
    let pool = c.new_id();
    c.request_with_fd_args(shm, 0, &[pool, w * h * 4], file.as_raw_fd());
    let buffer = c.new_id();
    c.request(pool, 0, &[buffer, 0, w, h, w * 4, 0]);
    s.roundtrip();
    s.roundtrip();
    (buffer, file)
}
struct Readback {
    size: (u32, u32),
    client: Client,
    session: u32,
}
impl Readback {
    fn new(s: &mut Server, size: (u32, u32)) -> Self {
        let mut c = s.connect();
        let list = c.bind("ext_foreign_toplevel_list_v1", 1);
        let sources = c.bind("ext_foreign_toplevel_image_capture_source_manager_v1", 1);
        let manager = c.bind("ext_image_copy_capture_manager_v1", 1);
        s.roundtrip();
        s.roundtrip();
        let handle = c
            .events()
            .into_iter()
            .find(|e| e.sender == list && e.opcode == 0)
            .unwrap()
            .args[0];
        let source = c.new_id();
        c.request(sources, 0, &[source, handle]);
        let session = c.new_id();
        c.request(manager, 0, &[session, source, 0]);
        s.roundtrip();
        s.roundtrip();
        assert!(
            c.events()
                .iter()
                .any(|e| e.sender == session && e.opcode == 0 && e.args == [size.0, size.1])
        );
        Self {
            client: c,
            session,
            size,
        }
    }
    fn pixels(&mut self, s: &mut Server, gl: &mut HeadlessSmithayGles) -> Vec<u8> {
        self.sample(s, gl)
            .expect("production GL readback source is still live")
    }

    fn sample(&mut self, s: &mut Server, gl: &mut HeadlessSmithayGles) -> Option<Vec<u8>> {
        let (buffer, mut file) = shm(s, &mut self.client, [0x5a; 4], self.size.0, self.size.1);
        let frame = self.client.new_id();
        self.client.request(self.session, 0, &[frame]);
        self.client.request(frame, 1, &[buffer]);
        self.client.request(frame, 3, &[]);
        s.roundtrip();
        s.roundtrip();
        fulfill_test_toplevel_capture(
            &mut gl.renderer,
            &mut None,
            &s.state,
            s.state.image_capture_pending.as_ref().unwrap(),
        );
        s.roundtrip();
        s.roundtrip();
        let events = self.client.events();
        self.client.request(frame, 0, &[]);
        s.roundtrip();
        // ext_image_copy_capture_frame_v1.failed(stopped)
        if events
            .iter()
            .any(|e| e.sender == frame && e.opcode == 4 && e.args == [2])
        {
            return None;
        }
        assert!(
            events.iter().any(|e| e.sender == frame && e.opcode == 3),
            "production GL readback at {:?} did not become ready: {:?}",
            self.size,
            events
                .iter()
                .filter(|e| e.sender == frame)
                .map(|e| (e.opcode, &e.args))
                .collect::<Vec<_>>()
        );
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut pixels = Vec::new();
        file.read_to_end(&mut pixels).unwrap();
        assert_eq!(pixels.len(), (self.size.0 * self.size.1 * 4) as usize);
        Some(pixels)
    }
}
type ProofFixtureConfig = Option<(bool, bool, bool, Arc<host::ProofDeltaProbe>)>;
type ResumableAckBarrier = (mpsc::SyncSender<()>, mpsc::Receiver<()>);
type FixtureConfig = (
    ProofFixtureConfig,
    FixtureLayout,
    (bool, bool),
    Option<ResumableAckBarrier>,
    bool,               // explicit local JWM seamless input contract
    Option<(u32, u16)>, // actual native advertised version and exact duration
);

#[derive(Clone, Copy)]
struct FixtureLayout {
    source: (u32, u32),
    viewer: (u32, u32),
    lossless: (bool, bool),
    managed: bool,
}
impl Default for FixtureLayout {
    fn default() -> Self {
        Self {
            source: (SW, SH),
            viewer: (VW, VH),
            lossless: (false, false),
            managed: false,
        }
    }
}
type RepairObservation = Arc<
    Mutex<
        Vec<(
            &'static str,
            Option<crate::remote::control_repair_wire::Token>,
            u64,
            usize,
        )>,
    >,
>;

struct Harness {
    seamless: bool,
    handoff_suppressed: std::collections::HashSet<u32>,
    identified_viewer: Option<WlSurface>,
    hold_visual_repair: bool,
    layout: FixtureLayout,
    controller: Option<Arc<ControlState>>,
    repair_observation: RepairObservation,
    control_lifetime: Arc<Mutex<Option<(Instant, Instant)>>>,
    resumable_commands: Arc<Mutex<std::collections::VecDeque<bool>>>,
    resumable_acks: Arc<Mutex<Vec<crate::remote::resumable_control::Record>>>,
    purposes: Arc<Mutex<Vec<(u64, crate::remote::source_wire::FramePurpose)>>>,
    native: Server,
    local: Server,
    target: App,
    other: App,
    target_pointer: u32,
    target_keyboard: u32,
    other_pointer: u32,
    other_keyboard: u32,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    held_on_enter: bool,
    shift_mask: u32,
    feedback: Vec<PresentationFeedbackCallback>,
    readback: Option<Readback>,
    received: Recipient,
    unexpected: Recipient,
    blue_presented: bool,
    presentations: u64,
    presented_sequence: Option<u64>,
    presented_commit: Option<CommitCounter>,
    frames: Arc<Mutex<(Option<u64>, Option<u64>)>>,
    ready: Arc<Mutex<Option<u64>>>,
    scroll_frames: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    _stop: Stop,
    client_done: mpsc::Receiver<Result<(), String>>,
    host_done: mpsc::Receiver<crate::remote::RemoteResult<()>>,
    client: Option<thread::JoinHandle<()>>,
    host: Option<thread::JoinHandle<()>>,
}
impl Harness {
    fn configure_viewer(&mut self, size: (u32, u32)) {
        let (&window, top) = self.local.state.toplevels.iter().next().unwrap();
        let geometry = self.local.state.window_geometry.get_mut(&window).unwrap();
        (geometry.w, geometry.h) = size;
        top.with_pending_state(|state| state.size = Some((size.0 as i32, size.1 as i32).into()));
        top.send_configure();
        self.layout.viewer = size;
        self.readback = None;
    }

    fn close_managed(&mut self, gl: &mut HeadlessSmithayGles) {
        self.controller.as_ref().unwrap().close();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut client = None;
        let mut host = None;
        while client.is_none() || host.is_none() {
            self.tick(gl, true);
            client = client.or_else(|| self.client_done.try_recv().ok());
            host = host.or_else(|| self.host_done.try_recv().ok());
            assert!(
                Instant::now() < deadline,
                "managed viewer or host did not disconnect"
            );
            thread::sleep(Duration::from_millis(1));
        }
        client.unwrap().unwrap();
        host.unwrap().unwrap();
        self.client.take().unwrap().join().unwrap();
        self.host.take().unwrap().join().unwrap();
    }

    fn new(gl: &mut HeadlessSmithayGles, held_on_enter: bool) -> Self {
        Self::new_with_scroll(gl, held_on_enter, false, false, 7)
    }
    fn new_with_scroll(
        gl: &mut HeadlessSmithayGles,
        held_on_enter: bool,
        host_scroll: bool,
        viewer_scroll: bool,
        recipient_version: u32,
    ) -> Self {
        Self::new_with_scroll_permissions(
            gl,
            held_on_enter,
            (host_scroll, false),
            (viewer_scroll, false),
            recipient_version,
        )
    }
    fn new_with_input_wake(
        gl: &mut HeadlessSmithayGles,
        held_on_enter: bool,
        enabled: bool,
        probe: Arc<host::InputWakeProbe>,
    ) -> Self {
        Self::new_with_wake_config(
            gl,
            held_on_enter,
            (false, false),
            (false, false),
            7,
            Some((enabled, probe)),
            None,
        )
    }
    fn new_with_scroll_permissions(
        gl: &mut HeadlessSmithayGles,
        held_on_enter: bool,
        host_scroll: (bool, bool),
        viewer_scroll: (bool, bool),
        recipient_version: u32,
    ) -> Self {
        Self::new_with_wake_config(
            gl,
            held_on_enter,
            host_scroll,
            viewer_scroll,
            recipient_version,
            None,
            None,
        )
    }
    fn new_with_proof_keyframes(
        gl: &mut HeadlessSmithayGles,
        held_on_enter: bool,
        legacy: bool,
        probe: Arc<host::ProofDeltaProbe>,
    ) -> Self {
        // Preserve the production ACK wake policy for all existing callers.
        Self::new_with_proof_policy(gl, held_on_enter, legacy, true, probe)
    }
    fn new_with_proof_policy(
        gl: &mut HeadlessSmithayGles,
        held_on_enter: bool,
        legacy_keyframe: bool,
        ack_wake: bool,
        probe: Arc<host::ProofDeltaProbe>,
    ) -> Self {
        Self::new_with_proof_schedule(gl, held_on_enter, legacy_keyframe, ack_wake, false, probe)
    }
    fn new_with_proof_schedule(
        gl: &mut HeadlessSmithayGles,
        held_on_enter: bool,
        legacy_keyframe: bool,
        ack_wake: bool,
        legacy_retained_slots: bool,
        probe: Arc<host::ProofDeltaProbe>,
    ) -> Self {
        Self::new_with_wake_config(
            gl,
            held_on_enter,
            (false, false),
            (false, false),
            7,
            None,
            Some((legacy_keyframe, ack_wake, legacy_retained_slots, probe)),
        )
    }
    fn new_with_wake_config(
        gl: &mut HeadlessSmithayGles,
        held_on_enter: bool,
        host_scroll: (bool, bool),
        viewer_scroll: (bool, bool),
        recipient_version: u32,
        wake_config: Option<(bool, Arc<host::InputWakeProbe>)>,
        proof_config: ProofFixtureConfig,
    ) -> Self {
        Self::new_configured(
            gl,
            held_on_enter,
            host_scroll,
            viewer_scroll,
            recipient_version,
            wake_config,
            (
                proof_config,
                FixtureLayout::default(),
                (false, false),
                None,
                false,
                None,
            ),
        )
    }
    fn new_lossless(gl: &mut HeadlessSmithayGles, layout: FixtureLayout) -> Self {
        Self::new_configured(
            gl,
            false,
            (false, false),
            (false, false),
            7,
            None,
            (None, layout, (false, false), None, false, None),
        )
    }
    fn new_resumable(gl: &mut HeadlessSmithayGles, host: bool, viewer: bool) -> Self {
        Self::new_configured(
            gl,
            false,
            (false, false),
            (false, false),
            7,
            None,
            (
                None,
                FixtureLayout::default(),
                (host, viewer),
                None,
                false,
                None,
            ),
        )
    }
    fn new_seamless(gl: &mut HeadlessSmithayGles) -> Self {
        Self::new_configured(
            gl,
            false,
            (false, false),
            (false, false),
            7,
            None,
            (
                None,
                FixtureLayout::default(),
                (true, true),
                None,
                true,
                None,
            ),
        )
    }
    fn new_seamless_with_ack_barrier(
        gl: &mut HeadlessSmithayGles,
        reached: mpsc::SyncSender<()>,
        release: mpsc::Receiver<()>,
    ) -> Self {
        Self::new_configured(
            gl,
            false,
            (false, false),
            (false, false),
            7,
            None,
            (
                None,
                FixtureLayout::default(),
                (true, true),
                Some((reached, release)),
                true,
                None,
            ),
        )
    }
    fn new_resumable_with_ack_barrier(
        gl: &mut HeadlessSmithayGles,
        reached: mpsc::SyncSender<()>,
        release: mpsc::Receiver<()>,
    ) -> Self {
        Self::new_configured(
            gl,
            false,
            (false, false),
            (false, false),
            7,
            None,
            (
                None,
                FixtureLayout::default(),
                (true, true),
                Some((reached, release)),
                false,
                None,
            ),
        )
    }
    fn new_duration(gl: &mut HeadlessSmithayGles, native_version: u32, seconds: u16) -> Self {
        Self::new_configured(
            gl,
            false,
            (false, false),
            (false, false),
            7,
            None,
            (
                None,
                FixtureLayout::default(),
                (true, true),
                None,
                seconds > 30,
                Some((native_version, seconds)),
            ),
        )
    }
    fn new_configured(
        gl: &mut HeadlessSmithayGles,
        held_on_enter: bool,
        host_scroll: (bool, bool),
        viewer_scroll: (bool, bool),
        recipient_version: u32,
        wake_config: Option<(bool, Arc<host::InputWakeProbe>)>,
        config: FixtureConfig,
    ) -> Self {
        let (proof_config, layout, resumable, ack_barrier, seamless, duration_config) = config;
        let (native_version, seconds) = duration_config.unwrap_or((5, 30));
        let control_duration =
            crate::remote::resumable_control::ControlDuration::from_secs(seconds).unwrap();
        let mut native = remote_control::with_manager_version_for_test(native_version, Server::new);
        let mut local = Server::new();
        if seamless {
            crate::backend::wayland_udev::viewer_handoff::init(&local.display.handle());
        }
        native.state.image_capture_pending =
            Some(init_image_copy_capture(&native.display.handle()));
        local.state.image_capture_pending = Some(init_image_copy_capture(&local.display.handle()));
        register_test_presentation(&mut local);
        let shift_mask = install_keymaps(&mut native, &mut local);
        let mut target = App::with_size_color(
            &mut native,
            [0, 0, 255, 255],
            layout.source.0,
            layout.source.1,
        );
        let (target_pointer, target_keyboard) =
            bind_inputs(&mut native, &mut target, recipient_version);
        focus(&mut native, &target);
        target.client.events();
        let (ns, capture_stream) = UnixStream::pair().unwrap();
        native
            .display
            .handle()
            .insert_client(ns, Arc::new(JwmClientState::default()))
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Stop(shutdown.clone());
        let stopping = shutdown.clone();
        let (selected_tx, selected) = mpsc::channel();
        let (host_tx, host_done) = mpsc::channel();
        let host = thread::spawn(move || {
            let run = || -> crate::remote::RemoteResult<()> {
                let capture = WaylandCapture::connect_test_stream(capture_stream, 1, 0)?;
                selected_tx.send(())?;
                let deadline = Instant::now() + Duration::from_secs(10);
                let stream = loop {
                    assert!(
                        !stopping.load(Ordering::Acquire) && Instant::now() < deadline,
                        "owned accept deadline"
                    );
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(e) => return Err(e.into()),
                    }
                };
                let peer = host::authenticate_peer(stream, &KEY)?;
                let mut opts = options(host_scroll.0, host_scroll.1);
                opts.allow_static_lossless = layout.lossless.0;
                opts.allow_resumable_control = resumable.0;
                opts.max_control_duration = control_duration;
                host::serve_authenticated(
                    peer,
                    &opts,
                    &stopping,
                    &Mutex::new(Some(host::GrantedCapture::Wayland(Box::new(capture)))),
                    false, // No hardware encoder in this JPEG/source-permission fixture.
                    false,
                )
            };
            let run_with_wake = || match wake_config {
                Some((enabled, probe)) => host::with_input_wake(enabled, probe, run),
                None => run(),
            };
            let result = match proof_config {
                Some((legacy, ack_wake, legacy_slots, probe)) => {
                    host::with_legacy_retained_proof_slots(legacy_slots, || {
                        host::with_legacy_disable_ack_wake(!ack_wake, || {
                            host::with_proof_delta(legacy, probe, run_with_wake)
                        })
                    })
                }
                None => run_with_wake(),
            };
            let _ = host_tx.send(result);
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            native.roundtrip();
            fulfill_test_toplevel_capture(
                &mut gl.renderer,
                &mut None,
                &native.state,
                native.state.image_capture_pending.as_ref().unwrap(),
            );
            native.roundtrip();
            match selected.recv_timeout(Duration::from_millis(1)) {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("capture selection worker ended: {:?}", host_done.try_recv())
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            assert!(Instant::now() < deadline, "owned target selection deadline");
        }
        // Add a different, green app only after the real capture selected red.
        // Neither red nor the click-triggered blue phase can be this bystander.
        let mut other = App::with_size_color(
            &mut native,
            [0, 255, 0, 255],
            layout.source.0,
            layout.source.1,
        );
        let (other_pointer, other_keyboard) =
            bind_inputs(&mut native, &mut other, recipient_version);
        focus(&mut native, &target);
        target.client.events();
        other.client.events();
        let (ls, stream) = UnixStream::pair().unwrap();
        local
            .display
            .handle()
            .insert_client(ls, Arc::new(JwmClientState::default()))
            .unwrap();
        let purposes = Arc::new(Mutex::new(Vec::new()));
        let observed_purposes = purposes.clone();
        let repair_observation = Arc::new(Mutex::new(Vec::new()));
        let observed_repair = repair_observation.clone();
        let control_lifetime = Arc::new(Mutex::new(None));
        let observed_lifetime = control_lifetime.clone();
        let ready = Arc::new(Mutex::new(None));
        let observer = ready.clone();
        let frames = Arc::new(Mutex::new((None, None)));
        let frame_observer = frames.clone();
        let scroll_frames = Arc::new(AtomicU64::new(0));
        let scroll_observer = scroll_frames.clone();
        let resumable_commands = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let client_commands = resumable_commands.clone();
        let resumable_acks = Arc::new(Mutex::new(Vec::new()));
        let client_acks = resumable_acks.clone();
        let (client_tx, client_done) = mpsc::channel();
        let cleanup_probe = crate::remote::client::cleanup_probe::current();
        let (toggle, controller) = if layout.managed {
            let (toggle, control) = ConnectToggle::local();
            (Some(toggle), Some(control))
        } else {
            (None, None)
        };
        let client = thread::spawn(move || {
            let opts = ClientOptions {
                stats_json: false,
                control_duration,
                viewer_backend: ViewerBackend::Wayland,
                viewer_wayland_display: None,
                wayland_keyboard: false,
                wayland_pointer: false,
                wayland_scroll: viewer_scroll.0,
                wayland_horizontal_scroll: viewer_scroll.1,
                wayland_popup_pointer: false,
                wayland_control: true,
                wayland_gestures: false,
                resumable_control: resumable.1,
                wayland_seamless_input: seamless,
                wayland_text: None,
                static_lossless: layout.lossless.1,
                resize_source: None,
                follow_source_size: false,
                window_size: Some(WindowSize {
                    width: layout.viewer.0 as u16,
                    height: layout.viewer.1 as u16,
                }),
                window_position: None,
                quality: Default::default(),
                x11_parent_window: None,
                frame_limits: Default::default(),
                address: address.to_string().into(),
                peer_label: "owned native control".into(),
                key: crate::remote::key::KeySource::Bytes(KEY.to_vec()),
                display: None,
                view_only: false,
                grab_input: false,
                seamless_input: None,
                clipboard: false,
                clipboard_mode: Default::default(),
                clipboard_direction: Default::default(),
                clipboard_file_limit: 0,
                escape_key: "Escape".into(),
                scaling: Default::default(),
            };
            let result = with_wayland_control_observer(observer, || {
                with_wayland_control_frame_observer(frame_observer, || {
                    with_wayland_control_scroll_observer(scroll_observer, || {
                        crate::remote::client::with_frame_purpose_observer(
                            observed_purposes,
                            || {
                                crate::remote::client::with_control_repair_observer(
                                    observed_repair,
                                    || {
                                        crate::remote::client::with_control_lifetime_observer(
                                            observed_lifetime,
                                            || {
                                                with_wayland_test_stream(stream, || {
                                                    crate::remote::client::with_resumable_control_test_driver(
                                                        client_commands, client_acks, || {
                                                            let connect = || match toggle.as_ref() {
                                                                Some(toggle) => crate::remote::client::reconnect_client(
                                                                    opts,
                                                                    0,
                                                                    crate::remote::messages::FrameCodec::JpegTiles,
                                                                    Some(toggle),
                                                                    false,
                                                                ),
                                                                None => run_client(opts),
                                                            };
                                                            let run = || match cleanup_probe {
                                                                Some(probe) => crate::remote::client::cleanup_probe::scoped(probe, connect),
                                                                None => connect(),
                                                            };
                                                            match ack_barrier {
                                                                Some((reached, release)) => crate::remote::client::with_resumable_control_ack_barrier(reached, release, run),
                                                                None => run(),
                                                            }
                                                        },
                                                    )
                                                })
                                            },
                                        )
                                    },
                                )
                            },
                        )
                    })
                })
            })
            .map_err(|e| e.to_string());
            let _ = client_tx.send(result);
        });
        Self {
            seamless,
            handoff_suppressed: std::collections::HashSet::new(),
            identified_viewer: None,
            hold_visual_repair: false,
            layout,
            controller,
            repair_observation,
            control_lifetime,
            resumable_commands,
            resumable_acks,
            purposes,
            native,
            local,
            target,
            other,
            target_pointer,
            target_keyboard,
            other_pointer,
            other_keyboard,
            pointer: None,
            keyboard: None,
            held_on_enter,
            shift_mask,
            feedback: Vec::new(),
            readback: None,
            received: Recipient::default(),
            unexpected: Recipient::default(),
            blue_presented: false,
            presentations: 0,
            presented_sequence: None,
            presented_commit: None,
            frames,
            ready,
            scroll_frames,
            shutdown,
            _stop: stop,
            client_done,
            host_done,
            client: Some(client),
            host: Some(host),
        }
    }
    fn tick(&mut self, gl: &mut HeadlessSmithayGles, drawn: bool) {
        self.tick_with_inspector(gl, drawn, |pixels, _sequence| {
            let blue = pixels
                .chunks_exact(4)
                .all(|p| p[0] >= 250 && p[1] <= 3 && p[2] <= 3 && p[3] == 255);
            let red = pixels
                .chunks_exact(4)
                .all(|p| p[2] >= 250 && p[1] <= 3 && p[0] <= 3 && p[3] == 255);
            assert!(
                blue || red,
                "actual viewer pixels must equal selected red/blue source"
            );
            blue
        });
    }
    /// Reuse the actual production GL readback and exact commit/presentation
    /// association. The inspector may observe pixels; it cannot manufacture
    /// feedback or alter its frame sequence. Its return value preserves the
    /// original fixture's red/blue observation for existing tests.
    fn tick_with_inspector(
        &mut self,
        gl: &mut HeadlessSmithayGles,
        drawn: bool,
        mut inspect: impl FnMut(&[u8], u64) -> bool,
    ) {
        if self.seamless {
            // Exercise the real compositor watchdog, not only socket dispatch.
            self.local.dispatch_timers(Duration::ZERO);
        }
        self.native.roundtrip();
        fulfill_test_toplevel_capture(
            &mut gl.renderer,
            &mut None,
            &self.native.state,
            self.native.state.image_capture_pending.as_ref().unwrap(),
        );
        self.native.roundtrip();
        // The test viewer takes this lock before emitting wl_surface.commit
        // and releases it after a nonblocking flush. Readback itself dispatches
        // local clients. Hold one snapshot through those dispatches so a
        // managed viewport redraw cannot replace the buffer under inspection.
        let frame_observer = self.frames.clone();
        let frame_snapshot = frame_observer.lock().unwrap();
        self.local.roundtrip();
        for (&window, top) in &self.local.state.toplevels {
            if !top.is_initial_configure_sent() {
                let geo = self.local.state.window_geometry.get_mut(&window).unwrap();
                geo.w = self.layout.viewer.0;
                geo.h = self.layout.viewer.1;
                top.with_pending_state(|s| {
                    s.size =
                        Some((self.layout.viewer.0 as i32, self.layout.viewer.1 as i32).into());
                    s.states.set(TopState::Activated);
                });
                top.send_configure();
            }
        }
        self.local.roundtrip();
        if let Some(top) = self.local.state.toplevels.values().find(|top| {
            self.identified_viewer
                .as_ref()
                .is_none_or(|surface| top.wl_surface() == surface)
        }) {
            let surface = top.wl_surface().clone();
            self.identified_viewer = Some(surface.clone());
            if self.pointer.is_none() || self.keyboard.is_none() {
                let owner = surface.client().unwrap();
                let pointers: Vec<_> = self
                    .local
                    .state
                    .seat
                    .get_pointer()
                    .unwrap()
                    .client_pointers(&owner)
                    .collect();
                let keyboards: Vec<_> = self
                    .local
                    .state
                    .seat
                    .get_keyboard()
                    .unwrap()
                    .client_keyboards(&owner)
                    .collect();
                // Deliver the two initial focuses together, never using an
                // arbitrary resource belonging to another native client.
                let handoff_registered = !self.seamless
                    || crate::backend::wayland_udev::viewer_handoff::registered_for_test(
                        &self.local.state,
                    );
                // A real compositor cannot enter a not-yet-mapped viewer.
                // Wait for its actual buffer commit and scene hit-test instead
                // of injecting focus while control resources are merely bound.
                let spatial_ready = !self.seamless
                    || self
                        .local
                        .state
                        .surface_under((160.0, 120.0).into())
                        .is_some_and(|(_, hit, _)| hit == surface);
                if pointers.len() == 1
                    && keyboards.len() == 1
                    && handoff_registered
                    && spatial_ready
                {
                    assert!(self.pointer.is_none() && self.keyboard.is_none());
                    let p = pointers[0].clone();
                    let k = keyboards[0].clone();
                    let held = if self.held_on_enter {
                        42u32.to_ne_bytes().to_vec()
                    } else {
                        Vec::new()
                    };
                    if self.seamless {
                        self.pointer = Some(p);
                        self.keyboard = Some(k);
                        self.seamless_pointer_focus(true);
                    } else {
                        k.enter(1, &surface, held);
                        k.modifiers(
                            2,
                            if self.held_on_enter {
                                self.shift_mask
                            } else {
                                0
                            },
                            0,
                            0,
                            0,
                        );
                        p.enter(3, &surface, 160.0, 120.0);
                        p.frame();
                        self.pointer = Some(p);
                        self.keyboard = Some(k);
                        self.local.roundtrip();
                    }
                } else {
                    assert!(
                        pointers.len() <= 1 && keyboards.len() <= 1,
                        "ambiguous native viewer input resources"
                    );
                }
            }
            self.feedback.extend(take_feedback(&surface));
        }
        // A managed resize can redraw the retained sequence. The compositor's
        // buffer commit identifies a fresh local presentation.
        let committed = frame_snapshot.0;
        let withhold_repair = self.hold_visual_repair
            && committed.is_some_and(|sequence| {
                self.purposes.lock().unwrap().iter().any(|&(seq, purpose)| {
                    seq == sequence
                        && purpose == crate::remote::source_wire::FramePurpose::VisualRepair
                })
            });
        if drawn
            && !withhold_repair
            && !self.feedback.is_empty()
            && let Some(sequence) = committed
        {
            assert_eq!(self.feedback.len(), 1, "one actual pending viewer frame");
            let surface = self.identified_viewer.as_ref().unwrap();
            let commit = with_renderer_surface_state(surface, |state| state.current_commit())
                .expect("feedback belongs to a committed viewer buffer");
            assert_ne!(
                self.presented_commit,
                Some(commit),
                "duplicate local presentation"
            );
            if let Some(old) = self.presented_sequence {
                assert!(
                    sequence > old || (self.layout.managed && sequence == old),
                    "only a managed viewport redraw may reuse the same source sequence"
                );
            }
            if self.readback.is_none() {
                self.readback = Some(Readback::new(&mut self.local, self.layout.viewer));
            }
            let pixels = self.readback.as_mut().unwrap().pixels(&mut self.local, gl);
            self.blue_presented = inspect(&pixels, sequence);
            assert_eq!(
                with_renderer_surface_state(surface, |state| state.current_commit()),
                Some(commit),
                "readback must still identify the exact local commit"
            );
            let feedback = std::mem::take(&mut self.feedback);
            self.presentations += feedback.len() as u64;
            self.presented_sequence = Some(sequence);
            self.presented_commit = Some(commit);
            present(&mut self.local, feedback);
        }
        drop(frame_snapshot);
        self.received
            .collect(&mut self.target, self.target_pointer, self.target_keyboard);
        self.unexpected
            .collect(&mut self.other, self.other_pointer, self.other_keyboard);
        self.unexpected.assert_no_input();
        assert!(
            !remote_keyboard::active(&self.native.state),
            "bundle must not acquire a separate keyboard lease"
        );
        assert!(
            !remote_pointer::active(&self.native.state),
            "bundle must not acquire a separate pointer lease"
        );
    }
    #[cold]
    fn progress(&self, start: Instant) -> String {
        // Never block on a worker during failure reporting. Keep only counts
        // and frame progress here, not the recorded input or image data.
        format!(
            "elapsed={:?} committed_and_drawn={:?} presented={:?} ready={:?} pending_feedback={} native_active={} native_attempts={} pointer_events={} keys={} wheel_groups={}",
            start.elapsed(),
            self.frames.try_lock().ok().map(|s| *s),
            self.presented_sequence,
            self.ready.try_lock().ok().map(|s| *s),
            self.feedback.len(),
            remote_control::active(&self.native.state),
            remote_control::attempts_for_test(&self.native.state),
            self.received.pointer_wire.len(),
            self.received.keys.len(),
            self.scroll_frames.load(Ordering::Acquire),
        )
    }
    fn wait(
        &mut self,
        gl: &mut HeadlessSmithayGles,
        phase: &str,
        drawn: bool,
        done: impl Fn(&Self) -> bool,
    ) {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(8);
        if done(self) {
            return;
        }
        loop {
            self.tick(gl, drawn);
            match self.client_done.try_recv() {
                Ok(r) => {
                    let host = self.host_done.try_recv();
                    panic!(
                        "{phase}: viewer ended prematurely: {r:?}; host result: {host:?}; {}",
                        self.progress(start)
                    );
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("{phase}: viewer worker panicked; {}", self.progress(start))
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            assert!(
                Instant::now() < deadline,
                "{phase}: timed out; {} handoff_registered={}, handoff_active={}, local_pointer_focus={:?}, local_keyboard_focus={:?}",
                self.progress(start),
                crate::backend::wayland_udev::viewer_handoff::registered_for_test(
                    &self.local.state
                ),
                crate::backend::wayland_udev::viewer_handoff::active(&self.local.state),
                self.local.state.seat.get_pointer().unwrap().current_focus(),
                self.local
                    .state
                    .seat
                    .get_keyboard()
                    .unwrap()
                    .current_focus(),
            );
            // Do not spend an extra polling turn sleeping after the exact
            // presentation we needed has already arrived.
            if done(self) {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
    fn activate(&mut self, gl: &mut HeadlessSmithayGles) -> u64 {
        self.wait(gl, "initial commit, no presentation feedback", false, |s| {
            s.pointer.is_some() && s.keyboard.is_some() && !s.feedback.is_empty()
        });
        let until = Instant::now() + Duration::from_millis(150);
        while Instant::now() < until {
            self.tick(gl, false);
            self.received.assert_no_input();
            assert!(!remote_control::active(&self.native.state));
            assert_eq!(
                remote_control::attempts_for_test(&self.native.state),
                0,
                "no grant request before actual presentation"
            );
            assert!(self.ready.lock().unwrap().is_none());
            thread::sleep(Duration::from_millis(1));
        }
        self.wait(gl, "single presented control grant", true, |s| {
            remote_control::active(&s.native.state) && s.ready.lock().unwrap().is_some()
        });
        assert!(!self.blue_presented, "initial selected app is red");
        assert_eq!(remote_control::attempts_for_test(&self.native.state), 1);
        self.ready.lock().unwrap().unwrap()
    }
    fn click(&mut self) {
        let pointer = self.pointer.as_ref().unwrap();
        pointer.button(10, 10, 0x110, ButtonState::Pressed);
        pointer.frame();
        pointer.button(11, 11, 0x110, ButtonState::Released);
        pointer.frame();
        self.local.roundtrip();
    }
    /// Drive the real seat so the compositor contract sees its focus and serial.
    /// Never synthesize wl_pointer enter events as proof of native handoff.
    fn seamless_pointer_focus(&mut self, inside: bool) {
        crate::backend::wayland_udev::backend::refresh_viewer_handoff_pointer_input(
            &mut self.local.state,
        );
        let surface = self
            .identified_viewer
            .clone()
            .expect("actual viewer identified");
        let location = if inside {
            (160.0, 120.0)
        } else {
            (5000.0, 5000.0)
        }
        .into();
        self.local.state.pointer_location = location;
        let focus = self
            .local
            .state
            .surface_under(location)
            .map(|(_, surface, origin)| (surface, origin));
        if inside {
            assert_eq!(focus.as_ref().map(|(hit, _)| hit), Some(&surface));
        }
        let pointer = self.local.state.seat.get_pointer().unwrap();
        pointer.motion(
            &mut self.local.state,
            focus,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::now(),
            },
        );
        pointer.frame(&mut self.local.state);
        self.local.roundtrip();
    }
    fn key(&mut self, serial: u32, code: u32, down: bool) {
        if self.seamless {
            use smithay::backend::input::KeyState as NativeKeyState;
            use smithay::input::keyboard::FilterResult;
            let native_state = if down {
                NativeKeyState::Pressed
            } else {
                NativeKeyState::Released
            };
            let native_serial = SERIAL_COUNTER.next_serial();
            let time = InputTime::now();
            // Use the same router as actual udev input, including active
            // shortcut policy and held-release quarantine. Suppression must
            // survive across physical press/release calls, just as in udev.
            if crate::backend::wayland_udev::backend::route_viewer_handoff_keyboard(
                &mut self.local.state,
                (code + 8).into(),
                native_state,
                native_serial,
                time,
                &crate::config::CONFIG.load(),
                &mut self.handoff_suppressed,
            )
            .is_none()
            {
                self.local.state.keyboard_input_for_popup(
                    (code + 8).into(),
                    native_state,
                    native_serial,
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
            self.local.roundtrip();
            return;
        }
        let k = self.keyboard.as_ref().unwrap();
        k.key(
            serial,
            serial,
            code,
            if down {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
        );
        if code == 42 {
            k.modifiers(serial + 1, if down { self.shift_mask } else { 0 }, 0, 0, 0);
        }
    }
    fn repaint(&mut self, blue: bool) {
        let (buffer, _file) = shm(
            &mut self.native,
            &mut self.target.client,
            if blue {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            },
            self.layout.source.0,
            self.layout.source.1,
        );
        self.target
            .client
            .request(self.target.surface, 1, &[buffer, 0, 0]);
        self.target.client.request(
            self.target.surface,
            2,
            &[0, 0, self.layout.source.0, self.layout.source.1],
        );
        self.target.client.request(self.target.surface, 6, &[]);
        self.native.roundtrip();
        self.native.roundtrip();
    }
    fn click_repaint_type(&mut self, gl: &mut HeadlessSmithayGles) {
        let first = self.activate(gl);
        self.click();
        self.wait(
            gl,
            "atomic click delivered to selected native app",
            true,
            |s| s.received.pointer_actions.len() >= 3,
        );
        let events = &self.received.pointer_actions;
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].0, 2);
        assert_eq!(&events[0].1[1..], &[80 * 256, 60 * 256]);
        assert_eq!(events[1].0, 3);
        assert_eq!(&events[1].1[2..], &[0x110, 1]);
        assert_eq!(events[2].0, 3);
        assert_eq!(&events[2].1[2..], &[0x110, 0]);
        assert!(
            self.received.keys.is_empty(),
            "no type before click feedback"
        );
        let presentations = self.presentations;
        // The owned app changes its actual SHM pixels only after the real click.
        self.repaint(true);
        self.wait(
            gl,
            "new blue pixels returned through TCP and real GL before type",
            true,
            |s| {
                assert!(s.received.keys.is_empty());
                s.blue_presented && s.presentations > presentations
            },
        );
        let blue_sequence = self.presented_sequence.unwrap();
        assert!(blue_sequence > first);
        // Withhold further feedback while checking the exact blue completion.
        // A late Ready belonging to a prior red frame cannot satisfy this gate.
        self.wait(
            gl,
            "exact blue frame consumed and acknowledged Ready",
            false,
            |s| {
                assert!(s.received.keys.is_empty());
                s.frames.lock().unwrap().1 == Some(blue_sequence)
                    && *s.ready.lock().unwrap() == Some(blue_sequence)
            },
        );
        self.key(20, 30, true);
        self.key(22, 30, false);
        self.wait(
            gl,
            "balanced A reaches same native target after blue feedback",
            true,
            |s| s.received.keys.len() >= 2,
        );
        assert_eq!(self.received.keys, [(30, 1), (30, 0)]);
        assert_eq!(self.received.pointer_actions.len(), 3);
        assert!(remote_control::active(&self.native.state));
        assert_eq!(
            remote_control::attempts_for_test(&self.native.state),
            1,
            "keyboard and pointer share one lease"
        );
        eprintln!(
            "owned control TCP: click -> actual blue GL/presented -> balanced A; bystander input zero"
        );
    }
    fn wheel(&mut self, step: i32) {
        self.wheel_axis(step, Axis::VerticalScroll);
    }
    fn wheel_axis(&mut self, step: i32, axis: Axis) {
        assert!(matches!(step, -1 | 1));
        let pointer = self.pointer.as_ref().unwrap();
        assert_eq!(
            pointer.version(),
            7,
            "viewer uses explicit discrete v7 wheel"
        );
        // Enter already supplied the surface-local point. Do not precede this
        // with motion: held-key negatives must reject the axis itself.
        pointer.axis_source(AxisSource::Wheel);
        pointer.axis_discrete(axis, step);
        pointer.axis(100, axis, f64::from(step) * 10.0);
        pointer.frame();
        self.local.roundtrip();
    }
    fn waiting_wheels_processed(&mut self, gl: &mut HeadlessSmithayGles, count: u64) {
        let before = self.received.pointer_wire.clone();
        let keys = self.received.keys.clone();
        self.wait(
            gl,
            "actual Waiting wheel groups consumed without input",
            false,
            |s| {
                assert_eq!(s.received.pointer_wire, before);
                assert_eq!(s.received.keys, keys);
                assert!(s.ready.lock().unwrap().is_none());
                s.scroll_frames.load(Ordering::Acquire) >= count
            },
        );
        assert_eq!(self.scroll_frames.load(Ordering::Acquire), count);
    }
    fn repaint_and_ready(&mut self, gl: &mut HeadlessSmithayGles, blue: bool) -> u64 {
        let before = self.received.pointer_wire.clone();
        let keys = self.received.keys.clone();
        let presentations = self.presentations;
        let previous_sequence = self.presented_sequence.unwrap();
        assert_ne!(
            self.blue_presented, blue,
            "actual new pixel phase, not unchanged capture"
        );
        self.repaint(blue);
        self.wait(
            gl,
            "post-action pixels traverse capture TCP and actual viewer GL",
            true,
            |s| {
                assert_eq!(
                    s.received.pointer_wire, before,
                    "Waiting wheel was replayed during repaint"
                );
                assert_eq!(s.received.keys, keys);
                s.blue_presented == blue && s.presentations > presentations
            },
        );
        let sequence = self.presented_sequence.unwrap();
        assert!(sequence > previous_sequence);
        self.wait(
            gl,
            "same exact new pixels presented and Ready",
            false,
            |s| {
                assert_eq!(
                    s.received.pointer_wire, before,
                    "Waiting wheel was replayed at Ready"
                );
                assert_eq!(s.received.keys, keys);
                s.frames.lock().unwrap().1 == Some(sequence)
                    && *s.ready.lock().unwrap() == Some(sequence)
            },
        );
        assert!(remote_control::active(&self.native.state));
        assert_eq!(remote_control::attempts_for_test(&self.native.state), 1);
        sequence
    }
    fn denied_scroll(self, gl: &mut HeadlessSmithayGles) {
        self.denied_scroll_with_error(gl, "Wayland scroll permission was not mutually negotiated");
    }
    fn denied_scroll_with_error(mut self, gl: &mut HeadlessSmithayGles, expected: &str) {
        // Negotiation can correctly fail before a viewer surface exists. This
        // is separate from rejected(), whose local-input cases require both
        // real owned device resources and a specific local failure cause.
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            self.tick(gl, false);
            self.received.assert_no_input();
            assert!(!remote_control::active(&self.native.state));
            assert_eq!(remote_control::attempts_for_test(&self.native.state), 0);
            match self.client_done.try_recv() {
                Ok(result) => {
                    let error =
                        result.expect_err("missing host scroll consent must fail negotiation");
                    assert!(
                        error.contains(expected),
                        "expected exact permission failure, not timeout/transport: {error}"
                    );
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("scroll negotiation worker panicked")
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            assert!(
                Instant::now() < deadline,
                "scroll permission denial did not complete"
            );
            thread::sleep(Duration::from_millis(1));
        }
        self.shutdown.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.tick(gl, false);
            self.received.assert_no_input();
            assert!(!remote_control::active(&self.native.state));
            assert_eq!(remote_control::attempts_for_test(&self.native.state), 0);
            match self.host_done.try_recv() {
                Ok(result) => {
                    eprintln!("owned denied-scroll host cleanup: {result:?}");
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("denied-scroll host worker panicked")
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            assert!(
                Instant::now() < deadline,
                "denied-scroll host cleanup deadline"
            );
            thread::sleep(Duration::from_millis(1));
        }
        self.client.take().unwrap().join().unwrap();
        self.host.take().unwrap().join().unwrap();
    }
    /// Wait for the production adapter's explicit local rejection, not any
    /// successful close, missing channel, panic, test timeout or input fallback.
    fn rejected(
        mut self,
        gl: &mut HeadlessSmithayGles,
        expected_keys: &[(u32, u32)],
        expected_pointer: &[(u16, Vec<u32>)],
        attempts: u32,
        expected_reason: &str,
    ) {
        let expected_pointer_wire = self.received.pointer_wire.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.tick(gl, false);
            assert_eq!(
                self.received.pointer_wire, expected_pointer_wire,
                "rejected input must not leak even partial pointer protocol events"
            );
            assert_eq!(self.received.pointer_actions, expected_pointer);
            assert!(expected_keys.starts_with(&self.received.keys));
            match self.client_done.try_recv() {
                Ok(result) => {
                    let error =
                        result.expect_err("unsafe native input must fail, not report success");
                    assert!(
                        self.pointer.is_some() && self.keyboard.is_some(),
                        "negative case must reach the owned dual input resources"
                    );
                    assert!(
                        error.contains(expected_reason),
                        "expected local input rejection {expected_reason:?}, not an unrelated failure: {error}"
                    );
                    eprintln!("owned control adapter rejected: {error}");
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("native control viewer worker panicked")
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            assert!(
                Instant::now() < deadline,
                "native control did not reject unsafe local input"
            );
            thread::sleep(Duration::from_millis(1));
        }
        self.shutdown.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut host_finished = false;
        loop {
            self.tick(gl, false);
            assert_eq!(
                self.received.pointer_wire, expected_pointer_wire,
                "rejected input must not leak even partial pointer protocol events"
            );
            assert_eq!(self.received.pointer_actions, expected_pointer);
            assert!(expected_keys.starts_with(&self.received.keys));
            if !host_finished {
                match self.host_done.try_recv() {
                    Ok(result) => {
                        eprintln!(
                            "owned control host after explicit adapter rejection: {result:?}"
                        );
                        host_finished = true;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        panic!("native control host worker panicked")
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
            assert_eq!(
                remote_control::attempts_for_test(&self.native.state),
                attempts,
                "terminal bundle cannot regrant after renewed local focus"
            );
            if host_finished
                && !remote_control::active(&self.native.state)
                && (!self.seamless
                    || (!crate::backend::wayland_udev::viewer_handoff::active(&self.local.state)
                        && !crate::backend::wayland_udev::viewer_handoff::inhibits(
                            &self.local.state,
                        )))
                && self.received.keys == expected_keys
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "native bundle cleanup, balanced keys and host exit must all finish"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(self.received.keys, expected_keys);
        self.unexpected.assert_no_input();
        self.client.take().unwrap().join().unwrap();
        self.host.take().unwrap().join().unwrap();
    }
}
#[test]
fn managed_wayland_control_releases_shift_before_confirming_and_continues_viewing() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    exercise_managed_release(&mut gl, ManagedRelease::Command);
}

#[test]
fn managed_wayland_focus_exit_releases_shift_and_retains_read_only_view() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    for trigger in [
        ManagedRelease::PointerLeave,
        ManagedRelease::KeyboardLeave,
        ManagedRelease::WindowDeactivation,
    ] {
        exercise_managed_release(&mut gl, trigger);
    }
}

#[test]
fn managed_wayland_resize_before_first_presentation_defers_control_admission() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let mut h = managed_fixture(&mut gl);
    h.wait(&mut gl, "first commit before configure", false, |s| {
        s.pointer.is_some() && s.keyboard.is_some() && !s.feedback.is_empty()
    });
    let obsolete = std::mem::take(&mut h.feedback);
    h.configure_viewer((320, 240));
    h.wait(
        &mut gl,
        "replacement commit before first feedback",
        false,
        |s| !s.feedback.is_empty(),
    );
    present(&mut h.local, obsolete);
    let drain = Instant::now() + Duration::from_millis(40);
    while Instant::now() < drain {
        h.tick(&mut gl, false);
        assert_eq!(h.frames.lock().unwrap().1, None);
        assert_eq!(remote_control::attempts_for_test(&h.native.state), 0);
        h.received.assert_no_input();
        thread::sleep(Duration::from_millis(1));
    }
    h.wait(
        &mut gl,
        "actual resized presentation grants once",
        true,
        |s| s.ready.lock().unwrap().is_some() && remote_control::active(&s.native.state),
    );
    assert_eq!(remote_control::attempts_for_test(&h.native.state), 1);
    h.close_managed(&mut gl);
    eprintln!("managed resize before admission: obsolete first feedback did not grant input");
}

#[test]
fn managed_wayland_resize_retires_old_feedback_and_remaps_on_original_lease() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let mut h = managed_fixture(&mut gl);
    h.activate(&mut gl);
    let initial_lease = remote_control::cli_lease_snapshot_for_test(&h.native.state).unwrap();
    let surface = viewer_surface(&h.local);
    let controller = h.controller.as_ref().unwrap().clone();
    h.wait(&mut gl, "managed lease active", false, |_| {
        controller.snapshot().wayland_input == Some(WaylandInputState::Active)
    });
    h.key(50, 42, true);
    h.wait(&mut gl, "Shift held on original surface", true, |s| {
        s.received.keys == [(42, 1)]
    });

    h.repaint(true);
    h.wait(&mut gl, "pending feedback from old viewport", false, |s| {
        !s.feedback.is_empty() && s.frames.lock().unwrap().0 > s.presented_sequence
    });
    let obsolete = std::mem::take(&mut h.feedback);
    let last_completed = h.frames.lock().unwrap().1;
    h.configure_viewer((320, 240));
    h.wait(
        &mut gl,
        "replacement commit before old feedback",
        false,
        |s| !s.feedback.is_empty(),
    );
    present(&mut h.local, obsolete);
    let drain = Instant::now() + Duration::from_millis(40);
    while Instant::now() < drain {
        h.tick(&mut gl, false);
        assert_eq!(h.frames.lock().unwrap().1, last_completed);
        assert_eq!(h.received.keys, [(42, 1)]);
        thread::sleep(Duration::from_millis(1));
    }
    h.wait(
        &mut gl,
        "new viewport is presented with held Shift",
        true,
        |s| s.blue_presented,
    );
    h.key(51, 42, false);
    h.wait(
        &mut gl,
        "balanced Shift reaches original surface",
        true,
        |s| s.received.keys == [(42, 1), (42, 0)],
    );
    h.repaint_and_ready(&mut gl, false);

    // One press before configure and its release after configure cannot turn
    // into a native click even if the pointer remains at the same local point.
    let pointer = h.pointer.as_ref().unwrap().clone();
    pointer.button(60, 60, 0x110, ButtonState::Pressed);
    pointer.frame();
    h.configure_viewer((480, 360));
    pointer.button(61, 61, 0x110, ButtonState::Released);
    pointer.frame();
    let presentations = h.presentations;
    h.wait(&mut gl, "second viewport presents red pixels", true, |s| {
        s.presentations > presentations && !s.blue_presented
    });
    h.repaint_and_ready(&mut gl, true);
    assert!(h.received.pointer_actions.is_empty());
    h.click();
    h.wait(
        &mut gl,
        "fresh click mapped using 480x360 viewport",
        true,
        |s| s.received.pointer_actions.len() == 3,
    );
    assert_eq!(h.received.pointer_actions[0].0, 2);
    assert_eq!(&h.received.pointer_actions[0].1[1..], &[66 * 256, 50 * 256]);
    assert_eq!(&h.received.pointer_actions[1].1[2..], &[0x110, 1]);
    assert_eq!(&h.received.pointer_actions[2].1[2..], &[0x110, 0]);
    assert_eq!(viewer_surface(&h.local), surface);
    assert_eq!(
        controller.snapshot().wayland_input,
        Some(WaylandInputState::Active)
    );
    assert_eq!(
        remote_control::cli_lease_snapshot_for_test(&h.native.state),
        Some(initial_lease)
    );
    assert_eq!(remote_control::attempts_for_test(&h.native.state), 1);
    h.close_managed(&mut gl);
    eprintln!(
        "managed resize: old feedback and split click discarded, same lease and new coordinates verified"
    );
}

#[derive(Debug)]
enum ManagedRelease {
    Command,
    PointerLeave,
    KeyboardLeave,
    WindowDeactivation,
}

fn managed_fixture(gl: &mut HeadlessSmithayGles) -> Harness {
    Harness::new_configured(
        gl,
        false,
        (false, false),
        (false, false),
        7,
        None,
        (
            None,
            FixtureLayout {
                managed: true,
                ..FixtureLayout::default()
            },
            (false, false),
            None,
            false,
            None,
        ),
    )
}

fn exercise_managed_release(gl: &mut HeadlessSmithayGles, trigger: ManagedRelease) {
    let mut h = managed_fixture(gl);
    let controller = h.controller.as_ref().unwrap().clone();
    assert!(controller.release_input().is_err());
    h.activate(gl);
    h.wait(gl, "managed input activated", true, |_| {
        controller.snapshot().wayland_input == Some(WaylandInputState::Active)
    });
    h.key(50, 42, true);
    h.wait(gl, "target received held Shift", true, |s| {
        s.received.keys == [(42, 1)]
    });
    let surface = viewer_surface(&h.local);
    match trigger {
        ManagedRelease::Command => controller.release_input().unwrap(),
        ManagedRelease::PointerLeave => {
            let pointer = h.pointer.as_ref().unwrap();
            pointer.leave(52, &surface);
            pointer.frame();
        }
        ManagedRelease::KeyboardLeave => h.keyboard.as_ref().unwrap().leave(52, &surface),
        ManagedRelease::WindowDeactivation => {
            let top = h.local.state.toplevels.values().next().unwrap();
            top.with_pending_state(|state| state.states.unset(TopState::Activated));
            top.send_configure();
        }
    }

    // Drive the local viewer but withhold the host compositor. The request
    // can cross TCP, but the host cannot yet process the native revoke.
    let deadline = Instant::now() + Duration::from_secs(1);
    while controller.snapshot().wayland_input != Some(WaylandInputState::Releasing) {
        h.local.roundtrip();
        assert!(
            Instant::now() < deadline,
            "managed controller did not start release"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(remote_control::active(&h.native.state));
    assert_eq!(h.received.keys, [(42, 1)]);
    assert!(controller.release_input().is_err());
    h.wait(gl, "host compositor confirmed managed release", true, |s| {
        controller.snapshot().wayland_input == Some(WaylandInputState::Released)
            && s.received.keys == [(42, 1), (42, 0)]
    });
    assert!(!remote_control::active(&h.native.state));
    h.unexpected.assert_no_input();

    let owner = surface.client().unwrap();
    assert_eq!(
        h.local
            .state
            .seat
            .get_keyboard()
            .unwrap()
            .client_keyboards(&owner)
            .count(),
        0
    );
    assert_eq!(
        h.local
            .state
            .seat
            .get_pointer()
            .unwrap()
            .client_pointers(&owner)
            .count(),
        0
    );
    h.configure_viewer((320, 240));
    let presentations = h.presentations;
    h.repaint(true);
    h.wait(
        gl,
        "resized viewer keeps presenting after input release",
        true,
        |s| s.presentations > presentations && s.blue_presented,
    );
    assert_eq!(viewer_surface(&h.local), surface);
    assert_eq!(h.received.keys, [(42, 1), (42, 0)]);
    assert_eq!(remote_control::attempts_for_test(&h.native.state), 1);

    h.close_managed(gl);
    eprintln!(
        "managed control ({trigger:?}): host Shift released, 320x240 view continued, clean disconnect"
    );
}

#[test]
fn actual_wayland_control_viewer_tcp_click_repaint_type_and_either_focus_loss_revoke_together() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    for keyboard_leave in [true, false] {
        let mut h = Harness::new(&mut gl, false);
        h.click_repaint_type(&mut gl);
        let before = h.received.pointer_actions.clone();
        let surface = viewer_surface(&h.local);
        if keyboard_leave {
            let keyboard = h.keyboard.as_ref().unwrap();
            keyboard.leave(40, &surface);
            keyboard.enter(41, &surface, Vec::new());
            keyboard.modifiers(42, 0, 0, 0, 0);
        } else {
            let pointer = h.pointer.as_ref().unwrap();
            pointer.leave(40, &surface);
            pointer.enter(41, &surface, 160.0, 120.0);
            pointer.frame();
        }
        // Same-dispatch clean-looking focus and both kinds of input cannot
        // reacquire either half of a revoked bundle.
        h.key(50, 30, true);
        h.key(52, 30, false);
        h.click();
        h.rejected(
            &mut gl,
            &[(30, 1), (30, 0)],
            &before,
            1,
            if keyboard_leave {
                "Wayland keyboard focus left"
            } else {
                "Wayland pointer left own surface"
            },
        );
    }
}
#[test]
fn actual_wayland_control_viewer_tcp_held_enter_never_requests_bundle() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let h = Harness::new(&mut gl, true);
    h.rejected(
        &mut gl,
        &[],
        &[],
        0,
        "Wayland keyboard enter is not a fresh clean own surface",
    );
}
#[test]
fn actual_wayland_control_viewer_tcp_shift_survives_new_pixels_then_types_and_releases() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let mut h = Harness::new(&mut gl, false);
    h.click_repaint_type(&mut gl);
    let before = h.received.pointer_actions.clone();
    h.key(60, 42, true);
    h.wait(
        &mut gl,
        "Shift reaches native target before redraw",
        true,
        |s| s.received.keys.len() >= 3,
    );
    assert_eq!(h.received.keys, [(30, 1), (30, 0), (42, 1)]);
    let presentations = h.presentations;
    h.repaint(false);
    h.wait(
        &mut gl,
        "held Shift survives actual new red viewer pixels and feedback",
        true,
        |s| {
            assert!(remote_control::active(&s.native.state));
            assert_eq!(s.received.keys, [(30, 1), (30, 0), (42, 1)]);
            assert_eq!(s.received.pointer_actions, before);
            s.presentations > presentations && !s.blue_presented
        },
    );
    let red_sequence = h.presented_sequence.unwrap();
    h.wait(
        &mut gl,
        "held-key client consumes this exact new red presentation",
        false,
        |s| {
            assert!(remote_control::active(&s.native.state));
            assert_eq!(s.received.keys, [(30, 1), (30, 0), (42, 1)]);
            s.frames.lock().unwrap().1 == Some(red_sequence)
        },
    );
    h.key(70, 30, true);
    h.key(72, 30, false);
    h.key(74, 42, false);
    let expected = [(30, 1), (30, 0), (42, 1), (30, 1), (30, 0), (42, 0)];
    h.wait(
        &mut gl,
        "Shift+A and release after a real intermediate frame",
        true,
        |s| s.received.keys.len() >= expected.len(),
    );
    assert_eq!(h.received.keys, expected);
    assert_eq!(h.received.pointer_actions, before);
    assert!(remote_control::active(&h.native.state));
    assert_eq!(remote_control::attempts_for_test(&h.native.state), 1);
    // Close with the same explicit local revoke used in the other positive
    // cases, preserving exact recipient assertions throughout host cleanup.
    let surface = viewer_surface(&h.local);
    h.keyboard.as_ref().unwrap().leave(80, &surface);
    h.local.roundtrip();
    h.rejected(
        &mut gl,
        &expected,
        &before,
        1,
        "Wayland keyboard focus left",
    );
}
#[test]
fn actual_wayland_control_viewer_tcp_held_key_pointer_rejection_cleans_original_recipient() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let mut h = Harness::new(&mut gl, false);
    h.click_repaint_type(&mut gl);
    let before = h.received.pointer_actions.clone();
    h.key(60, 42, true);
    h.wait(
        &mut gl,
        "Shift positive control delivered before pointer conflict",
        true,
        |s| s.received.keys.len() >= 3,
    );
    assert_eq!(h.received.keys, [(30, 1), (30, 0), (42, 1)]);
    assert!(remote_control::active(&h.native.state));
    let pointer = h.pointer.as_ref().unwrap();
    pointer.motion(62, 170.0, 125.0);
    pointer.frame();
    h.local.roundtrip();
    // A native cleanup release must target the original key recipient only.
    // Do not send a local Shift-up that could hide absent bundle cleanup.
    h.rejected(
        &mut gl,
        &[(30, 1), (30, 0), (42, 1), (42, 0)],
        &before,
        1,
        "Wayland control pointer overlaps held keys",
    );
}

fn assert_control_wheel_120(events: &[(u16, Vec<u32>)], step: i32, axis: Axis) {
    assert_eq!(
        events.iter().map(|e| e.0).collect::<Vec<_>>(),
        [2, 6, 9, 4, 5],
        "one exact v9 recipient wheel group, no duplicate axis or button"
    );
    assert_eq!(&events[0].1[1..], &[80 * 256, 60 * 256]);
    assert_eq!(events[1].1, [0]); // wheel source
    assert_eq!(events[2].1, [axis as u32, (step * 120) as u32]);
    assert_eq!(&events[3].1[1..], &[axis as u32, (step * 10 * 256) as u32]);
    assert!(events[4].1.is_empty());
}

#[test]
fn actual_wayland_control_scroll_tcp_click_type_both_directions_and_no_waiting_replay() {
    exercise_control_scroll_tcp(false);
}

#[test]
fn actual_wayland_control_horizontal_scroll_tcp_click_type_both_directions_no_waiting_replay() {
    exercise_control_scroll_tcp(true);
}

fn exercise_control_scroll_tcp(horizontal: bool) {
    let axis = if horizontal {
        Axis::HorizontalScroll
    } else {
        Axis::VerticalScroll
    };
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let mut h = Harness::new_with_scroll_permissions(
        &mut gl,
        false,
        (!horizontal, horizontal),
        (!horizontal, horizontal),
        9,
    );
    h.wait(
        &mut gl,
        "owned scroll viewer before initial presentation",
        false,
        |s| s.pointer.is_some() && s.keyboard.is_some() && !s.feedback.is_empty(),
    );
    h.wheel_axis(-1, axis);
    h.wheel_axis(1, axis);
    h.waiting_wheels_processed(&mut gl, 2);
    assert_eq!(remote_control::attempts_for_test(&h.native.state), 0);
    h.click_repaint_type(&mut gl);
    assert_eq!(
        h.received.pointer_actions.len(),
        3,
        "initial Waiting axes not replayed at grant"
    );
    // Keyboard invalidated its old pointer ticket. Repaint before the first
    // scroll instead of borrowing the pre-key blue Ready.
    h.repaint_and_ready(&mut gl, false);
    let mut processed = 2;
    for step in [-1, 1] {
        let before = h.received.pointer_wire.len();
        h.wheel_axis(step, axis);
        processed += 1;
        h.wait(
            &mut gl,
            "native selected recipient receives real +/-120 axis",
            false,
            |s| s.received.pointer_wire.len() >= before + 5,
        );
        assert_control_wheel_120(&h.received.pointer_wire[before..], step, axis);
        h.wait(&mut gl, "axis consumes shared Ready", false, |s| {
            s.ready.lock().unwrap().is_none()
                && s.scroll_frames.load(Ordering::Acquire) == processed
        });
        let after_axis = h.received.pointer_wire.clone();
        h.wheel_axis(1, axis);
        h.wheel_axis(-1, axis);
        h.wheel_axis(1, axis);
        processed += 3;
        h.waiting_wheels_processed(&mut gl, processed);
        assert_eq!(h.received.pointer_wire, after_axis);
        let next = h.repaint_and_ready(&mut gl, true);
        assert_eq!(
            h.received.pointer_wire, after_axis,
            "Waiting axes cannot turn into late input after a new exact frame"
        );
        eprintln!(
            "owned control scroll {step}: exact new blue presented Ready {next}, bystander zero"
        );
        if step == -1 {
            // Same authenticated session and same native bundle: scroll then
            // type B on the new screen, then another scroll after new evidence.
            h.key(120, 48, true);
            h.key(122, 48, false);
            h.wait(
                &mut gl,
                "post-scroll keyboard uses same original recipient",
                true,
                |s| s.received.keys.len() >= 4,
            );
            assert_eq!(h.received.keys, [(30, 1), (30, 0), (48, 1), (48, 0)]);
            assert_eq!(h.received.pointer_wire, after_axis);
            h.repaint_and_ready(&mut gl, false);
        }
    }
    assert_eq!(h.received.keys, [(30, 1), (30, 0), (48, 1), (48, 0)]);
    if horizontal {
        // The new exact presentation is an input barrier, not scroll-only:
        // keyboard B above and this click still use the original bundle.
        let before = h.received.pointer_actions.len();
        h.click();
        h.wait(
            &mut gl,
            "post-horizontal exact Ready admits same-bundle click",
            false,
            |s| s.received.pointer_actions.len() == before + 3,
        );
        let click = &h.received.pointer_actions[before..];
        assert_eq!(click.iter().map(|e| e.0).collect::<Vec<_>>(), [2, 3, 3]);
        assert_eq!(&click[1].1[2..], &[0x110, 1]);
        assert_eq!(&click[2].1[2..], &[0x110, 0]);
    }
    assert_eq!(remote_control::attempts_for_test(&h.native.state), 1);
    let before = h.received.pointer_actions.clone();
    let surface = viewer_surface(&h.local);
    h.keyboard.as_ref().unwrap().leave(140, &surface);
    h.local.roundtrip();
    h.rejected(
        &mut gl,
        &[(30, 1), (30, 0), (48, 1), (48, 0)],
        &before,
        1,
        "Wayland keyboard focus left",
    );
}

#[test]
fn actual_wayland_control_scroll_tcp_requires_both_explicit_permissions() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    Harness::new_with_scroll(&mut gl, false, false, true, 9).denied_scroll(&mut gl);
    let mut h = Harness::new_with_scroll(&mut gl, false, true, false, 9);
    h.activate(&mut gl);
    h.wheel(1); // host permission alone cannot supply the viewer's omitted intent
    h.rejected(
        &mut gl,
        &[],
        &[],
        1,
        "Wayland scroll lacks permission or conflicts with held button",
    );
}

#[test]
fn actual_wayland_control_scroll_tcp_held_key_or_left_button_revokes_whole_bundle() {
    exercise_control_scroll_held(false);
}

#[test]
fn actual_wayland_control_horizontal_scroll_tcp_held_key_or_left_button_revokes_whole_bundle() {
    exercise_control_scroll_held(true);
}

fn exercise_control_scroll_held(horizontal: bool) {
    let axis = if horizontal {
        Axis::HorizontalScroll
    } else {
        Axis::VerticalScroll
    };
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    for held_key in [true, false] {
        let mut h = Harness::new_with_scroll_permissions(
            &mut gl,
            false,
            (!horizontal, horizontal),
            (!horizontal, horizontal),
            9,
        );
        h.activate(&mut gl);
        if held_key {
            h.key(160, 42, true);
            h.wait(
                &mut gl,
                "real original Shift-down before axis conflict",
                false,
                |s| !s.received.keys.is_empty(),
            );
            assert_eq!(h.received.keys, [(42, 1)]);
            assert!(remote_control::active(&h.native.state));
        } else {
            let pointer = h.pointer.as_ref().unwrap();
            pointer.button(161, 161, 0x110, ButtonState::Pressed);
            pointer.frame();
            // Ordered on the same real Wayland connection. No fake host key
            // state, synthetic grant or local left-up conceals cancellation.
        }
        h.wheel_axis(-1, axis);
        h.rejected(
            &mut gl,
            if held_key { &[(42, 1), (42, 0)] } else { &[] },
            &[],
            1,
            if held_key {
                "Wayland control pointer overlaps held keys"
            } else {
                "Wayland scroll lacks permission or conflicts with held button"
            },
        );
    }
}

#[test]
fn actual_wayland_control_horizontal_scroll_tcp_requires_each_permission() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    Harness::new_with_scroll_permissions(&mut gl, false, (true, false), (true, true), 9)
        .denied_scroll_with_error(
            &mut gl,
            "Wayland horizontal scroll permission was not mutually negotiated",
        );
    let mut h =
        Harness::new_with_scroll_permissions(&mut gl, false, (true, true), (true, false), 9);
    h.activate(&mut gl);
    h.wheel_axis(1, Axis::HorizontalScroll);
    h.rejected(&mut gl, &[], &[], 1, "unapproved Wayland wheel notch axis");
}

#[test]
fn actual_wayland_control_horizontal_scroll_tcp_mixed_axis_revokes_without_input() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let mut h = Harness::new_with_scroll_permissions(&mut gl, false, (true, true), (true, true), 9);
    h.activate(&mut gl);
    let pointer = h.pointer.as_ref().unwrap();
    pointer.axis_source(AxisSource::Wheel);
    pointer.axis_discrete(Axis::VerticalScroll, 1);
    pointer.axis(190, Axis::VerticalScroll, 10.0);
    pointer.axis_discrete(Axis::HorizontalScroll, -1);
    pointer.axis(190, Axis::HorizontalScroll, -10.0);
    pointer.frame();
    h.local.roundtrip();
    h.rejected(
        &mut gl,
        &[],
        &[],
        1,
        "duplicate or mixed Wayland wheel notch",
    );
}

#[test]
fn actual_control_zero_dirty_proof_requires_new_exact_presentation() {
    exercise_zero_dirty_proof_after_hold(Duration::ZERO);
}
#[test]
fn actual_control_retained_hold_click_requires_fresh_proof_and_presentation() {
    exercise_zero_dirty_proof_after_hold(Duration::from_millis(250));
}
fn exercise_zero_dirty_proof_after_hold(hold: Duration) {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let probe = Arc::new(host::ProofDeltaProbe::default());
    let mut h = Harness::new_with_proof_keyframes(&mut gl, false, false, probe.clone());
    let first = h.activate(&mut gl);
    // Hold across multiple 30 FPS slots without consuming or releasing the
    // current proof. This stays below the native one-second proof lifetime.
    let retained_evidence_count = probe.snapshot().len();
    let held_until = Instant::now() + hold;
    while Instant::now() < held_until {
        h.tick(&mut gl, false);
        assert_eq!(*h.ready.lock().unwrap(), Some(first));
        assert_eq!(h.frames.lock().unwrap().0, Some(first));
        h.received.assert_no_input();
        assert_eq!(
            probe.snapshot().len(),
            retained_evidence_count,
            "retained wait must not duplicate a proof"
        );
        thread::sleep(Duration::from_millis(1));
    }
    h.click();
    // Consume the old ticket without changing the application's red pixels.
    // Keep the next real viewer commit's feedback pending.
    h.wait(
        &mut gl,
        "new unchanged proof committed without presentation",
        false,
        |s| {
            s.received.pointer_actions.len() == 3
                && s.frames.lock().unwrap().0.is_some_and(|seq| {
                    seq > first && probe.snapshot().iter().any(|frame| frame.sequence == seq)
                })
                && !s.feedback.is_empty()
                && s.ready.lock().unwrap().is_none()
        },
    );
    let next = h.frames.lock().unwrap().0.unwrap();
    let sent = probe.snapshot();
    let old = sent
        .iter()
        .find(|frame| frame.sequence == first)
        .expect("first proof wire evidence");
    let new = sent
        .iter()
        .find(|frame| frame.sequence == next)
        .expect("unchanged proof wire evidence");
    assert!(new.native_serial > old.native_serial);
    assert_eq!(
        (new.source_epoch, new.geometry_epoch),
        (old.source_epoch, old.geometry_epoch)
    );
    assert!(!new.keyframe);
    assert_eq!(
        new.dirty_tiles, 0,
        "test must exercise an actual zero-dirty record"
    );
    assert!(new.total_tiles > 0);
    // The previous, legitimately acknowledged frame must not authorize this
    // newer native proof. No replayed ACK is manufactured by the fixture.
    let until = Instant::now() + Duration::from_millis(120);
    while Instant::now() < until {
        h.tick(&mut gl, false);
        assert_eq!(h.frames.lock().unwrap().1, Some(first));
        assert!(h.ready.lock().unwrap().is_none());
        assert_eq!(h.received.pointer_actions.len(), 3);
        assert!(h.received.keys.is_empty());
        thread::sleep(Duration::from_millis(1));
    }
    h.wait(
        &mut gl,
        "unchanged pixels actually GL verified and exactly presented",
        true,
        |s| s.presented_sequence == Some(next),
    );
    h.wait(
        &mut gl,
        "new exact unchanged presentation earns a new ticket",
        false,
        |s| s.frames.lock().unwrap().1 == Some(next) && *s.ready.lock().unwrap() == Some(next),
    );
    assert!(!h.blue_presented);
    h.click();
    h.wait(
        &mut gl,
        "second authorized click after exact new feedback",
        false,
        |s| s.received.pointer_actions.len() == 6,
    );
    let before = h.received.pointer_actions.clone();
    let surface = viewer_surface(&h.local);
    h.pointer.as_ref().unwrap().leave(80, &surface);
    h.pointer.as_ref().unwrap().frame();
    h.local.roundtrip();
    h.rejected(&mut gl, &[], &before, 1, "Wayland pointer left own surface");
}

#[path = "host_wayland_control_latency_benchmark.rs"]
mod latency_benchmark;

#[path = "host_wayland_control_lossless_integration.rs"]
mod lossless_integration;

#[path = "host_wayland_resumable_control_integration.rs"]
mod resumable_integration;

#[path = "host_wayland_seamless_control_integration.rs"]
mod seamless_integration;

#[path = "host_wayland_cli_process_integration.rs"]
mod cli_process_integration;

#[cfg(feature = "remote-h264")]
#[path = "host_wayland_gpu_fence_integration.rs"]
mod gpu_fence_integration;

#[path = "host_wayland_application_integration.rs"]
mod application_integration;

#[path = "host_wayland_duration_integration.rs"]
mod duration_integration;
