//! Shared bounded I/O for native capture and input. Buffer release is
//! independent of the lifetime of the local permission to share.
use super::{RemoteResult, x11_capture::CaptureImageRecycler};
use image::RgbImage;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::memfd::{MFdFlags, memfd_create};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::time::Instant;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn local_connection() -> RemoteResult<Connection> {
    use super::wayland_capture::{PROTOCOL_TIMEOUT, socket_path};
    let stream = jwm_ipc_transport::connect(&socket_path(None)?, PROTOCOL_TIMEOUT)?;
    Ok(Connection::from_socket(stream)?)
}

/// Clipboard traffic uses its own bounded queue and must not block capture.
/// Reject replacement displays even if the same socket name was reused.
pub(super) fn clipboard_target(
    display: Option<&str>,
    original: &Connection,
) -> RemoteResult<crate::backend::clipboard_x11::ClipboardTarget> {
    use super::wayland_capture::{PROTOCOL_TIMEOUT, socket_path};
    use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
    let socket = jwm_ipc_transport::connect(&socket_path(display)?, PROTOCOL_TIMEOUT)?;
    let expected = getsockopt(&original.backend().poll_fd(), PeerCredentials)?;
    if getsockopt(&socket, PeerCredentials)? != expected {
        return Err("Wayland clipboard compositor changed".into());
    }
    Ok(crate::backend::clipboard_x11::ClipboardTarget::Wayland(
        socket,
    ))
}

pub(super) const MAX_KEYMAP: usize = 1024 * 1024;
pub(super) fn read_keymap(fd: OwnedFd, size: u32) -> RemoteResult<Vec<u8>> {
    let file = File::from(fd);
    let size = size as usize;
    let metadata = file.metadata()?;
    if !(2..=MAX_KEYMAP).contains(&size) || !metadata.is_file() || metadata.len() != size as u64 {
        return Err("Wayland keymap must be a bounded regular file".into());
    }
    let mut bytes = vec![0; size];
    file.read_exact_at(&mut bytes, 0)?;
    if bytes.last() != Some(&0) || bytes[..size - 1].contains(&0) {
        return Err("Wayland keymap must have exactly one terminal NUL".into());
    }
    Ok(bytes)
}

pub(super) fn allocate_xrgb<D>(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<D>,
    size: (u16, u16),
) -> RemoteResult<(File, wl_buffer::WlBuffer)>
where
    D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
{
    allocate_shm(shm, qh, size, wl_shm::Format::Xrgb8888)
}

pub(super) fn allocate_shm<D>(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<D>,
    size: (u16, u16),
    format: wl_shm::Format,
) -> RemoteResult<(File, wl_buffer::WlBuffer)>
where
    D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
{
    let (stride, bytes) = buffer_layout(u32::from(size.0), u32::from(size.1))?;
    let file = File::from(memfd_create("jwm-remote-wayland", MFdFlags::MFD_CLOEXEC)?);
    file.set_len(bytes as u64)?;

    let pool = shm.create_pool(file.as_fd(), i32::try_from(bytes)?, qh, ());
    let buffer = pool.create_buffer(
        0,
        i32::from(size.0),
        i32::from(size.1),
        stride,
        format,
        qh,
        (),
    );
    pool.destroy();

    Ok((file, buffer))
}

pub(super) fn buffer_layout(width: u32, height: u32) -> RemoteResult<(i32, usize)> {
    let width = u16::try_from(width)?;
    let height = u16::try_from(height)?;
    super::frame::validate_dimensions(width, height)?;
    let stride = u32::from(width)
        .checked_mul(4)
        .ok_or_else(|| invalid("Wayland stride overflow"))?;
    let bytes = u64::from(stride)
        .checked_mul(u64::from(height))
        .ok_or_else(|| invalid("Wayland SHM size overflow"))?;
    let bytes = usize::try_from(bytes)?;
    i32::try_from(bytes)?;
    Ok((i32::try_from(stride)?, bytes))
}
pub(super) fn decode_xrgb(
    bytes: &[u8],
    width: u16,
    height: u16,
    recycler: &mut CaptureImageRecycler,
) -> RemoteResult<RgbImage> {
    let (_stride, expected) = buffer_layout(u32::from(width), u32::from(height))?;
    if bytes.len() != expected {
        return Err(invalid("Wayland SHM buffer length changed").into());
    }
    #[cfg(target_endian = "little")]
    {
        super::x11_capture::decode_bgrx32_rows_reusing(
            bytes,
            width,
            height,
            _stride as usize,
            recycler,
        )
    }
    #[cfg(target_endian = "big")]
    {
        let mut rgb = recycler.take(width, height)?;
        for (pixel, output) in bytes.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
            output.copy_from_slice(&pixel[1..4]);
        }
        RgbImage::from_raw(u32::from(width), u32::from(height), rgb)
            .ok_or_else(|| invalid("invalid decoded Wayland image").into())
    }
}

/// The optional descriptor is a wakeup hint and is never consumed here.
/// Callers recheck their own terminal state after protocol dispatch.
pub(crate) fn pump_wayland<D: 'static>(
    conn: &Connection,
    queue: &mut EventQueue<D>,
    state: &mut D,
    deadline: Instant,
    wake: Option<BorrowedFd<'_>>,
) -> RemoteResult<bool> {
    pump_wayland_with_input(conn, queue, state, deadline, wake, |_| None)
}

/// The optional transfer pipe belongs to the current selection. Borrow it
/// only across poll, after dispatching any pending replacement or revocation.
/// Its EOF wakes the caller to finish the transfer.
pub(crate) fn pump_wayland_with_input<D: 'static>(
    conn: &Connection,
    queue: &mut EventQueue<D>,
    state: &mut D,
    deadline: Instant,
    wake: Option<BorrowedFd<'_>>,
    input: impl FnOnce(&D) -> Option<BorrowedFd<'_>>,
) -> RemoteResult<bool> {
    let dispatched = queue.dispatch_pending(state)?;

    if dispatched > 0 {
        return Ok(true);
    }
    let backend = conn.backend();
    if backend.dispatch_inner_queue()? > 0 {
        queue.dispatch_pending(state)?;

        return Ok(true);
    }
    let Some(guard) = backend.prepare_read() else {
        queue.dispatch_pending(state)?;

        return Ok(true);
    };
    let needs_write = match backend.flush() {
        Ok(()) => false,
        Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => true,
        Err(error) => return Err(error.into()),
    };
    let mut flags = PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP;
    if needs_write {
        flags |= PollFlags::POLLOUT;
    }
    // Ordinary pumps still poll only the native fd and any explicit wake.
    let input = input(state);
    let mut storage = [
        PollFd::new(backend.poll_fd(), flags),
        PollFd::new(
            wake.or(input).unwrap_or_else(|| backend.poll_fd()),
            PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP,
        ),
        PollFd::new(
            input.unwrap_or_else(|| backend.poll_fd()),
            PollFlags::POLLIN,
        ),
    ];
    let count = 1 + usize::from(wake.is_some()) + usize::from(input.is_some());
    let fds = &mut storage[..count];
    loop {
        // A zero wait still services already readable messages. In
        // particular a desktop with no video changes must keep processing
        // repaint hints and revocation without sleeping in the capture path.
        let timeout = deadline.checked_duration_since(Instant::now()).map_or(
            PollTimeout::ZERO,
            |remaining| {
                let millis = remaining
                    .as_millis()
                    .saturating_add(1)
                    .min(i32::MAX as u128) as i32;
                PollTimeout::try_from(millis).unwrap_or(PollTimeout::MAX)
            },
        );
        match poll(fds, timeout) {
            Ok(0) => return Ok(false),
            Ok(_) => break,
            Err(nix::errno::Errno::EINTR) if Instant::now() >= deadline => return Ok(false),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let ready = activity_readiness(
        fds[0].revents().unwrap_or(PollFlags::empty()),
        wake.and_then(|_| fds[1].revents())
            .unwrap_or(PollFlags::empty()),
    );
    if ready.native_failed {
        return Err(invalid("Wayland compositor disconnected").into());
    }
    if ready.read_native {
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
    } else {
        drop(guard);
    }
    queue.dispatch_pending(state)?;

    if ready.wake_failed {
        return Err(invalid("host activity wake descriptor failed").into());
    }
    Ok(true)
}

#[derive(Debug, PartialEq, Eq)]
struct ActivityReadiness {
    native_failed: bool,
    read_native: bool,
    wake_failed: bool,
}
fn activity_readiness(native: PollFlags, wake: PollFlags) -> ActivityReadiness {
    let errors = PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL;
    ActivityReadiness {
        native_failed: native.intersects(errors),
        read_native: native.contains(PollFlags::POLLIN),
        wake_failed: wake.intersects(errors),
    }
}
#[cfg(test)]
mod activity_wake_tests {
    use super::*;
    #[test]
    fn wake_only_never_reads_native_guard() {
        let ready = activity_readiness(PollFlags::empty(), PollFlags::POLLIN);
        assert!(!ready.read_native && !ready.native_failed && !ready.wake_failed);
    }
    #[test]
    fn simultaneous_native_data_is_not_skipped_by_wake() {
        let ready = activity_readiness(PollFlags::POLLIN, PollFlags::POLLIN);
        assert!(ready.read_native && !ready.native_failed);
        let ready = activity_readiness(PollFlags::POLLIN, PollFlags::POLLHUP);
        assert!(ready.read_native && ready.wake_failed);
    }
    #[test]
    fn native_error_precedes_any_wakeup() {
        for error in [PollFlags::POLLERR, PollFlags::POLLHUP, PollFlags::POLLNVAL] {
            assert!(activity_readiness(error | PollFlags::POLLIN, PollFlags::POLLIN).native_failed);
            assert!(activity_readiness(PollFlags::empty(), error).wake_failed);
        }
        assert!(!activity_readiness(PollFlags::POLLOUT, PollFlags::POLLIN).read_native);
    }
    #[test]
    fn transfer_data_and_eof_wake_without_consuming_or_masking_disconnects() {
        use nix::{fcntl::OFlag, unistd::pipe2};
        use std::{
            fs::File,
            io::{Read, Write},
            os::{fd::AsFd, unix::net::UnixStream},
        };

        let (client, peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let mut queue = conn.new_event_queue::<File>();
        let (read, write) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
        let (command, signal) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
        let mut input = File::from(read);
        let mut writer = File::from(write);
        let command = File::from(command);
        let mut signal = File::from(signal);
        let poll = |queue: &mut EventQueue<File>, input: &mut File, wake| {
            pump_wayland_with_input(&conn, queue, input, Instant::now(), wake, |pipe| {
                Some(pipe.as_fd())
            })
        };
        assert!(!poll(&mut queue, &mut input, None).unwrap());
        writer.write_all(b"x").unwrap();
        assert!(!pump_wayland(&conn, &mut queue, &mut input, Instant::now(), None).unwrap());
        assert!(poll(&mut queue, &mut input, None).unwrap());
        signal.write_all(b"y").unwrap();
        assert!(poll(&mut queue, &mut input, Some(command.as_fd())).unwrap());
        let mut byte = [0];
        input.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
        assert!(poll(&mut queue, &mut input, Some(command.as_fd())).unwrap());
        (&command).read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"y");
        assert!(!poll(&mut queue, &mut input, Some(command.as_fd())).unwrap());
        drop(writer);
        assert!(poll(&mut queue, &mut input, Some(command.as_fd())).unwrap());
        assert!(poll(&mut queue, &mut input, None).unwrap());
        drop(signal);
        assert!(poll(&mut queue, &mut input, Some(command.as_fd())).is_err());
        drop(peer);
        assert!(poll(&mut queue, &mut input, None).is_err());
    }
}
