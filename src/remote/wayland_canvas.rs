//! Native Remote Control dialogs. Use one layer on the pointer's output.
//! Invites lose their entire surface and keyboard focus before a stream
//! starts. The separate stop strip never requests keyboard ownership.
use super::{
    RemoteResult,
    canvas::{Canvas, Event, Layout, MAX_DIALOG_EVENTS, PaintScale, Role, Window},
    wayland_capture::PROTOCOL_TIMEOUT,
    wayland_io::{allocate_shm, buffer_layout, local_connection, pump_wayland, read_keymap},
    wayland_scroll::Scroll,
};
use std::{
    collections::VecDeque,
    fs::File,
    os::unix::fs::FileExt,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard as kb, wl_pointer as ptr, wl_registry,
        wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self as layer, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};
use xkbcommon::xkb;
use zeroize::Zeroizing;

struct Buffer {
    format: wl_shm::Format,
    file: File,
    object: wl_buffer::WlBuffer,
    busy: bool,
    size: (u16, u16),
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.object.destroy();
    }
}

/// Two bounded SHM slots per dialog or viewer overlay.
/// Keep each buffer immutable until the compositor releases it.
#[derive(Default)]
pub(super) struct CanvasBuffers(Vec<Buffer>);

impl CanvasBuffers {
    pub(super) fn available(&self) -> bool {
        self.0.len() < 2 || self.0.iter().any(|slot| !slot.busy)
    }

    pub(super) fn release(&mut self, object: &wl_buffer::WlBuffer) {
        if let Some(slot) = self.0.iter_mut().find(|slot| slot.object == *object) {
            slot.busy = false;
        }
    }

    pub(super) fn present<D>(
        &mut self,
        canvas: &Canvas<'_>,
        surface: &wl_surface::WlSurface,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
    ) -> RemoteResult<()>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
    {
        let (width, height) = canvas.pixel_size();
        let size = (u16::try_from(width)?, u16::try_from(height)?);
        let (_, len) = buffer_layout(size.0.into(), size.1.into())?;
        let mut pixels = Zeroizing::new(vec![0; len]);
        jwm_remote_pixels::rgb_to_xrgb(&canvas.pixels, &mut pixels);
        self.present_pixels(size, wl_shm::Format::Xrgb8888, &pixels, surface, shm, qh)
    }

    pub(super) fn present_pixels<D>(
        &mut self,
        size: (u16, u16),
        format: wl_shm::Format,
        pixels: &[u8],
        surface: &wl_surface::WlSurface,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
    ) -> RemoteResult<()>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
    {
        let (_, len) = buffer_layout(u32::from(size.0), u32::from(size.1))?;
        if !matches!(format, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888)
            || pixels.len() != len
        {
            return Err("invalid Wayland overlay pixels".into());
        }
        self.0
            .retain(|slot| slot.busy || (slot.size == size && slot.format == format));
        let slot = if let Some(i) = self.0.iter().position(|slot| !slot.busy) {
            i
        } else {
            if self.0.len() >= 2 {
                return Err("Wayland dialog buffers still busy".into());
            }
            let (file, object) = allocate_shm(shm, qh, size, format)?;
            self.0.push(Buffer {
                format,
                file,
                object,
                size,
                busy: false,
            });
            self.0.len() - 1
        };
        let buffer = &mut self.0[slot];
        buffer.file.write_all_at(pixels, 0)?;
        surface.attach(Some(&buffer.object), 0, 0);
        surface.damage_buffer(0, 0, size.0.into(), size.1.into());
        buffer.busy = true;
        surface.commit();

        Ok(())
    }
}

struct Panel {
    cancel_only: bool,
    surface: wl_surface::WlSurface,
    role: ZwlrLayerSurfaceV1,
    sizing: Option<(WpFractionalScaleV1, WpViewport)>,
    scale: PaintScale,
    configured: Option<(u32, u32)>,
    buffers: CanvasBuffers,
}

#[derive(Default)]
struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    scales: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
    shell: Option<ZwlrLayerShellV1>,
    shm: Option<wl_shm::WlShm>,
    panel: Option<Panel>,
    seat: Option<u32>,
    keyboard: Option<kb::WlKeyboard>,
    pointer: Option<ptr::WlPointer>,
    map: Option<xkb::State>,
    repeat: Option<(u32, Instant)>,
    repeat_settings: Option<(Duration, Duration)>,
    focused: bool,
    position: Option<(i16, i16)>,
    scroll: Scroll,
    events: VecDeque<Event>,
    synced: bool,
    closed: bool,
}

impl State {
    fn emit(&mut self, event: Event) {
        if matches!(event, Event::Motion(..))
            && matches!(self.events.back(), Some(Event::Motion(..)))
        {
            self.events.pop_back();
        }
        if self.events.len() >= MAX_DIALOG_EVENTS {
            self.closed = true;
            return;
        }
        self.events.push_back(event);
    }

    fn cancel_only(&self) -> bool {
        self.panel.as_ref().is_some_and(|panel| panel.cancel_only)
    }

    // Only the waiting panel has a single Cancel action. An Esc or a
    // completed click before wl_keyboard.leave must still reach the picker.
    // A press may already be held there. Keep hit testing in the picker.
    fn retain_waiting_cancel(&mut self) {
        let mut prior_press = true;
        let mut down = None;
        for event in std::mem::take(&mut self.events) {
            match event {
                Event::Key { symbol, .. } if symbol == xkb::keysyms::KEY_Escape => {
                    self.emit(event);
                    break;
                }
                Event::Button {
                    detail: 1, pressed, ..
                } => {
                    if pressed {
                        down = Some(event);
                        continue;
                    }
                    if let Some(press) = down {
                        self.emit(press);
                    }
                    if down.is_some() || prior_press {
                        self.emit(event);
                    }
                }
                Event::Redraw | Event::Motion(..) | Event::Leave => continue,
                _ => {}
            }
            prior_press = false;
            down = None;
        }
    }

    fn scroll_event(&mut self, event: ptr::Event) {
        let Some((x, y)) = self.position else { return };
        if !matches!(event, ptr::Event::Frame) {
            self.scroll.observe(event);
            return;
        }
        let ([vertical, horizontal], time) = self.scroll.finish();
        // A horizontal step interrupts a held Cancel just like X11 buttons
        // 6/7. Only vertical steps scroll the prompt.
        if vertical == 0 && horizontal != 0 && self.cancel_only() {
            self.emit(Event::Button {
                detail: if horizontal > 0 { 7 } else { 6 },
                pressed: true,
                x,
                y,
                time,
            });
        }
        for _ in 0..vertical.abs() {
            self.emit(Event::Button {
                detail: if vertical > 0 { 5 } else { 4 },
                pressed: true,
                x,
                y,
                time,
            });
        }
    }

    fn key(&mut self, key: u32, first: bool) {
        if !self.focused {
            return;
        }
        let Some(map) = self.map.as_ref() else { return };
        let active = |name: &str| map.mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE);
        // A launcher chord can still be depressed when the new layer opens.
        if active(xkb::MOD_NAME_LOGO) || active(xkb::MOD_NAME_ALT) {
            return;
        }
        let Some(code) = key.checked_add(8).map(xkb::Keycode::new) else {
            return;
        };
        let sym = map.key_get_one_sym(code);
        if sym.raw() == 0 {
            return;
        }
        let base = map
            .get_keymap()
            .key_get_syms_by_level(code, map.key_get_layout(code), 0)
            .first()
            .copied()
            .unwrap_or(sym);
        let control = active(xkb::MOD_NAME_CTRL);
        let shift = active(xkb::MOD_NAME_SHIFT);
        if first
            && !control
            && map.get_keymap().key_repeats(code)
            && repeatable(sym)
            && let Some((delay, _)) = self.repeat_settings
        {
            self.repeat = Some((key, Instant::now() + delay));
        }
        self.emit(Event::Key {
            base: base.raw(),
            symbol: sym.raw(),
            shift,
            control,
        });
    }
}

pub(super) fn repeat_timing(rate: i32, delay: i32) -> Option<(Duration, Duration)> {
    (rate > 0 && delay >= 0).then(|| {
        (
            Duration::from_millis(delay as u64),
            Duration::from_millis(1000 / (rate.min(100) as u64)),
        )
    })
}

fn repeatable(sym: xkb::Keysym) -> bool {
    use xkb::keysyms::*;
    [KEY_BackSpace, KEY_Up, KEY_Down, KEY_Page_Up, KEY_Page_Down].contains(&sym.raw())
        || char::from_u32(xkb::keysym_to_utf32(sym)).is_some_and(|c| !c.is_control())
}

pub(super) struct Surface {
    role: Role,
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    size: (u16, u16),
    available: (u16, u16),
}

// Keep the stop control clear of the compositor's permission prompt.
// It docks to the top by default, or grows up from a bottom bar.
fn strip_placement(
    available: (u16, u16),
    size: (u16, u16),
    bottom_bar: bool,
) -> (Anchor, i32, i32, i32) {
    let right = available.0.saturating_sub(size.0).min(16).into();
    let gap = available.1.saturating_sub(size.1).min(40).into();
    if bottom_bar {
        (Anchor::Top | Anchor::Right, gap, right, 0)
    } else {
        (Anchor::Bottom | Anchor::Right, 0, right, gap)
    }
}

impl Surface {
    pub(super) fn open(role: Role, layout: &mut Layout<'_>) -> RemoteResult<Self> {
        let conn = local_connection()?;
        let queue = conn.new_event_queue();
        let mut window = Self {
            role,
            conn,
            queue,
            state: State::default(),
            size: (0, 0),
            available: (0, 0),
        };
        window
            .conn
            .display()
            .get_registry(&window.queue.handle(), ());
        window.sync()?;
        if window.state.shm.is_none()
            || window.state.compositor.is_none()
            || window.state.shell.is_none()
        {
            return Err("Remote Control requires Wayland layer shell and shared memory".into());
        }
        // Let the compositor choose the pointer's output. The first empty
        // configure measures its available area without mapping a covering
        // buffer or claiming the seat.
        let available = window.create_panel(false)?;
        window.available = available;
        let (w, h) = layout(available.0, available.1)?;
        window.size = (u16::try_from(w)?, u16::try_from(h)?);
        let panel = window.state.panel.as_ref().unwrap();
        panel.role.set_anchor(Anchor::empty());
        panel.role.set_size(w as u32, h as u32);
        if role != Role::Sharing {
            window.keyboard()?;
        }
        Ok(window)
    }

    fn request_panel(&mut self, strip: bool) {
        let qh = self.queue.handle();
        let s = &mut self.state;
        let surface = s.compositor.as_ref().unwrap().create_surface(&qh, ());
        let role = s.shell.as_ref().unwrap().get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            "jwm-remote-hub".into(),
            &qh,
            (),
        );
        if strip {
            use crate::config::Config;
            let bottom_bar = Config::load_from_file(Config::resolve_load_path()).is_ok_and(|c| {
                c.show_bar() && c.status_bar_position() == xbar_core::placement::BarEdge::Bottom
            });
            let (anchor, top, right, bottom) =
                strip_placement(self.available, self.size, bottom_bar);
            role.set_size(self.size.0.into(), self.size.1.into());
            role.set_anchor(anchor);
            role.set_margin(top, right, bottom, 0);
        } else {
            role.set_size(0, 0);
            role.set_anchor(Anchor::Top | Anchor::Right | Anchor::Bottom | Anchor::Left);
        }
        role.set_exclusive_zone(0);
        role.set_keyboard_interactivity(KeyboardInteractivity::None);
        // Ask about this surface, not the first output in the registry.
        // A remapped stop strip may be on another monitor. Without both
        // protocols the buffer and the layer keep the original 1:1 layout.
        let sizing = s
            .scales
            .as_ref()
            .zip(s.viewporter.as_ref())
            .map(|(scales, viewporter)| {
                (
                    scales.get_fractional_scale(&surface, &qh, ()),
                    viewporter.get_viewport(&surface, &qh, ()),
                )
            });
        surface.commit();
        s.panel = Some(Panel {
            cancel_only: self.role == Role::Waiting,
            surface,
            role,
            sizing,
            scale: PaintScale::ONE,
            configured: None,
            buffers: CanvasBuffers::default(),
        });
    }

    fn create_panel(&mut self, strip: bool) -> RemoteResult<(u16, u16)> {
        self.request_panel(strip);
        self.wait(|s| s.panel.as_ref().unwrap().configured.is_some())?;
        let (w, h) = self.state.panel.as_ref().unwrap().configured.unwrap();
        Ok((u16::try_from(w)?, u16::try_from(h)?))
    }

    fn keyboard(&mut self) -> RemoteResult<()> {
        self.sync()?;
        if self.state.keyboard.is_none() || self.state.map.is_none() {
            return Err("Remote Control needs a local Wayland keyboard and keymap".into());
        }
        self.state
            .panel
            .as_ref()
            .unwrap()
            .role
            .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        Ok(())
    }

    fn wait(&mut self, ready: impl Fn(&State) -> bool) -> RemoteResult<()> {
        let deadline = Instant::now() + PROTOCOL_TIMEOUT;
        while !ready(&self.state) {
            if self.state.closed {
                return Err("Wayland dialog was closed".into());
            }
            if Instant::now() >= deadline
                || !pump_wayland(&self.conn, &mut self.queue, &mut self.state, deadline, None)?
            {
                return Err("Timed out waiting for the Wayland dialog".into());
            }
        }
        Ok(())
    }

    fn sync(&mut self) -> RemoteResult<()> {
        self.state.synced = false;
        self.conn.display().sync(&self.queue.handle(), ());
        self.wait(|s| s.synced)
    }

    fn unmap(&mut self) {
        if let Some(panel) = self.state.panel.take() {
            if let Some((scale, viewport)) = panel.sizing {
                scale.destroy();
                viewport.destroy();
            }
            panel.role.destroy();
            panel.surface.destroy();
        }
        self.state.focused = false;
        self.state.position = None;
        self.state.repeat = None;
        self.state.scroll = Scroll::default();
        self.state.events.clear();
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.unmap();
        let _ = self.conn.flush();
    }
}

impl Window for Surface {
    fn canvas<'a>(
        &self,
        width: usize,
        height: usize,
        color: [f32; 4],
        font: &'a str,
    ) -> Canvas<'a> {
        let scale = self
            .state
            .panel
            .as_ref()
            .map_or(PaintScale::ONE, |panel| panel.scale);
        Canvas::scaled(width, height, color, font, scale)
    }

    fn next_event(&mut self, timeout_ms: Option<u16>) -> RemoteResult<Option<Event>> {
        let now = Instant::now();
        let timeout = timeout_ms.map(|ms| now + Duration::from_millis(u64::from(ms)));
        let mut polls = 2;
        loop {
            if self.state.closed {
                return Ok(Some(Event::Close));
            }
            if let Some(event) = self.state.events.pop_front() {
                return Ok(Some(event));
            }
            let now = Instant::now();
            if timeout_ms == Some(0) {
                // Pending callbacks may consume a pump before we reach the
                // socket. Bound both passes and don't synthesize key repeats.
                if polls == 0
                    || !pump_wayland(&self.conn, &mut self.queue, &mut self.state, now, None)?
                {
                    return Ok(None);
                }
                polls -= 1;
                continue;
            }
            if let Some((key, at)) = self.state.repeat
                && at <= now
            {
                // A slow redraw can leave a release, focus change or new
                // key waiting on the socket when repeat is already due.
                // Pump once without waiting. Queue the repeat behind any
                // unrelated motion so a busy pointer cannot starve it.
                pump_wayland(&self.conn, &mut self.queue, &mut self.state, now, None)?;
                if self.state.closed || self.state.repeat != Some((key, at)) {
                    continue;
                }
                self.state.repeat = self
                    .state
                    .repeat_settings
                    .map(|(_, interval)| (key, Instant::now() + interval));
                self.state.key(key, false);
                continue;
            }
            if timeout.is_some_and(|end| now >= end) {
                return Ok(None);
            }
            let mut wake = timeout.unwrap_or(now + Duration::from_secs(60));
            if let Some((_, at)) = self.state.repeat {
                wake = wake.min(at)
            }
            pump_wayland(&self.conn, &mut self.queue, &mut self.state, wake, None)?;
        }
    }

    fn draw(&mut self, canvas: &Canvas<'_>) -> RemoteResult<()> {
        if (usize::from(self.size.0), usize::from(self.size.1)) != (canvas.width, canvas.height) {
            return Err("Wayland dialog geometry changed".into());
        }
        if self.state.panel.is_none() {
            return Err("Wayland dialog is no longer visible".into());
        }
        self.wait(|s| s.closed || s.panel.as_ref().unwrap().buffers.available())?;
        if self.state.closed {
            // Output removal can close the layer while both slots are busy,
            // even in the same batch as a release. Leave cancellation to
            // next_event, but never report a missing status strip or
            // network wait as successfully drawn.
            return match self.role {
                Role::Dialog | Role::Secret => Ok(()),
                Role::Sharing | Role::Waiting => Err("Wayland dialog was closed".into()),
            };
        }
        let panel = self.state.panel.as_mut().unwrap();
        if let Some((_, viewport)) = &panel.sizing {
            viewport.set_destination(self.size.0.into(), self.size.1.into());
        }
        panel.buffers.present(
            canvas,
            &panel.surface,
            self.state.shm.as_ref().unwrap(),
            &self.queue.handle(),
        )?;
        self.conn.flush()?;
        Ok(())
    }

    fn focus_invitation(&mut self) -> RemoteResult<()> {
        self.keyboard()
    }

    fn status_strip(&mut self, (width, height): (usize, usize)) -> RemoteResult<()> {
        self.dismiss()?;
        self.size = (u16::try_from(width)?, u16::try_from(height)?);
        self.create_panel(true)?;
        Ok(())
    }

    fn dismiss(&mut self) -> RemoteResult<()> {
        self.unmap();
        // A socket flush alone cannot prove the old layer has gone.
        self.sync()?;
        self.state.events.clear();
        Ok(())
    }
}

wayland_client::delegate_noop!(State: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(State: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(State: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore ZwlrLayerShellV1);
wayland_client::delegate_noop!(State: ignore WpFractionalScaleManagerV1);
wayland_client::delegate_noop!(State: ignore WpViewporter);
wayland_client::delegate_noop!(State: ignore WpViewport);

impl Dispatch<WpFractionalScaleV1, ()> for State {
    fn event(
        state: &mut Self,
        object: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && let Some(panel) = &mut state.panel
            && panel.sizing.as_ref().is_some_and(|(id, _)| id == object)
        {
            let scale = PaintScale::from_120ths(scale);
            if panel.scale != scale {
                panel.scale = scale;
                if panel.configured.is_some() {
                    state.emit(Event::Redraw);
                }
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" if version >= 4 => {
                    state.compositor = Some(registry.bind(name, 4, qh, ()))
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "wp_fractional_scale_manager_v1" => {
                    state.scales = Some(registry.bind(name, 1, qh, ()))
                }
                "wp_viewporter" => state.viewporter = Some(registry.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" if version >= 2 => {
                    state.shell = Some(registry.bind(name, version.min(4), qh, ()))
                }
                "wl_seat" if version >= 5 && state.seat.is_none() => {
                    state.seat = Some(name);
                    // Since v7 the compositor can send a sealed XKB keymap,
                    // including its required trailing NUL.
                    let _: wl_seat::WlSeat = registry.bind(name, version.min(8), qh, ());
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } if state.seat == Some(name) => {
                state.closed = true
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        object: &ZwlrLayerSurfaceV1,
        event: layer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(panel) = state.panel.as_mut().filter(|p| p.role == *object) else {
            return;
        };
        match event {
            layer::Event::Configure {
                serial,
                width,
                height,
            } => {
                object.ack_configure(serial);
                if panel.configured.replace((width, height)).is_some() {
                    state.emit(Event::Redraw);
                }
            }
            layer::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        state: &mut Self,
        object: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(panel) = &mut state.panel {
            panel.buffers.release(object);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) {
                state
                    .keyboard
                    .get_or_insert_with(|| seat.get_keyboard(qh, ()));
            } else if state.keyboard.is_some() {
                state.closed = true;
            }
            if caps.contains(wl_seat::Capability::Pointer) {
                state
                    .pointer
                    .get_or_insert_with(|| seat.get_pointer(qh, ()));
            } else if let Some(p) = state.pointer.take() {
                p.release();
                state.position = None;
                state.scroll = Scroll::default();
                state.emit(Event::Leave);
            }
        }
    }
}

fn keyboard_state(bytes: &[u8]) -> RemoteResult<xkb::State> {
    let text = std::str::from_utf8(bytes.strip_suffix(&[0]).unwrap_or(bytes))?;
    if text.contains('\0') {
        return Err("Invalid Wayland keyboard map".into());
    }
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_string(
        &context,
        text.into(),
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or("Invalid Wayland keyboard map")?;
    Ok(xkb::State::new(&keymap))
}

impl Dispatch<kb::WlKeyboard, ()> for State {
    fn event(
        s: &mut Self,
        _: &kb::WlKeyboard,
        event: kb::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            kb::Event::Keymap {
                format: WEnum::Value(kb::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                s.repeat = None;
                s.map = read_keymap(fd, size)
                    .and_then(|bytes| keyboard_state(&bytes))
                    .ok();
                if s.map.is_none() {
                    s.closed = true;
                }
            }
            kb::Event::Keymap { .. } => s.closed = true,
            kb::Event::RepeatInfo { rate, delay } => {
                s.repeat_settings = repeat_timing(rate, delay);
                s.repeat = None;
            }
            kb::Event::Enter { surface, .. }
                if s.panel.as_ref().is_some_and(|p| p.surface == surface) =>
            {
                s.focused = true;
                s.repeat = None;
            }
            kb::Event::Leave { surface, .. }
                if s.panel.as_ref().is_some_and(|p| p.surface == surface) =>
            {
                s.focused = false;
                s.repeat = None;
                if s.cancel_only() {
                    s.retain_waiting_cancel();
                } else {
                    s.events.clear();
                }
                s.emit(Event::FocusOut { lost: true });
            }
            kb::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(state) = s.map.as_mut() {
                    state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                }
                s.repeat = None;
            }
            kb::Event::Key {
                key,
                state: WEnum::Value(kb::KeyState::Pressed),
                ..
            } => {
                s.repeat = None;
                s.key(key, true);
            }
            kb::Event::Key { key, .. } if s.repeat.is_some_and(|(held, _)| held == key) => {
                s.repeat = None
            }
            _ => {}
        }
    }
}

impl Dispatch<ptr::WlPointer, ()> for State {
    fn event(
        s: &mut Self,
        _: &ptr::WlPointer,
        event: ptr::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ptr::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } if s.panel.as_ref().is_some_and(|p| p.surface == surface) => {
                s.position = Some((surface_x as i16, surface_y as i16));
                s.emit(Event::Motion(surface_x as i16, surface_y as i16));
            }
            ptr::Event::Leave { surface, .. }
                if s.panel.as_ref().is_some_and(|p| p.surface == surface) =>
            {
                s.position = None;
                s.scroll = Scroll::default();
                s.emit(Event::Leave);
            }
            ptr::Event::Motion {
                surface_x,
                surface_y,
                ..
            } if s.position.is_some() => {
                s.position = Some((surface_x as i16, surface_y as i16));
                s.emit(Event::Motion(surface_x as i16, surface_y as i16));
            }
            ptr::Event::Button {
                button,
                time,
                state: WEnum::Value(edge),
                ..
            } => {
                let detail = match (button, edge) {
                    (272, _) => 1,
                    (273, ptr::ButtonState::Pressed) if s.cancel_only() => 3,
                    (274, ptr::ButtonState::Pressed) if s.cancel_only() => 2,
                    _ => return,
                };
                if let Some((x, y)) = s.position {
                    s.emit(Event::Button {
                        detail,
                        pressed: edge == ptr::ButtonState::Pressed,
                        x,
                        y,
                        time,
                    });
                }
            }
            event => s.scroll_event(event),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "backend-wayland-udev")]
    use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
    #[cfg(feature = "backend-wayland-udev")]
    use smithay::reexports::wayland_server::Client;

    #[test]
    fn waiting_cancel_cannot_join_a_click_across_intervening_input() {
        let mut state = State::default();
        let button = |pressed| Event::Button {
            detail: 1,
            pressed,
            x: 41,
            y: 24,
            time: 1,
        };
        let down = button(true);
        let up = button(false);
        let enter = Event::Key {
            base: xkb::keysyms::KEY_Return,
            symbol: xkb::keysyms::KEY_Return,
            shift: false,
            control: false,
        };
        for interrupted in [enter, Event::FocusOut { lost: true }] {
            state.events.extend([down, interrupted, up]);
            state.retain_waiting_cancel();
            assert!(state.events.is_empty());
        }
        // The picker already consumed the press. Motion alone does not
        // invalidate it. A separate, unfinished press must be discarded.
        state.events.extend([Event::Motion(41, 24), up, down]);
        state.retain_waiting_cancel();
        assert_eq!(state.events, [up]);
    }

    #[test]
    fn stop_strip_faces_away_from_the_prompt_and_fits_compact_outputs() {
        assert_eq!(
            strip_placement((1024, 768), (386, 62), false),
            (Anchor::Bottom | Anchor::Right, 0, 16, 40)
        );
        assert_eq!(
            strip_placement((320, 240), (320, 62), true),
            (Anchor::Top | Anchor::Right, 40, 0, 0)
        );
        assert_eq!(
            strip_placement((394, 84), (386, 62), false),
            (Anchor::Bottom | Anchor::Right, 0, 8, 22)
        );
    }

    #[test]
    fn dialogs_select_once_per_wheel_step_and_ignore_horizontal_motion() {
        let mut s = State {
            position: Some((25, 36)),
            ..Default::default()
        };
        let axis = WEnum::Value(ptr::Axis::VerticalScroll);
        s.scroll_event(ptr::Event::AxisDiscrete { axis, discrete: -1 });
        s.scroll_event(ptr::Event::Axis {
            axis,
            value: -3.,
            time: 51,
        });
        assert!(s.events.is_empty());
        s.scroll_event(ptr::Event::Frame);
        for i in 1..=3 {
            s.scroll_event(ptr::Event::AxisValue120 { axis, value120: 40 });
            s.scroll_event(ptr::Event::Axis {
                axis,
                value: 15.,
                time: 51 + i,
            });
            s.scroll_event(ptr::Event::Frame);
        }
        s.scroll_event(ptr::Event::AxisValue120 {
            axis: WEnum::Value(ptr::Axis::HorizontalScroll),
            value120: 360,
        });
        s.scroll_event(ptr::Event::Frame);
        let click = |detail, time| Event::Button {
            detail,
            pressed: true,
            x: 25,
            y: 36,
            time,
        };
        assert_eq!(s.events, [click(4, 51), click(5, 54)]);
    }

    #[test]
    fn dialog_wheel_frames_expand_into_a_bounded_queue() {
        let mut s = State {
            position: Some((45, 240)),
            ..Default::default()
        };
        for _ in 0..4 {
            s.scroll_event(ptr::Event::AxisValue120 {
                axis: WEnum::Value(ptr::Axis::VerticalScroll),
                value120: 16 * 120,
            });
            s.scroll_event(ptr::Event::Frame);
        }
        assert_eq!(s.events.len(), 64);
        for _ in s.events.len()..MAX_DIALOG_EVENTS {
            s.emit(Event::Redraw);
        }
        assert!(!s.closed);
        s.emit(Event::Redraw);
        assert!(s.closed);
        assert_eq!(s.events.len(), MAX_DIALOG_EVENTS);
    }

    #[cfg(feature = "backend-wayland-udev")]
    fn wire_dialog(role: Role) -> (Server, Client, Surface) {
        use crate::backend::wayland::state::JwmClientState;
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::test_output;
        use std::{os::unix::net::UnixStream, sync::Arc};

        let mut server = Server::new();
        server.state.outputs.push(test_output("PANEL"));
        let (stream, peer) = UnixStream::pair().unwrap();
        let client = server
            .display
            .handle()
            .insert_client(peer, Arc::new(JwmClientState::default()))
            .unwrap();
        let conn = Connection::from_socket(stream).unwrap();
        let queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let mut dialog = Surface {
            role,
            conn,
            queue,
            state: State::default(),
            size: (64, 48),
            available: (64, 48),
        };
        dialog.conn.display().get_registry(&qh, ());
        // Discover globals, bind the seat, then receive its keymap.
        for _ in 0..3 {
            dialog.state.synced = false;
            dialog.conn.display().sync(&qh, ());
            dialog.conn.flush().unwrap();
            server.roundtrip();
            dialog.wait(|s| s.synced).unwrap();
        }
        dialog.request_panel(false);
        dialog.conn.flush().unwrap();
        server.roundtrip();
        dialog
            .wait(|s| s.panel.as_ref().unwrap().configured.is_some())
            .unwrap();
        (server, client, dialog)
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn only_waiting_dialogs_forward_click_interruptions() {
        use smithay::reexports::wayland_server::protocol::wl_pointer::{Axis, ButtonState};

        for role in [Role::Dialog, Role::Secret, Role::Sharing, Role::Waiting] {
            let (mut server, client, mut dialog) = wire_dialog(role);
            let pointer = server
                .state
                .seat
                .get_pointer()
                .unwrap()
                .client_pointers(&client)
                .next()
                .unwrap();
            dialog.state.position = Some((45, 240));
            for button in [273, 274] {
                pointer.button(1, 1, button, ButtonState::Pressed);
                pointer.button(2, 2, button, ButtonState::Released);
            }
            pointer.axis(3, Axis::HorizontalScroll, -15.);
            pointer.frame();
            pointer.axis(4, Axis::HorizontalScroll, 15.);
            pointer.frame();
            server.roundtrip();
            if role == Role::Waiting {
                for expected in [3, 2, 6, 7] {
                    assert!(matches!(
                        dialog.next_event(Some(500)).unwrap(),
                        Some(Event::Button { detail, pressed: true, .. }) if detail == expected
                    ));
                }
            }
            assert_eq!(dialog.next_event(Some(0)).unwrap(), None);
        }
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn close_during_redraw_never_reuses_a_released_buffer() {
        use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
        use wayland_client::Proxy;

        for (role, release) in [
            (Role::Dialog, false),
            (Role::Dialog, true),
            (Role::Secret, true),
            (Role::Sharing, true),
            (Role::Waiting, true),
        ] {
            let (mut server, client, mut dialog) = wire_dialog(role);
            let canvas = dialog.canvas(64, 48, [0.; 4], "");
            dialog.draw(&canvas).unwrap();
            server.roundtrip();
            dialog.draw(&canvas).unwrap();
            let slots = &dialog.state.panel.as_ref().unwrap().buffers;
            assert!(!slots.available());

            // Remove the output before processing the second commit. The
            // server can also release the first frame in the same batch.
            let previous = std::mem::take(&mut server.state.outputs);
            server.state.reconcile_layer_outputs(&previous);
            if release {
                let first: WlBuffer = client
                    .object_from_protocol_id(
                        &server.display.handle(),
                        slots.0[0].object.id().protocol_id(),
                    )
                    .unwrap();
                first.release();
            }
            server.display.flush_clients().unwrap();
            assert_eq!(
                dialog.draw(&canvas).is_ok(),
                matches!(role, Role::Dialog | Role::Secret)
            );
            assert_eq!(
                dialog.state.panel.as_ref().unwrap().buffers.available(),
                release
            );
            assert_eq!(dialog.next_event(Some(1)).unwrap(), Some(Event::Close));
        }
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn dialog_dispatches_pending_input_before_an_overdue_repeat() {
        use smithay::reexports::wayland_server::protocol::{
            wl_keyboard::KeyState, wl_pointer::ButtonState,
        };

        let (mut server, client, mut dialog) = wire_dialog(Role::Waiting);
        let seat = &server.state.seat;
        let keyboard = seat
            .get_keyboard()
            .unwrap()
            .client_keyboards(&client)
            .next()
            .unwrap();
        let pointer = seat
            .get_pointer()
            .unwrap()
            .client_pointers(&client)
            .next()
            .unwrap();
        let layer = server
            .state
            .layer_shell_state
            .layer_surfaces()
            .next()
            .unwrap();
        keyboard.enter(0, layer.wl_surface(), Vec::new());
        dialog.state.position = Some((0, 0));
        keyboard.repeat_info(25, 600);
        keyboard.key(1, 1, 108, KeyState::Pressed); // Down
        server.roundtrip();
        let down = dialog.next_event(Some(500)).unwrap();
        assert!(matches!(
            down,
            Some(Event::Key {
                symbol: xkb::keysyms::KEY_Down,
                ..
            })
        ));

        // Reproduce a redraw ending after the deadline without sleeping.
        dialog.state.repeat.as_mut().unwrap().1 = Instant::now();
        keyboard.key(2, 2, 108, KeyState::Released);
        keyboard.key(3, 3, 103, KeyState::Pressed); // Up
        keyboard.key(4, 4, 103, KeyState::Released);
        server.roundtrip();
        assert!(matches!(
            dialog.next_event(Some(500)).unwrap(),
            Some(Event::Key {
                symbol: xkb::keysyms::KEY_Up,
                ..
            })
        ));
        assert_eq!(dialog.next_event(Some(1)).unwrap(), None);

        keyboard.key(5, 5, 108, KeyState::Pressed);
        server.roundtrip();
        assert_eq!(dialog.next_event(Some(500)).unwrap(), down);
        for x in 1..=3 {
            dialog.state.repeat.as_mut().unwrap().1 = Instant::now();
            pointer.motion(6, f64::from(x), 2.);
            server.roundtrip();
            assert_eq!(
                dialog.next_event(Some(500)).unwrap(),
                Some(Event::Motion(x, 2))
            );
            assert_eq!(dialog.next_event(Some(500)).unwrap(), down);
        }
        dialog.state.repeat.as_mut().unwrap().1 = Instant::now();
        keyboard.key(7, 7, 108, KeyState::Released);
        server.roundtrip();
        assert_eq!(dialog.next_event(Some(1)).unwrap(), None);
        assert!(dialog.state.repeat.is_none());

        keyboard.key(8, 8, 108, KeyState::Pressed);
        server.roundtrip();
        assert_eq!(dialog.next_event(Some(500)).unwrap(), down);
        dialog.state.repeat.as_mut().unwrap().1 = Instant::now();
        // A connection handoff only considers real input, even with an
        // overdue repeat. It must still service a readable socket.
        assert_eq!(dialog.next_event(Some(0)).unwrap(), None);
        keyboard.leave(9, layer.wl_surface());
        server.roundtrip();
        assert_eq!(
            dialog.next_event(Some(500)).unwrap(),
            Some(Event::FocusOut { lost: true })
        );
        assert!(dialog.state.repeat.is_none());

        keyboard.enter(10, layer.wl_surface(), Vec::new());
        keyboard.key(11, 11, 28, KeyState::Pressed); // Return must not survive leave.
        keyboard.key(12, 12, 28, KeyState::Released);
        keyboard.key(13, 13, 1, KeyState::Pressed); // Escape
        keyboard.key(14, 14, 1, KeyState::Released);
        keyboard.leave(15, layer.wl_surface());
        server.roundtrip();
        assert!(matches!(
            dialog.next_event(Some(0)).unwrap(),
            Some(Event::Key {
                symbol: xkb::keysyms::KEY_Escape,
                ..
            })
        ));
        assert_eq!(
            dialog.next_event(Some(0)).unwrap(),
            Some(Event::FocusOut { lost: true })
        );

        keyboard.enter(16, layer.wl_surface(), Vec::new());
        pointer.button(17, 17, 272, ButtonState::Pressed);
        pointer.button(18, 18, 272, ButtonState::Released);
        keyboard.leave(19, layer.wl_surface());
        server.roundtrip();
        for expected in [true, false] {
            assert!(matches!(
                dialog.next_event(Some(0)).unwrap(),
                Some(Event::Button { detail: 1, pressed, .. }) if pressed == expected
            ));
        }
        assert_eq!(
            dialog.next_event(Some(0)).unwrap(),
            Some(Event::FocusOut { lost: true })
        );
    }

    #[test]
    fn native_dialog_keeps_launcher_chords_and_confirmation_local() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            "us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let mut s = State {
            map: Some(
                keyboard_state(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1).as_bytes())
                    .unwrap(),
            ),
            repeat_settings: Some((Duration::from_millis(300), Duration::from_millis(40))),
            ..Default::default()
        };
        s.key(28, true);
        assert!(s.events.is_empty());
        s.focused = true;
        s.map.as_mut().unwrap().update_mask(1 << 6, 0, 0, 0, 0, 0);
        s.key(28, true);
        assert!(s.events.is_empty());
        s.map.as_mut().unwrap().update_mask(0, 0, 0, 0, 0, 0);
        s.key(28, true);
        assert!(matches!(
            s.events.pop_front(),
            Some(Event::Key { symbol: 0xff0d, .. })
        ));
        assert!(s.repeat.is_none());
        s.key(30, true);
        assert!(s.repeat.is_some());
        assert!(matches!(
            s.events.pop_front(),
            Some(Event::Key { symbol: 97, .. })
        ));
    }
}
