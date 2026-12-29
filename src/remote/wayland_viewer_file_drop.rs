//! Native file drops on the desktop viewer. DnD and selection offers share
//! one wl_data_device. Only a real COPY drop on the current picture can
//! request URI bytes. The existing clipboard worker stages the transfer.
use super::{Desktop, DisplayMenu, Mapping, State, WaylandViewer, map_point};
use crate::{
    backend::clipboard_offer::{URI_LIST_MIME, is_secret, parse_file_list},
    remote::{
        clipboard_policy::ClipboardDirection,
        clipboard_sync::{ClipboardControl, Destination},
        wayland_desktop::{DropPipe, DropSite, read_available},
        x11_drag::Session,
    },
    remote_desktop_protocol::client::{
        jwm_remote_desktop_v1::JwmRemoteDesktopV1,
        jwm_remote_file_drop_v1::{Event as DropEvent, JwmRemoteFileDropV1 as DropObject},
    },
};
use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    protocol::{
        wl_data_device::{self as device, WlDataDevice as Device},
        wl_data_device_manager::{DndAction, WlDataDeviceManager as Manager},
        wl_data_offer::{self as offer, WlDataOffer as Handle},
    },
};

const READ_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const REDRAW_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Types {
    uris: bool,
    private: bool,
    copy: bool,
    chosen: bool,
}

impl Types {
    fn add(&mut self, mime: String) {
        self.uris |= mime == URI_LIST_MIME;
        self.private |= is_secret(&[mime]);
    }

    fn allowed(&self) -> bool {
        self.uris && self.copy && !self.private
    }
}

struct Offer {
    handle: Handle,
    types: Types,
}

impl Drop for Offer {
    fn drop(&mut self) {
        if self.handle.is_alive() {
            self.handle.destroy();
        }
    }
}

struct Hover {
    offer: Offer,
    serial: u32,
    position: (f64, f64),
    accepted: Option<bool>,
}

impl Hover {
    fn accept(&mut self, allowed: bool) {
        let accepted = allowed && self.offer.types.allowed();
        if self.accepted != Some(accepted) {
            self.offer
                .handle
                .accept(self.serial, accepted.then(|| URI_LIST_MIME.into()));
            if accepted {
                self.offer
                    .handle
                    .set_actions(DndAction::Copy, DndAction::Copy);
            }
            self.accepted = Some(accepted);
        }
    }
}

struct Reading {
    offer: Offer,
    socket: UnixStream,
    bytes: Vec<u8>,
    destination: Destination,
    until: Instant,
}

// A compositor can discard a commit during an otherwise valid drag.
// Keep the offer, never request bytes or deliver on an unconfirmed frame.
struct Redraw {
    last: Mapping,
    until: Instant,
}

impl Redraw {
    fn matches(&self, next: Mapping) -> bool {
        self.last
            == Mapping {
                sequence: self.last.sequence,
                generation: self.last.generation,
                ..next
            }
    }
}

fn destination(mapping: Mapping, (x, y): (f64, f64)) -> Option<Destination> {
    let (x, y, _, _) = map_point(mapping, x, y)?;
    Some(Destination::Host {
        x: i16::try_from(x).ok()?,
        y: i16::try_from(y).ok()?,
        geometry: mapping.geometry_epoch,
    })
}

pub(super) struct Target {
    device: Device,
    control: ClipboardControl,
    announced: Option<Offer>,
    hover: Option<Hover>,
    dropped: Option<Hover>,
    reading: Option<Reading>,
    redraw: Option<Redraw>,
}

impl Drop for Target {
    fn drop(&mut self) {
        self.cancel();
        self.device.release();
    }
}

impl Target {
    pub(super) fn cancel(&mut self) {
        self.announced = None;
        self.hover = None;
        self.dropped = None;
        self.reading = None;
        self.redraw = None;
    }

    pub(super) fn pause(&mut self, last: Option<Mapping>, now: Instant) {
        if self.redraw.is_none()
            && let Some(last) = last
            && (self.hover.is_some() || self.dropped.is_some() || self.reading.is_some())
        {
            self.redraw = Some(Redraw {
                last,
                until: now + REDRAW_TIMEOUT,
            });
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        let read = self.reading.as_ref().map(|r| r.until);
        if let Some(redraw) = &self.redraw {
            // The URI read still expires while a discarded frame is retried.
            return Some(read.map_or(redraw.until, |until| until.min(redraw.until)));
        }
        read.map(|until| until.min(Instant::now() + POLL_INTERVAL))
    }

    fn update_hover(&mut self, picture: Option<Mapping>) {
        if let Some(hover) = &mut self.hover {
            let preview = picture.or_else(|| {
                self.redraw
                    .as_ref()
                    .filter(|_| hover.accepted == Some(true))
                    .map(|r| r.last)
            });
            hover.accept(
                self.reading.is_none()
                    && self.dropped.is_none()
                    && self.control.drag_active()
                    && preview
                        .and_then(|map| destination(map, hover.position))
                        .is_some(),
            );
        }
    }

    fn receive(&mut self, picture: Option<Mapping>) {
        let Some(hover) = self.dropped.take() else {
            return;
        };
        let Some(destination) = picture.and_then(|map| destination(map, hover.position)) else {
            return;
        };
        if self.reading.is_some()
            || !self.control.drag_active()
            || hover.accepted != Some(true)
            || !hover.offer.types.allowed()
            || !hover.offer.types.chosen
        {
            return;
        }
        let Ok((socket, writer)) = UnixStream::pair() else {
            return;
        };
        if socket.set_nonblocking(true).is_err() {
            return;
        }
        hover
            .offer
            .handle
            .receive(URI_LIST_MIME.into(), writer.as_fd());
        self.reading = Some(Reading {
            offer: hover.offer,
            socket,
            bytes: Vec::new(),
            destination,
            until: Instant::now() + READ_TIMEOUT,
        });
    }

    fn poll(&mut self, now: Instant, picture: Option<Mapping>) {
        if let Some(redraw) = &self.redraw {
            if now >= redraw.until || picture.is_some_and(|m| !redraw.matches(m)) {
                self.cancel();
                return;
            }
            if picture.is_none() {
                // Release this source without cancelling a newer hover.
                if self.reading.as_ref().is_some_and(|r| now >= r.until) {
                    self.reading = None;
                }
                return;
            }
            self.redraw = None;
        }
        self.receive(picture);
        let Some(mut read) = self.reading.take() else {
            return;
        };
        if now >= read.until
            || !read.offer.types.allowed()
            || !read.offer.types.chosen
            || !self.control.drag_active()
            || !matches!((read.destination, picture), (Destination::Host { geometry, .. }, Some(m)) if m.geometry_epoch == geometry)
        {
            return;
        }
        match read_available(&mut read.socket, &mut read.bytes) {
            Ok(false) => self.reading = Some(read),
            Ok(true) => {
                if let Some(paths) = parse_file_list(URI_LIST_MIME, &read.bytes)
                    && self.control.send_drop(paths, read.destination)
                {
                    read.offer.handle.finish();
                }
            }
            Err(_) => {}
        }
    }
}

// The viewer binds only the release watcher. No share or input request
// is made on its own desktop. The peer gets no local coordinates.
pub(super) struct Reverse {
    desktop: JwmRemoteDesktopV1,
    control: ClipboardControl,
    pressed: Option<DropSite>,
    release_keys_on_leave: bool,
}

impl Drop for Reverse {
    fn drop(&mut self) {
        self.pressed = None;
        if self.desktop.is_alive() {
            self.desktop.destroy();
        }
    }
}

wayland_client::delegate_noop!(State: ignore JwmRemoteDesktopV1);

impl Dispatch<DropObject, DropPipe> for State {
    fn event(
        _: &mut Self,
        _: &DropObject,
        event: DropEvent,
        pipe: &DropPipe,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        pipe.handle(event);
    }
}

pub(super) fn outside_window(map: Mapping, (x, y): (f64, f64)) -> bool {
    // Logical surface coordinates include the black bars around the image.
    x.is_finite()
        && y.is_finite()
        && (x < 0. || y < 0. || x >= f64::from(map.viewport.0) || y >= f64::from(map.viewport.1))
}

impl Desktop {
    pub(super) fn watch_viewer_press(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<State>,
        serial: u32,
    ) {
        self.cancel_viewer_press();
        if let Some(r) = &mut self.reverse_drop
            && self.local_buttons.len() == 1
            && self.buttons.len() == 1
            && self.grab.confinement.is_none()
            && r.control.drag_active()
        {
            r.pressed = DropSite::watch(&r.desktop, conn, qh, serial);
        }
    }

    pub(super) fn dragging_out(&self) -> bool {
        self.reverse_drop
            .as_ref()
            .is_some_and(|r| r.pressed.is_some() && r.control.drag_active())
    }

    pub(super) fn cancel_viewer_press(&mut self) {
        if let Some(r) = &mut self.reverse_drop {
            r.pressed = None;
            r.release_keys_on_leave = false;
        }
    }

    pub(super) fn leaving_after_drop(&self) -> bool {
        self.focused
            && self.drop_picture().is_some()
            && self
                .reverse_drop
                .as_ref()
                .is_some_and(|r| r.release_keys_on_leave && r.control.drag_active())
    }

    pub(super) fn take_outside_release(&mut self) -> Option<u32> {
        let site = self.reverse_drop.as_mut()?.pressed.take()?;
        if !self.local_buttons.is_empty()
            || !outside_window(self.drop_picture()?, self.position?)
            || !site.pending()
        {
            return None;
        }
        let r = self.reverse_drop.as_mut()?;
        let token = r.control.release_native(site)?;
        // The next pointer leave can arrive after this drop was polled.
        r.release_keys_on_leave = self.grab.seamless.is_none() && !self.keys.is_empty();
        Some(token)
    }

    fn allows_drop(&self) -> bool {
        self.admitted
            && !self.closing
            && !self.reconnecting
            && self.pointer_enabled
            && self.clipboard
            && self.failure.is_none()
            && self.buttons.is_empty()
            && !self.menu.as_ref().is_some_and(DisplayMenu::is_open)
    }

    fn drop_picture(&self) -> Option<Mapping> {
        self.presented.filter(|_| self.allows_drop())
    }

    pub(in crate::remote::wayland_viewer) fn disable_forward_drop(&mut self) {
        self.file_drop = None;
    }

    pub(super) fn poll_reverse_drop(&mut self, closed: bool) {
        // A frame ACK can defer input. Check the watch as we take the
        // batch, including a local restriction the worker has yet to apply.
        if self
            .reverse_drop
            .as_ref()
            .is_some_and(|r| closed || self.user_restricted_clipboard || !r.control.drag_active())
        {
            self.disable_reverse_drop();
        }
    }

    pub(in crate::remote::wayland_viewer) fn disable_reverse_drop(&mut self) {
        use super::ViewerEvent::{Button, DropOutside, Key, Pointer};
        self.reverse_drop = None;
        // A frame ACK may have kept both edges local. Omit each matching
        // pair without turning a cancelled drop into a remote click.
        let mut kept = Vec::with_capacity(self.events.len());
        let mut held = Some(self.keys.len() + self.buttons.len());
        let mut clean = 0;
        let mut unmatched = None;
        for event in self.events.drain(..).rev() {
            match event {
                DropOutside { .. } => {
                    unmatched = Some(clean);
                    continue;
                }
                Button {
                    button: 1,
                    pressed: true,
                } if unmatched.take().is_some() => continue,
                Key { pressed, .. } | Button { pressed, .. } => {
                    held = held.and_then(|n| n.checked_add_signed(if pressed { -1 } else { 1 }));
                }
                Pointer { .. } => {}
                _ => held = None,
            }
            kept.push(event);
            if held == Some(0) {
                clean = kept.len();
            }
        }
        if let Some(fresh) = unmatched {
            // A previous poll took this press. Fence it, keeping only
            // gestures that started after all earlier holds had ended.
            self.events.extend(kept.drain(fresh..).rev());
            self.invalidate_events();
            self.queue_release_all();
            if fresh == 0 {
                self.release();
            }
        }
        self.events.extend(kept.into_iter().rev());
    }

    pub(super) fn disable_file_drop(&mut self) {
        self.disable_forward_drop();
        self.disable_reverse_drop();
    }

    pub(in crate::remote::wayland_viewer) fn poll_file_drop(&mut self, now: Instant, closed: bool) {
        let allowed = self.allows_drop();
        if let Some(target) = &mut self.file_drop {
            if closed || !target.control.drag_active() {
                self.disable_forward_drop();
            } else if !allowed {
                target.cancel();
            } else {
                target.poll(now, self.presented);
                target.update_hover(self.presented);
            }
        }
    }

    fn drag_directions(&self, globals: &super::Globals) -> u8 {
        if self.device.is_none() || self.pointer.is_none() {
            return 0;
        }
        let mut mask = 0;
        if globals.data_device.is_some() {
            mask |= ClipboardDirection::ToHost.mask();
        }
        // Respect a requested pointer confinement for the entire session.
        if globals.jwm_desktop.is_some() && self.grab.constraints.is_none() {
            mask |= ClipboardDirection::FromHost.mask();
        }
        mask
    }
}

impl WaylandViewer {
    pub(in crate::remote) fn supports_file_drop(&self, directions: u8) -> bool {
        self.state
            .desktop
            .as_ref()
            .is_some_and(|d| d.drag_directions(&self.state.desktop_globals) & directions != 0)
    }

    pub(in crate::remote) fn enable_file_drop(
        &mut self,
        control: ClipboardControl,
        directions: u8,
    ) {
        let Some(d) = self
            .state
            .desktop
            .as_mut()
            .filter(|d| d.admitted && d.pointer_enabled)
        else {
            return;
        };
        let Some(seat) = &d.device else { return };
        let qh = self.queue.handle();
        let globals = &self.state.desktop_globals;
        let directions = directions & d.drag_directions(globals);
        if directions == 0 {
            return;
        }
        if let Some(name) = globals.jwm_desktop
            && directions & ClipboardDirection::FromHost.mask() != 0
        {
            d.reverse_drop = Some(Box::new(Reverse {
                desktop: self.registry.bind(name, 3, &qh, ()),
                control: control.clone(),
                pressed: None,
                release_keys_on_leave: false,
            }));
        }
        control.enable_drag(Session::native_viewer(d.reverse_drop.is_some()));
        let Some(name) = globals
            .data_device
            .filter(|_| directions & ClipboardDirection::ToHost.mask() != 0)
        else {
            return;
        };
        let manager: Manager = self.registry.bind(name, 3, &qh, ());
        let device = manager.get_data_device(seat, &qh, ());
        d.file_drop = Some(Box::new(Target {
            device,
            control,
            announced: None,
            hover: None,
            dropped: None,
            reading: None,
            redraw: None,
        }));
    }
}

wayland_client::delegate_noop!(State: ignore Manager);

impl Dispatch<Device, ()> for State {
    wayland_client::event_created_child!(State, Device, [0 => (Handle, ())]);

    fn event(
        state: &mut Self,
        device: &Device,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(d) = state.desktop.as_mut() else {
            return;
        };
        let picture = d.drop_picture();
        let Some(target) = d.file_drop.as_mut().filter(|t| t.device == *device) else {
            if let device::Event::DataOffer { id } = event {
                id.destroy();
            }
            return;
        };
        match event {
            device::Event::DataOffer { id } => {
                target.announced = Some(Offer {
                    handle: id,
                    types: Types::default(),
                });
            }
            device::Event::Selection { .. } => {
                // Clipboard observation has its own negotiated data-control path.
                target.announced = None;
            }
            device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                target.hover = target
                    .announced
                    .take()
                    .filter(|o| {
                        id.as_ref() == Some(&o.handle) && d.surface.as_ref() == Some(&surface)
                    })
                    .map(|offer| Hover {
                        offer,
                        serial,
                        position: (x, y),
                        accepted: None,
                    });
            }
            device::Event::Motion { x, y, .. } => {
                if let Some(hover) = &mut target.hover {
                    hover.position = (x, y);
                }
            }
            device::Event::Drop => {
                if target.dropped.is_none() {
                    target.dropped = target.hover.take();
                }
            }
            // A leave after the drop does not cancel the request for bytes.
            device::Event::Leave => target.hover = None,
            _ => {}
        }
        target.update_hover(picture);
    }
}

impl Dispatch<Handle, ()> for State {
    fn event(
        state: &mut Self,
        handle: &Handle,
        event: offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(d) = state.desktop.as_mut() else {
            return;
        };
        let picture = d.drop_picture();
        let Some(target) = d.file_drop.as_mut() else {
            return;
        };
        let Some(offer) = target
            .announced
            .iter_mut()
            .chain(target.hover.iter_mut().map(|h| &mut h.offer))
            .chain(target.dropped.iter_mut().map(|h| &mut h.offer))
            .chain(target.reading.iter_mut().map(|r| &mut r.offer))
            .find(|o| o.handle == *handle)
        else {
            return;
        };
        match event {
            offer::Event::Offer { mime_type } => offer.types.add(mime_type),
            offer::Event::SourceActions { source_actions } => {
                offer.types.copy = matches!(source_actions, WEnum::Value(actions) if actions.contains(DndAction::Copy));
            }
            offer::Event::Action { dnd_action } => {
                offer.types.chosen = dnd_action == WEnum::Value(DndAction::Copy);
            }
            _ => {}
        }
        // A source can change its actions while the pointer stays still.
        target.update_hover(picture);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::clipboard_offer::MAX_TEXT_BYTES;
    use std::io::{self, Write};

    #[test]
    fn only_explicit_copy_offers_without_private_hints_are_eligible() {
        let mut types = Types::default();
        types.add("text/plain".into());
        types.copy = true;
        assert!(!types.allowed());
        types.add(URI_LIST_MIME.into());
        assert!(types.allowed());
        types.copy = false;
        assert!(!types.allowed());
        types.copy = true;
        types.add("application/X-Secret".into());
        types.add(URI_LIST_MIME.into());
        assert!(!types.allowed());
    }

    fn picture() -> Mapping {
        Mapping {
            sequence: 42,
            source_epoch: 2,
            geometry_epoch: 17,
            generation: 1,
            viewport: (160, 120),
            buffer_scale: 2,
            encoded: (160, 90),
            source: (640, 360),
        }
    }

    #[test]
    fn drag_out_requires_release_outside_the_logical_surface_including_bars() {
        for p in [
            (0., 0.),
            (159.99, 119.99),
            (45., 3.),
            (f64::NAN, -1.),
            (-1., f64::INFINITY),
        ] {
            assert!(!outside_window(picture(), p));
        }
        for p in [(-0.01, 60.), (80., -1.), (160., 60.), (80., 120.)] {
            assert!(outside_window(picture(), p));
        }
    }

    #[test]
    fn native_desktop_pointer_leave_preserves_ctrl_drop_without_a_grab() {
        use super::super::{Device as Input, KeymapTable, ViewerEvent::*, WlSurface, ptr};
        enum Step {
            Joined,
            Polled,
            Restricted,
            NotSent,
            NarrowFirst,
            NextPress,
            Blur,
        }
        use Step::*;

        // No compositor. Keep the local v3 watch alive until the primary release.
        let (socket, _peer) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let qh = conn.new_event_queue::<State>().handle();
        let registry = conn.display().get_registry(&qh, ());
        let pointer = ptr::WlPointer::inert(conn.backend().downgrade());
        for step in [
            Joined,
            Polled,
            Restricted,
            NotSent,
            NarrowFirst,
            NextPress,
            Blur,
        ] {
            let control = ClipboardControl::for_test(7);
            control.enable_drag(Session::native_viewer(true));
            let surface = WlSurface::inert(conn.backend().downgrade());
            let mut state = State::new(160, 120);
            let d = state.desktop.insert(Box::new(Desktop {
                admitted: true,
                focused: true,
                pointer_enabled: true,
                clipboard: true,
                surface: Some(surface.clone()),
                presented: Some(picture()),
                position: Some((80., 60.)),
                negotiated: Some(KeymapTable::empty()),
                keys: [37].into(),
                local_keys: [37].into(),
                reverse_drop: Some(Box::new(Reverse {
                    desktop: registry.bind(1, 3, &qh, ()),
                    control: control.clone(),
                    pressed: None,
                    release_keys_on_leave: false,
                })),
                ..Default::default()
            }));
            if matches!(step, NarrowFirst) {
                d.user_restricted_clipboard = true;
                d.push(NarrowClipboard);
            }
            d.button(1, true, &qh, &conn, 1);
            if !matches!(step, NotSent | NarrowFirst) {
                d.events(false);
            }
            d.motion(160., 60., &qh);
            d.button(1, false, &qh, &conn, 2);
            assert!(d.keys.contains(&37) && d.leaving_after_drop());
            let mut events = Vec::new();
            match step {
                Joined => {}
                Polled => events = d.events(false),
                Blur => {
                    d.keyboard_leave();
                    assert_eq!(d.events(false), [ReleaseAll]);
                    continue;
                }
                Restricted => control.policy().narrow(3).unwrap(),
                NotSent => {
                    d.disable_reverse_drop();
                    assert!(matches!(d.events(false).as_slice(), [Pointer { .. }]));
                    assert!(d.keys.contains(&37));
                    continue;
                }
                NarrowFirst => {
                    assert!(control.drag_active());
                    assert!(matches!(
                        d.events(false).as_slice(),
                        [NarrowClipboard, Pointer { .. }]
                    ));
                    continue;
                }
                NextPress => {
                    d.disable_reverse_drop();
                    d.key(37, false);
                    d.motion(80., 60., &qh);
                    d.button(1, true, &qh, &conn, 4);
                    assert!(matches!(
                        d.events(false).as_slice(),
                        [
                            ReleaseAll,
                            Pointer { .. },
                            Button {
                                button: 1,
                                pressed: true
                            }
                        ]
                    ));
                    assert!(d.buttons.contains(&1));
                    continue;
                }
            }
            let leave = ptr::Event::Leave { serial: 3, surface };
            <State as Dispatch<_, _>>::event(&mut state, &pointer, leave, &Input, &conn, &qh);
            let d = state.desktop.as_mut().unwrap();
            assert!(d.keys.is_empty() && !d.leaving_after_drop());
            d.key(37, false);
            events.extend(d.events(false));
            if matches!(step, Restricted) {
                assert_eq!(events, [ReleaseAll]);
            } else {
                assert!(matches!(events.first(), Some(DropOutside { token }) if *token != 0));
                assert!(matches!(
                    events[1..],
                    [Key {
                        keycode: 37,
                        pressed: false
                    }]
                ));
            }
        }
    }

    #[test]
    fn a_retried_commit_must_preserve_the_entire_display_mapping() {
        let last = picture();
        let wait = Redraw {
            last,
            until: Instant::now() + REDRAW_TIMEOUT,
        };
        assert!(wait.matches(Mapping {
            sequence: 43,
            generation: 2,
            ..last
        }));
        for changed in [
            Mapping {
                source_epoch: 3,
                ..last
            },
            Mapping {
                geometry_epoch: 18,
                ..last
            },
            Mapping {
                viewport: (150, 120),
                ..last
            },
            Mapping {
                buffer_scale: 1,
                ..last
            },
            Mapping {
                encoded: (144, 90),
                ..last
            },
            Mapping {
                source: (800, 360),
                ..last
            },
        ] {
            assert!(!wait.matches(changed));
        }
    }

    #[test]
    fn discarded_frame_preserves_both_drop_deadlines() -> io::Result<()> {
        use std::io::Read;
        let (client, _server) = UnixStream::pair()?;
        let conn = Connection::from_socket(client).unwrap();
        let backend = conn.backend().downgrade();
        let now = Instant::now();
        let redraw_due = now + REDRAW_TIMEOUT;
        for read_due in [
            now + Duration::from_millis(100),
            redraw_due,
            now + READ_TIMEOUT,
        ] {
            let (socket, mut source) = UnixStream::pair()?;
            socket.set_nonblocking(true)?;
            source.set_nonblocking(true)?;
            let control = ClipboardControl::for_test(7);
            control.enable_drag(Session::native_viewer(false));
            let mut target = Target {
                device: Device::inert(backend.clone()),
                control,
                announced: None,
                hover: None,
                dropped: None,
                reading: Some(Reading {
                    offer: Offer {
                        handle: Handle::inert(backend.clone()),
                        types: Types {
                            uris: true,
                            copy: true,
                            chosen: true,
                            private: false,
                        },
                    },
                    socket,
                    bytes: Vec::new(),
                    destination: destination(picture(), (80., 60.)).unwrap(),
                    until: read_due,
                }),
                redraw: None,
            };
            target.pause(Some(picture()), now);
            let due = read_due.min(redraw_due);
            assert_eq!(target.deadline(), Some(due));
            if read_due > redraw_due {
                // A matching frame in time resumes the original read.
                target.poll(due - Duration::from_millis(1), Some(picture()));
                assert!(target.redraw.is_none() && target.reading.is_some());
                target.pause(Some(picture()), due);
                target.poll(due + REDRAW_TIMEOUT, Some(picture()));
            } else {
                target.poll(due, None);
            }
            assert_eq!(source.read(&mut [0])?, 0);
            assert!(target.reading.is_none());
            assert_eq!(
                target.deadline(),
                (read_due < redraw_due).then_some(redraw_due)
            );
        }
        Ok(())
    }

    #[test]
    fn drop_uses_presented_scale_and_geometry_and_rejects_letterbox_bars() {
        let map = picture();
        assert_eq!(
            destination(map, (80., 60.)),
            Some(Destination::Host {
                x: 320,
                y: 180,
                geometry: 17,
            })
        );
        for pos in [(0., 14.99), (0., 105.), (160., 60.), (f64::NAN, 60.)] {
            assert_eq!(destination(map, pos), None);
        }
        let large = Mapping {
            source: (u16::MAX, 360),
            ..map
        };
        assert_eq!(destination(large, (155., 60.)), None);
    }

    #[test]
    fn partial_uri_lists_wait_for_eof_without_blocking() -> io::Result<()> {
        let (mut reader, mut writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let mut bytes = Vec::new();
        assert!(!read_available(&mut reader, &mut bytes)?);
        writer.write_all(b"file:///tmp/one\r\n")?;
        assert!(!read_available(&mut reader, &mut bytes)?);
        writer.write_all(b"file:///tmp/two\r\n")?;
        drop(writer);
        assert!(read_available(&mut reader, &mut bytes)?);
        assert_eq!(bytes, b"file:///tmp/one\r\nfile:///tmp/two\r\n");
        Ok(())
    }

    #[test]
    fn bound_applies_to_the_whole_drop_even_with_an_endless_source() {
        let mut bytes = vec![b'x'; MAX_TEXT_BYTES - 1];
        assert!(read_available(&mut &b"x"[..], &mut bytes).unwrap());
        let error = read_available(&mut io::repeat(b'x'), &mut bytes).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(bytes.len(), MAX_TEXT_BYTES + 1);
    }
}
