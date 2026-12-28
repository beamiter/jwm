//! File drag endpoints limited to the disposable KMS guest. The only URI
//! offered is a fixed guest fixture, independent of the clipboard.
use super::{Client, event_log};
use anyhow::{Result, ensure};
use std::{
    io::{Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
    time::Duration,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    globals::GlobalList,
    protocol::{
        wl_data_device::{self as device, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::{self as offer, WlDataOffer},
        wl_data_source::{self as source, WlDataSource},
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
};

const URI: &str = "text/uri-list";

fn require_guest() -> Result<()> {
    ensure!(
        Path::new("/jwm-test-guest").exists(),
        "guest-only drop probe"
    );
    Ok(())
}

pub(super) struct Endpoint {
    manager: WlDataDeviceManager,
    device: WlDataDevice,
    mode: String,
    announced: Option<WlDataOffer>,
    hover: Option<WlDataOffer>,
    copy: bool,
    pending_write: Option<std::fs::File>,
}

impl Endpoint {
    pub(super) fn new(
        globals: &GlobalList,
        qh: &QueueHandle<Client>,
        seat: WlSeat,
        mode: String,
    ) -> Result<Self> {
        require_guest()?;
        ensure!(matches!(
            mode.as_str(),
            "copy" | "move" | "private" | "delayed" | "target" | "reject"
        ));
        let manager = globals.bind::<WlDataDeviceManager, _, _>(qh, 3..=3, ())?;
        let device = manager.get_data_device(&seat, qh, ());
        Ok(Self {
            manager,
            device,
            mode,
            announced: None,
            hover: None,
            copy: false,
            pending_write: None,
        })
    }

    pub(super) fn start(&self, surface: &WlSurface, serial: u32, qh: &QueueHandle<Client>) {
        if matches!(self.mode.as_str(), "target" | "reject") {
            return;
        }
        let source = self.manager.create_data_source(qh, ());
        source.offer(URI.into());
        if self.mode == "private" {
            source.offer("application/x-secret".into());
        }
        source.set_actions(if self.mode == "move" {
            DndAction::Move
        } else {
            DndAction::Copy
        });
        self.device.start_drag(Some(&source), surface, None, serial);
        event_log("drag_started");
    }
}

delegate_noop!(Client: ignore WlDataDeviceManager);

fn verify_copy(bytes: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(bytes)?.trim();
    let path = Path::new(
        text.strip_prefix("file://")
            .ok_or_else(|| anyhow::anyhow!("expected file URI"))?,
    );
    ensure!(
        path.starts_with("/root/.cache/jwm/remote-clipboard") && path.ends_with("native-drag.txt")
    );
    ensure!(std::fs::read(path)? == b"Wayland drop fixture\n");
    Ok(())
}

fn receive(conn: &Connection, id: &WlDataOffer) -> Result<()> {
    let (read, writer) = UnixStream::pair()?;
    read.set_read_timeout(Some(Duration::from_secs(4)))?;
    id.receive(URI.into(), writer.as_fd());
    conn.flush()?;
    drop(writer);
    let mut bytes = Vec::new();
    read.take(4096).read_to_end(&mut bytes)?;
    verify_copy(&bytes)?;
    id.finish();
    event_log("drop_received");
    Ok(())
}

impl Dispatch<WlDataDevice, ()> for Client {
    wayland_client::event_created_child!(Client, WlDataDevice, [0 => (WlDataOffer, ())]);
    fn event(
        client: &mut Client,
        _: &WlDataDevice,
        event: device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Client>,
    ) {
        let endpoint = client.file_drag.as_mut().unwrap();
        match event {
            device::Event::DataOffer { id } => endpoint.announced = Some(id),
            device::Event::Selection { .. } => {
                if let Some(id) = endpoint.announced.take() {
                    id.destroy();
                }
            }
            device::Event::Enter {
                serial,
                x,
                y,
                id: Some(id),
                ..
            } => {
                assert_eq!(Some(&id), endpoint.announced.take().as_ref());
                endpoint.copy = false;
                if matches!(endpoint.mode.as_str(), "target" | "reject") {
                    event_log(&format!("drop_at {} {}", x.round(), y.round()));
                    if endpoint.mode == "target" {
                        id.accept(serial, Some(URI.into()));
                        id.set_actions(DndAction::Copy, DndAction::Copy);
                    } else {
                        id.accept(serial, None);
                    }
                }
                endpoint.hover = Some(id);
            }
            device::Event::Drop => {
                assert_eq!(endpoint.mode, "target");
                assert!(endpoint.copy);
                let id = endpoint.hover.take().unwrap();
                if let Err(error) = receive(conn, &id) {
                    client.failure = Some(error);
                }
                id.destroy();
            }
            device::Event::Leave => {
                if let Some(id) = endpoint.hover.take() {
                    id.destroy();
                    event_log("drop_cancelled");
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, ()> for Client {
    fn event(
        client: &mut Client,
        id: &WlDataOffer,
        event: offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Client>,
    ) {
        let endpoint = client.file_drag.as_mut().unwrap();
        if endpoint.hover.as_ref() == Some(id)
            && let offer::Event::Action { dnd_action } = event
        {
            endpoint.copy = dnd_action == WEnum::Value(DndAction::Copy);
        }
    }
}

impl Dispatch<WlDataSource, ()> for Client {
    fn event(
        client: &mut Client,
        source: &WlDataSource,
        event: source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Client>,
    ) {
        match event {
            source::Event::Send { mime_type, fd } => {
                assert_eq!(mime_type, URI);
                let mut file = std::fs::File::from(fd);
                file.write_all(b"file:///root/native-drag.txt\r\n").unwrap();
                let endpoint = client.file_drag.as_mut().unwrap();
                if endpoint.mode == "delayed" {
                    // A complete-looking list is not a completed offer until EOF.
                    endpoint.pending_write = Some(file);
                }
                event_log("drag_requested");
            }
            source::Event::DndFinished => {
                event_log("drag_finished");
                source.destroy();
            }
            source::Event::Cancelled => {
                client.file_drag.as_mut().unwrap().pending_write = None;
                event_log("drag_cancelled");
                source.destroy();
            }
            _ => {}
        }
    }
}

/// The X11 target actually converts XdndSelection and checks the staged
/// copy, so a change to the normal clipboard alone cannot pass the test.
pub(super) fn x11_target() -> Result<()> {
    use x11rb::{
        connection::Connection as _,
        protocol::{
            Event,
            xproto::{
                AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask,
                PropMode, WindowClass,
            },
        },
        wrapper::ConnectionExt as _,
    };
    require_guest()?;
    x11rb::atom_manager! {
        Atoms: AtomsCookie {
            XdndAware, XdndEnter, XdndPosition, XdndStatus, XdndDrop,
            XdndActionCopy, XdndSelection, XdndFinished, URIS: URI.as_bytes(),
        }
    }
    let (conn, screen) = x11rb::connect(Some(":92"))?;
    let a = Atoms::new(&conn)?.reply()?;
    let root = &conn.setup().roots[screen];
    let window = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root.root,
        0,
        0,
        root.width_in_pixels,
        root.height_in_pixels,
        0,
        WindowClass::INPUT_OUTPUT,
        root.root_visual,
        &CreateWindowAux::new()
            .background_pixel(0x20ef20)
            .override_redirect(1),
    )?
    .check()?;
    conn.change_property32(PropMode::REPLACE, window, a.XdndAware, AtomEnum::ATOM, &[5])?;
    conn.map_window(window)?.check()?;
    event_log("target_ready");
    let send = |owner, kind, data: [u32; 5]| -> Result<()> {
        conn.send_event(
            false,
            owner,
            EventMask::NO_EVENT,
            ClientMessageEvent::new(32, owner, kind, data),
        )?
        .check()?;
        Ok(())
    };
    let mut owner = x11rb::NONE;
    loop {
        match conn.wait_for_event()? {
            Event::ClientMessage(msg) if msg.window == window => {
                let data = msg.data.as_data32();
                if msg.type_ == a.XdndEnter {
                    ensure!(data[2] == a.URIS);
                    owner = data[0];
                } else if msg.type_ == a.XdndPosition {
                    ensure!(data[0] == owner && data[4] == a.XdndActionCopy);
                    event_log(&format!("drop_at {} {}", data[2] >> 16, data[2] & 0xffff));
                    send(owner, a.XdndStatus, [window, 1, 0, 0, a.XdndActionCopy])?;
                } else if msg.type_ == a.XdndDrop {
                    ensure!(data[0] == owner);
                    conn.convert_selection(window, a.XdndSelection, a.URIS, a.URIS, data[2])?
                        .check()?;
                }
            }
            Event::SelectionNotify(event) if event.requestor == window => {
                ensure!(event.property == a.URIS && event.selection == a.XdndSelection);
                let prop = conn
                    .get_property(true, window, a.URIS, a.URIS, 0, 4096)?
                    .reply()?;
                verify_copy(&prop.value)?;
                send(owner, a.XdndFinished, [window, 1, a.XdndActionCopy, 0, 0])?;
                event_log("drop_received");
            }
            _ => {}
        }
    }
}
