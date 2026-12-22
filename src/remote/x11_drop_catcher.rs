//! Finish a native drag that left the viewer on a temporary host-side COPY
//! target. The injector still owns the one and only button release. Never
//! manufacture a click, read CLIPBOARD, or leave a permanent target on screen.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt as _, CreateWindowAux, KeyButMask, MOTION_NOTIFY_EVENT, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::wrapper::ConnectionExt as _;

use super::RemoteResult;
use super::x11_drop_target::DropTarget;
use super::x11_viewer::open_root;

// A hung X server or unresponsive drag source must not keep the input
// injector waiting for the clipboard, or spawn a thread for every release.
const ARM_LIMIT: Duration = Duration::from_millis(100);
const POSITION_WAIT: Duration = Duration::from_millis(50);
const DROP_LIMIT: Duration = Duration::from_secs(2);
static BUSY: AtomicBool = AtomicBool::new(false);

struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

pub(super) struct Catcher {
    released: SyncSender<()>,
}

impl Drop for Catcher {
    fn drop(&mut self) {
        let _ = self.released.try_send(());
    }
}

/// Only for an explicitly authorized full-root drag. Hold the returned guard
/// through the XTEST release so a premature XdndDrop cannot publish a copy.
pub(super) fn catch_release(
    display: Option<&str>,
    allowed: impl Fn() -> bool + Send + 'static,
    on_files: impl FnOnce(Vec<PathBuf>) -> bool + Send + 'static,
) -> Option<Catcher> {
    if !allowed() || BUSY.swap(true, Ordering::AcqRel) {
        return None;
    }
    let slot = Slot;
    let display = display.map(str::to_owned);
    let (armed, ready) = mpsc::sync_channel(1);
    let (released, release) = mpsc::sync_channel(1);
    let start = Instant::now();
    thread::Builder::new()
        .name("jwm-remote-drop".into())
        .spawn(move || {
            let _slot = slot;
            let _ = receive(display.as_deref(), start, armed, release, allowed, on_files);
        })
        .ok()?;
    ready.recv_timeout(ARM_LIMIT).ok()?;
    Some(Catcher { released })
}

fn receive(
    display: Option<&str>,
    start: Instant,
    armed: SyncSender<()>,
    release: Receiver<()>,
    allowed: impl Fn() -> bool,
    on_files: impl FnOnce(Vec<PathBuf>) -> bool,
) -> RemoteResult<()> {
    let (conn, root) = open_root(display)?;
    let selection = conn.intern_atom(false, b"XdndSelection")?.reply()?.atom;
    let owner = conn.get_selection_owner(selection)?.reply()?.owner;
    if owner == x11rb::NONE {
        return Ok(());
    }
    let pointer = conn.query_pointer(root)?.reply()?;
    if !pointer.same_screen || !pointer.mask.contains(KeyButMask::BUTTON1) {
        return Ok(());
    }
    let geometry = conn.get_geometry(root)?.reply()?;
    let Some((x, y)) = nudge(
        pointer.root_x,
        pointer.root_y,
        geometry.width,
        geometry.height,
    ) else {
        return Ok(());
    };
    // A mapped InputOutput window is visible to GTK's drag target search.
    // No background paint, input grab, focus change, or window-manager UI.
    let window = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        pointer.root_x.min(x),
        pointer.root_y.min(y),
        2,
        2,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().override_redirect(1).save_under(1),
    )?;
    let mut target = DropTarget::new(&conn, window)?;
    let same_owner = || -> RemoteResult<bool> {
        Ok(conn.get_selection_owner(selection)?.reply()?.owner == owner)
    };
    if !allowed() || !same_owner()? || start.elapsed() >= ARM_LIMIT {
        return Ok(());
    }
    conn.map_window(window)?;
    // Mapping alone does not make the source rediscover the target. Move by
    // one pixel inside it and back, including at the edges of the root.
    for (x, y) in [(x, y), (pointer.root_x, pointer.root_y)] {
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0)?;
    }
    conn.sync()?;
    let positioned = Instant::now();
    let mut released = false;
    while start.elapsed() < DROP_LIMIT && allowed() {
        if !released && (target.position_accepted() || positioned.elapsed() >= POSITION_WAIT) {
            if !same_owner()? || armed.send(()).is_err() || release.recv_timeout(ARM_LIMIT).is_err()
            {
                return Ok(());
            }
            released = true;
        }
        let Some(event) = conn.poll_for_event()? else {
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        if let Some(files) = target.handle(&conn, &event)? {
            let accepted = released
                && same_owner()?
                && !conn
                    .query_pointer(root)?
                    .reply()?
                    .mask
                    .contains(KeyButMask::BUTTON1)
                && allowed()
                && on_files(files.paths);
            target.finish(&conn, accepted)?;
            conn.sync()?;
            return Ok(());
        }
    }
    Ok(())
}

fn nudge(x: i16, y: i16, width: u16, height: u16) -> Option<(i16, i16)> {
    if x < 0 || y < 0 || x as u16 >= width || y as u16 >= height {
        return None;
    }
    if width > 1 {
        Some((if x == 0 { 1 } else { x - 1 }, y))
    } else if height > 1 {
        Some((x, if y == 0 { 1 } else { y - 1 }))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_motion_stays_in_root_even_at_clamped_edges() {
        assert_eq!(nudge(0, 0, 800, 600), Some((1, 0)));
        assert_eq!(nudge(799, 599, 800, 600), Some((798, 599)));
        assert_eq!(nudge(0, 599, 1, 600), Some((0, 598)));
        assert_eq!(nudge(0, 0, 1, 1), None);
        assert_eq!(nudge(-1, 0, 800, 600), None);
        assert_eq!(nudge(800, 599, 800, 600), None);
        assert_eq!(nudge(0, 600, 800, 600), None);
    }
}
