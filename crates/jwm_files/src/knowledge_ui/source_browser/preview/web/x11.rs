//! WebKit's sandbox can mount an X11 socket file but cannot see the host's
//! abstract sockets. A missing socket otherwise aborts the UI process during
//! the WebProcess handshake, before WebKit can report a load error.
use gtk4::{gdk, gio, prelude::*};
use std::{
    cell::RefCell,
    fs, io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::UnixListener,
    },
    path::PathBuf,
    rc::{Rc, Weak},
};

fn socket_path(display: &str) -> Option<PathBuf> {
    let local = display.strip_prefix(':')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let number = match local.split_once('.') {
        Some((number, screen)) if digits(screen) => number,
        Some(_) => return None,
        None => local,
    };
    if !digits(number) {
        return None;
    }
    Some(PathBuf::from(format!("/tmp/.X11-unix/X{number}")))
}

pub(super) struct Bridge {
    service: gio::SocketService,
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.service.stop();
        self.service.close();
        if let Ok(meta) = self.path.symlink_metadata()
            && meta.file_type().is_socket()
            && (meta.dev(), meta.ino()) == self.identity
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) fn prepare() -> Result<Option<Rc<Bridge>>, String> {
    let Some(display) = gdk::Display::default().filter(|d| d.type_().name() == "GdkX11Display")
    else {
        return Ok(None);
    };
    let Some(path) = socket_path(&display.name()) else {
        return Ok(None);
    };
    thread_local! {
        static ACTIVE: RefCell<Weak<Bridge>> = const { RefCell::new(Weak::new()) };
    }
    ACTIVE.with(|active| {
        if let Some(bridge) = active.borrow().upgrade()
            && bridge.path == path
            && path
                .symlink_metadata()
                .is_ok_and(|m| (m.dev(), m.ino()) == bridge.identity)
        {
            return Ok(Some(bridge));
        }
        let bridge = ensure_socket(path)
            .map_err(|error| format!("交互预览无法连接 X11 显示器，请返回正文。{error}"))?;
        if let Some(bridge) = &bridge {
            active.replace(Rc::downgrade(bridge));
        }
        Ok(bridge)
    })
}

// Don't wait on a saturated listener on the GTK thread, or pass X authority
// to a substitute socket owned by an unrelated user.
fn check_server(address: &gio::UnixSocketAddress) -> io::Result<()> {
    let socket = gio::Socket::new(
        gio::SocketFamily::Unix,
        gio::SocketType::Stream,
        gio::SocketProtocol::Default,
    )
    .map_err(io::Error::other)?;
    socket.set_blocking(false);
    gio::prelude::SocketExt::connect(&socket, address, gio::Cancellable::NONE)
        .map_err(io::Error::other)?;
    check_owner(&socket)
}

fn check_owner(socket: &gio::Socket) -> io::Result<()> {
    let owner = socket
        .credentials()
        .and_then(|c| c.unix_user())
        .map_err(io::Error::other)?;
    if owner != 0 && owner != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn ensure_socket(path: PathBuf) -> io::Result<Option<Rc<Bridge>>> {
    match path.symlink_metadata() {
        Ok(meta) if meta.file_type().is_socket() => {
            check_server(&gio::UnixSocketAddress::new(&path))?;
            return Ok(None);
        }
        Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let parent = path
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .symlink_metadata()?;
    if !parent.is_dir() || parent.uid() != 0 || parent.mode() & 0o1000 == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let name = path.as_os_str().as_encoded_bytes();
    let upstream =
        gio::UnixSocketAddress::with_type(gio::prelude::UnixSocketAddressPath::Abstract(name));
    check_server(&upstream)?;
    // bind never replaces an existing name. Share this endpoint only while
    // previews need it and leave X11 authentication to the real server.
    let listener = UnixListener::bind(&path)?;
    let meta = path.symlink_metadata()?;
    let service = gio::SocketService::new();
    let bridge = Rc::new(Bridge {
        service: service.clone(),
        path,
        identity: (meta.dev(), meta.ino()),
    });
    fs::set_permissions(&bridge.path, fs::Permissions::from_mode(0o600))?;
    let socket = gio::Socket::from_fd(listener.into()).map_err(io::Error::other)?;
    service.connect_incoming(move |_, client, _| {
        let uid = client.socket().credentials().and_then(|c| c.unix_user());
        if uid.ok() != Some(unsafe { libc::geteuid() }) {
            return true;
        }
        let connector = gio::SocketClient::new();
        connector.set_enable_proxy(false);
        let client = client.clone();
        connector.connect_async(&upstream, gio::Cancellable::NONE, move |result| {
            let Ok(server) = result else { return };
            if check_owner(&server.socket()).is_err() {
                return;
            }
            // SAFETY: both SocketConnections implement GIOStream. GIO retains
            // them for the async splice and closes both when either end exits.
            unsafe {
                gio::ffi::g_io_stream_splice_async(
                    client.as_ptr().cast(),
                    server.as_ptr().cast(),
                    gio::ffi::G_IO_STREAM_SPLICE_CLOSE_STREAM1
                        | gio::ffi::G_IO_STREAM_SPLICE_CLOSE_STREAM2,
                    0,
                    std::ptr::null_mut(),
                    None,
                    std::ptr::null_mut(),
                );
            }
        });
        true
    });
    service
        .add_socket(&socket, None::<&gio::Socket>)
        .map_err(io::Error::other)?;
    service.start();
    Ok(Some(bridge))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};

    #[test]
    fn only_local_x11_displays_map_to_socket_names() {
        for display in [":1", ":1.0"] {
            assert_eq!(socket_path(display), Some("/tmp/.X11-unix/X1".into()));
        }
        for display in ["wayland-0", "remote:10", ":", ":../../test", ":1.bad"] {
            assert!(socket_path(display).is_none());
        }
    }

    #[test]
    fn abstract_only_bridge_cleans_up_only_its_own_socket() {
        let path = PathBuf::from(format!(
            "/tmp/jwm-display-{}",
            gtk4::glib::uuid_string_random()
        ));
        let address = SocketAddr::from_abstract_name(path.as_os_str().as_encoded_bytes()).unwrap();
        let _server = UnixListener::bind_addr(&address).unwrap();
        let context = gtk4::glib::MainContext::new();
        context
            .with_thread_default(|| {
                let bridge = ensure_socket(path.clone()).unwrap().unwrap();
                let meta = path.symlink_metadata().unwrap();
                assert!(meta.file_type().is_socket());
                assert_eq!(meta.mode() & 0o777, 0o600);
                drop(bridge);
                assert!(!path.exists());

                let bridge = ensure_socket(path.clone()).unwrap().unwrap();
                fs::remove_file(&path).unwrap();
                let _replacement = UnixListener::bind(&path).unwrap();
                drop(bridge);
                assert!(ensure_socket(path.clone()).unwrap().is_none());
                fs::remove_file(&path).unwrap();
            })
            .unwrap();
    }
}
