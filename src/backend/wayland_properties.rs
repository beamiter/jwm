//! Translate Smithay surface properties at the same boundary for the KMS and
//! nested hosts. The WM owns the resulting placement and focus decisions.
use super::state::JwmWaylandState;
use crate::backend::api::{
    AllowedAction, BackendEvent, ColorAllocator, EwmhSourceIndication, MotifWmHints, NormalHints,
    PropertyKind, WindowType, WmHints,
};
use crate::backend::common_define::{ColorScheme, Pixel, SchemeType, WindowId};
use crate::backend::error::BackendError;
use crate::backend::ewmh_properties as ewmh;
use crate::backend::ewmh_state::{
    NetWmStateAtoms, expand_net_wm_state_requests, net_wm_action_from_raw, net_wm_state_from_atom,
};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities;
use smithay::reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface};
use smithay::reexports::x11rb::protocol::xproto::AtomEnum;
use smithay::wayland::{compositor::with_states, shell::xdg::SurfaceCachedState};
use smithay::xwayland::xwm::{Atoms, WmWindowType};
use std::collections::HashMap;

/// Native frames use the same resolved theme inks as X11. On Wayland a
/// pixel is packed ARGB, so there is no server colormap to allocate.
#[derive(Default)]
pub(crate) struct WaylandColors {
    borders: HashMap<SchemeType, Pixel>,
}

impl ColorAllocator for WaylandColors {
    fn set_scheme(&mut self, scheme: SchemeType, colors: ColorScheme) {
        self.borders.insert(scheme, Pixel(colors.border.value));
    }

    fn allocate_schemes_pixels(&mut self) -> Result<(), BackendError> {
        Ok(())
    }

    fn get_border_pixel_of(&mut self, scheme: SchemeType) -> Result<Pixel, BackendError> {
        self.borders
            .get(&scheme)
            .copied()
            .ok_or(BackendError::NotFound("scheme not found"))
    }

    fn free_all_theme_pixels(&mut self) -> Result<(), BackendError> {
        self.borders.clear();
        Ok(())
    }
}

/// Policy can publish the desktop before the asynchronous XWM handshake.
/// Keep its most recent snapshot for the next connection.
#[derive(Default)]
pub(super) struct XwmDesktop {
    current: u32,
    total: u32,
    names: Vec<u8>,
    workarea: Vec<u32>,
}

pub(crate) fn is_shell_layer(has_layer_role: bool, names: &[&str]) -> bool {
    has_layer_role && names.iter().any(|name| name.starts_with("jwm-shell-"))
}

impl JwmWaylandState {
    pub(crate) fn set_policy_decoration(&mut self, win: WindowId, width: u32, pixel: Pixel) {
        let [a, r, g, b] = pixel.0.to_be_bytes();
        let rgba = [r, g, b, a].map(|v| f32::from(v) / 255.0);
        if self.window_border_color.insert(win, rgba) != Some(rgba) {
            self.needs_redraw = true;
        }
        // Retain the outer origin on a width change. Moving the client
        // area does not require a new buffer or an xdg size configure.
        if let Some(geo) = self.window_geometry.get_mut(&win)
            && geo.border != width
        {
            let x = geo.x.saturating_sub(geo.border as i32);
            let y = geo.y.saturating_sub(geo.border as i32);
            geo.border = width;
            self.position_window(win, x, y);
        }
    }

    pub(crate) fn set_xwm_desktop(
        &mut self,
        current: u32,
        total: u32,
        names: &[&str],
    ) -> Result<(), BackendError> {
        self.xwm_desktop.current = current;
        self.xwm_desktop.total = total;
        self.xwm_desktop.names = ewmh::desktop_names(names);
        self.publish_xwm_desktop()
    }

    pub(crate) fn set_xwm_workarea(
        &mut self,
        areas: &[(i32, i32, u32, u32)],
    ) -> Result<(), BackendError> {
        self.xwm_desktop.workarea = ewmh::workarea_values(areas);
        self.publish_xwm_workarea()
    }

    fn publish_xwm_desktop(&self) -> Result<(), BackendError> {
        if let Some(wm) = self.published_xwm() {
            let desktop = &self.xwm_desktop;
            wm.set_desktop_info(
                desktop.current,
                desktop.total,
                &desktop.names,
                &ewmh::desktop_viewports(desktop.total),
            )
            .map_err(|error| BackendError::Other(Box::new(error)))?;
        }
        Ok(())
    }

    fn publish_xwm_workarea(&self) -> Result<(), BackendError> {
        if let Some(wm) = self.published_xwm() {
            wm.set_workarea(&self.xwm_desktop.workarea)
                .map_err(|error| BackendError::Other(Box::new(error)))?;
        }
        Ok(())
    }

    pub(super) fn replay_xwm_desktop(&self) -> Result<(), BackendError> {
        if self.xwm_desktop.total != 0 {
            self.publish_xwm_desktop()?;
        }
        if !self.xwm_desktop.workarea.is_empty() {
            self.publish_xwm_workarea()?;
        }
        Ok(())
    }

    pub(super) fn request_xwm_desktop(&mut self, index: u32) {
        if self.published_xwm().is_some()
            && let Some(event) =
                crate::backend::ewmh_state::desktop_activation(index, self.xwm_desktop.total)
        {
            self.push_event(event);
        }
    }
}

macro_rules! delegate_desktop_properties {
    ($state:ident) => {
        fn on_desktop_changed(
            &mut self,
            current: u32,
            total: u32,
            names: &[&str],
        ) -> Result<(), BackendError> {
            self.state.$state().set_xwm_desktop(current, total, names)
        }
        fn set_workarea(&mut self, areas: &[(i32, i32, u32, u32)]) -> Result<(), BackendError> {
            self.state.$state().set_xwm_workarea(areas)
        }
    };
}
pub(crate) use delegate_desktop_properties;

fn window_type(kind: WmWindowType) -> WindowType {
    match kind {
        WmWindowType::Normal => WindowType::Normal,
        WmWindowType::Desktop => WindowType::Desktop,
        WmWindowType::Dock => WindowType::Dock,
        WmWindowType::Toolbar => WindowType::Toolbar,
        WmWindowType::Menu => WindowType::Menu,
        WmWindowType::Utility => WindowType::Utility,
        WmWindowType::Splash => WindowType::Splash,
        WmWindowType::Dialog => WindowType::Dialog,
        WmWindowType::DropdownMenu => WindowType::DropdownMenu,
        WmWindowType::PopupMenu => WindowType::PopupMenu,
        WmWindowType::Tooltip => WindowType::Tooltip,
        WmWindowType::Notification => WindowType::Notification,
        WmWindowType::Combo => WindowType::Combo,
        WmWindowType::Dnd => WindowType::Dnd,
    }
}

impl JwmWaylandState {
    /// The same policy list drives X11 pagers and native client decorations.
    /// An xdg maximize button always requests both axes.
    pub(crate) fn set_client_allowed_actions(
        &self,
        win: WindowId,
        actions: &[AllowedAction],
    ) -> Result<(), BackendError> {
        let Some(toplevel) = self.toplevels.get(&win) else {
            return self.xwm_properties(win).allowed_actions(actions);
        };
        if toplevel.xdg_toplevel().version() < 5 {
            return Ok(());
        }
        // Preserve the initial size negotiation and the single configure
        // carrying a policy transaction's accepted state and geometry.
        let coalesce = toplevel.has_pending_changes() || self.xdg_state_reply_owed.contains(&win);
        let has = |action| actions.contains(&action);
        let capabilities = [
            (WmCapabilities::Minimize, has(AllowedAction::Minimize)),
            (WmCapabilities::Fullscreen, has(AllowedAction::Fullscreen)),
            (
                WmCapabilities::Maximize,
                has(AllowedAction::MaximizeHorz) && has(AllowedAction::MaximizeVert),
            ),
        ];
        toplevel.with_pending_state(|state| {
            state.capabilities.replace(
                capabilities
                    .into_iter()
                    .filter_map(|(capability, allowed)| allowed.then_some(capability)),
            );
        });
        if !coalesce && toplevel.send_pending_configure().is_some() {
            self.request_client_flush();
        }
        Ok(())
    }

    pub(crate) fn window_class(&self, win: WindowId) -> (String, String) {
        if let Some(surface) = self.x11_surfaces.get(&win) {
            return (surface.instance(), surface.class());
        }
        let app_id = self.window_app_id.get(&win).cloned().unwrap_or_default();
        (app_id.clone(), app_id)
    }

    pub(super) fn is_lower_layer(&self, win: WindowId) -> bool {
        use smithay::wayland::shell::wlr_layer::Layer;
        matches!(
            self.layer_surfaces.get(&win),
            Some((_, Layer::Background | Layer::Bottom))
        )
    }

    /// Use the actual layer role for layout and task-list policy. A desktop
    /// widget may occupy only one corner of an output. Its anchors alone do
    /// not distinguish it from a notification or a regular tiled application.
    pub(crate) fn policy_window_types(&self, win: WindowId) -> Vec<WindowType> {
        let types = self.client_window_types(win);
        if types.iter().any(|kind| *kind != WindowType::Normal) {
            return types;
        }
        let title = self.window_title.get(&win).map_or("", String::as_str);
        let app_id = self.window_app_id.get(&win).map_or("", String::as_str);
        let cfg = crate::config::CONFIG.load();
        let bar = cfg.status_bar_name();
        if !bar.is_empty() && (title == bar || app_id == bar) {
            return vec![WindowType::Dock];
        }
        if let Some(info) = self.window_layer_info.get(&win) {
            if is_shell_layer(true, &[title, app_id]) {
                return vec![WindowType::Dock];
            }
            if self.is_lower_layer(win) && info.exclusive_zone <= 0 {
                return vec![WindowType::Desktop];
            }
            if info.exclusive_zone != 0 {
                return vec![WindowType::Dock];
            }
            if info.anchor_top && info.anchor_bottom && info.anchor_left && info.anchor_right {
                return vec![WindowType::Desktop];
            }
            // A centered overlay is still a layer, even before its first
            // commit. Keyboard interactivity is negotiated with the seat,
            // independently of the active application.
            if self.layer_surfaces.contains_key(&win)
                || info.anchor_top
                || info.anchor_bottom
                || info.anchor_left
                || info.anchor_right
            {
                return vec![WindowType::Notification];
            }
        }
        vec![WindowType::Normal]
    }

    pub(crate) fn client_window_types(&self, win: WindowId) -> Vec<WindowType> {
        if let Some(surface) = self.x11_surfaces.get(&win) {
            return surface
                .window_types()
                .into_iter()
                .map(window_type)
                .collect();
        }
        if self.is_dialog_like_toplevel(win) {
            vec![WindowType::Dialog]
        } else {
            Vec::new()
        }
    }

    pub(crate) fn client_title(&self, win: WindowId) -> String {
        self.window_title
            .get(&win)
            .filter(|s| !s.is_empty())
            .or_else(|| self.window_app_id.get(&win).filter(|s| !s.is_empty()))
            .cloned()
            .unwrap_or_else(|| "Wayland Window".to_owned())
    }

    pub(crate) fn transient_parent(&self, win: WindowId) -> Option<WindowId> {
        let parent = if let Some(surface) = self.x11_surfaces.get(&win) {
            self.x11_surface_to_window
                .get(&surface.is_transient_for()?)?
        } else {
            self.surface_to_window
                .get(&self.toplevels.get(&win)?.parent()?.id())?
        };
        (*parent != win).then_some(*parent)
    }

    /// A force request belongs to the client that owns this window.
    /// XWayland shares a single Wayland connection among all its clients,
    /// so resolve the XID before considering a native xdg_toplevel.
    pub(crate) fn close_policy_window(
        &self,
        win: WindowId,
        force: bool,
    ) -> Result<crate::backend::api::CloseResult, BackendError> {
        use crate::backend::api::CloseResult;
        use smithay::reexports::wayland_server::backend::DisconnectReason;
        if let Some(surface) = self.x11_surfaces.get(&win) {
            let graceful = surface
                .close_client(force)
                .map_err(|error| BackendError::Other(Box::new(error)))?;
            return Ok(if graceful {
                CloseResult::Graceful
            } else {
                CloseResult::Forced
            });
        }
        let missing = || BackendError::NotFound("window no longer exists");
        let toplevel = self
            .toplevels
            .get(&win)
            .filter(|t| t.alive())
            .ok_or_else(missing)?;
        let client = toplevel.wl_surface().client().ok_or_else(missing)?;
        if force {
            self.display_handle
                .backend_handle()
                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
            Ok(CloseResult::Forced)
        } else {
            toplevel.send_close();
            self.request_client_flush();
            Ok(CloseResult::Graceful)
        }
    }

    pub(crate) fn ping_client(
        &mut self,
        win: WindowId,
        timestamp: u32,
    ) -> Result<bool, BackendError> {
        if let Some(surface) = self.x11_surfaces.get(&win) {
            use smithay::xwayland::xwm::PingError;
            return match surface.send_ping(timestamp) {
                Ok(()) => Ok(true),
                Err(PingError::NotSupported | PingError::PingAlreadyPending(_)) => Ok(false),
                Err(error) => Err(BackendError::Other(Box::new(error))),
            };
        }
        let Some(surface) = self.toplevels.get(&win) else {
            return Ok(false);
        };
        if surface
            .client()
            .send_ping(smithay::utils::SERIAL_COUNTER.next_serial())
            .is_err()
        {
            // A dead client or another toplevel sharing this xdg_wm_base
            // must never start a new, unanswerable timeout.
            return Ok(false);
        }
        self.pending_xdg_pings.insert(win);
        self.request_client_flush();
        Ok(true)
    }

    pub(crate) fn client_wm_hints(&self, win: WindowId) -> Option<WmHints> {
        let hints = self.x11_surfaces.get(&win)?.hints()?;
        Some(WmHints {
            urgent: hints.urgent,
            input: hints.input,
        })
    }

    pub(crate) fn set_client_urgent(
        &self,
        win: WindowId,
        urgent: bool,
    ) -> Result<(), BackendError> {
        if let Some(surface) = self.x11_surfaces.get(&win) {
            surface
                .set_urgent_hint(urgent)
                .map_err(|error| BackendError::Other(Box::new(error)))?;
        }
        Ok(())
    }

    pub(crate) fn client_motif_hints(&self, win: WindowId) -> Option<MotifWmHints> {
        let hints = Self::motif_wm_hints_from_smithay(&self.x11_surfaces.get(&win)?.motif_hints());
        (hints.flags != 0).then_some(hints)
    }

    pub(crate) fn client_gtk_frame_extents(&self, win: WindowId) -> Option<[u32; 4]> {
        let frame = self.x11_surfaces.get(&win)?.toolkit_frame_extents()?;
        Some([frame.left, frame.right, frame.top, frame.bottom].map(|n| n.max(0) as u32))
    }

    pub(crate) fn client_normal_hints(&self, win: WindowId) -> Option<NormalHints> {
        if let Some(surface) = self.x11_surfaces.get(&win) {
            let hints = surface.size_hints()?;
            let pair = |(w, h): (i32, i32)| (w as u32, h as u32);
            return Some(NormalHints::from_constraints(
                hints.min_size.map(pair),
                hints.max_size.map(pair),
                hints.base_size.map(pair),
                hints.size_increment.map(pair),
                hints.aspect.map(|(lo, hi)| {
                    [lo.numerator, lo.denominator, hi.numerator, hi.denominator].map(|v| v as u32)
                }),
            ));
        }
        self.xdg_size_hints.get(&win).copied()
    }

    /// xdg min/max are double buffered. Only publish new limits on commit,
    /// including a transition back to unconstrained sizes. A regular redraw
    /// must not invalidate the WM's size-hint cache.
    pub(crate) fn commit_size_hints(&mut self, win: WindowId, surface: &WlSurface) {
        if !self.toplevels.contains_key(&win) {
            return;
        }
        let hints = with_states(surface, |states| {
            let mut cache = states.cached_state.get::<SurfaceCachedState>();
            let current = cache.current();
            NormalHints::from_constraints(
                Some((current.min_size.w as u32, current.min_size.h as u32)),
                Some((current.max_size.w as u32, current.max_size.h as u32)),
                None,
                None,
                None,
            )
        });
        let limits = |h: &NormalHints| (h.min_w, h.min_h, h.max_w, h.max_h);
        let new = limits(&hints);
        if self
            .xdg_size_hints
            .get(&win)
            .map(limits)
            .unwrap_or_default()
            == new
        {
            return;
        }
        if new == (0, 0, 0, 0) {
            self.xdg_size_hints.remove(&win);
        } else {
            self.xdg_size_hints.insert(win, hints);
        }
        self.push_event(BackendEvent::PropertyChanged {
            window: win,
            kind: PropertyKind::SizeHints,
        });
    }

    pub(crate) fn dispatch_xwm_state_request(
        &mut self,
        xid: u32,
        atoms: &Atoms,
        data: [u32; 5],
    ) -> bool {
        let Some(&win) = self.x11_surface_to_window.get(&xid) else {
            return false;
        };
        let Some(action) = net_wm_action_from_raw(data[0]) else {
            return false;
        };
        let states = NetWmStateAtoms {
            fullscreen: atoms._NET_WM_STATE_FULLSCREEN,
            maximized_vert: atoms._NET_WM_STATE_MAXIMIZED_VERT,
            maximized_horz: atoms._NET_WM_STATE_MAXIMIZED_HORZ,
            hidden: atoms._NET_WM_STATE_HIDDEN,
            above: atoms._NET_WM_STATE_ABOVE,
            below: atoms._NET_WM_STATE_BELOW,
            demands_attention: atoms._NET_WM_STATE_DEMANDS_ATTENTION,
            sticky: atoms._NET_WM_STATE_STICKY,
            skip_taskbar: atoms._NET_WM_STATE_SKIP_TASKBAR,
            skip_pager: atoms._NET_WM_STATE_SKIP_PAGER,
        };
        let events = expand_net_wm_state_requests(
            win,
            action,
            data[1],
            data[2],
            EwmhSourceIndication::from_raw(data[3]),
            |atom| net_wm_state_from_atom(atom, states),
        );
        if events.is_empty() {
            return false;
        }
        for event in events {
            self.push_event(event);
        }
        true
    }
}

/// EWMH metadata belongs to the associated X11 client. A native xdg or
/// layer-shell surface has no such properties and keeps its native policy.
pub(crate) struct XwmProperties<'a>(Option<&'a smithay::xwayland::X11Surface>);

impl JwmWaylandState {
    pub(crate) fn xwm_properties(&self, win: WindowId) -> XwmProperties<'_> {
        XwmProperties(self.x11_surfaces.get(&win))
    }
}

impl XwmProperties<'_> {
    fn publish(
        &self,
        write: impl FnOnce(
            &smithay::xwayland::X11Surface,
            &Atoms,
        ) -> Result<(), smithay::reexports::x11rb::errors::ConnectionError>,
    ) -> Result<(), BackendError> {
        if let Some(surface) = self.0 {
            write(surface, surface.atoms())
                .map_err(|error| BackendError::Other(Box::new(error)))?;
        }
        Ok(())
    }

    pub(crate) fn frame_extents(&self, edges: [u32; 4]) -> Result<(), BackendError> {
        self.publish(|s, a| s.replace_property32(a._NET_FRAME_EXTENTS, AtomEnum::CARDINAL, &edges))
    }

    pub(crate) fn client_info(&self, tags: u32, monitor: u32) -> Result<(), BackendError> {
        self.publish(|s, a| {
            s.replace_property32(a._NET_CLIENT_INFO, AtomEnum::CARDINAL, &[tags, monitor])
        })
    }

    pub(crate) fn allowed_actions(
        &self,
        actions: &[crate::backend::api::AllowedAction],
    ) -> Result<(), BackendError> {
        self.publish(|s, a| {
            let atoms = ewmh::AllowedActionAtoms {
                move_: a._NET_WM_ACTION_MOVE,
                resize: a._NET_WM_ACTION_RESIZE,
                minimize: a._NET_WM_ACTION_MINIMIZE,
                maximize_horz: a._NET_WM_ACTION_MAXIMIZE_HORZ,
                maximize_vert: a._NET_WM_ACTION_MAXIMIZE_VERT,
                fullscreen: a._NET_WM_ACTION_FULLSCREEN,
                close: a._NET_WM_ACTION_CLOSE,
                stick: a._NET_WM_ACTION_STICK,
                above: a._NET_WM_ACTION_ABOVE,
                below: a._NET_WM_ACTION_BELOW,
            };
            let values = actions
                .iter()
                .map(|&action| ewmh::atom_for_allowed_action(action, atoms))
                .collect::<Vec<_>>();
            s.replace_property32(a._NET_WM_ALLOWED_ACTIONS, AtomEnum::ATOM, &values)
        })
    }

    pub(crate) fn set_dock(&self) -> Result<(), BackendError> {
        self.publish(|s, a| {
            s.replace_property32(
                a._NET_WM_WINDOW_TYPE,
                AtomEnum::ATOM,
                &[a._NET_WM_WINDOW_TYPE_DOCK],
            )
        })
    }

    pub(crate) fn set_strut(&self, partial: Option<&[u32; 12]>) -> Result<(), BackendError> {
        self.publish(|s, a| {
            if let Some(values) = partial {
                s.replace_property32(a._NET_WM_STRUT, AtomEnum::CARDINAL, &values[..4])?;
                s.replace_property32(a._NET_WM_STRUT_PARTIAL, AtomEnum::CARDINAL, values)
            } else {
                s.delete_property(a._NET_WM_STRUT)?;
                s.delete_property(a._NET_WM_STRUT_PARTIAL)
            }
        })
    }

    pub(crate) fn strut(&self) -> Option<crate::backend::api::StrutPartial> {
        let s = self.0?;
        s.read_cardinals(s.atoms()._NET_WM_STRUT_PARTIAL, 12)
            .and_then(|values| ewmh::parse_strut_partial(&values))
            .or_else(|| ewmh::parse_strut(&s.read_cardinals(s.atoms()._NET_WM_STRUT, 4)?))
    }

    pub(crate) fn icons(&self) -> Option<Vec<crate::backend::api::IconData>> {
        let s = self.0?;
        ewmh::parse_icon_data(&s.read_cardinals(s.atoms()._NET_WM_ICON, ewmh::MAX_ICON_ITEMS_U32)?)
    }

    pub(crate) fn opaque_region(&self) -> Option<Vec<(i32, i32, u32, u32)>> {
        let s = self.0?;
        ewmh::parse_opaque_region(&s.read_cardinals(
            s.atoms()._NET_WM_OPAQUE_REGION,
            ewmh::MAX_OPAQUE_REGION_ITEMS_U32,
        )?)
    }

    // The first counter is the ICCCM/EWMH resize counter exposed by
    // get_windows. Extended frame feedback observes the optional second one.
    pub(crate) fn sync_counter(&self) -> Option<u32> {
        let s = self.0?;
        s.read_cardinals(s.atoms()._NET_WM_SYNC_REQUEST_COUNTER, 2)?
            .first()
            .copied()
    }

    pub(crate) fn user_time(&self) -> Option<u32> {
        let s = self.0?;
        s.read_cardinals(s.atoms()._NET_WM_USER_TIME, 1)?
            .first()
            .copied()
    }

    pub(crate) fn bypass_compositor(&self) -> Option<u32> {
        let s = self.0?;
        s.read_cardinals(s.atoms()._NET_WM_BYPASS_COMPOSITOR, 1)?
            .first()
            .copied()
    }
}

// Both hosts use PropertyOps. Keep their different borrow mechanisms in
// their adapters and all ICCCM/EWMH translations on the same path.
macro_rules! delegate_surface_properties {
    () => {
        fn get_wm_state(&self, win: WindowId) -> Result<i64, BackendError> {
            use crate::backend::api::{ICCCM_ICONIC_STATE, ICCCM_NORMAL_STATE};
            Ok(i64::from(
                if self.has_net_wm_state_flag(win, NetWmState::Hidden)? {
                    ICCCM_ICONIC_STATE
                } else {
                    ICCCM_NORMAL_STATE
                },
            ))
        }
        fn set_wm_state(&self, win: WindowId, state: i64) -> Result<(), BackendError> {
            self.set_net_wm_state_flag(
                win,
                NetWmState::Hidden,
                state == i64::from(crate::backend::api::ICCCM_ICONIC_STATE),
            )
        }
        fn has_net_wm_state_flag(
            &self,
            win: WindowId,
            flag: NetWmState,
        ) -> Result<bool, BackendError> {
            Ok(self.with_property_state(|state| state.has_window_net_state(win, flag)))
        }
        fn get_window_types(&self, win: WindowId) -> Vec<WindowType> {
            self.with_property_state(|state| state.policy_window_types(win))
        }
        fn get_layer_surface_info(
            &self,
            win: WindowId,
        ) -> Option<crate::backend::api::LayerSurfaceInfo> {
            self.with_property_state(|state| state.window_layer_info.get(&win).copied())
        }
        fn get_title(&self, win: WindowId) -> String {
            self.with_property_state(|state| state.client_title(win))
        }
        fn get_class(&self, win: WindowId) -> (String, String) {
            self.with_property_state(|state| state.window_class(win))
        }
        fn transient_for(&self, win: WindowId) -> Option<WindowId> {
            self.with_property_state(|state| state.transient_parent(win))
        }
        fn get_wm_hints(&self, win: WindowId) -> Option<crate::backend::api::WmHints> {
            self.with_property_state(|state| state.client_wm_hints(win))
        }
        fn set_urgent_hint(&self, win: WindowId, urgent: bool) -> Result<(), BackendError> {
            self.with_property_state(|state| state.set_client_urgent(win, urgent))
        }
        fn fetch_normal_hints(
            &self,
            win: WindowId,
        ) -> Result<Option<crate::backend::api::NormalHints>, BackendError> {
            Ok(self.with_property_state(|state| state.client_normal_hints(win)))
        }
        fn get_motif_hints(&self, win: WindowId) -> Option<crate::backend::api::MotifWmHints> {
            self.with_property_state(|state| state.client_motif_hints(win))
        }
        fn get_gtk_frame_extents(&self, win: WindowId) -> Option<[u32; 4]> {
            self.with_property_state(|state| state.client_gtk_frame_extents(win))
        }
        fn set_frame_extents(
            &self,
            win: WindowId,
            left: u32,
            right: u32,
            top: u32,
            bottom: u32,
        ) -> Result<(), BackendError> {
            self.with_property_state(|state| {
                state
                    .xwm_properties(win)
                    .frame_extents([left, right, top, bottom])
            })
        }
        fn set_client_info_props(
            &self,
            win: WindowId,
            tags: u32,
            monitor_num: u32,
        ) -> Result<(), BackendError> {
            self.with_property_state(|state| {
                state.xwm_properties(win).client_info(tags, monitor_num)
            })
        }
        fn set_allowed_actions(
            &self,
            win: WindowId,
            actions: &[crate::backend::api::AllowedAction],
        ) -> Result<(), BackendError> {
            self.with_property_state(|state| state.set_client_allowed_actions(win, actions))
        }
        fn get_window_strut_partial(
            &self,
            win: WindowId,
        ) -> Option<crate::backend::api::StrutPartial> {
            self.with_property_state(|state| state.xwm_properties(win).strut())
        }
        fn set_window_strut_top(
            &self,
            win: WindowId,
            top: u32,
            start_x: u32,
            end_x: u32,
        ) -> Result<(), BackendError> {
            self.set_window_strut(win, &[0, 0, top, 0, 0, 0, 0, 0, start_x, end_x, 0, 0])
        }
        fn set_window_strut(&self, win: WindowId, partial: &[u32; 12]) -> Result<(), BackendError> {
            self.with_property_state(|state| state.xwm_properties(win).set_strut(Some(partial)))
        }
        fn clear_window_strut(&self, win: WindowId) -> Result<(), BackendError> {
            self.with_property_state(|state| state.xwm_properties(win).set_strut(None))
        }
        fn set_window_type_dock(&self, win: WindowId) -> Result<(), BackendError> {
            self.with_property_state(|state| state.xwm_properties(win).set_dock())
        }
        fn get_net_wm_icon(&self, win: WindowId) -> Option<Vec<crate::backend::api::IconData>> {
            self.with_property_state(|state| state.xwm_properties(win).icons())
        }
        fn get_opaque_region(&self, win: WindowId) -> Option<Vec<(i32, i32, u32, u32)>> {
            self.with_property_state(|state| state.xwm_properties(win).opaque_region())
        }
        fn get_bypass_compositor(&self, win: WindowId) -> Option<u32> {
            self.with_property_state(|state| state.xwm_properties(win).bypass_compositor())
        }
        fn get_sync_counter(&self, win: WindowId) -> Option<u32> {
            self.with_property_state(|state| state.xwm_properties(win).sync_counter())
        }
        fn get_user_time(&self, win: WindowId) -> Option<u32> {
            self.with_property_state(|state| state.xwm_properties(win).user_time())
        }
    };
}
pub(crate) use delegate_surface_properties;
