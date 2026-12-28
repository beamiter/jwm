//! Transfer the staged URI list via the original desktop grant. The capture
//! queue receives the application pipe but never waits for a slow reader.
#[path = "file_drag.rs"]
mod from_host;

use super::{JwmRemoteDesktopV1, State, Wire};
use crate::remote_desktop_protocol::FILE_DROP;
use crate::{
    backend::{
        clipboard_offer::{MAX_TEXT_BYTES, file_list_payloads},
        clipboard_x11::nonblocking_clipboard_fd,
    },
    remote::x11_input::InputArea,
    remote_desktop_protocol::client::jwm_remote_file_drop_v1::{
        Event, JwmRemoteFileDropV1 as Object,
    },
};
use nix::poll::{PollFd, PollFlags, poll};
use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::FileTypeExt,
    },
    path::PathBuf,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

const IO_SLICE: u16 = 25;
const RESPONSE: Duration = Duration::from_secs(4);

pub(in crate::remote) struct DropSender {
    desktop: JwmRemoteDesktopV1,
    conn: Connection,
    queue: QueueHandle<State>,
    flags: u32,
    reading: Arc<AtomicBool>,
    pub(in crate::remote) area: InputArea,
}

fn release_point(area: InputArea, x: i16, y: i16) -> Option<(i32, i32)> {
    let (w, h) = area.size?;
    if u16::try_from(x).ok()? >= w || u16::try_from(y).ok()? >= h {
        return None;
    }
    Some((
        i32::from(x) + i32::from(area.origin.0),
        i32::from(y) + i32::from(area.origin.1),
    ))
}

impl DropSender {
    pub(in crate::remote::wayland_desktop) fn new(
        wire: &Wire,
        area: InputArea,
        permitted: u32,
    ) -> Option<Self> {
        let flags = wire.state.file_flags & permitted;
        if flags == 0 || !wire.state.ready {
            return None;
        }
        Some(Self {
            desktop: wire.state.desktop.clone()?,
            conn: wire.conn.clone(),
            queue: wire.queue.handle(),
            flags,
            reading: Arc::default(),
            area,
        })
    }

    pub(in crate::remote) fn probe(&self, x: i16, y: i16) -> Option<DropSite> {
        let (x, y) = release_point(self.area, x, y)?;
        if self.flags & FILE_DROP == 0 || !self.desktop.is_alive() {
            return None;
        }
        let (tx, rx) = mpsc::sync_channel(2);
        let object = self
            .desktop
            .prepare_file_drop(x, y, &self.queue, DropPipe(tx));
        let site = DropSite {
            object,
            conn: self.conn.clone(),
            rx,
        };
        self.conn.flush().ok()?;
        Some(site)
    }
}

pub(in crate::remote) struct DropSite {
    object: Object,
    conn: Connection,
    rx: Receiver<Option<OwnedFd>>,
}

impl Drop for DropSite {
    fn drop(&mut self) {
        if self.object.is_alive() {
            self.object.destroy();
            let _ = self.conn.flush();
        }
    }
}

pub(in crate::remote) struct DropPipe(SyncSender<Option<OwnedFd>>);

impl Dispatch<Object, DropPipe> for State {
    fn event(
        _: &mut Self,
        _: &Object,
        event: Event,
        pipe: &DropPipe,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        pipe.handle(event);
    }
}

impl DropPipe {
    pub(in crate::remote) fn handle(&self, event: Event) {
        let _ = self.0.try_send(match event {
            Event::Send { fd } => Some(fd),
            Event::Stopped => None,
        });
    }
}

impl DropSite {
    pub(in crate::remote) fn watch<D: Dispatch<Object, DropPipe> + 'static>(
        desktop: &JwmRemoteDesktopV1,
        conn: &Connection,
        qh: &QueueHandle<D>,
        serial: u32,
    ) -> Option<Self> {
        if !desktop.is_alive() || desktop.version() < 3 {
            return None;
        }
        let (tx, rx) = mpsc::sync_channel(2);
        let object = desktop.watch_viewer_drop(serial, qh, DropPipe(tx));
        let site = Self {
            conn: conn.clone(),
            object,
            rx,
        };
        conn.flush().ok()?;
        Some(site)
    }

    pub(in crate::remote) fn pending(&self) -> bool {
        self.object.is_alive() && matches!(self.rx.try_recv(), Err(mpsc::TryRecvError::Empty))
    }

    pub(in crate::remote) fn deliver(self, paths: &[PathBuf], allowed: impl Fn() -> bool) -> bool {
        if paths.is_empty() || !allowed() || !self.object.is_alive() {
            return false;
        }
        let bytes = file_list_payloads(paths).uri_list;
        if bytes.is_empty() || bytes.len() > MAX_TEXT_BYTES {
            return false;
        }
        let until = Instant::now() + RESPONSE;
        self.object.commit();
        if self.conn.flush().is_err() {
            return false;
        }
        let current = || Instant::now() < until && allowed() && self.object.is_alive();
        while current() {
            match self.rx.recv_timeout(Duration::from_millis(IO_SLICE.into())) {
                Ok(Some(fd)) => {
                    return write_uris(fd, &bytes, || current() && self.rx.try_recv().is_err())
                        .is_ok();
                }
                Err(RecvTimeoutError::Timeout) => {}
                _ => break,
            }
        }
        false
    }
}

// Bound work and storage even if the source supplies an endless list.
// Never wait on a foreign writer from the presentation/input loop.
pub(in crate::remote) fn read_available(
    reader: &mut impl Read,
    bytes: &mut Vec<u8>,
) -> io::Result<bool> {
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

fn write_uris(fd: OwnedFd, mut bytes: &[u8], current: impl Fn() -> bool) -> io::Result<()> {
    // Only stream to Wayland data-transfer pipes and sockets, never files.
    let file = std::fs::File::from(fd);
    let ty = file.metadata()?.file_type();
    if !ty.is_fifo() && !ty.is_socket() {
        return Err(io::Error::other("invalid file drop pipe"));
    }
    let mut pipe = nonblocking_clipboard_fd(file.into())?;
    while !bytes.is_empty() && current() {
        match pipe.write(bytes) {
            Ok(0) => break,
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                poll(
                    &mut [PollFd::new(pipe.as_fd(), PollFlags::POLLOUT)],
                    IO_SLICE,
                )?;
            }
            Err(e) => return Err(e),
        }
    }
    if bytes.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other("file drop cancelled"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs::File, io::Read, os::unix::net::UnixStream};

    #[test]
    fn translate_once_and_never_clamp_a_drop_to_the_desktop() {
        let area = InputArea {
            origin: (-1280, -100),
            size: Some((3200, 1080)),
        };
        assert_eq!(release_point(area, 0, 0), Some((-1280, -100)));
        assert_eq!(release_point(area, 3199, 1079), Some((1919, 979)));
        for (x, y) in [(-1, 0), (0, -1), (3200, 0), (0, 1080)] {
            assert_eq!(release_point(area, x, y), None);
        }
        assert_eq!(release_point((0, 0).into(), 10, 10), None);
    }

    #[test]
    fn only_write_an_approved_offer_to_a_stream() -> io::Result<()> {
        let payload = b"file:///tmp/jwm-test\r\n";
        for allowed in [true, false] {
            let (mut reader, writer) = UnixStream::pair()?;
            let mut data = Vec::new();
            assert_eq!(
                write_uris(writer.into(), payload, || allowed).is_ok(),
                allowed
            );
            reader.read_to_end(&mut data)?;
            if allowed {
                assert_eq!(data, payload);
            } else {
                assert!(data.is_empty());
            }
        }
        let sink = File::options().write(true).open("/dev/null")?;
        assert!(write_uris(sink.into(), payload, || true).is_err());
        Ok(())
    }

    #[test]
    fn a_full_application_pipe_cannot_block_revocation() -> io::Result<()> {
        let (_reader, writer) = nix::unistd::pipe()?;
        let mut writer = nonblocking_clipboard_fd(writer)?;
        let full = loop {
            match writer.write(&[0; 4096]) {
                Ok(0) => break false,
                Ok(_) => continue,
                Err(e) => break e.kind() == io::ErrorKind::WouldBlock,
            }
        };
        assert!(full);
        let calls = Cell::new(0);
        let result = write_uris(writer.into(), b"file:///tmp/test\r\n", || {
            calls.set(calls.get() + 1);
            calls.get() <= 2
        });
        assert!(result.is_err());
        assert_eq!(calls.get(), 3);
        Ok(())
    }
}
