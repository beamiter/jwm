//! Read the native drag on a bounded worker. The shared Wayland dispatch
//! thread remains available to process input, frames and cancellations.
use super::{DropSender, IO_SLICE, JwmRemoteDesktopV1, State, read_available};
use crate::{
    backend::{clipboard_offer::URI_LIST_MIME, clipboard_x11::CopiedClipboard},
    remote::clipboard_sync::{ClipboardControl, Destination},
    remote_desktop_protocol::{
        FILE_SEND,
        client::jwm_remote_file_drag_v1::{Event, JwmRemoteFileDragV1 as Object},
    },
};
use nix::poll::{PollFd, PollFlags, poll};
use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

const LIMIT: Duration = Duration::from_secs(5);

struct Reading {
    object: Object,
    conn: Connection,
    busy: Arc<AtomicBool>,
    until: Instant,
    rx: Receiver<Event>,
    control: ClipboardControl,
}

impl Drop for Reading {
    fn drop(&mut self) {
        if self.object.is_alive() {
            self.object.destroy();
            let _ = self.conn.flush();
        }
        self.busy.store(false, Ordering::Release);
    }
}

impl Dispatch<Object, SyncSender<Event>> for State {
    fn event(
        _: &mut Self,
        _: &Object,
        event: Event,
        tx: &SyncSender<Event>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let _ = tx.try_send(event);
    }
}

impl DropSender {
    // True means this request already replaces the primary release, even
    // if the worker cannot start. Never send a second button-up in that case.
    pub(in crate::remote) fn release_drag(
        &self,
        desktop: &JwmRemoteDesktopV1,
        control: ClipboardControl,
        token: u32,
    ) -> bool {
        if self.flags & FILE_SEND == 0
            || desktop != &self.desktop
            || !desktop.is_alive()
            || !control.drag_active()
            || self.reading.swap(true, Ordering::AcqRel)
        {
            return false;
        }
        let (tx, rx) = mpsc::sync_channel(2);
        let reading = Reading {
            object: desktop.release_file_drag(&self.queue, tx),
            conn: self.conn.clone(),
            busy: self.reading.clone(),
            until: Instant::now() + LIMIT,
            rx,
            control,
        };
        let _ = std::thread::Builder::new()
            .name("jwm-remote-drag".into())
            .spawn(move || {
                if let Some(paths) = reading.receive() {
                    reading
                        .control
                        .send_drop(paths, Destination::Viewer { token });
                }
            });
        true
    }
}

impl Reading {
    fn active(&self) -> bool {
        Instant::now() < self.until && self.object.is_alive() && self.control.drag_active()
    }

    fn next(&self) -> Option<Event> {
        while self.active() {
            match self.rx.recv_timeout(Duration::from_millis(IO_SLICE.into())) {
                Ok(event) => return Some(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
        }
        None
    }

    fn receive(&self) -> Option<Vec<PathBuf>> {
        let Event::Receive { fd } = self.next()? else {
            return None;
        };
        let mut stream = UnixStream::from(fd);
        stream.set_nonblocking(true).ok()?;
        let mut bytes = Vec::new();
        while self.active() && matches!(self.rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            if read_available(&mut stream, &mut bytes).ok()? {
                // Finish tells the source its copy succeeded. Validate the
                // same file-list limits as the sender before requesting it.
                let CopiedClipboard::Files(paths) =
                    CopiedClipboard::file_selection(URI_LIST_MIME, &bytes)?
                else {
                    return None;
                };
                if !self.active() {
                    return None;
                }
                // The compositor checks the original grant again after EOF.
                self.object.finish();
                self.conn.flush().ok()?;
                return (matches!(self.next()?, Event::Done) && self.active()).then_some(paths);
            }
            poll(
                &mut [PollFd::new(stream.as_fd(), PollFlags::POLLIN)],
                IO_SLICE,
            )
            .ok()?;
        }
        None
    }
}
