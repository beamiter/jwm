//! File drag endpoints limited to the disposable KMS guest. The only URI
//! offered is a fixed guest fixture, independent of the clipboard.
use super::{Client, event_log};
use anyhow::{Result, ensure};
use std::{io::Write, path::Path};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    globals::GlobalList,
    protocol::{
        wl_data_device::{self as device, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::WlDataOffer,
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

pub(super) struct Source {
    manager: WlDataDeviceManager,
    device: WlDataDevice,
    mode: String,
}

impl Source {
    pub(super) fn new(
        globals: &GlobalList,
        qh: &QueueHandle<Client>,
        seat: WlSeat,
        mode: String,
    ) -> Result<Self> {
        require_guest()?;
        ensure!(matches!(mode.as_str(), "copy" | "move" | "private"));
        let manager = globals.bind::<WlDataDeviceManager, _, _>(qh, 3..=3, ())?;
        let device = manager.get_data_device(&seat, qh, ());
        Ok(Self {
            manager,
            device,
            mode,
        })
    }

    pub(super) fn start(&self, surface: &WlSurface, serial: u32, qh: &QueueHandle<Client>) {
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
delegate_noop!(Client: ignore WlDataOffer);

impl Dispatch<WlDataDevice, ()> for Client {
    wayland_client::event_created_child!(Client, WlDataDevice, [0 => (WlDataOffer, ())]);
    fn event(
        _: &mut Client,
        _: &WlDataDevice,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Client>,
    ) {
        if let device::Event::DataOffer { id } = event {
            id.destroy();
        }
    }
}

impl Dispatch<WlDataSource, ()> for Client {
    fn event(
        _: &mut Client,
        source: &WlDataSource,
        event: source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Client>,
    ) {
        match event {
            source::Event::Send { mime_type, fd } => {
                event_log("drag_requested");
                if mime_type == URI {
                    let _ = std::fs::File::from(fd).write_all(b"file:///root/native-drag.txt\r\n");
                }
            }
            source::Event::DndFinished => {
                event_log("drag_finished");
                source.destroy();
            }
            source::Event::Cancelled => {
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
                let text = std::str::from_utf8(&prop.value)?.trim();
                let path = Path::new(
                    text.strip_prefix("file://")
                        .ok_or_else(|| anyhow::anyhow!("expected file URI"))?,
                );
                ensure!(
                    path.starts_with("/root/.cache/jwm/remote-clipboard")
                        && path.ends_with("native-drag.txt")
                );
                ensure!(std::fs::read(path)? == b"Wayland drop fixture\n");
                send(owner, a.XdndFinished, [window, 1, a.XdndActionCopy, 0, 0])?;
                event_log("drop_received");
            }
            _ => {}
        }
    }
}
