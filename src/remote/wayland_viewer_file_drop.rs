//! Native file drops on the desktop viewer. DnD and selection offers share
//! one wl_data_device. Only a real COPY drop on the current picture can
//! request URI bytes. The existing clipboard worker stages the transfer.
use super::{Desktop, DisplayMenu, Mapping, State, WaylandViewer, map_point};
use crate::{
    backend::clipboard_offer::{MAX_TEXT_BYTES, URI_LIST_MIME, is_secret, parse_file_list},
    remote::{
        clipboard_sync::{ClipboardControl, Destination},
        x11_drag::Session,
    },
};
use std::{
    io::{self, Read},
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

// Bound work and storage even if the source supplies an endless list.
// Never wait on a foreign writer from the presentation/input loop.
fn read_available(reader: &mut impl Read, bytes: &mut Vec<u8>) -> io::Result<bool> {
    let remaining = MAX_TEXT_BYTES.saturating_sub(bytes.len()) + 1;
    let result = reader.take(remaining as u64).read_to_end(bytes);
    if bytes.len() > MAX_TEXT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file drop URI list too large",
        ));
    }
    match result {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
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
        if let Some(redraw) = &self.redraw {
            return Some(redraw.until);
        }
        self.reading
            .as_ref()
            .map(|r| r.until.min(Instant::now() + POLL_INTERVAL))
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

impl Desktop {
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

    pub(in crate::remote::wayland_viewer) fn disable_file_drop(&mut self) {
        self.file_drop = None;
    }

    pub(in crate::remote::wayland_viewer) fn poll_file_drop(&mut self, now: Instant, closed: bool) {
        let allowed = self.allows_drop();
        if let Some(target) = &mut self.file_drop {
            if closed || !target.control.drag_active() {
                self.disable_file_drop();
            } else if !allowed {
                target.cancel();
            } else {
                target.poll(now, self.presented);
                target.update_hover(self.presented);
            }
        }
    }
}

impl WaylandViewer {
    pub(in crate::remote) fn supports_file_drop(&self) -> bool {
        self.state.desktop_globals.data_device.is_some()
            && self
                .state
                .desktop
                .as_ref()
                .is_some_and(|d| d.device.is_some() && d.pointer.is_some())
    }

    pub(in crate::remote) fn enable_file_drop(&mut self, control: ClipboardControl) {
        let Some(name) = self.state.desktop_globals.data_device else {
            return;
        };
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
        let manager: Manager = self.registry.bind(name, 3, &qh, ());
        let device = manager.get_data_device(seat, &qh, ());
        control.enable_drag(Session::native_viewer());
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
    use std::io::Write;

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
