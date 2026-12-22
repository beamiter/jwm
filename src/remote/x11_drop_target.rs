//! Xdnd file drops for both ends of a remote session. Read XdndSelection
//! only after a drop, never the ordinary clipboard or a hover preview.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use x11rb::NONE;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, GetPropertyReply, PropMode,
    Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::RemoteResult;
use crate::backend::clipboard_offer::{MAX_TEXT_BYTES, URI_LIST_MIME, parse_file_list};

x11rb::atom_manager! {
    pub(super) Atoms: AtomsCookie {
        XdndAware, XdndProxy, XdndSelection, XdndTypeList,
        XdndEnter, XdndPosition, XdndStatus, XdndLeave, XdndDrop, XdndFinished,
        XdndActionCopy, XdndActionList, TARGETS, URI_LIST: URI_LIST_MIME.as_bytes(),
        _JWM_REMOTE_DROP,
    }
}

const XDND_VERSION: u32 = 5;
const CONVERSION_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct FileDrop {
    pub paths: Vec<PathBuf>,
    pub root_x: i16,
    pub root_y: i16,
}

struct Drag {
    source: Window,
    version: u32,
    offers_files: bool,
    offers_copy: bool,
    position: Option<(i16, i16)>,
    conversion: Option<(u32, Instant)>,
}

pub(super) struct DropTarget {
    window: Window,
    atoms: Atoms,
    drag: Option<Drag>,
}

impl DropTarget {
    pub(super) fn new(conn: &RustConnection, window: Window) -> RemoteResult<Self> {
        let atoms = Atoms::new(conn)?.reply()?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.XdndAware,
            AtomEnum::ATOM,
            &[XDND_VERSION],
        )?
        .check()?;
        Ok(Self {
            window,
            atoms,
            drag: None,
        })
    }

    pub(super) fn position_accepted(&self) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|drag| drag.position.is_some())
    }

    /// A returned drop must be acknowledged with `finish` after the caller
    /// checks the current sharing policy and attempts to enqueue the files.
    pub(super) fn handle(
        &mut self,
        conn: &RustConnection,
        event: &Event,
    ) -> RemoteResult<Option<FileDrop>> {
        let a = self.atoms;
        if self
            .drag
            .as_ref()
            .and_then(|drag| drag.conversion)
            .is_some_and(|(_, start)| start.elapsed() >= CONVERSION_TIMEOUT)
        {
            self.finish(conn, false)?;
        }
        if let Event::ClientMessage(message) = event
            && message.window == self.window
            && message.format == 32
        {
            let data = message.data.as_data32();
            let source = data[0];
            let kind = message.type_;
            if kind == a.XdndEnter && source != NONE && source != self.window {
                self.finish(conn, false)?;
                let version = data[1] >> 24;
                let offers_files = (3..=XDND_VERSION).contains(&version)
                    && if data[1] & 1 != 0 {
                        advertises(conn, source, a.XdndTypeList, a.URI_LIST)?
                    } else {
                        data[2..].contains(&a.URI_LIST)
                    };
                self.drag = Some(Drag {
                    source,
                    version,
                    offers_files,
                    offers_copy: offers_files
                        && advertises(conn, source, a.XdndActionList, a.XdndActionCopy)?,
                    position: None,
                    conversion: None,
                });
            } else if let Some(drag) = &mut self.drag
                && drag.source == source
                && drag.conversion.is_none()
            {
                if kind == a.XdndLeave {
                    self.drag = None;
                } else if kind == a.XdndPosition {
                    // A file manager can suggest a move on the same desktop.
                    // Counteroffer COPY only when the source permits it.
                    let accept = drag.offers_files
                        && data[4] != NONE
                        && (data[4] == a.XdndActionCopy || drag.offers_copy);
                    drag.position = accept.then_some(((data[2] >> 16) as i16, data[2] as i16));
                    // Bit 1 requests all positions, including the final one.
                    let action = if accept { a.XdndActionCopy } else { NONE };
                    reply(
                        conn,
                        source,
                        a.XdndStatus,
                        [self.window, 2 | u32::from(accept), 0, 0, action],
                    )?;
                } else if kind == a.XdndDrop {
                    drag.conversion = Some((data[2], Instant::now()));
                    if drag.position.is_none()
                        || conn.get_selection_owner(a.XdndSelection)?.reply()?.owner != source
                    {
                        self.finish(conn, false)?;
                    } else {
                        conn.delete_property(self.window, a._JWM_REMOTE_DROP)?;
                        conn.convert_selection(
                            self.window,
                            a.XdndSelection,
                            a.URI_LIST,
                            a._JWM_REMOTE_DROP,
                            data[2],
                        )?;
                        conn.flush()?;
                    }
                }
            }
        } else if let Event::SelectionNotify(notify) = event
            && notify.requestor == self.window
            && notify.selection == a.XdndSelection
            && notify.target == a.URI_LIST
            && let Some(drag) = &self.drag
            && let Some((time, _)) = drag.conversion
            && notify.time == time
        {
            if notify.property == a._JWM_REMOTE_DROP
                && let Some((root_x, root_y)) = drag.position
                && conn.get_selection_owner(a.XdndSelection)?.reply()?.owner == drag.source
                && let Some(paths) = dropped_files(
                    a.URI_LIST,
                    conn.get_property(
                        false,
                        self.window,
                        a._JWM_REMOTE_DROP,
                        a.URI_LIST,
                        0,
                        MAX_TEXT_BYTES.div_ceil(4) as u32,
                    )?
                    .reply()?,
                )
            {
                return Ok(Some(FileDrop {
                    paths,
                    root_x,
                    root_y,
                }));
            }
            self.finish(conn, false)?;
        }
        Ok(None)
    }

    pub(super) fn finish(&mut self, conn: &RustConnection, accepted: bool) -> RemoteResult<()> {
        if let Some(drag) = self.drag.take()
            && drag.conversion.is_some()
        {
            let a = self.atoms;
            conn.delete_property(self.window, a._JWM_REMOTE_DROP)?;
            // Prior to v5 the success and action fields are reserved.
            let success = accepted && drag.version == XDND_VERSION;
            let action = if success { a.XdndActionCopy } else { NONE };
            reply(
                conn,
                drag.source,
                a.XdndFinished,
                [self.window, u32::from(success), action, 0, 0],
            )?;
        }
        Ok(())
    }

    pub(super) fn disable(&mut self, conn: &RustConnection) -> RemoteResult<()> {
        self.finish(conn, false)?;
        conn.delete_property(self.window, self.atoms.XdndAware)?
            .ignore_error();
        conn.flush()?;
        Ok(())
    }
}

fn advertises(
    conn: &RustConnection,
    source: Window,
    property: Atom,
    item: Atom,
) -> RemoteResult<bool> {
    // Both lists belong to a foreign window that can disappear at any time.
    Ok(conn
        .get_property(false, source, property, AtomEnum::ATOM, 0, 256)?
        .reply()
        .is_ok_and(|list| {
            list.type_ == Atom::from(AtomEnum::ATOM)
                && list.bytes_after == 0
                && list
                    .value32()
                    .is_some_and(|mut atoms| atoms.any(|atom| atom == item))
        }))
}

fn reply(conn: &RustConnection, source: Window, kind: Atom, data: [u32; 5]) -> RemoteResult<()> {
    let message = ClientMessageEvent::new(32, source, kind, data);
    conn.send_event(false, source, EventMask::NO_EVENT, message)?
        .ignore_error();
    conn.flush()?;
    Ok(())
}

fn dropped_files(uri_list: Atom, property: GetPropertyReply) -> Option<Vec<PathBuf>> {
    // Never accept an INCR header or a valid-looking prefix of a larger list.
    if property.type_ != uri_list
        || property.format != 8
        || property.bytes_after != 0
        || property.value.len() > MAX_TEXT_BYTES
    {
        return None;
    }
    parse_file_list(URI_LIST_MIME, &property.value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_local_uri_lists_can_be_queued() {
        let property = GetPropertyReply {
            type_: 12,
            format: 8,
            value: b"file:///tmp/a%20b\r\n".to_vec(),
            ..Default::default()
        };
        assert_eq!(
            dropped_files(12, property.clone()),
            Some(vec![PathBuf::from("/tmp/a b")])
        );
        assert!(dropped_files(13, property.clone()).is_none());
        for invalid in [
            GetPropertyReply {
                bytes_after: 1,
                ..property.clone()
            },
            GetPropertyReply {
                format: 32,
                ..property.clone()
            },
            GetPropertyReply {
                value: b"file:///tmp/a\nfile://peer/tmp/b\n".to_vec(),
                ..property.clone()
            },
            GetPropertyReply {
                value: vec![b'x'; MAX_TEXT_BYTES + 1],
                ..property
            },
        ] {
            assert!(dropped_files(12, invalid).is_none());
        }
    }

    #[test]
    #[ignore = "requires a dedicated JWM_TEST_X11_DISPLAY Xvfb server"]
    fn native_drop_round_trip_preserves_paths_and_root_position() -> RemoteResult<()> {
        use super::super::x11_drop_source::DropSite;
        use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};

        let display = std::env::var("JWM_TEST_X11_DISPLAY")?;
        let (conn, screen) = xbar_core::x11_connection::connect(Some(&display))?;
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id()?;
        conn.create_window(
            0,
            window,
            root,
            20,
            10,
            100,
            60,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        let mut target = DropTarget::new(&conn, window)?;
        conn.map_window(window)?.check()?;
        let site = DropSite::probe(Some(&display), 47, 23).unwrap();
        let paths = [PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/文件#2")];
        let sent = paths.clone();
        let source = std::thread::spawn(move || site.deliver(&sent, || true));
        let start = Instant::now();
        let mut first = true;
        loop {
            assert!(start.elapsed() < CONVERSION_TIMEOUT && !source.is_finished());
            if let Some(event) = conn.poll_for_event()? {
                // GTK 4 may not choose an action until motion follows enter.
                if let Event::ClientMessage(msg) = &event
                    && msg.type_ == target.atoms.XdndPosition
                    && first
                {
                    first = false;
                    reply(
                        &conn,
                        msg.data.as_data32()[0],
                        target.atoms.XdndStatus,
                        [window, 0, 0, 0, NONE],
                    )?;
                    continue;
                }
                if let Some(drop) = target.handle(&conn, &event)? {
                    assert!(target.position_accepted());
                    assert_eq!(drop.paths, paths);
                    assert_eq!((drop.root_x, drop.root_y), (47, 23));
                    target.finish(&conn, true)?;
                    break;
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(source.join().unwrap());
        target.disable(&conn)?;
        assert!(DropSite::probe(Some(&display), 47, 23).is_none());
        Ok(())
    }
}
