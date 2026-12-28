//! Render the local display chooser as a non-grabbing xdg_popup. The empty
//! input region keeps focus, coordinates and pointer constraints on the
//! viewer. A subsurface would force offscreen import of the whole tree,
//! losing presentation feedback for the independently acknowledged video.
use super::{RemoteResult, State, WaylandViewer};
use crate::remote::{
    display_menu::DisplayMenu, source_session::SourceId, source_wire::SourceCatalog,
    wayland_canvas::CanvasBuffers,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{wl_buffer, wl_compositor::WlCompositor, wl_region, wl_surface::WlSurface},
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::{self, XdgPopup},
    xdg_positioner::{Anchor, Gravity},
    xdg_surface::{self, XdgSurface},
    xdg_wm_base::XdgWmBase,
};

pub(super) struct Overlay {
    surface: WlSurface,
    xdg: XdgSurface,
    popup: XdgPopup,
    rect: (i32, i32, i32),
    configured: bool,
    buffers: CanvasBuffers,
}

impl Overlay {
    fn new(
        compositor: &WlCompositor,
        wm: &XdgWmBase,
        parent: &XdgSurface,
        qh: &QueueHandle<State>,
        rect: (i32, i32, i32),
    ) -> Self {
        let (left, w, h) = rect;
        let surface = compositor.create_surface(qh, ());
        let empty = compositor.create_region(qh, ());
        surface.set_input_region(Some(&empty));
        empty.destroy();
        let xdg = wm.get_xdg_surface(&surface, qh, ());
        let pos = wm.create_positioner(qh, ());
        pos.set_anchor_rect(left, 0, w, h);
        pos.set_anchor(Anchor::TopLeft);
        pos.set_gravity(Gravity::BottomRight);
        pos.set_size(w, h);
        let popup = xdg.get_popup(Some(parent), &pos, qh, ());
        pos.destroy();
        surface.commit();
        Self {
            surface,
            xdg,
            popup,
            rect,
            configured: false,
            buffers: CanvasBuffers::default(),
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.popup.destroy();
        self.xdg.destroy();
        self.surface.destroy();
    }
}

impl WaylandViewer {
    pub(in crate::remote) fn update_display_menu(&mut self, catalog: &SourceCatalog) {
        let size = self.viewport();
        let Some(desktop) = self.state.desktop.as_mut() else {
            return;
        };
        let menu = desktop
            .menu
            .get_or_insert_with(|| DisplayMenu::new(catalog, size));
        menu.update(catalog, size);
        self.paint_display_menu();
    }

    pub(in crate::remote) fn take_display_choice(&mut self) -> Option<SourceId> {
        self.state.desktop.as_mut()?.choice.take()
    }

    pub(super) fn paint_display_menu(&mut self) {
        if let Err(e) = self.upload_display_menu() {
            // The keyboard-only source cycle remains available.
            eprintln!("jwm-remote: display menu unavailable: {e}");
            if let Some(d) = self.state.desktop.as_mut() {
                d.menu = None;
                d.overlay = None;
            }
        }
    }

    fn upload_display_menu(&mut self) -> RemoteResult<()> {
        let size = self.viewport();
        let Some(d) = self.state.desktop.as_mut() else {
            return Ok(());
        };
        let Some(menu) = &mut d.menu else {
            return Ok(());
        };
        menu.resize(size);
        if !menu.needs_paint() {
            return Ok(());
        }
        let Some((left, canvas)) = menu.paint() else {
            d.overlay = None;
            return Ok(());
        };
        // The menu has priority. Never create sibling popup roles for a
        // cursor and a chooser with competing dismissal lifetimes.
        if let Some(cursor) = &mut d.remote_cursor {
            cursor.hide();
        }
        let rect = (left, canvas.width as i32, canvas.height as i32);
        let qh = self.queue.handle();
        // v1 has no reposition request. Replace the role on expansion,
        // and submit only after its own configure has arrived.
        if d.overlay.as_ref().is_none_or(|p| p.rect != rect) {
            d.overlay = None;
            d.overlay = Some(Overlay::new(
                self.state.compositor.as_ref().unwrap(),
                self.state.wm.as_ref().unwrap(),
                &self.role.xdg_surface,
                &qh,
                rect,
            ));
            return Ok(());
        }
        let layer = d.overlay.as_mut().unwrap();
        if !layer.configured {
            return Ok(());
        }
        if !layer.buffers.available() {
            // Coalesce hover updates. A wl_buffer.release will wake the loop.
            menu.repaint();
            return Ok(());
        }
        layer.buffers.present(
            &canvas,
            &layer.surface,
            self.state.shm.as_ref().unwrap(),
            &qh,
        )
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        s: &mut Self,
        xdg: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event
            && let Some(d) = s.desktop.as_mut()
            && let Some(layer) = d.overlay.as_mut().filter(|p| p.xdg == *xdg)
        {
            xdg.ack_configure(serial);
            layer.configured = true;
            if let Some(menu) = d.menu.as_mut() {
                menu.repaint();
            }
        }
    }
}

impl Dispatch<XdgPopup, ()> for State {
    fn event(
        s: &mut Self,
        popup: &XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(d) = s.desktop.as_mut() else {
            return;
        };
        let Some(layer) = d.overlay.as_ref().filter(|p| p.popup == *popup) else {
            return;
        };
        // Never hit-test a menu at a position different from the one drawn.
        let dismiss = match event {
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => y != 0 || (x, width, height) != layer.rect,
            xdg_popup::Event::PopupDone => true,
            _ => false,
        };
        if dismiss {
            d.overlay = None;
            if let Some(menu) = d.menu.as_mut() {
                menu.hide();
            }
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        s: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(d) = s.desktop.as_mut() {
            if let Some(layer) = &mut d.overlay {
                layer.buffers.release(buffer);
            }
            if let Some(cursor) = &mut d.remote_cursor {
                cursor.release(buffer);
            }
        }
    }
}

wayland_client::delegate_noop!(State: ignore wayland_protocols::xdg::shell::client::xdg_positioner::XdgPositioner);
wayland_client::delegate_noop!(State: ignore WlSurface);
wayland_client::delegate_noop!(State: ignore wl_region::WlRegion);
