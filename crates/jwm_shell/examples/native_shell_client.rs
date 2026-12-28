//! Real xdg-shell client used by shared-shell Wayland acceptance. Requests
//! fullscreen through the native protocol, rather than a WM layout shortcut.
#[path = "native_shell_client/dmabuf.rs"]
mod dmabuf;
#[path = "native_shell_client/drop_probe.rs"]
mod drop_probe;

use anyhow::Result;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_output, delegate_registry, delegate_shm, delegate_xdg_shell,
    delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols::wp::tearing_control::v1::client::{
    wp_tearing_control_manager_v1::WpTearingControlManagerV1,
    wp_tearing_control_v1::{PresentationHint, WpTearingControlV1},
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ZwpTextInputV3},
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_manager_v2::ZwpInputMethodManagerV2, zwp_input_method_v2::ZwpInputMethodV2,
};

fn option(name: &str) -> Option<String> {
    let args: Vec<_> = std::env::args().collect();
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}
fn event_log(event: &str) {
    use std::io::Write;
    if let Some(path) = std::env::var_os("JWM_TEST_EVENT_LOG")
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        let _ = writeln!(file, "{} {timestamp} {event}", std::process::id());
    }
}
fn main() -> Result<()> {
    event_log("start");
    if std::env::args().any(|arg| arg == "--x11-drop-target") {
        return drop_probe::x11_target();
    }
    let color = option("--color")
        .map(|value| -> Result<[u8; 4]> {
            anyhow::ensure!(value.len() == 6 && value.is_ascii(), "color must be RRGGBB");
            Ok([
                u8::from_str_radix(&value[4..6], 16)?,
                u8::from_str_radix(&value[2..4], 16)?,
                u8::from_str_radix(&value[0..2], 16)?,
                255,
            ])
        })
        .transpose()?;
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Client>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let shell = XdgShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let producer = option("--dmabuf-probe")
        .map(|path| {
            let limit = option("--frames").as_deref().unwrap_or("120").parse()?;
            let pause = option("--pause-after").map(|s| s.parse()).transpose()?;
            dmabuf::Producer::new(&path, limit, pause, &globals, &qh)
        })
        .transpose()?;
    let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 5..=5, ())?;
    let drop_source = option("--file-offer")
        .map(|mode| drop_probe::Source::new(&globals, &qh, seat.clone(), mode))
        .transpose()?;
    let _keyboard = seat.get_keyboard(&qh, ());
    let _pointer = seat.get_pointer(&qh, ());
    // The disposable KMS guest has no other input method. A real
    // text-input-v3 recipient is required for the phone IME round trip.
    let _text_probe = if std::env::args().any(|arg| arg == "--text-probe") {
        anyhow::ensure!(
            std::path::Path::new("/jwm-test-guest").exists(),
            "guest-only text probe"
        );
        let ime = globals.bind::<ZwpInputMethodManagerV2, _, _>(&qh, 1..=1, ())?;
        let text = globals.bind::<ZwpTextInputManagerV3, _, _>(&qh, 1..=1, ())?;
        Some((
            ime.get_input_method(&seat, &qh, ()),
            text.get_text_input(&seat, &qh, ()),
        ))
    } else {
        None
    };
    let window = shell.create_window(
        compositor.create_surface(&qh),
        WindowDecorations::RequestServer,
        &qh,
    );
    let fullscreen = std::env::args().any(|arg| arg == "--fullscreen");
    window.set_title(if fullscreen {
        "SharedShellNativeFullscreen"
    } else {
        "SharedShellNativeTask"
    });
    if let Some(title) = option("--title") {
        window.set_title(title);
    }
    window.set_app_id("jwm.shared-shell.native-test");
    window.set_min_size(Some((200, 120)));
    if fullscreen {
        window.set_fullscreen(None);
    }
    // Exercise a committed hint independently of buffer and plane selection.
    let tearing = if std::env::args().any(|arg| arg == "--async-hint") {
        let manager = globals.bind::<WpTearingControlManagerV1, _, _>(&qh, 1..=1, ())?;
        let hint = manager.get_tearing_control(window.wl_surface(), &qh, ());
        manager.destroy();
        hint.set_presentation_hint(PresentationHint::Async);
        Some(hint)
    } else {
        None
    };
    window.commit();
    let cursor = if std::env::args().any(|arg| arg == "--cursor-probe") {
        let surface = compositor.create_surface(&qh);
        anyhow::ensure!(
            surface.version() >= 5,
            "cursor offset probe needs wl_surface v5"
        );
        Some(CursorProbe {
            surface,
            enter: None,
            phase: None,
            attached: false,
        })
    } else {
        None
    };
    let pool = SlotPool::new(1024 * 1024, &shm)?;
    let mut state = Client {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        shm,
        pool,
        window,
        drop_source,
        cursor,
        hide_pointer: producer.is_some() && !std::env::args().any(|arg| arg == "--keep-pointer"),
        producer,
        exit: false,
        failure: None,
        color,
    };
    while !state.exit && state.failure.is_none() {
        queue.blocking_dispatch(&mut state)?;
    }
    if let Some(hint) = tearing {
        hint.destroy();
    }
    state.failure.map_or(Ok(()), Err)
}
struct Client {
    registry: RegistryState,
    outputs: OutputState,
    shm: Shm,
    pool: SlotPool,
    window: Window,
    drop_source: Option<drop_probe::Source>,
    cursor: Option<CursorProbe>,
    producer: Option<dmabuf::Producer>,
    hide_pointer: bool,
    exit: bool,
    failure: Option<anyhow::Error>,
    color: Option<[u8; 4]>,
}

/// Four horizontal bands on the owned 1280-pixel acceptance display.
/// A distinctive opaque 24x18 surface makes host pixel checks independent
/// of the system pointer theme. Reuse its buffer across hotspot changes.
struct CursorProbe {
    surface: wl_surface::WlSurface,
    enter: Option<u32>,
    phase: Option<u8>,
    attached: bool,
}

impl CursorProbe {
    fn update(
        &mut self,
        pool: &mut SlotPool,
        pointer: &wl_pointer::WlPointer,
        x: f64,
        qh: &QueueHandle<Client>,
    ) -> Result<()> {
        let Some(serial) = self.enter else {
            return Ok(());
        };
        let phase = match x as i32 {
            ..400 => 0,
            400..800 => 1,
            800..1000 => 2,
            _ => 3,
        };
        if self.phase == Some(phase) {
            return Ok(());
        }
        self.phase = Some(phase);
        if phase == 1 {
            pointer.set_cursor(serial, None, 0, 0);
        } else {
            let (dx, dy) = if phase == 3 { (13, 9) } else { (7, 5) };
            pointer.set_cursor(serial, Some(&self.surface), dx, dy);
            if !self.attached {
                let (buffer, bytes) = pool.create_buffer(24, 18, 96, wl_shm::Format::Argb8888)?;
                bytes.as_chunks_mut::<4>().0.fill([255, 0, 255, 255]);
                buffer.attach_to(&self.surface)?;
                self.surface.damage_buffer(0, 0, 24, 18);
                self.attached = true;
            }
            if phase == 2 {
                self.surface.offset(3, -2);
            }
            self.surface.frame(qh, self.surface.clone());
            self.surface.commit();
        }
        event_log(&format!("cursor_request {phase}"));
        Ok(())
    }
}

impl CompositorHandler for Client {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(producer) = &mut self.producer
            && surface == self.window.wl_surface()
            && let Err(error) = producer.frame(surface, qh)
        {
            self.failure = Some(error.context("DMA-BUF frame failed"));
        }
        if let Some(cursor) = &self.cursor
            && cursor.surface == *surface
        {
            event_log("cursor_frame");
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}
impl OutputHandler for Client {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}
// The acceptance client is built in debug mode. Drawing a checkerboard for
// each solid-color configure can queue seconds of work ahead of input events.
fn paint_buffer(canvas: &mut [u8], width: usize, color: Option<[u8; 4]>) {
    let pixels = canvas.as_chunks_mut::<4>().0;
    if let Some(color) = color {
        let (first, rest) = pixels.split_at_mut(width);
        first.fill(color);
        for row in rest.chunks_exact_mut(width) {
            row.copy_from_slice(first);
        }
    } else {
        for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
            for (x, tile) in row.chunks_mut(40).enumerate() {
                let blue = if (x + y / 40).is_multiple_of(2) {
                    140
                } else {
                    190
                };
                tile.fill([blue, 110, 60, 255]);
            }
        }
    }
}

impl WindowHandler for Client {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        let width = configure
            .new_size
            .0
            .map(|n| n.get())
            .unwrap_or(360)
            .clamp(1, 8192);
        let height = configure
            .new_size
            .1
            .map(|n| n.get())
            .unwrap_or(240)
            .clamp(1, 8192);
        if let Some(producer) = self.producer.as_mut() {
            if let Err(error) = producer.configure(
                self.window.wl_surface(),
                qh,
                (width, height),
                self.color.unwrap_or([239, 32, 32, 255]),
            ) {
                self.failure = Some(error.context("DMA-BUF configuration failed"));
            }
            return;
        }
        match self.pool.create_buffer(
            width as i32,
            height as i32,
            width as i32 * 4,
            wl_shm::Format::Argb8888,
        ) {
            Ok((buffer, canvas)) => {
                paint_buffer(canvas, width as usize, self.color);
                if let Err(error) = buffer.attach_to(self.window.wl_surface()) {
                    self.failure = Some(anyhow::anyhow!("native test attach failed: {error}"));
                    return;
                }
                self.window
                    .wl_surface()
                    .damage_buffer(0, 0, width as i32, height as i32);
                self.window.commit();
                event_log(&format!("commit {width} {height}"));
            }
            Err(error) => {
                self.failure = Some(anyhow::anyhow!("native test buffer failed: {error}"));
            }
        }
    }
}
impl ShmHandler for Client {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}
impl Dispatch<wl_keyboard::WlKeyboard, ()> for Client {
    fn event(
        _: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match &event {
            wl_keyboard::Event::Enter { serial, .. } => {
                event_log(&format!("keyboard_enter {serial}"))
            }
            wl_keyboard::Event::Leave { serial, .. } => {
                event_log(&format!("keyboard_leave {serial}"))
            }
            wl_keyboard::Event::Key {
                serial,
                time,
                key,
                state,
            } => event_log(&format!("key {serial} {time} {key} {state:?}")),
            _ => {}
        }
        if let wl_keyboard::Event::Key {
            key,
            state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
            && let Some(path) = std::env::var_os("JWM_TEST_KEYBOARD_LOG")
        {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(file, "{key}");
            }
        }
    }
}
impl Dispatch<wl_pointer::WlPointer, ()> for Client {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let Some(source) = &state.drop_source
            && let wl_pointer::Event::Button {
                serial,
                button: 272,
                state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } = &event
        {
            source.start(state.window.wl_surface(), *serial, qh);
        }
        if state.hide_pointer
            && let wl_pointer::Event::Enter { serial, .. } = &event
        {
            pointer.set_cursor(*serial, None, 0, 0);
        }
        if let Some(cursor) = state.cursor.as_mut() {
            let x = match &event {
                wl_pointer::Event::Enter {
                    serial, surface_x, ..
                } => {
                    cursor.enter = Some(*serial);
                    cursor.phase = None;
                    Some(*surface_x)
                }
                wl_pointer::Event::Motion { surface_x, .. } => Some(*surface_x),
                wl_pointer::Event::Leave { .. } => {
                    cursor.enter = None;
                    None
                }
                _ => None,
            };
            if let Some(x) = x
                && let Err(error) = cursor.update(&mut state.pool, pointer, x, qh)
            {
                state.failure = Some(error.context("cursor probe failed"));
            }
        }
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => event_log(&format!("pointer_enter {serial} {surface_x} {surface_y}")),
            wl_pointer::Event::Leave { serial, .. } => {
                event_log(&format!("pointer_leave {serial}"))
            }
            wl_pointer::Event::Button {
                serial,
                time,
                button,
                state,
            } => event_log(&format!("button {serial} {time} {button} {state:?}")),
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => event_log(&format!("motion {surface_x} {surface_y}")),
            wl_pointer::Event::Axis { axis, value, .. } => {
                event_log(&format!("axis {axis:?} {value}"))
            }
            _ => {}
        }
    }
}
delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore ZwpTextInputManagerV3);
delegate_noop!(Client: ignore ZwpInputMethodManagerV2);
delegate_noop!(Client: ignore ZwpInputMethodV2);

impl Dispatch<ZwpTextInputV3, ()> for Client {
    fn event(
        _: &mut Self,
        input: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { .. } => {
                input.enable();
                input.commit();
                event_log("text_enter");
            }
            zwp_text_input_v3::Event::CommitString { text: Some(text) } if text == "手机中文" =>
            {
                event_log("phone_text");
            }
            _ => {}
        }
    }
}
delegate_noop!(Client: ignore WpTearingControlManagerV1);
delegate_noop!(Client: ignore WpTearingControlV1);
delegate_compositor!(Client);
delegate_output!(Client);
delegate_shm!(Client);
delegate_xdg_shell!(Client);
delegate_xdg_window!(Client);
delegate_registry!(Client);
impl ProvidesRegistryState for Client {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

#[test]
fn shm_colors_and_partial_tiles_survive_odd_sized_configures() {
    for (width, height) in [(1, 1), (40, 3), (83, 41)] {
        let mut canvas = vec![0; width * height * 4];
        paint_buffer(&mut canvas, width, None);
        for (index, pixel) in canvas.as_chunks::<4>().0.iter().enumerate() {
            let tile = (index % width) / 40 + (index / width) / 40;
            let blue = if tile.is_multiple_of(2) { 140 } else { 190 };
            assert_eq!(pixel, &[blue, 110, 60, 255]);
        }
        let solid = [239, 32, 32, 255];
        paint_buffer(&mut canvas, width, Some(solid));
        assert!(
            canvas
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == solid)
        );
    }
}
