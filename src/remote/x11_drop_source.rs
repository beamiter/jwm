//! Deliver an already staged copy to the X11 window chosen at button-up.
//! A transfer can take long enough for that window to move or disappear.
//! Never retarget a drop to whatever now happens to occupy the same point.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use x11rb::NONE;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
    SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::{ConnectionExt as _, GrabServer};

use super::RemoteResult;
use super::x11_drop_target::Atoms;
use crate::backend::clipboard_offer::{
    MAX_TEXT_BYTES, file_list_payloads, x11_selection_time_is_valid,
};

const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Eq)]
struct Target {
    window: Window,
    recipient: Window,
    version: u32,
    local: (i16, i16),
}

fn locate(conn: &RustConnection, atoms: &Atoms, root: Window, x: i16, y: i16) -> Option<Target> {
    let property = |window, atom, kind: AtomEnum| {
        let reply = conn
            .get_property(false, window, atom, kind, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        if reply.type_ != Atom::from(kind) || reply.bytes_after != 0 {
            return None;
        }
        reply.value32()?.next()
    };
    // Look through WM frames without following unbounded client window trees.
    let mut window = root;
    for _ in 0..32 {
        let point = conn
            .translate_coordinates(root, window, x, y)
            .ok()?
            .reply()
            .ok()?;
        if !point.same_screen {
            return None;
        }
        if window != root || point.child == NONE {
            // XDND requires a proxy to name itself. Send the event to the
            // proxy but keep the original target in ClientMessage.window.
            let proxy = |w| property(w, atoms.XdndProxy, AtomEnum::WINDOW);
            let recipient = proxy(window)
                .filter(|&p| p != NONE && proxy(p) == Some(p))
                .unwrap_or(window);
            if let Some(version) = property(recipient, atoms.XdndAware, AtomEnum::ATOM)
                && version >= 3
            {
                return Some(Target {
                    window,
                    recipient,
                    version: version.min(5),
                    local: (point.dst_x, point.dst_y),
                });
            }
        }
        if point.child == NONE {
            break;
        }
        window = point.child;
    }
    None
}

/// A private connection keeps the short-lived source and its selection
/// requests independent of both the viewer and the CLIPBOARD owner.
pub(super) struct DropSite {
    conn: RustConnection,
    atoms: Atoms,
    root: Window,
    x: i16,
    y: i16,
    target: Target,
}

impl DropSite {
    pub(super) fn probe(display: Option<&str>, x: i16, y: i16) -> Option<Self> {
        let (conn, screen) = xbar_core::x11_connection::connect(display).ok()?;
        let screen = conn.setup().roots.get(screen)?;
        if x < 0
            || y < 0
            || x as u16 >= screen.width_in_pixels
            || y as u16 >= screen.height_in_pixels
        {
            return None;
        }
        let root = screen.root;
        let atoms = Atoms::new(&conn).ok()?.reply().ok()?;
        let target = locate(&conn, &atoms, root, x, y)?;
        Some(Self {
            conn,
            atoms,
            root,
            x,
            y,
            target,
        })
    }

    fn unchanged(&self) -> bool {
        locate(&self.conn, &self.atoms, self.root, self.x, self.y).as_ref() == Some(&self.target)
    }

    pub(super) fn deliver(self, paths: &[PathBuf], allowed: impl Fn() -> bool) -> bool {
        if paths.is_empty() || !allowed() || !self.unchanged() {
            return false;
        }
        let bytes = file_list_payloads(paths).uri_list;
        if bytes.len() > MAX_TEXT_BYTES || bytes.len() + 32 > self.conn.maximum_request_bytes() {
            return false;
        }
        self.run(&bytes, allowed).unwrap_or(false)
    }

    fn run(&self, bytes: &[u8], allowed: impl Fn() -> bool) -> RemoteResult<bool> {
        let conn = &self.conn;
        let a = self.atoms;
        let source = conn.generate_id()?;
        conn.create_window(
            0,
            source,
            self.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;

        // Compare and acquire atomically. Never displace another native drag,
        // and never hold the server while waiting for an application.
        let grab = GrabServer::grab(conn)?;
        let free = conn.get_selection_owner(a.XdndSelection)?.reply()?.owner == NONE;
        if free {
            conn.set_selection_owner(source, a.XdndSelection, x11rb::CURRENT_TIME)?;
        }
        drop(grab);
        conn.flush()?;
        if !free {
            return Ok(false);
        }
        conn.change_property32(
            PropMode::REPLACE,
            source,
            a.XdndActionList,
            AtomEnum::ATOM,
            &[a.XdndActionCopy],
        )?;
        if conn.get_selection_owner(a.XdndSelection)?.reply()?.owner != source {
            return Ok(false);
        }
        // The preceding round trip also queues our property timestamp.
        let time = loop {
            match conn.poll_for_event()? {
                Some(Event::PropertyNotify(event))
                    if event.window == source && event.atom == a.XdndActionList =>
                {
                    break event.time;
                }
                Some(Event::MappingNotify(_)) => continue,
                _ => return Ok(false),
            }
        };
        let target = &self.target;
        let send = |kind, data: [u32; 5]| -> RemoteResult<()> {
            let event = ClientMessageEvent::new(32, target.window, kind, data);
            conn.send_event(false, target.recipient, EventMask::NO_EVENT, event)?
                .check()?;
            Ok(())
        };
        if !allowed() {
            return Ok(false);
        }
        send(
            a.XdndEnter,
            [source, target.version << 24, a.URI_LIST, 0, 0],
        )?;
        let point = (u32::from(self.x as u16) << 16) | u32::from(self.y as u16);
        let position = [source, 0, point, time, a.XdndActionCopy];
        send(a.XdndPosition, position)?;
        let mut first_status = true;

        let deadline = Instant::now() + TIMEOUT;
        let mut dropped = false;
        let mut served = false;
        while Instant::now() < deadline && allowed() {
            match conn.poll_for_event()? {
                None => std::thread::sleep(Duration::from_millis(4)),
                Some(Event::SelectionClear(_) | Event::Error(_)) => break,
                Some(Event::SelectionRequest(req))
                    if req.owner == source
                        && req.selection == a.XdndSelection
                        && req.response_type & 0x80 == 0 =>
                {
                    // GTK may request a preview while deciding whether to accept.
                    served |= self.serve(req, time, bytes)?;
                }
                Some(Event::ClientMessage(msg)) if msg.window == source && msg.format == 32 => {
                    let data = msg.data.as_data32();
                    if data[0] != target.window && data[0] != target.recipient {
                        continue;
                    }
                    if !dropped && msg.type_ == a.XdndStatus {
                        if !self.unchanged() || !allowed() {
                            break;
                        }
                        // GTK 4 treats the first position as entry. Its drop
                        // controller may only choose an action on motion.
                        if first_status && data[1] & 1 == 0 && data[4] == NONE {
                            first_status = false;
                            send(a.XdndPosition, position)?;
                            continue;
                        }
                        if data[1] & 1 == 0 || data[4] != a.XdndActionCopy {
                            break;
                        }
                        send(a.XdndDrop, [source, 0, time, 0, 0])?;
                        dropped = true;
                    } else if dropped && msg.type_ == a.XdndFinished {
                        return Ok(served
                            && (target.version < 5
                                || (data[1] & 1 != 0 && data[2] == a.XdndActionCopy)));
                    }
                }
                _ => {}
            }
        }
        if !dropped {
            send(a.XdndLeave, [source, 0, 0, 0, 0])?;
        }
        Ok(false)
    }

    fn serve(&self, req: SelectionRequestEvent, time: u32, bytes: &[u8]) -> RemoteResult<bool> {
        let conn = &self.conn;
        let a = self.atoms;
        let mut property = if req.property == NONE {
            req.target
        } else {
            req.property
        };
        if !x11_selection_time_is_valid(req.time, Some(time)) {
            property = NONE;
        } else if req.target == a.TARGETS {
            conn.change_property32(
                PropMode::REPLACE,
                req.requestor,
                property,
                AtomEnum::ATOM,
                &[a.TARGETS, a.URI_LIST],
            )?;
        } else if req.target == a.URI_LIST {
            conn.change_property8(
                PropMode::REPLACE,
                req.requestor,
                property,
                req.target,
                bytes,
            )?;
        } else {
            // In particular, a target cannot request DELETE.
            property = NONE;
        }
        let event = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property,
        };
        conn.send_event(false, req.requestor, EventMask::NO_EVENT, event)?;
        conn.flush()?;
        Ok(property != NONE && req.target == a.URI_LIST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::ConfigureWindowAux;

    #[test]
    #[ignore = "requires a dedicated owned JWM_TEST_X11_DISPLAY Xvfb server"]
    fn stale_revoked_busy_or_move_only_drops_do_not_land() -> RemoteResult<()> {
        let display = std::env::var("JWM_TEST_X11_DISPLAY")?;
        assert!(!display.is_empty());
        let (conn, screen) = x11rb::connect(Some(&display))?;
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id()?;
        let atoms = Atoms::new(&conn)?.reply()?;
        conn.create_window(
            0,
            window,
            root,
            0,
            0,
            96,
            96,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )?;
        conn.map_window(window)?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.XdndAware,
            AtomEnum::ATOM,
            &[5],
        )?
        .check()?;
        let probe = || DropSite::probe(Some(&display), 50, 50).unwrap();
        let files = [PathBuf::from("/tmp/test-drop")];
        assert!(!probe().deliver(&files, || false));
        let before_move = probe();
        conn.configure_window(window, &ConfigureWindowAux::new().x(10))?
            .check()?;
        assert!(!before_move.deliver(&files, || true));

        let selection = atoms.XdndSelection;
        assert_eq!(conn.get_selection_owner(selection)?.reply()?.owner, NONE);
        conn.set_selection_owner(window, selection, x11rb::CURRENT_TIME)?
            .check()?;
        assert!(!probe().deliver(&files, || true));
        assert_eq!(conn.get_selection_owner(selection)?.reply()?.owner, window);
        assert!(conn.poll_for_event()?.is_none());
        conn.set_selection_owner(NONE, selection, x11rb::CURRENT_TIME)?
            .check()?;

        // Pretend to be a receiver that asks to move instead of copy.
        let move_action = conn.intern_atom(false, b"XdndActionMove")?.reply()?.atom;
        let site = probe();
        let thread = std::thread::spawn(move || site.deliver(&files, || true));
        let deadline = Instant::now() + TIMEOUT;
        let mut left = false;
        while !left && Instant::now() < deadline {
            let Some(Event::ClientMessage(msg)) = conn.poll_for_event()? else {
                std::thread::sleep(Duration::from_millis(4));
                continue;
            };
            assert_ne!(msg.type_, atoms.XdndDrop);
            if msg.type_ == atoms.XdndPosition {
                let source = msg.data.as_data32()[0];
                let status = ClientMessageEvent::new(
                    32,
                    source,
                    atoms.XdndStatus,
                    [window, 1, 0, 0, move_action],
                );
                conn.send_event(false, source, EventMask::NO_EVENT, status)?;
                conn.flush()?;
            }
            left = msg.type_ == atoms.XdndLeave;
        }
        assert!(left);
        assert!(!thread.join().unwrap());
        Ok(())
    }
}
