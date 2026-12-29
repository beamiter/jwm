//! Render the local display chooser as a non-grabbing xdg_popup. The empty
//! input region keeps focus, coordinates and pointer constraints on the
//! viewer. A subsurface would force offscreen import of the whole tree,
//! losing presentation feedback for the independently acknowledged video.
use super::{RemoteResult, State, WaylandViewer};
use crate::remote::{
    canvas::PaintScale, display_menu::DisplayMenu, source_session::SourceId,
    source_wire::SourceCatalog, wayland_canvas::CanvasBuffers,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{wl_buffer, wl_compositor::WlCompositor, wl_region, wl_surface::WlSurface},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::{self, XdgPopup},
    xdg_positioner::{Anchor, Gravity},
    xdg_surface::{self, XdgSurface},
    xdg_wm_base::XdgWmBase,
};

// JWM configures desktop toplevels in output pixels. Follow the parent
// surface, including when the pointer is outside the popup or the menu is
// hidden. A replacement source has a different parent and scale object.
pub(super) struct MenuScale {
    object: WpFractionalScaleV1,
    preferred: PaintScale,
}

impl Drop for MenuScale {
    fn drop(&mut self) {
        self.object.destroy();
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for State {
    fn event(
        state: &mut Self,
        object: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && let Some(d) = state.desktop.as_mut()
            && let Some(current) = d.menu_scale.as_mut().filter(|m| m.object == *object)
        {
            let preferred = PaintScale::from_120ths(scale);
            current.preferred = preferred;
            d.with_menu(|menu| menu.set_scale((state.width, state.height), preferred));
        }
    }
}

wayland_client::delegate_noop!(State: ignore WpFractionalScaleManagerV1);

pub(super) struct Overlay {
    surface: WlSurface,
    xdg: XdgSurface,
    popup: XdgPopup,
    pub(super) rect: (i32, i32, i32),
    pub(super) mapped: bool,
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
            mapped: false,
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
    pub(super) fn watch_menu_scale(&self) -> Option<MenuScale> {
        let globals = &self.state.desktop_globals;
        // JWM still uses output pixels when local screen sharing is disabled.
        globals.jwm_desktop.or(self.state.handoff.global)?;
        let qh = self.queue.handle();
        let manager: WpFractionalScaleManagerV1 =
            self.registry.bind(globals.fractional_scale?, 1, &qh, ());
        let object = manager.get_fractional_scale(&self.role.surface, &qh, ());
        manager.destroy();
        Some(MenuScale {
            object,
            preferred: PaintScale::ONE,
        })
    }

    pub(in crate::remote) fn update_display_menu(&mut self, catalog: &SourceCatalog) {
        let size = self.viewport();
        let Some(desktop) = self.state.desktop.as_mut() else {
            return;
        };
        desktop
            .menu
            .get_or_insert_with(|| DisplayMenu::new(catalog, size));
        let preferred = desktop.menu_scale.as_ref().map(|scale| scale.preferred);
        desktop.with_menu(|menu| {
            if let Some(scale) = preferred {
                menu.set_scale(size, scale);
            }
            menu.update(catalog, size);
        });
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
                d.hide_menu();
                d.menu = None;
                d.clear_overlays();
            }
        }
    }

    fn upload_display_menu(&mut self) -> RemoteResult<()> {
        let size = self.viewport();
        let parent_scale = self.state.buffer_scale().min(4);
        let Some(d) = self.state.desktop.as_mut() else {
            return Ok(());
        };
        d.with_menu(|menu| menu.resize(size));
        let Some(menu) = &mut d.menu else {
            return Ok(());
        };
        if !menu.needs_paint() {
            return Ok(());
        }
        // With conventional logical surface coordinates only increase
        // buffer density. On JWM the chooser already lays out its rows and
        // paints them in the parent's pixel coordinates.
        let buffer_scale = if d.menu_scale.is_some() {
            1
        } else {
            parent_scale
        };
        let density =
            (buffer_scale > 1).then(|| PaintScale::from_120ths(u32::from(buffer_scale) * 120));
        let Some((left, canvas)) = menu.paint(density) else {
            if d.overlay.is_some() {
                d.clear_overlays();
            }
            return Ok(());
        };
        let (width, height) = canvas.pixel_size();
        let rect = (
            left,
            (width / usize::from(buffer_scale)) as i32,
            (height / usize::from(buffer_scale)) as i32,
        );
        let qh = self.queue.handle();
        // v1 has no reposition request. Replace the role on expansion,
        // and submit only after its own configure has arrived.
        if d.overlay.as_ref().is_none_or(|p| p.rect != rect) {
            d.clear_overlays();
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
        layer.surface.set_buffer_scale(i32::from(buffer_scale));
        layer.buffers.present(
            &canvas,
            &layer.surface,
            self.state.shm.as_ref().unwrap(),
            &qh,
        )?;
        layer.mapped = true;
        Ok(())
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
            d.clear_overlays();
            d.hide_menu();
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
