//! One bounded connection for the immutable catalog, local authorization,
//! capture buffers and the control handle. Never resolve a replacement by name.
#[path = "cursor.rs"]
mod cursor;
#[cfg(feature = "remote-h264")]
#[path = "gpu.rs"]
mod gpu;
#[cfg(feature = "remote-h264")]
use crate::remote::wayland_dma_capture::{Formats, Gpu};
#[path = "file_drop.rs"]
pub(super) mod file_drop;

use super::super::{
    RemoteResult,
    wayland_capture::{PROTOCOL_TIMEOUT, socket_path},
    wayland_io::{allocate_xrgb, buffer_layout, pump_wayland, read_keymap},
    x11_capture::ActiveMonitor,
    x11_keymap::{KeymapTable, NativeKeymap},
};
use crate::remote_desktop_protocol::{
    CONFIRM_KEY, CONFIRM_SECONDS, CONFIRM_VIEW, DESKTOP_VERSION, FILE_DROP, FILE_SEND, INPUT,
    MAX_OUTPUTS, PIXEL_LAYOUT_VERSION, SELECTED_PIXELS_VERSION, WATCH_VERSION,
    client::jwm_remote_desktop_v1::{self as desktop, JwmRemoteDesktopV1},
};
use std::{
    fs::File,
    os::{fd::BorrowedFd, unix::net::UnixStream},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    protocol::{wl_buffer, wl_callback, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::{
    image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{self as manager, ExtImageCopyCaptureManagerV1},
        ext_image_copy_capture_session_v1::{self as session, ExtImageCopyCaptureSessionV1},
    },
};

#[derive(Default)]
struct Output {
    session: Option<ExtImageCopyCaptureSessionV1>,
    source: Option<ExtImageCaptureSourceV1>,
    size: Option<(u16, u16)>,
    xrgb: bool,
    done: bool,
    storage: Option<(File, wl_buffer::WlBuffer)>,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    normal: bool,
    changed: bool,
    result: Option<Result<(), ()>>,
    #[cfg(feature = "remote-h264")]
    formats: Formats,
}

// The launcher's read-only registry pass also works when local screen
// sharing is off. Never use these hints to open a desktop or request input.
#[derive(Default)]
struct ViewerProbe {
    handoff: bool,
    compositor: bool,
    shell: bool,
    presentation: bool,
    output: bool,
    seats: usize,
    frame_seat: bool,
    xrgb: bool,
}

impl ViewerProbe {
    fn observe(&mut self, interface: &str, version: u32) -> bool {
        match interface {
            "jwm_remote_viewer_handoff_manager_v1" if version >= 2 => self.handoff = true,
            "wl_compositor" if version >= 4 => self.compositor = true,
            "xdg_wm_base" => self.shell = true,
            "wp_presentation" => self.presentation = true,
            "wl_output" if version >= 2 => self.output = true,
            "wl_seat" => {
                self.seats += 1;
                self.frame_seat = version >= 5;
            }
            _ => return false,
        }
        true
    }

    fn ready(&self) -> bool {
        self.compositor
            && self.shell
            && self.presentation
            && self.output
            && self.seats == 1
            && self.frame_seat
            && self.xrgb
    }
}

#[derive(Default)]
struct State {
    viewer: Option<ViewerProbe>,
    #[cfg(feature = "remote-h264")]
    gpu: Gpu,
    globals: Vec<u32>,
    desktop: Option<JwmRemoteDesktopV1>,
    shm: Option<wl_shm::WlShm>,
    manager: Option<ExtImageCopyCaptureManagerV1>,
    monitors: Vec<ActiveMonitor>,
    pixel_sizes: Vec<(u16, u16)>,
    pixel_layout: bool,
    catalog_done: bool,
    watching: bool,
    cursor: cursor::Cursor,
    file_flags: u32,
    keymap: Option<NativeKeymap>,
    input_result: Option<u32>,
    ready: bool,
    outputs: Vec<Output>,
    synced: bool,
    failure: Option<&'static str>,
    stopped_locally: bool,
}

impl State {
    fn pending_outputs<'a>(&'a self, monitors: &'a [usize]) -> impl Iterator<Item = usize> + 'a {
        monitors.iter().copied().filter(|&i| {
            let output = &self.outputs[i];
            output.changed || output.result != Some(Ok(()))
        })
    }

    fn fail(&mut self, reason: &'static str) {
        self.failure.get_or_insert(reason);
    }
    fn check(&self) -> RemoteResult<()> {
        if self.stopped_locally {
            return Err(super::Stopped.into());
        }
        if let Some(reason) = self.failure {
            return Err(reason.into());
        }
        Ok(())
    }
}

pub(super) struct Wire {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
}

impl Wire {
    pub(super) fn connect(display: Option<&str>) -> RemoteResult<Self> {
        let stream = jwm_ipc_transport::connect(&socket_path(display)?, PROTOCOL_TIMEOUT)?;
        Self::open(stream)
    }

    pub(super) fn open(stream: UnixStream) -> RemoteResult<Self> {
        stream.set_nonblocking(true)?;
        let deadline = Instant::now() + PROTOCOL_TIMEOUT;
        let mut wire = Self::registry(Connection::from_socket(stream)?, None, deadline)?;
        wire.require_catalog(deadline)?;
        Ok(wire)
    }

    pub(super) fn viewer_available(conn: Connection) -> RemoteResult<bool> {
        let deadline = Instant::now() + PROTOCOL_TIMEOUT;
        let mut wire = Self::registry(conn, Some(ViewerProbe::default()), deadline)?;
        if wire.state.shm.is_none() {
            return Ok(false);
        }
        // Collect wl_shm.format and any catalog replies in the same budget.
        wire.sync(deadline)?;
        // Only JWM udev advertises handoff while both local sharing globals
        // are disabled. Keep the catalog check if either one is present.
        if wire.state.desktop.is_some() || wire.state.manager.is_some() {
            wire.require_catalog(deadline)?;
        }
        let viewer = wire.state.viewer.as_ref().unwrap();
        Ok(viewer.ready() && (viewer.handoff || wire.state.desktop.is_some()))
    }

    fn registry(
        conn: Connection,
        viewer: Option<ViewerProbe>,
        deadline: Instant,
    ) -> RemoteResult<Self> {
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let mut wire = Self {
            conn,
            queue,
            state: State {
                viewer,
                ..State::default()
            },
        };
        wire.sync(deadline)?;
        Ok(wire)
    }

    fn require_catalog(&mut self, deadline: Instant) -> RemoteResult<()> {
        if self.state.desktop.is_none() || self.state.manager.is_none() || self.state.shm.is_none()
        {
            return Err(
                "desktop sharing requires JWM wayland-udev with image capture enabled".into(),
            );
        }
        self.wait(deadline, |s| s.catalog_done)?;
        if self.state.monitors.is_empty() {
            return Err("JWM has no active Wayland displays".into());
        }
        Ok(())
    }

    pub(super) fn connection(&self) -> &Connection {
        &self.conn
    }

    pub(super) fn monitors(&self) -> &[ActiveMonitor] {
        &self.state.monitors
    }

    pub(super) fn prepare_layout(&mut self, areas: &[super::CaptureArea]) {
        let selected_pixels = self
            .state
            .desktop
            .as_ref()
            .is_some_and(|owner| owner.version() >= SELECTED_PIXELS_VERSION);
        if let Some(monitors) = super::layout::pixel_catalog(
            areas,
            &self.state.monitors,
            &self.state.pixel_sizes,
            selected_pixels,
        ) {
            self.state.monitors = monitors;
            self.state.pixel_layout = true;
        }
    }

    pub(super) fn authorize(
        &mut self,
        selected: &[usize],
        flags: u32,
        cancelled: Option<&AtomicBool>,
    ) -> RemoteResult<()> {
        let owner = self.state.desktop.as_ref().unwrap().clone();
        let flags = supported_flags(owner.version(), flags)?;
        let check_channel = || -> RemoteResult<()> {
            if cancelled.is_some_and(|stop| stop.load(Ordering::Acquire)) {
                return Err("SSH closed before desktop approval".into());
            }
            Ok(())
        };
        check_channel()?;
        self.state.file_flags = flags & (FILE_DROP | FILE_SEND);
        for &i in selected {
            owner.include_output(self.state.monitors[i].name.clone());
        }
        if !self.state.pixel_layout {
            owner.share(flags);
        } else if selected.len() > 1 && selected.len() == self.state.monitors.len() {
            owner.share_pixels(flags);
        } else {
            owner.share_selected_pixels(flags);
        }
        if flags != 0 {
            eprintln!(
                "jwm-remote: confirm desktop sharing on the host keyboard with {CONFIRM_KEY} within {CONFIRM_SECONDS}s. Esc declines."
            );
        }
        let deadline = Instant::now() + Duration::from_secs(CONFIRM_SECONDS) + PROTOCOL_TIMEOUT;
        while !self.state.ready {
            check_channel()?;
            let now = Instant::now();
            if now >= deadline {
                return Err("Wayland desktop did not respond in time".into());
            }
            let until = if cancelled.is_some() {
                deadline.min(now + Duration::from_millis(100))
            } else {
                deadline
            };
            self.pump(until, None)?;
        }
        check_channel()?;
        if flags & INPUT != 0 && self.state.keymap.is_none() {
            return Err("Wayland input is missing the approved seat keymap".into());
        }
        let qh = self.queue.handle();
        self.state
            .outputs
            .resize_with(self.state.monitors.len(), Output::default);
        for &i in selected {
            let source = owner.create_source(self.state.monitors[i].name.clone(), &qh, ());
            let session = self.state.manager.as_ref().unwrap().create_session(
                &source,
                manager::Options::PaintCursors,
                &qh,
                i,
            );
            let out = &mut self.state.outputs[i];
            out.source = Some(source);
            out.session = Some(session);
        }
        self.wait(Instant::now() + PROTOCOL_TIMEOUT, |s| {
            selected.iter().all(|&i| s.outputs[i].done)
        })?;
        let mut pixels = 0u64;
        for &i in selected {
            let out = &mut self.state.outputs[i];
            let size = out.size.ok_or("missing Wayland desktop dimensions")?;
            if self.state.pixel_layout && size != self.state.monitors[i].size {
                return Err("Wayland output size changed during desktop approval".into());
            }
            pixels += u64::from(size.0) * u64::from(size.1);
            if pixels > super::super::frame::MAX_PIXELS {
                return Err("shared Wayland displays exceed the total capture budget".into());
            }
            out.storage = Some(allocate_xrgb(self.state.shm.as_ref().unwrap(), &qh, size)?);
        }
        if owner.version() >= WATCH_VERSION {
            self.state.watching = true;
            owner.watch_changes();
        }
        self.sync(Instant::now() + PROTOCOL_TIMEOUT)
    }

    pub(super) fn watching(&self) -> bool {
        self.state.watching
    }

    pub(super) fn changed(&mut self, monitors: &[usize]) -> RemoteResult<bool> {
        self.pump(Instant::now(), None)?;
        Ok(self.state.pending_outputs(monitors).next().is_some())
    }

    /// Each output keeps its own SHM buffer for this grant. Take a
    /// snapshot before requesting frames. A later notification while
    /// waiting for another output belongs to the next capture.
    pub(super) fn changed_outputs(&self, monitors: &[usize]) -> Vec<usize> {
        self.state.pending_outputs(monitors).collect()
    }

    pub(super) fn control(&self) -> Option<(Connection, JwmRemoteDesktopV1, KeymapTable)> {
        Some((
            self.conn.clone(),
            self.state.desktop.clone()?,
            self.state.keymap.as_ref()?.table.clone(),
        ))
    }

    pub(super) fn keyboard(&mut self) -> RemoteResult<(&NativeKeymap, bool)> {
        let caps = self.query(None)? == 2;
        Ok((
            self.state.keymap.as_ref().ok_or("missing Wayland keymap")?,
            caps,
        ))
    }

    pub(super) fn commit_text(&mut self, text: &str) -> RemoteResult<()> {
        if !crate::remote_desktop_protocol::valid_text(text) {
            return Err("unsupported phone text".into());
        }
        self.query(Some(text))?;
        Ok(())
    }

    fn query(&mut self, text: Option<&str>) -> RemoteResult<u32> {
        let desktop = self.state.desktop.as_ref().ok_or("missing Wayland share")?;
        if let Some(text) = text {
            desktop.commit_text(text.as_bytes().to_vec());
        } else {
            desktop.keyboard_state();
        }
        let deadline = Instant::now() + PROTOCOL_TIMEOUT;
        if let Err(e) = self.wait(deadline, |s| s.input_result.is_some()) {
            // Never reuse a response for another input after a timeout.
            self.state.fail("Wayland input check failed");
            return Err(e);
        }
        match self.state.input_result.take() {
            Some(result @ (1 | 2)) => Ok(result),
            _ => Err("Wayland keyboard or text field is not available".into()),
        }
    }

    pub(super) fn request_frames(
        &mut self,
        monitors: &[usize],
        deadline: Instant,
    ) -> RemoteResult<()> {
        self.capture(monitors, None, deadline)
    }

    fn capture(
        &mut self,
        monitors: &[usize],
        target: Option<&wl_buffer::WlBuffer>,
        deadline: Instant,
    ) -> RemoteResult<()> {
        self.state.check()?;
        if target.is_some() && monitors.len() != 1 {
            return Err("a DMA-BUF capture needs one Wayland output".into());
        }
        let qh = self.queue.handle();
        for &i in monitors {
            let out = &mut self.state.outputs[i];
            let frame = out
                .session
                .as_ref()
                .ok_or("display was not authorized")?
                .create_frame(&qh, i);
            let (w, h) = out.size.unwrap();
            frame.attach_buffer(target.unwrap_or_else(|| &out.storage.as_ref().unwrap().1));
            frame.damage_buffer(0, 0, w.into(), h.into());
            frame.capture();
            out.frame = Some(frame);
            out.normal = false;
            out.result = None;
        }
        let wait = self.wait(deadline, |s| {
            monitors.iter().all(|&i| s.outputs[i].result.is_some())
        });
        // End the frame before a failed DMA-BUF attempt can retry in SHM.
        // Revocation and protocol errors remain terminal on this connection.
        for &i in monitors {
            self.state.outputs[i].frame.take().unwrap().destroy();
        }
        wait?;
        if monitors
            .iter()
            .any(|&i| self.state.outputs[i].result != Some(Ok(())))
        {
            return Err("Wayland compositor rejected desktop capture frame".into());
        }
        Ok(())
    }

    pub(super) fn buffer(&self, index: usize) -> (&File, (u16, u16)) {
        let out = &self.state.outputs[index];
        (&out.storage.as_ref().unwrap().0, out.size.unwrap())
    }

    pub(super) fn sync(&mut self, deadline: Instant) -> RemoteResult<()> {
        self.state.synced = false;
        self.conn.display().sync(&self.queue.handle(), ());
        self.wait(deadline, |s| s.synced)
    }

    fn wait(&mut self, deadline: Instant, done: impl Fn(&State) -> bool) -> RemoteResult<()> {
        self.state.check()?;
        while !done(&self.state) {
            if Instant::now() >= deadline || !self.pump(deadline, None)? {
                return Err("Wayland desktop did not respond in time".into());
            }
        }
        Ok(())
    }

    pub(super) fn pump(
        &mut self,
        deadline: Instant,
        wake: Option<BorrowedFd<'_>>,
    ) -> RemoteResult<bool> {
        let ready = pump_wayland(&self.conn, &mut self.queue, &mut self.state, deadline, wake)?;
        self.state.check()?;
        Ok(ready)
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        if let Some(owner) = self.state.desktop.take() {
            owner.destroy();
            let _ = self.conn.flush();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        s: &mut Self,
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
            } if version >= 1 => {
                match interface.as_str() {
                    #[cfg(feature = "remote-h264")]
                    "zwp_linux_dmabuf_v1" if s.viewer.is_none() => {
                        // This global is optional. Withdrawal switches the
                        // existing authorized session back to SHM.
                        s.gpu.bind(registry, name, version, qh);
                        return;
                    }
                    "jwm_remote_desktop_v1" if s.desktop.is_none() => {
                        s.desktop = Some(registry.bind(name, version.min(DESKTOP_VERSION), qh, ()))
                    }
                    "ext_image_copy_capture_manager_v1" if s.manager.is_none() => {
                        s.manager = Some(registry.bind(name, 1, qh, ()))
                    }
                    "wl_shm" if s.shm.is_none() => s.shm = Some(registry.bind(name, 1, qh, ())),
                    _ if s
                        .viewer
                        .as_mut()
                        .is_some_and(|v| v.observe(&interface, version)) => {}
                    _ => return,
                }
                s.globals.push(name);
            }
            wl_registry::Event::GlobalRemove { name } if s.globals.contains(&name) => {
                s.fail("Wayland desktop global withdrawn")
            }
            #[cfg(feature = "remote-h264")]
            wl_registry::Event::GlobalRemove { name } => s.gpu.remove_global(name),
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        s.synced = true;
    }
}

impl Dispatch<JwmRemoteDesktopV1, ()> for State {
    fn event(
        s: &mut Self,
        owner: &JwmRemoteDesktopV1,
        event: desktop::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            desktop::Event::Output {
                name,
                x,
                y,
                width,
                height,
            } if !s.catalog_done => {
                let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                    i16::try_from(x),
                    i16::try_from(y),
                    u16::try_from(width),
                    u16::try_from(height),
                ) else {
                    s.fail("invalid Wayland desktop extent");
                    return;
                };
                if s.monitors.len() >= MAX_OUTPUTS
                    || name.is_empty()
                    || name.len() > 256
                    || name.chars().any(char::is_control)
                    || s.monitors
                        .iter()
                        .any(|m| m.name.eq_ignore_ascii_case(&name))
                    || super::super::frame::validate_dimensions(w, h).is_err()
                {
                    s.fail("invalid or ambiguous Wayland desktop catalog");
                    return;
                }
                s.monitors.push(ActiveMonitor {
                    name,
                    origin: (x, y),
                    size: (w, h),
                    primary: s.monitors.is_empty(),
                });
            }
            desktop::Event::OutputPixels { width, height }
                if !s.catalog_done
                    && owner.version() >= PIXEL_LAYOUT_VERSION
                    && s.pixel_sizes.len() + 1 == s.monitors.len() =>
            {
                match (u16::try_from(width), u16::try_from(height)) {
                    (Ok(w), Ok(h)) if w > 0 && h > 0 => s.pixel_sizes.push((w, h)),
                    _ => s.fail("invalid Wayland output pixel extent"),
                }
            }
            desktop::Event::Done if !s.catalog_done => {
                if owner.version() >= PIXEL_LAYOUT_VERSION
                    && s.pixel_sizes.len() != s.monitors.len()
                {
                    s.fail("incomplete Wayland output pixel catalog");
                }
                s.catalog_done = true;
            }
            desktop::Event::Keymap { fd, size } if !s.ready && s.keymap.is_none() => {
                match read_keymap(fd, size).and_then(|bytes| KeymapTable::native(&bytes)) {
                    Ok(map) => s.keymap = Some(map),
                    Err(_) => s.fail("invalid Wayland desktop keymap"),
                }
            }
            desktop::Event::Ready if s.catalog_done && !s.ready => s.ready = true,
            desktop::Event::OutputChanged { name } if s.watching && s.ready => {
                let Some(out) = s
                    .monitors
                    .iter()
                    .position(|o| o.name == name)
                    .and_then(|i| s.outputs.get_mut(i))
                    .filter(|o| o.session.is_some())
                else {
                    s.fail("change for an unselected Wayland output");
                    return;
                };
                out.changed = true;
            }
            desktop::Event::CursorMode { enabled }
                if s.ready && s.cursor.mode.is_none() && enabled <= 1 =>
            {
                s.cursor.mode = Some(enabled == 1);
            }
            desktop::Event::CursorShape {
                pixels,
                width,
                height,
                hotspot_x,
                hotspot_y,
            } => {
                if s.cursor
                    .shape(File::from(pixels), width, height, hotspot_x, hotspot_y)
                    .is_err()
                {
                    s.fail("invalid Wayland desktop cursor image");
                }
            }
            desktop::Event::CursorPosition { visible, x, y } => {
                if !s.cursor.position(visible, x, y) {
                    s.fail("invalid Wayland desktop cursor position");
                }
            }
            desktop::Event::InputResult { status } if s.ready && s.input_result.is_none() => {
                s.input_result = Some(status)
            }
            desktop::Event::Stopped { reason: 2 } if s.ready && s.failure.is_none() => {
                s.stopped_locally = true;
            }
            desktop::Event::Stopped { reason } => s.fail(match reason {
                1 => "Wayland desktop sharing declined or unavailable",
                2 => "Wayland desktop sharing stopped locally",
                3 => "Wayland display or keyboard layout changed. Start a new share.",
                _ => "Wayland desktop session stopped",
            }),
            _ => s.fail("unexpected Wayland desktop event"),
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, usize> for State {
    fn event(
        s: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: session::Event,
        &i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let out = &mut s.outputs[i];
        match event {
            session::Event::BufferSize { width, height }
                if out.size.is_none() && buffer_layout(width, height).is_ok() =>
            {
                out.size = Some((width as u16, height as u16));
            }
            session::Event::ShmFormat { format } if !out.done => {
                out.xrgb |= format == WEnum::Value(wl_shm::Format::Xrgb8888)
            }
            session::Event::Done if out.size.is_some() && out.xrgb && !out.done => out.done = true,
            #[cfg(feature = "remote-h264")]
            session::Event::DmabufDevice { device } if !out.done => {
                out.formats.read_device(&device)
            }
            #[cfg(feature = "remote-h264")]
            session::Event::DmabufFormat { format, modifiers } if !out.done => {
                out.formats.read_format(format, &modifiers)
            }
            #[cfg(not(feature = "remote-h264"))]
            session::Event::DmabufDevice { .. } | session::Event::DmabufFormat { .. }
                if !out.done => {}
            session::Event::Stopped => s.fail("Wayland display capture stopped"),
            _ => s.fail("invalid or changed Wayland desktop capture constraints"),
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, usize> for State {
    fn event(
        s: &mut Self,
        object: &ExtImageCopyCaptureFrameV1,
        event: frame::Event,
        &i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let out = &mut s.outputs[i];
        if out.frame.as_ref() != Some(object) || out.result.is_some() {
            s.fail("unexpected desktop frame");
            return;
        }
        match event {
            frame::Event::Transform {
                transform: WEnum::Value(wl_output::Transform::Normal),
            } if !out.normal => out.normal = true,
            frame::Event::Ready if out.normal => {
                // Clear the hint in protocol order. Another monitor can still
                // be in flight when a new change arrives for this one.
                out.changed = false;
                out.result = Some(Ok(()));
            }
            frame::Event::Failed { .. } => out.result = Some(Err(())),
            frame::Event::PresentationTime { .. } | frame::Event::Damage { .. } => {}
            _ => s.fail("Wayland desktop frame failed or changed transform"),
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        s: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(viewer) = &mut s.viewer
            && let wl_shm::Event::Format {
                format: WEnum::Value(wl_shm::Format::Xrgb8888),
            } = event
        {
            viewer.xrgb = true;
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(State: ignore ExtImageCaptureSourceV1);

fn supported_flags(version: u32, flags: u32) -> RemoteResult<u32> {
    if flags & CONFIRM_VIEW != 0 && version < 5 {
        return Err(
            "update the JWM Wayland host for physical approval of a view-only share".into(),
        );
    }
    Ok(match version {
        0 | 1 => flags & !(FILE_DROP | FILE_SEND),
        2 | 3 => flags & !FILE_SEND,
        _ => flags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn native_viewer_probe_does_not_need_local_sharing_or_request_handoff() {
        use crate::backend::wayland::state::{JwmClientState, JwmWaylandState};
        use crate::backend::wayland_udev::{
            image_copy_capture::wire_test_client::{Server, test_output},
            viewer_handoff,
        };
        use smithay::wayland::presentation::PresentationState;
        use std::{sync::Arc, thread};

        for (handoff, presentation) in [(true, true), (true, false), (false, true)] {
            let mut server = Server::new();
            let mut dh = server.display.handle();
            let output = test_output("VIEWER");
            output.create_global::<JwmWaylandState>(&dh);
            server.state.outputs.push(output);
            if handoff {
                viewer_handoff::init(&dh);
            }
            if presentation {
                server.state.presentation_state =
                    PresentationState::new::<JwmWaylandState>(&dh, libc::CLOCK_MONOTONIC as u32);
            }
            let (peer, stream) = UnixStream::pair().unwrap();
            dh.insert_client(peer, Arc::new(JwmClientState::default()))
                .unwrap();
            let probe = thread::spawn(move || {
                Wire::viewer_available(Connection::from_socket(stream).unwrap()).unwrap()
            });
            let deadline = Instant::now() + PROTOCOL_TIMEOUT;
            while !probe.is_finished() {
                server.roundtrip();
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(probe.join().unwrap(), handoff && presentation);
            assert!(server.state.image_capture_pending.is_none());
            assert!(server.state.toplevels.is_empty());
            assert!(!viewer_handoff::registered_for_test(&server.state));
        }
    }

    #[test]
    fn only_completed_unchanged_outputs_are_reusable_within_the_selected_plan() {
        let mut state = State::default();
        state.outputs.resize_with(4, Output::default);
        let selected = [3, 1, 2];
        assert!(state.pending_outputs(&selected).eq(selected));
        for i in selected {
            state.outputs[i].result = Some(Ok(()));
        }
        assert!(state.pending_outputs(&selected).next().is_none());
        state.outputs[1].changed = true;
        let requested: Vec<_> = state.pending_outputs(&selected).collect();
        assert_eq!(requested, [1]);
        // The other head can change while this copy is in flight.
        state.outputs[3].changed = true;
        state.outputs[1].changed = false;
        assert!(state.pending_outputs(&selected).eq([3]));
        state.outputs[2].result = Some(Err(()));
        assert!(state.pending_outputs(&selected).eq([3, 2]));
        assert!(state.pending_outputs(&[1]).next().is_none());
    }

    #[test]
    fn required_physical_approval_cannot_be_downgraded() {
        for version in 1..=4 {
            assert!(supported_flags(version, CONFIRM_VIEW).is_err());
            assert_eq!(supported_flags(version, 0).unwrap(), 0);
        }
        assert_eq!(
            supported_flags(DESKTOP_VERSION, CONFIRM_VIEW).unwrap(),
            CONFIRM_VIEW
        );
    }

    #[test]
    fn earlier_compositors_keep_only_supported_drop_directions() {
        let base = INPUT | crate::remote_desktop_protocol::CLIPBOARD;
        let both = base | FILE_DROP | FILE_SEND;
        assert_eq!(supported_flags(1, both).unwrap(), base);
        for v in 2..=3 {
            assert_eq!(supported_flags(v, both).unwrap(), base | FILE_DROP);
            assert_eq!(supported_flags(v, base | FILE_SEND).unwrap(), base);
        }
        assert_eq!(supported_flags(DESKTOP_VERSION, both).unwrap(), both);
        assert_eq!(supported_flags(DESKTOP_VERSION, base).unwrap(), base);
    }
}
