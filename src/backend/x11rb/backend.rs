use crate::backend::api::BackendEvent;
// src/backend/x11rb/backend.rs
use self::ids::X11IdRegistry;
use crate::backend::api::EventHandler;
use crate::backend::api::Geometry;
use crate::backend::api::InteractionAction;
use crate::backend::api::PropertyKind;
use crate::backend::api::ResizeEdge;
use crate::backend::common_define::EventMaskBits;
use crate::backend::common_define::StdCursorKind;
use crate::backend::common_define::WindowId;
use crate::backend::error::BackendError;
use calloop::signals::{Signal, Signals};
use std::any::Any;
use std::env;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering as AtomicOrdering},
};
use x11rb::connection::Connection;
use x11rb::connection::RequestConnection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::randr::NotifyMask;
use x11rb::protocol::xproto::Screen;
use x11rb::rust_connection::RustConnection;

use calloop::{
    Dispatcher, EventLoop, Interest, Mode, PostAction,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};

use crate::backend::api::{
    Backend, Capabilities, ColorAllocator, CompositorBenchmark, CursorProvider, DisplayControl,
    EwmhFacade, InputOps, KeyOps, OutputOps, PropertyOps, RenderScheduler, VrrCapabilities,
    WindowHandoffIdentity, WindowOps,
};
use crate::backend::x11::scheduling;
use crate::backend::x11::wm::compositor_delegation::X11CompositorDesiredState;
use crate::backend::x11::wm::event_bridge::{
    CompositorEventSources, compositor_event_ops, initial_remote_capture_op,
};
use crate::backend::x11::wm::iconify::IconifyCoordinator;
use crate::backend::x11::wm::interactive_resize::{
    interactive_move_origin, interactive_resize_geometry,
};
use crate::backend::x11::wm::managed_unmap::{ManagedUnmapTracker, SharedManagedUnmaps};
use crate::backend::x11::wm::pointer_event_drain::PointerEventDrain;
use crate::backend::x11::wm::{SUPPORTED_EWMH_FEATURES, SigchldBlockedForSpawns, primary_refresh};

use self::{
    color::X11ColorAllocator, cursor::X11CursorProvider, event_source::X11EventSource,
    ewmh_facade::X11EwmhFacade, input_ops::X11InputOps, key_ops::X11KeyOps,
    output_ops::X11OutputOps, property_ops::X11PropertyOps, window_ops::X11WindowOps,
};
use super::Atoms;

#[path = "native_loss.rs"]
mod native_loss;

pub(super) const SNAPSHOT_STATE_LIMIT: u32 = property_ops::MAX_ATOM_LIST_ITEMS;

pub(super) fn snapshot_fullscreen(
    reply: &x11rb::protocol::xproto::GetPropertyReply,
    fullscreen: u32,
) -> bool {
    let values: Vec<_> = reply.value32().into_iter().flatten().collect();
    property_ops::decode_net_wm_state_list(
        reply.type_,
        u32::from(x11rb::protocol::xproto::AtomEnum::ATOM),
        reply.format,
        reply.value_len,
        reply.bytes_after,
        &values,
    )
    .is_some_and(|states| states.contains(&fullscreen))
}

pub struct X11rbLoopData<'a> {
    pub backend: &'a mut X11rbBackend,
    pub handler: &'a mut dyn EventHandler,
    pub should_exit: bool,
    /// The timer consumed compositor work that was pending before its handler
    /// update. X events arriving later in the same dispatch clear this so their
    /// new damage still takes the immediate path.
    compositor_frame_consumed_this_dispatch: bool,
    update_requested: bool,
    update_ran_this_dispatch: bool,
    handler_readiness_registered: bool,
}

#[allow(dead_code)]
pub struct X11rbBackend {
    conn: Arc<RustConnection>,
    gesture_host: crate::application::X11GestureHost,
    screen: Screen,
    screen_num: usize,
    root: WindowId,
    root_x11: u32,
    ids: X11IdRegistry,
    atoms: Atoms,
    managed_unmaps: SharedManagedUnmaps,
    iconify: IconifyCoordinator,

    caps: Capabilities,

    window_ops: Box<dyn WindowOps>,
    input_ops: Box<dyn InputOps>,
    property_ops: Box<dyn PropertyOps>,
    output_ops: Box<dyn OutputOps>,
    key_ops: Box<X11KeyOps<RustConnection>>,
    ewmh_facade: Option<Box<dyn EwmhFacade>>,

    cursor_provider: Box<dyn CursorProvider>,
    color_allocator: Box<dyn ColorAllocator>,

    _init_event_source: Option<X11EventSource>,
    /// Live overlay identity consumed by the already-registered event source.
    event_overlay_x11: Arc<AtomicU32>,
    pointer_drain: Arc<PointerEventDrain>,

    interaction: Option<X11Interaction>,

    compositor: Option<super::compositor::Compositor<RustConnection>>,
    compositor_desired: X11CompositorDesiredState,
    compositor_loop_signal: Option<calloop::LoopSignal>,
    native_loss_binding: Option<(companion_protocol::x11_loss::X11SurfaceBinding, bool)>,

    systray: Option<super::systray::SystemTray<RustConnection>>,
    clipboard: Option<crate::backend::clipboard_x11::Clipboard>,

    benchmark_auto_exit: bool,

    /// Reused per-frame scratch buffer for the WindowId→x11 scene translation
    /// in `compositor_render_frame`, avoiding a Vec allocation every frame.
    scratch_x11_scene: Vec<(u32, i32, i32, u32, u32)>,

    /// Whether the X server has the XScreenSaver extension, learned on the
    /// first idle query and remembered: a server without it will not grow one.
    screensaver: Option<bool>,

    /// Pixmap currently installed as the compositor-off root wallpaper.
    native_root_pixmap: Option<u32>,
    pair_input_window: Option<u32>,
    pair_input_rect: Option<[i32; 4]>,
}

struct X11Interaction {
    win: WindowId,
    start_geom: Geometry,
    start_root_x: f64,
    start_root_y: f64,
    action: InteractionAction,
    /// Current geometry during drag, updated each handle_motion call.
    current_x: i32,
    current_y: i32,
    current_w: u32,
    current_h: u32,
}

/// Whether a `JWM_DEBUG_DRAG` value turns drag tracing on. Tracing is
/// opt-in, as on the xcb transport: an unset or unrecognised value leaves
/// it off so a debug-level logger is not flooded on every drag motion.
fn drag_trace_flag(value: Option<&str>) -> bool {
    value.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// The one drag-trace switch for this transport, shared by the backend's
/// interaction code and `X11WindowOps`: two private copies once disagreed
/// about the default. Cached because it is read on every MotionNotify
/// during a drag, so the env lookup (process-wide env lock + alloc) must
/// not run per event.
fn drag_trace_enabled() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| drag_trace_flag(env::var("JWM_DEBUG_DRAG").ok().as_deref()))
}

fn commit_owned_root_pixmap(
    conn: &RustConnection,
    root: u32,
    properties: [u32; 2],
    owned: &mut Option<u32>,
    pixmap: u32,
) -> Result<(), BackendError> {
    use x11rb::protocol::xproto::{AtomEnum, ChangeWindowAttributesAux, ConnectionExt, PropMode};
    use x11rb::wrapper::ConnectionExt as _;
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
    )?;
    conn.clear_area(false, root, 0, 0, 0, 0)?;
    for property in properties {
        conn.change_property32(
            PropMode::REPLACE,
            root,
            property,
            AtomEnum::PIXMAP,
            &[pixmap],
        )?;
    }
    let previous = owned.replace(pixmap);
    // Root properties may be stale or name a reused XID. They do not prove
    // resource ownership; KillClient could terminate us or an unrelated app.
    // Only a pixmap created and tracked by this backend is ours to release.
    if let Some(old) = previous.filter(|old| *old != pixmap) {
        let _ = conn.free_pixmap(old);
    }
    conn.flush()?;
    Ok(())
}

impl X11rbBackend {
    /// No cadence is armed for an idle compositor. The clock comes from
    /// cached RandR state, so this path issues no X requests.
    fn pending_frame_interval(&self, handler_needs_tick: bool) -> Option<std::time::Duration> {
        (handler_needs_tick || self.compositor_needs_render()).then(|| {
            self.compositor
                .as_ref()
                .map(|c| c.frame_clock())
                .unwrap_or_default()
                .period
        })
    }

    fn debug_drag_enabled() -> bool {
        drag_trace_enabled()
    }

    fn restore_installed_root_pixmap(&self) -> Result<(), BackendError> {
        let Some(pixmap) = self.native_root_pixmap else {
            return Ok(());
        };
        self.apply_root_background_pixmap(pixmap)
    }

    fn apply_root_background_pixmap(&self, pixmap: u32) -> Result<(), BackendError> {
        use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt};
        self.conn.change_window_attributes(
            self.root_x11,
            &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
        )?;
        self.conn.clear_area(false, self.root_x11, 0, 0, 0, 0)?;
        self.conn.flush()?;
        Ok(())
    }

    fn install_composed_root_wallpaper(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), BackendError> {
        use crate::backend::x11::root_wallpaper::{put_image_rows, rgba_to_bgra_le};
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{ConnectionExt, CreateGCAux, ImageFormat, ImageOrder};

        if width == 0 || height == 0 {
            return Err(BackendError::Message(
                "native root wallpaper has empty geometry".into(),
            ));
        }
        if width > u16::MAX as u32 || height > u16::MAX as u32 {
            return Err(BackendError::Message(format!(
                "native root wallpaper {width}x{height} exceeds the X11 pixmap axis"
            )));
        }
        let expected = width as usize * height as usize * 4;
        if rgba.len() != expected {
            return Err(BackendError::Message(format!(
                "native root wallpaper is {0} bytes, expected {expected} for {width}x{height}",
                rgba.len()
            )));
        }

        let depth = self.screen.root_depth;
        let bits_per_pixel = self
            .conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|format| format.depth == depth)
            .map(|format| format.bits_per_pixel)
            .unwrap_or(32);
        if bits_per_pixel != 32 {
            return Err(BackendError::Message(format!(
                "native root wallpaper needs 32-bit pixmap packing, root depth {depth} is {bits_per_pixel} bpp"
            )));
        }

        let mut packed = rgba_to_bgra_le(rgba);
        if self.conn.setup().image_byte_order != ImageOrder::LSB_FIRST {
            for pixel in packed.chunks_exact_mut(4) {
                pixel.reverse();
            }
        }

        let pixmap = self.conn.generate_id()?;
        self.conn
            .create_pixmap(depth, pixmap, self.root_x11, width as u16, height as u16)?;
        let gc = self.conn.generate_id()?;
        self.conn.create_gc(gc, pixmap, &CreateGCAux::new())?;
        let rows = put_image_rows(self.conn.maximum_request_bytes(), width);
        let row_bytes = width as usize * 4;
        let mut y = 0u32;
        while y < height {
            let count = (height - y).min(rows);
            let start = y as usize * row_bytes;
            let end = start + count as usize * row_bytes;
            let dest_y = i16::try_from(y).map_err(|_| {
                BackendError::Message("native root wallpaper row is outside i16".into())
            })?;
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                gc,
                width as u16,
                count as u16,
                0,
                dest_y,
                0,
                depth,
                &packed[start..end],
            )?;
            y += count;
        }
        self.conn.free_gc(gc)?;

        commit_owned_root_pixmap(
            &self.conn,
            self.root_x11,
            [self.atoms._XROOTPMAP_ID, self.atoms.ESETROOT_PMAP_ID],
            &mut self.native_root_pixmap,
            pixmap,
        )
    }

    fn apply_compositor_window_metadata(
        &self,
        compositor: &mut super::compositor::Compositor<RustConnection>,
        x11w: u32,
        win: WindowId,
    ) {
        self.apply_compositor_window_metadata_with_attributes(compositor, x11w, win, None, None);
    }

    fn apply_compositor_window_metadata_with_attributes(
        &self,
        compositor: &mut super::compositor::Compositor<RustConnection>,
        x11w: u32,
        win: WindowId,
        override_redirect: Option<bool>,
        metadata: Option<&crate::backend::x11::wm::batch::WindowMetadata>,
    ) {
        let class = metadata
            .and_then(|value| value.class.as_deref())
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| std::borrow::Cow::Owned(self.property_ops.get_class(win).1));
        if !class.is_empty() {
            compositor.set_window_class(x11w, &class);
        }
        if override_redirect
            .or_else(|| {
                self.window_ops
                    .get_window_attributes(win)
                    .ok()
                    .map(|attributes| attributes.override_redirect)
            })
            .unwrap_or(false)
        {
            compositor.set_window_override_redirect(x11w, true);
        }
        if let Some(value) = metadata
            .and_then(|value| value.bypass_compositor)
            .unwrap_or_else(|| self.property_ops.get_bypass_compositor(win))
        {
            compositor.set_window_bypass_compositor(x11w, value);
        }
        if let Some([l, r, t, b]) = metadata
            .and_then(|value| value.frame_extents)
            .unwrap_or_else(|| self.property_ops.get_gtk_frame_extents(win))
        {
            compositor.set_frame_extents(x11w, l, r, t, b);
        }
        if metadata
            .and_then(|value| value.fullscreen)
            .unwrap_or_else(|| self.property_ops.is_fullscreen(win))
        {
            compositor.set_window_fullscreen(x11w, true);
        }
    }

    fn replay_compositor_desired_state(
        &mut self,
        compositor: &mut super::compositor::Compositor<RustConnection>,
    ) {
        let ids = &self.ids;
        let plan = self
            .compositor_desired
            .replay_plan(|window| ids.x11(window).ok());
        plan.apply(compositor);
    }

    /// Raw window named by JWM's root `_JWM_REMOTE_CAPTURE_OWNER` marker, or
    /// `None` when the marker is missing, names `None`, or cannot be read.
    fn read_remote_capture_owner(conn: &RustConnection, root: u32, atom: u32) -> Option<u32> {
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
        let reply = conn
            .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        reply
            .value32()?
            .next()
            .filter(|owner| *owner != x11rb::NONE)
    }

    /// Tell a freshly created compositor about a remote-capture lease that is
    /// already held. It otherwise hears of one only when the marker changes,
    /// so a lease taken before startup or before a runtime re-enable let
    /// fullscreen unredirect freeze the remote view until jwm-remote
    /// republished it. Runs before the compositor's first frame.
    fn seed_remote_capture_state(
        conn: &RustConnection,
        root: u32,
        atom: u32,
        compositor: &mut super::compositor::Compositor<RustConnection>,
    ) {
        use x11rb::protocol::xproto::ConnectionExt as _;
        let owner = Self::read_remote_capture_owner(conn, root, atom);
        let op = initial_remote_capture_op(owner, |owner| {
            conn.get_window_attributes(owner)
                .is_ok_and(|cookie| cookie.reply().is_ok())
        });
        compositor.apply_event_op(root, op);
    }

    fn register_existing_windows_with_compositor(
        &self,
        compositor: &mut super::compositor::Compositor<RustConnection>,
    ) {
        // Use batched geometry requests for all windows (one X11 round trip).
        let overlay = compositor.overlay_window();
        let windows: Vec<_> = self
            .ids
            .all_x11_windows()
            .into_iter()
            .filter(|(x11w, _)| *x11w != self.root_x11 && *x11w != overlay)
            .collect();
        if windows.is_empty() {
            return;
        }

        match crate::backend::x11rb::batch::compositor_registration_snapshots(
            &*self.conn,
            windows.iter().map(|&(native, _)| native),
            crate::backend::x11::wm::batch::MetadataAtoms {
                bypass_compositor: self.atoms._NET_WM_BYPASS_COMPOSITOR,
                frame_extents: self.atoms._GTK_FRAME_EXTENTS,
                state: self.atoms._NET_WM_STATE,
                fullscreen: self.atoms._NET_WM_STATE_FULLSCREEN,
            },
        ) {
            Ok(snapshots) => {
                for (x11w, win) in windows {
                    if let Some(snapshot) = snapshots.get(&x11w) {
                        let (x, y, w, h) = snapshot.geometry;
                        compositor.add_window(x11w, x as i32, y as i32, w as u32, h as u32);
                        self.apply_compositor_window_metadata_with_attributes(
                            compositor,
                            x11w,
                            win,
                            snapshot.override_redirect,
                            Some(&snapshot.metadata),
                        );
                    }
                }
                log::info!(
                    "Compositor enabled at runtime (batched {} windows)",
                    snapshots.len()
                );
                return;
            }
            Err(error) => {
                log::warn!(
                    "Batched window snapshot failed: {error:?}, falling back to individual queries"
                );
            }
        }

        let mut registered = 0usize;
        for (x11w, window) in self.ids.all_x11_windows() {
            if x11w == self.root_x11 || x11w == overlay {
                continue;
            }
            if let Ok(geometry) = self.window_ops.get_geometry(window) {
                compositor.add_window(x11w, geometry.x, geometry.y, geometry.w, geometry.h);
                self.apply_compositor_window_metadata(compositor, x11w, window);
                registered += 1;
            }
        }
        log::info!("Compositor enabled at runtime ({registered} individually queried windows)");
    }

    fn systray_handle_event(&mut self, ev: &BackendEvent) -> bool {
        let systray = match self.systray.as_mut() {
            Some(s) => s,
            None => return false,
        };
        match ev {
            BackendEvent::ClientMessage {
                window: _,
                type_,
                data,
                ..
            } => {
                if *type_ == u32::from(self.atoms._NET_SYSTEM_TRAY_OPCODE) {
                    return systray.handle_client_message(self.root_x11, data);
                }
                false
            }
            BackendEvent::WindowDestroyed(win) => {
                let x11w = self.ids.x11(*win).unwrap_or(0);
                if systray.is_tray_icon(x11w) {
                    systray.handle_destroy(x11w);
                    return true;
                }
                false
            }
            BackendEvent::WindowUnmapped { window, .. } => {
                let x11w = self.ids.x11(*window).unwrap_or(0);
                if systray.is_tray_icon(x11w) {
                    systray.handle_unmap(x11w);
                    return true;
                }
                false
            }
            BackendEvent::WindowMapped(win) => {
                let x11w = self.ids.x11(*win).unwrap_or(0);
                if systray.is_tray_icon(x11w) {
                    systray.handle_map(x11w);
                    return true;
                }
                false
            }
            BackendEvent::PropertyChanged { window, kind } => {
                if matches!(kind, PropertyKind::Other) {
                    let x11w = self.ids.x11(*window).unwrap_or(0);
                    if systray.is_tray_icon(x11w) {
                        systray.handle_xembed_info_change(x11w);
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// Retire the transport mapping only after every consumer has observed a
    /// `DestroyNotify`.  The compositor needs the raw X11 id while translating
    /// `WindowDestroyed`, and the systray/JWM paths need the same stable
    /// `WindowId` during their callbacks.
    fn cleanup_destroyed_window(&mut self, win: Option<WindowId>) {
        let Some(win) = win else {
            return;
        };
        if let Ok(x11) = self.ids.x11(win) {
            self.ids.remove_x11(x11);
        }
    }

    fn enrich_event_with_output(&self, mut ev: BackendEvent) -> BackendEvent {
        crate::backend::x11::wm::enrich_background_event(
            &mut ev,
            |x, y| self.output_ops.output_at(x, y),
            || self.output_ops.invalidate_output_cache(),
        );
        ev
    }
    pub fn new() -> Result<Self, BackendError> {
        let gesture_host = crate::application::X11GestureHost::from_env();
        // Before any worker thread exists: the compositor, clipboard and tray
        // threads started below must inherit a blocked SIGCHLD, or one of them
        // can swallow the signal `run`'s signalfd is waiting for.
        let _sigchld_blocked = SigchldBlockedForSpawns::new();
        let (raw_conn, screen_num) = xbar_core::x11_connection::connect(None)?;
        let conn = Arc::new(raw_conn);
        use x11rb::connection::Connection;
        let screen = conn.setup().roots[screen_num].clone();
        let ids = X11IdRegistry::new(1);
        let root_x11 = screen.root;
        let root = ids.intern(root_x11);

        if conn
            .extension_information(x11rb::protocol::randr::X11_EXTENSION_NAME)?
            .is_some()
        {
            let mask = NotifyMask::SCREEN_CHANGE
                | NotifyMask::OUTPUT_CHANGE
                | NotifyMask::CRTC_CHANGE
                | NotifyMask::RESOURCE_CHANGE;
            conn.randr_select_input(screen.root, mask)?;
        }

        let numlock_mask = Arc::new(Mutex::new(0u16));
        let atoms = Atoms::new(conn.as_ref())?.reply()?;
        let managed_unmaps = Arc::new(Mutex::new(ManagedUnmapTracker::default()));

        let window_ops: Box<dyn WindowOps> = Box::new(X11WindowOps::new(
            conn.clone(),
            atoms.clone(),
            numlock_mask.clone(),
            screen.root,
            ids.clone(),
            managed_unmaps.clone(),
        ));

        let pointer_drain = Arc::new(PointerEventDrain::default());
        let x11_input_ops = X11InputOps::new(
            conn.clone(),
            screen.root,
            ids.clone(),
            pointer_drain.clone(),
        );
        let input_ops: Box<dyn InputOps> = Box::new(x11_input_ops.clone());
        let property_ops: Box<dyn PropertyOps> = Box::new(X11PropertyOps::new(
            conn.clone(),
            atoms.clone(),
            ids.clone(),
        ));
        let output_ops: Box<dyn OutputOps> = Box::new(X11OutputOps::new(
            conn.clone(),
            screen.root,
            screen.width_in_pixels as i32,
            screen.height_in_pixels as i32,
        ));
        let key_ops = Box::new(X11KeyOps::new(
            conn.clone(),
            numlock_mask.clone(),
            ids.clone(),
        ));
        let ewmh_facade: Option<Box<dyn EwmhFacade>> = Some(Box::new(X11EwmhFacade::new(
            conn.clone(),
            root,
            atoms.clone(),
            ids.clone(),
        )));
        let cursor_provider: Box<dyn CursorProvider> =
            Box::new(X11CursorProvider::new(conn.clone(), root_x11, ids.clone())?);
        let color_allocator: Box<dyn ColorAllocator> = Box::new(X11ColorAllocator::new(
            conn.clone(),
            screen.default_colormap,
        ));

        let caps = Capabilities {
            can_warp_pointer: true,
            supports_client_list: true,
            ..Default::default()
        };

        // Try to initialize compositor (GPU compositing)
        // The shared compositor uses MANUAL redirect and imports named X pixmaps
        // through the configured GLX/OpenGL or EGL/GLES platform. GLX still requires
        // direct rendering; `compositor_api = "auto"` can probe EGL before GLX.
        // Enabled via config.toml [behavior] compositor = true, or env JWM_COMPOSITOR=1.
        let compositor_enabled = crate::config::effective_x11_compositor_enabled(
            crate::config::CONFIG.load().compositor_enabled(),
        );

        // P4: Query primary monitor refresh rate before compositor init
        let refresh = primary_refresh(&OutputOps::enumerate_outputs(output_ops.as_ref()));
        log::info!(
            "x11rb backend: primary monitor refresh rate: {:.3}Hz ({}Hz compositor policy)",
            refresh.millihz as f64 / 1000.0,
            refresh.hz
        );

        let compositor = if compositor_enabled {
            match super::compositor::Compositor::new(
                conn.clone(),
                root_x11,
                screen.width_in_pixels as u32,
                screen.height_in_pixels as u32,
                refresh.hz,
            ) {
                Ok(mut c) => {
                    log::info!("GPU compositor initialized successfully");
                    Self::seed_remote_capture_state(
                        &conn,
                        root_x11,
                        atoms._JWM_REMOTE_CAPTURE_OWNER,
                        &mut c,
                    );
                    Some(c)
                }
                Err(e) => {
                    let error = BackendError::Message(e).with_context(
                        crate::backend::error::BackendErrorContext::new(
                            "x11rb",
                            crate::backend::error::ErrorBoundary::Renderer,
                            "initialize GPU compositor",
                        ),
                    );
                    log::warn!("falling back to non-composited mode: {error}");
                    None
                }
            }
        } else {
            log::info!("Compositor disabled (set JWM_COMPOSITOR=1 to enable)");
            // Keep whatever is already on the root (a previous wallpaper
            // tool, or the last session) until the native wallpaper path
            // installs `behavior.wallpaper`. Painting black here used to
            // flash a blank desktop for the whole decode.
            let _ = conn.flush();
            None
        };

        let event_overlay_x11 = Arc::new(AtomicU32::new(
            compositor.as_ref().map_or(0, |c| c.overlay_window()),
        ));
        let event_source = X11EventSource::new(
            conn.clone(),
            atoms.clone(),
            screen.root,
            Arc::clone(&event_overlay_x11),
            ids.clone(),
            managed_unmaps.clone(),
            pointer_drain.clone(),
        );

        let mut backend = Self {
            conn,
            gesture_host,
            screen,
            screen_num,
            root,
            root_x11,
            ids,
            atoms,
            managed_unmaps,
            iconify: IconifyCoordinator::default(),
            caps,
            window_ops,
            input_ops,
            property_ops,
            output_ops,
            key_ops,
            ewmh_facade,
            cursor_provider,
            color_allocator,
            _init_event_source: Some(event_source),
            event_overlay_x11,
            pointer_drain,
            interaction: None,
            compositor,
            compositor_desired: X11CompositorDesiredState::default(),
            compositor_loop_signal: None,
            systray: None,
            clipboard: None,
            benchmark_auto_exit: false,
            scratch_x11_scene: Vec::new(),
            screensaver: None,
            native_root_pixmap: None,
            pair_input_window: None,
            pair_input_rect: None,
            native_loss_binding: None,
        };

        // Watch CLIPBOARD on its own connection and thread. Failing here
        // costs the clipboard history, not the session.
        match crate::backend::clipboard_x11::Clipboard::start(None) {
            Ok(clipboard) => backend.clipboard = Some(clipboard),
            Err(error) => log::warn!("clipboard: history unavailable: {error}"),
        }

        // Initialize system tray — not yet. The host window lives at (-1,-1)
        // and never parents icons into the status bar, so claiming
        // `_NET_SYSTEM_TRAY` only hides other trays. Skip the selection until
        // icons are laid into the bar.
        log::info!(
            "[systray] Not claiming _NET_SYSTEM_TRAY until tray icons are drawn in the status bar"
        );

        backend.compositor_auto_configure_hdr();
        Ok(backend)
    }

    fn compositor_handle_event(&mut self, event: &BackendEvent) {
        self.observe_iconify_event(event);
        if let BackendEvent::WindowUnmapped {
            window,
            from_configure: false,
        }
        | BackendEvent::WindowDestroyed(window) = event
        {
            self.compositor_desired.retire_window(*window);
        }
        let remote_conn = Arc::clone(&self.conn);
        let remote_root = self.root_x11;
        let remote_atom = self.atoms._JWM_REMOTE_CAPTURE_OWNER;
        let remote_capture_owner =
            || Self::read_remote_capture_owner(&remote_conn, remote_root, remote_atom);
        let native_destroy = if let BackendEvent::WindowDestroyed(window) = event {
            self.ids.take_native_loss_destroy(*window)
        } else {
            None
        };
        let Some(compositor) = self.compositor.as_mut() else {
            return;
        };
        if matches!(event, BackendEvent::ScreenLayoutChanged) {
            compositor.invalidate_native_loss_route();
        }
        let overlay = compositor.overlay_window();
        let ids = &self.ids;
        let window_ops = &self.window_ops;
        let property_ops = &self.property_ops;
        let sources = CompositorEventSources {
            resolve: &|win| ids.x11(win).ok(),
            geometry: &|win| {
                window_ops
                    .get_geometry(win)
                    .ok()
                    .map(|geometry| (geometry.x, geometry.y, geometry.w, geometry.h))
            },
            class: &|win| property_ops.get_class(win).1,
            override_redirect: &|win| {
                window_ops
                    .get_window_attributes(win)
                    .is_ok_and(|attributes| attributes.override_redirect)
            },
            bypass_compositor: &|win| property_ops.get_bypass_compositor(win).unwrap_or(0),
            fullscreen: &|win| property_ops.is_fullscreen(win),
            remote_capture_owner: &remote_capture_owner,
        };
        for op in compositor_event_ops(event, self.root_x11, overlay, &sources) {
            if let crate::backend::x11::wm::event_bridge::CompositorEventOp::DestroyWindow {
                window,
            } = &op
                && let Some((xid, generation)) = native_destroy
                && *window == xid
                && compositor.destroy_guarded_window(xid, generation)
            {
                continue;
            }
            compositor.apply_event_op(self.root_x11, op);
        }
    }

    /// Entry point for an authenticated coordinator request. The list
    /// comes from this WM's managed-client registry, never from an IPC caller.
    pub(crate) fn arm_native_loss(
        &mut self,
        claim: crate::backend::x11::native_loss::WindowClaim,
        managed: &[WindowId],
    ) -> Result<crate::backend::x11::native_loss::Binding, BackendError> {
        use crate::backend::x11::native_loss::{Binding, next_serial};
        use x11rb::protocol::xproto::ConnectionExt as _;

        let unavailable = || BackendError::Message("native loss guard unavailable".into());
        if self.ids.has_native_loss_watch()
            || managed.len() > 128
            || claim.owner_pid == 0
            || native_loss::process_start_ticks(claim.owner_pid)? != claim.owner_start_ticks
        {
            return Err(unavailable());
        }
        if !self
            .compositor
            .as_ref()
            .is_some_and(|compositor| compositor.has_native_loss_completion_route())
        {
            return Err(BackendError::Message(
                "native loss guard requires an active GLX OML swap-completion route".into(),
            ));
        }
        let conn = Arc::clone(&self.conn);
        let server_generation = native_loss::server_generation(&conn)?;
        native_loss::supported(&conn)?;
        let window = self
            .ids
            .existing_window(claim.window_xid)
            .ok_or_else(unavailable)?;
        let managed = managed
            .iter()
            .map(|id| Ok((*id, self.ids.x11(*id)?)))
            .collect::<Result<Vec<_>, BackendError>>()?;
        if !native_loss::unique_managed_window(&conn, &managed, window, claim.owner_pid)? {
            return Err(unavailable());
        }
        let observer_generation =
            crate::backend::compositor_common::companion_desktop::observer_generation()
                .ok_or_else(unavailable)?
                .to_owned();
        let binding_id = native_loss::opaque_id()?;
        conn.grab_server()?.check()?;
        let enrollment = (|| -> Result<Binding, BackendError> {
            self.ids
                .fence_native_loss(&conn, claim.window_xid, window)?;
            if !native_loss::verify_root_window(
                &conn,
                self.root_x11,
                claim.window_xid,
                claim.owner_pid,
            )? || native_loss::process_start_ticks(claim.owner_pid)? != claim.owner_start_ticks
            {
                return Err(unavailable());
            }
            let binding = Binding {
                binding_id: binding_id.clone(),
                observer_generation,
                server_generation,
                root_xid: self.root_x11,
                claim,
                window_generation: window.raw(),
                route_generation: next_serial().ok_or_else(unavailable)?,
                enrollment_serial: next_serial().ok_or_else(unavailable)?,
            };
            if !self
                .compositor
                .as_mut()
                .is_some_and(|compositor| compositor.arm_native_loss(binding.clone()))
            {
                return Err(unavailable());
            }
            self.ids.arm_native_loss_watch(native_loss::Watch {
                binding_id: binding_id.clone(),
                xid: claim.window_xid,
                window,
                destruction_observed: false,
            });
            Ok(binding)
        })();
        let released = conn
            .ungrab_server()
            .map_err(BackendError::from)
            .and_then(|cookie| cookie.check().map_err(BackendError::from));
        if let Err(error) = released {
            self.disarm_native_loss(&binding_id);
            return Err(error);
        }
        enrollment
    }

    pub(crate) fn native_loss_receipt(&self) -> Option<&crate::backend::x11::native_loss::Receipt> {
        self.compositor.as_ref()?.native_loss_receipt()
    }

    fn locate_retained_native_owner(
        &self,
        binding_id: &str,
        managed: &[WindowId],
    ) -> Option<WindowId> {
        use x11rb::protocol::xproto::ConnectionExt as _;

        let (binding, false) = self.native_loss_binding.as_ref()? else {
            return None;
        };
        let xid = binding.window_xid;
        let window =
            self.ids
                .locatable_native_loss_window(binding_id, xid, binding.window_generation)?;
        if !binding.valid()
            || binding.binding_id != binding_id
            || binding.root_xid != self.root_x11
            || crate::backend::compositor_common::companion_desktop::observer_generation()
                != Some(binding.observer_generation.as_str())
            || !self.compositor.as_ref().is_some_and(|compositor| {
                compositor.has_locatable_native_loss_guard(binding_id, xid, window.raw())
            })
            || !managed.contains(&window)
            || managed.len() > 128
        {
            return None;
        }
        let conn = self.conn.as_ref();
        if native_loss::server_generation(conn).ok()? != binding.server_generation {
            return None;
        }
        let managed = managed
            .iter()
            .map(|id| self.ids.x11(*id).ok().map(|xid| (*id, xid)))
            .collect::<Option<Vec<_>>>()?;

        // The original resource may have been destroyed/reused while its X
        // events were queued. Fence that lifecycle on the same connection
        // as the lookups, with no compositor or placement call in the grab.
        conn.grab_server().ok()?.check().ok()?;
        let verified = (|| {
            self.ids.fence_native_loss(conn, xid, window)?;
            Ok::<_, BackendError>(
                self.ids
                    .locatable_native_loss_window(binding_id, xid, binding.window_generation)
                    == Some(window)
                    && native_loss::verify_root_window(
                        conn,
                        binding.root_xid,
                        xid,
                        binding.owner_pid,
                    )?
                    && native_loss::process_start_ticks(binding.owner_pid)?
                        == binding.owner_start_ticks
                    && native_loss::unique_managed_window(
                        conn,
                        &managed,
                        window,
                        binding.owner_pid,
                    )?,
            )
        })();
        conn.ungrab_server().ok()?.check().ok()?;
        verified.ok()?.then_some(window)
    }

    pub(crate) fn disarm_native_loss(&mut self, binding_id: &str) {
        self.ids.disarm_native_loss_watch(binding_id);
        if let Some(compositor) = &mut self.compositor {
            compositor.disarm_native_loss(binding_id);
        }
        if self
            .native_loss_binding
            .as_ref()
            .is_some_and(|(binding, _)| binding.binding_id == binding_id)
        {
            self.native_loss_binding = None;
        }
    }

    fn publish_native_loss_receipt(&mut self) {
        let Some((binding, false)) = self.native_loss_binding.as_ref() else {
            return;
        };
        let Some(receipt) = self
            .native_loss_receipt()
            .filter(|receipt| receipt.binding.binding_id == binding.binding_id)
        else {
            return;
        };
        let receipt = companion_protocol::x11_loss::X11LossReceipt {
            binding: binding.clone(),
            destroy_serial: receipt.destroy_serial,
            purge_serial: receipt.purge_serial,
            frame_serial: receipt.frame_serial,
            submitted_sbc: receipt.submitted_sbc,
            completed_sbc: receipt.completed_sbc,
        };
        if let Some((_, reported)) = &mut self.native_loss_binding {
            *reported = true;
        }
        crate::backend::compositor_common::companion_desktop::publish_native_loss_receipt(receipt);
    }

    pub fn atoms(&self) -> &Atoms {
        &self.atoms
    }

    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    fn compositor_auto_configure_hdr(&mut self) {
        let cfg = crate::config::CONFIG.load();
        let behavior = cfg.behavior();
        if !behavior.hdr_enabled {
            return;
        }

        if let Some(output_id) = self.query_primary_randr_output() {
            if let Some(caps) = super::edid::query_edid_hdr(&self.conn, output_id) {
                log::info!(
                    "HDR EDID: max={:.0} nits, min={:.2} nits, PQ={}, HLG={}, BT.2020={}",
                    caps.max_luminance_nits,
                    caps.min_luminance_nits,
                    caps.supports_pq,
                    caps.supports_hlg,
                    caps.supports_bt2020
                );

                let plan = crate::backend::edid::hdr_compositor_plan(&caps);
                if let Some(c) = self.compositor.as_mut() {
                    c.apply_hdr_plan(&plan);
                }

                self.set_output_hdr_properties(output_id, true);
            } else {
                log::info!("HDR enabled but display EDID has no HDR metadata; using SDR EOTF");
            }
        }
    }

    fn set_output_hdr_properties(&self, output: u32, enable: bool) {
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::protocol::xproto::PropMode;

        if enable {
            if let Ok(atom_cookie) = self.conn.intern_atom(false, b"max_bpc") {
                if let Ok(atom_reply) = atom_cookie.reply() {
                    let max_bpc_atom = atom_reply.atom;
                    let value: u32 = 10;
                    let _ = self.conn.randr_change_output_property(
                        output,
                        max_bpc_atom,
                        x11rb::protocol::xproto::AtomEnum::INTEGER.into(),
                        32,
                        PropMode::REPLACE,
                        1,
                        &value.to_le_bytes(),
                    );
                    log::info!("HDR: set max_bpc=10 on output 0x{:x}", output);
                }
            }

            if let Ok(cs_atom_cookie) = self.conn.intern_atom(false, b"Colorspace") {
                if let Ok(cs_atom_reply) = cs_atom_cookie.reply() {
                    let cs_atom = cs_atom_reply.atom;
                    if let Ok(val_cookie) = self.conn.intern_atom(false, b"BT2020_RGB") {
                        if let Ok(val_reply) = val_cookie.reply() {
                            let val_atom = val_reply.atom;
                            let _ = self.conn.randr_change_output_property(
                                output,
                                cs_atom,
                                x11rb::protocol::xproto::AtomEnum::ATOM.into(),
                                32,
                                PropMode::REPLACE,
                                1,
                                &val_atom.to_le_bytes(),
                            );
                            log::info!("HDR: set Colorspace=BT2020_RGB on output 0x{:x}", output);
                        }
                    }
                }
            }
        } else {
            if let Ok(atom_cookie) = self.conn.intern_atom(false, b"max_bpc") {
                if let Ok(atom_reply) = atom_cookie.reply() {
                    let max_bpc_atom = atom_reply.atom;
                    let value: u32 = 8;
                    let _ = self.conn.randr_change_output_property(
                        output,
                        max_bpc_atom,
                        x11rb::protocol::xproto::AtomEnum::INTEGER.into(),
                        32,
                        PropMode::REPLACE,
                        1,
                        &value.to_le_bytes(),
                    );
                    log::info!("HDR: restored max_bpc=8 on output 0x{:x}", output);
                }
            }
        }

        let _ = self.conn.flush();
    }

    fn query_output_vrr_capable(&self, output: u32) -> bool {
        use x11rb::protocol::xproto::AtomEnum;
        use x11rb::protocol::xproto::ConnectionExt as _;

        let atom = match self.conn.intern_atom(false, b"vrr_capable") {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply.atom,
                Err(_) => return false,
            },
            Err(_) => return false,
        };
        let reply = match self.conn.randr_get_output_property(
            output,
            atom,
            AtomEnum::ANY,
            0,
            1,
            false,
            false,
        ) {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply,
                Err(_) => return false,
            },
            Err(_) => return false,
        };
        match reply.format {
            8 => reply.data.first().copied().unwrap_or(0) != 0,
            32 => {
                reply
                    .data
                    .get(..4)
                    .and_then(|bytes| bytes.try_into().ok())
                    .map(u32::from_ne_bytes)
                    .unwrap_or(0)
                    != 0
            }
            _ => false,
        }
    }

    fn query_primary_randr_output(&self) -> Option<u32> {
        let resources = self
            .conn
            .randr_get_screen_resources_current(self.root_x11)
            .ok()?
            .reply()
            .ok()?;
        for &output in resources.outputs.iter() {
            let oi = self
                .conn
                .randr_get_output_info(output, 0)
                .ok()?
                .reply()
                .ok()?;
            if oi.crtc != 0 && oi.connection == x11rb::protocol::randr::Connection::CONNECTED {
                return Some(output);
            }
        }
        None
    }
}

crate::backend::x11::wm::compositor_delegation::delegate_compositor_capabilities!(
    X11rbBackend,
    intern_raw = intern
);

impl DisplayControl for X11rbBackend {
    fn supports_output_layout(&self) -> bool {
        true
    }

    fn apply_output_layout(
        &mut self,
        layout: &[crate::backend::api::OutputPlacement],
    ) -> Result<crate::backend::api::OutputLayoutRefresh, BackendError> {
        crate::backend::x11::wm::output_layout::apply(self.output_ops(), layout)?;
        Ok(crate::backend::api::OutputLayoutRefresh::ReadNow)
    }

    fn query_vrr_capabilities(
        &self,
        output: crate::backend::common_define::OutputId,
    ) -> Option<VrrCapabilities> {
        let config = crate::config::CONFIG.load();
        if !config.behavior().vrr_enabled {
            return None;
        }
        let outputs = OutputOps::enumerate_outputs(self.output_ops.as_ref());
        outputs
            .iter()
            .any(|candidate| candidate.id == output)
            .then(|| VrrCapabilities {
                supported: self.query_output_vrr_capable(output.0 as u32),
                current_enabled: false,
                min_refresh_hz: config.behavior().vrr_min_fps,
                max_refresh_hz: config.behavior().vrr_max_fps,
                control: None,
            })
    }
    fn set_vrr_enabled(
        &mut self,
        _output: crate::backend::common_define::OutputId,
        _enabled: bool,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported(
            "X11 set_vrr_enabled not implemented",
        ))
    }
    fn set_hdr_metadata(
        &mut self,
        output: crate::backend::common_define::OutputId,
        enabled: bool,
    ) -> Result<(), BackendError> {
        self.set_output_hdr_properties(output.0 as u32, enabled);
        Ok(())
    }
}

impl RenderScheduler for X11rbBackend {
    fn request_render(&mut self) {
        let _ = self.conn.flush();
    }
    fn has_compositor(&self) -> bool {
        self.compositor.is_some()
    }
    fn compositor_needs_render(&self) -> bool {
        self.compositor.as_ref().is_some_and(|c| c.needs_render())
    }
    fn compositor_frame_deadline(&self) -> Option<std::time::Duration> {
        self.compositor.as_ref().and_then(|c| c.frame_deadline())
    }
    fn compositor_overlay_window(&self) -> Option<WindowId> {
        self.compositor
            .as_ref()
            .map(|c| self.ids.intern(c.overlay_window()))
    }

    fn install_root_wallpaper(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), BackendError> {
        self.install_composed_root_wallpaper(width, height, rgba)
    }

    fn restore_native_root_background(&mut self) {
        if let Err(error) = self.restore_installed_root_pixmap() {
            log::warn!("native root wallpaper restore failed: {error}");
        }
    }

    fn native_root_wallpaper_supported(&self) -> bool {
        true
    }
}

impl Backend for X11rbBackend {
    fn set_pair_input_region(&mut self, rect: Option<[f32; 4]>) {
        use x11rb::protocol::xproto::{
            ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, StackMode, WindowClass,
        };
        let rect = rect
            .filter(|r| r.iter().all(|v| v.is_finite()) && r[2] > 0. && r[3] > 0.)
            .map(|[x, y, w, h]| {
                [
                    x.floor() as i32,
                    y.floor() as i32,
                    w.ceil() as i32,
                    h.ceil() as i32,
                ]
            })
            .filter(|r| {
                i16::try_from(r[0]).is_ok()
                    && i16::try_from(r[1]).is_ok()
                    && r[2] <= i32::from(u16::MAX)
                    && r[3] <= i32::from(u16::MAX)
            });
        if self.pair_input_rect == rect {
            return;
        }
        let result = (|| -> Result<(), BackendError> {
            let Some([x, y, w, h]) = rect else {
                if let Some(window) = self.pair_input_window {
                    self.conn.unmap_window(window)?.check()?;
                }
                self.conn.flush()?;
                return Ok(());
            };
            let window = if let Some(window) = self.pair_input_window {
                window
            } else {
                let window = self.conn.generate_id()?;
                self.conn
                    .create_window(
                        0,
                        window,
                        self.root_x11,
                        x as i16,
                        y as i16,
                        w as u16,
                        h as u16,
                        0,
                        WindowClass::INPUT_ONLY,
                        0,
                        &CreateWindowAux::new().override_redirect(1).event_mask(
                            EventMask::BUTTON_PRESS
                                | EventMask::BUTTON_RELEASE
                                | EventMask::POINTER_MOTION,
                        ),
                    )?
                    .check()?;
                self.pair_input_window = Some(window);
                window
            };
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(w as u32)
                        .height(h as u32)
                        .stack_mode(StackMode::ABOVE),
                )?
                .check()?;
            self.conn.map_window(window)?.check()?;
            self.conn.flush()?;
            Ok(())
        })();
        match result {
            Ok(()) => self.pair_input_rect = rect,
            Err(error) => log::warn!("Cannot update the split handle input region: {error}"),
        }
    }

    fn set_clipboard_text(&mut self, text: &str) -> bool {
        self.clipboard
            .as_ref()
            .is_some_and(|clipboard| clipboard.set_text(text))
    }

    fn offer_clipboard_with_receipt(
        &mut self,
        offer: crate::backend::clipboard_offer::CapturedClipboard,
    ) -> Option<crate::backend::clipboard_offer::ClipboardReceipt> {
        self.clipboard
            .as_ref()
            .and_then(|clipboard| clipboard.offer_with_receipt(offer))
    }

    fn clipboard_image_sender(
        &self,
    ) -> Option<crate::backend::clipboard_offer::ClipboardImageSender> {
        self.clipboard
            .as_ref()
            .map(crate::backend::clipboard_x11::Clipboard::image_sender)
    }

    fn drain_clipboard(&mut self) -> Vec<crate::backend::clipboard_offer::CapturedClipboard> {
        self.clipboard
            .as_ref()
            .map(crate::backend::clipboard_x11::Clipboard::drain_captured)
            .unwrap_or_default()
    }

    fn idle_millis(&mut self) -> Option<u64> {
        use x11rb::protocol::screensaver::ConnectionExt as _;

        // The extension is what makes this answerable at all: the window
        // manager only receives the events it grabbed, so a session spent
        // typing into one client would otherwise look idle.
        let present = *self.screensaver.get_or_insert_with(|| {
            self.conn
                .extension_information(x11rb::protocol::screensaver::X11_EXTENSION_NAME)
                .ok()
                .flatten()
                .is_some()
        });
        if !present {
            return None;
        }
        let info = self
            .conn
            .screensaver_query_info(self.root_x11)
            .ok()?
            .reply()
            .ok()?;
        Some(u64::from(info.ms_since_user_input))
    }

    fn suppress_server_screensaver(&mut self) -> bool {
        use x11rb::protocol::xproto::{Blanking, ConnectionExt as _, Exposures};

        // A zero timeout disables the server's blanker; the rest is left at
        // whatever the server prefers.
        let result = self
            .conn
            .set_screen_saver(0, 0, Blanking::DEFAULT, Exposures::DEFAULT)
            .map_err(|error| error.to_string())
            .and_then(|cookie| cookie.check().map_err(|error| error.to_string()));
        match result {
            Ok(()) => true,
            Err(error) => {
                log::warn!("idle: could not disable the X screen saver: {error}");
                false
            }
        }
    }

    fn capabilities(&self) -> Capabilities {
        self.caps
    }

    fn root_window(&self) -> Option<WindowId> {
        Some(self.root)
    }

    fn window_handoff_identity(&self, window: WindowId) -> Option<WindowHandoffIdentity> {
        self.ids.x11(window).ok().map(WindowHandoffIdentity::X11)
    }

    fn resolve_window_handoff_identity(&self, identity: WindowHandoffIdentity) -> Option<WindowId> {
        match identity {
            WindowHandoffIdentity::X11(x11) => self.ids.existing_window(x11),
        }
    }

    fn check_existing_wm(&self) -> Result<(), BackendError> {
        let mask_bits = EventMaskBits::SUBSTRUCTURE_REDIRECT.bits();
        self.window_ops
            .change_event_mask(self.root, mask_bits)
            .map_err(|e| {
                BackendError::Message(format!(
                    "Another window manager is already running: {:?}",
                    e
                ))
            })
    }

    fn set_compositor_enabled(&mut self, enabled: bool) -> Result<bool, BackendError> {
        let currently_enabled = self.compositor.is_some();
        if enabled == currently_enabled {
            return Ok(false);
        }
        if enabled {
            let refresh = primary_refresh(&OutputOps::enumerate_outputs(self.output_ops.as_ref()));
            match super::compositor::Compositor::new(
                self.conn.clone(),
                self.root_x11,
                self.screen.width_in_pixels as u32,
                self.screen.height_in_pixels as u32,
                refresh.hz,
            ) {
                Ok(mut compositor) => {
                    compositor.start_frame_feedback();
                    if let Some(signal) = self.compositor_loop_signal.clone() {
                        compositor.set_event_loop_signal(signal);
                    }
                    self.replay_compositor_desired_state(&mut compositor);
                    Self::seed_remote_capture_state(
                        &self.conn,
                        self.root_x11,
                        self.atoms._JWM_REMOTE_CAPTURE_OWNER,
                        &mut compositor,
                    );
                    self.register_existing_windows_with_compositor(&mut compositor);

                    self.event_overlay_x11
                        .store(compositor.overlay_window(), AtomicOrdering::Release);
                    self.compositor = Some(compositor);
                    self.service_pending_iconify_admissions();
                    self.compositor_auto_configure_hdr();
                    Ok(true)
                }
                Err(e) => {
                    log::warn!("Failed to enable compositor at runtime: {e}");
                    Err(BackendError::Message(format!(
                        "compositor init failed: {e}"
                    )))
                }
            }
        } else {
            self.prepare_iconify_compositor_disable()?;
            log::info!("Compositor disabled at runtime");
            self.compositor.take(); // Drop triggers cleanup
            self.event_overlay_x11.store(0, AtomicOrdering::Release);
            self.restore_installed_root_pixmap()?;
            Ok(true)
        }
    }

    fn has_partial_damage(&self) -> bool {
        self.compositor
            .as_ref()
            .is_some_and(|c| c.has_partial_damage())
    }

    fn set_partial_damage(&mut self, enabled: bool) -> Result<bool, BackendError> {
        Ok(self
            .compositor
            .as_mut()
            .is_some_and(|c| c.set_partial_damage(enabled)))
    }

    fn compositor_set_terminal_slide_clip(
        &mut self,
        clip: Option<(WindowId, crate::core::types::Rect)>,
    ) {
        let clip = clip.and_then(|(window, rect)| self.ids.x11(window).ok().map(|id| (id, rect)));
        if let Some(compositor) = &mut self.compositor {
            compositor.set_terminal_slide_clip(clip);
        }
    }

    fn compositor_render_frame(
        &mut self,
        scene: &[(u64, i32, i32, u32, u32)],
        focused_window: Option<u64>,
    ) -> Result<bool, BackendError> {
        if self.compositor.is_none() {
            return Ok(false);
        }
        // Convert WindowId raw u64 to x11 window u32 via ids registry.
        // Reuse a persistent scratch Vec (detached via take) so this runs
        // allocation-free every frame.
        let mut x11_scene = std::mem::take(&mut self.scratch_x11_scene);
        x11_scene.clear();
        x11_scene.reserve(scene.len());
        x11_scene.extend(scene.iter().filter_map(|&(wid_raw, x, y, w, h)| {
            let wid = WindowId::from_raw(wid_raw);
            self.ids.x11(wid).ok().map(|x11w| (x11w, x, y, w, h))
        }));
        let focused_x11 = focused_window.and_then(|raw| {
            let wid = WindowId::from_raw(raw);
            self.ids.x11(wid).ok()
        });
        let compositor = self.compositor.as_mut().unwrap();
        compositor.ensure_scene_windows_tracked(&x11_scene, self.root_x11, scene.len());

        let _ = self.conn.flush();
        let rendered = compositor.render_frame(&x11_scene, focused_x11);
        // Return the buffer to its home for reuse next frame.
        self.scratch_x11_scene = x11_scene;
        self.publish_native_loss_receipt();
        self.service_pending_iconify_admissions();
        Ok(rendered)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
    fn native_x11_loss_tick(
        &mut self,
        managed: &[WindowId],
        location: &dyn Fn(&dyn Backend, WindowId) -> Option<companion_protocol::OwnerLocation>,
    ) {
        use crate::backend::compositor_common::companion_desktop::{self, NativeLossCommand};
        use companion_protocol::x11_loss::{X11LossVersion, X11SurfaceBinding};

        for command in companion_desktop::native_loss_commands() {
            match command {
                NativeLossCommand::Enroll(offer) => {
                    let claim = crate::backend::x11::native_loss::WindowClaim {
                        window_xid: offer.window_xid,
                        owner_pid: offer.owner_pid,
                        owner_start_ticks: offer.owner_start_ticks,
                    };
                    let binding = match self.arm_native_loss(claim, managed) {
                        Ok(native) => {
                            let binding = X11SurfaceBinding {
                                version: X11LossVersion::V1,
                                token: offer.token,
                                session_id: offer.session_id,
                                binding_id: native.binding_id,
                                observer_generation: native.observer_generation,
                                server_generation: native.server_generation,
                                root_xid: native.root_xid,
                                window_xid: native.claim.window_xid,
                                window_generation: native.window_generation,
                                owner_pid: native.claim.owner_pid,
                                owner_start_ticks: native.claim.owner_start_ticks,
                                route_generation: native.route_generation,
                                enrollment_serial: native.enrollment_serial,
                            };
                            self.native_loss_binding = Some((binding.clone(), false));
                            Some(binding)
                        }
                        Err(error) => {
                            log::info!("Native X11 loss enrollment unavailable: {error}");
                            None
                        }
                    };
                    companion_desktop::complete_native_enrollment(offer.challenge, binding);
                }
                NativeLossCommand::Disarm(binding_id) => self.disarm_native_loss(&binding_id),
                NativeLossCommand::Retain(binding_id) => {
                    let displaced = self
                        .native_loss_binding
                        .as_ref()
                        .map(|(binding, _)| &binding.binding_id)
                        .filter(|old| Some(*old) != binding_id.as_ref())
                        .cloned();
                    if let Some(displaced) = displaced {
                        self.disarm_native_loss(&displaced);
                    }
                }
                NativeLossCommand::Locate(query) => {
                    let result = companion_desktop::owner_location_allowed()
                        .then(|| self.locate_retained_native_owner(&query.binding_id, managed))
                        .flatten()
                        .and_then(|window| location(self, window));
                    companion_desktop::complete_previous_owner_location(query, result);
                }
            }
        }
    }
    fn window_ops(&self) -> &dyn WindowOps {
        &*self.window_ops
    }
    fn input_ops(&self) -> &dyn InputOps {
        &*self.input_ops
    }
    fn property_ops(&self) -> &dyn PropertyOps {
        &*self.property_ops
    }
    fn output_ops(&self) -> &dyn OutputOps {
        &*self.output_ops
    }
    fn key_ops(&self) -> &dyn KeyOps {
        &*self.key_ops
    }
    fn key_ops_mut(&mut self) -> &mut dyn KeyOps {
        &mut *self.key_ops
    }
    fn register_wm(&mut self, wm_name: &str) -> Result<(), BackendError> {
        if let Some(facade) = self.ewmh_facade.as_ref() {
            // GDK refreshes its capability cache when this WM becomes known.
            facade.declare_supported(SUPPORTED_EWMH_FEATURES)?;
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.start_frame_feedback();
            }
            let _support_win = facade.setup_supporting_wm_check(wm_name)?;
        }
        Ok(())
    }

    fn cleanup(&mut self) -> Result<(), BackendError> {
        // Drop compositor before other X11 resources
        self.compositor.take();

        // Clean up system tray
        if let Some(ref tray) = self.systray {
            tray.cleanup();
        }
        self.systray.take();

        // Free X11 resources
        let _ = self.color_allocator.free_all_theme_pixels();
        let _ = self.cursor_provider.cleanup();

        if let Some(facade) = self.ewmh_facade.as_ref() {
            let _ = facade.reset_root_properties();
        }
        Ok(())
    }

    fn on_focused_client_changed(&mut self, win: Option<WindowId>) -> Result<(), BackendError> {
        let focused = if let Some(w) = win {
            let native = self.ids.x11(w)?;
            let properties = super::focus::query(
                &*self.conn,
                native,
                self.atoms.WM_PROTOCOLS,
                self.atoms.WM_TAKE_FOCUS,
            )
            .ok();
            // Absent input hints mean Passive. No Input/Globally Active
            // clients keep their own focus, while WM_TAKE_FOCUS is independent.
            let wants_input = properties
                .map(|properties| properties.wants_input)
                .unwrap_or_else(|| {
                    self.property_ops
                        .get_wm_hints(w)
                        .and_then(|hints| hints.input)
                        .unwrap_or(true)
                });
            if wants_input {
                self.window_ops.set_input_focus(w)?;
            }
            match properties {
                Some(properties) if properties.take_focus => {
                    let _ = super::focus::send(
                        &*self.conn,
                        native,
                        self.atoms.WM_PROTOCOLS,
                        self.atoms.WM_TAKE_FOCUS,
                    );
                }
                Some(_) => {}
                None => {
                    let _ = self.window_ops.send_take_focus(w);
                }
            }

            // 3. 更新 EWMH 属性
            if let Some(facade) = self.ewmh_facade.as_ref() {
                facade.set_active_window(w)?;
            }
            Some(native)
        } else {
            // 清除焦点到 Root
            self.window_ops.set_input_focus_root()?;
            if let Some(facade) = self.ewmh_facade.as_ref() {
                facade.clear_active_window()?;
            }
            None
        };

        if let Some(compositor) = self.compositor.as_mut() {
            compositor.redraw_for_focus(focused);
        }

        Ok(())
    }

    fn on_client_list_changed(
        &mut self,
        clients: &[WindowId],
        stack: &[WindowId],
    ) -> Result<(), BackendError> {
        if let Some(facade) = self.ewmh_facade.as_ref() {
            facade.set_client_list(clients)?;
            facade.set_client_list_stacking(stack)?;
        }
        Ok(())
    }

    fn on_client_stacking_changed(&mut self, stack: &[WindowId]) -> Result<(), BackendError> {
        if let Some(facade) = self.ewmh_facade.as_ref() {
            facade.set_client_list_stacking(stack)?;
        }
        Ok(())
    }

    fn on_desktop_changed(
        &mut self,
        current: u32,
        total: u32,
        names: &[&str],
    ) -> Result<(), BackendError> {
        if let Some(facade) = self.ewmh_facade.as_ref() {
            facade.set_desktop_info(current, total, names)?;
        }
        Ok(())
    }

    fn set_workarea(&mut self, areas: &[(i32, i32, u32, u32)]) -> Result<(), BackendError> {
        if let Some(facade) = self.ewmh_facade.as_ref() {
            facade.set_workarea(areas)?;
        }
        Ok(())
    }
    // [实现] 开始移动
    fn begin_move(&mut self, win: WindowId) -> Result<(), BackendError> {
        let (geom, (rx, ry)) =
            super::interaction_start::query(&*self.conn, self.ids.x11(win)?, self.root_x11)?;
        if Self::debug_drag_enabled() {
            log::info!(
                "[drag] begin_move win={:?} geom={:?} pointer=({:.1},{:.1})",
                win,
                geom,
                rx,
                ry
            );
        }

        // 1. 设置光标
        self.cursor_provider.get(StdCursorKind::Hand)?; // 预加载
        self.input_ops.set_cursor(StdCursorKind::Hand)?;

        // 2. 抓取指针
        let mask = (EventMaskBits::BUTTON_RELEASE | EventMaskBits::POINTER_MOTION).bits();
        // X11 Cursor handle 是一层封装，这里需要解开
        let cursor_handle = self.cursor_provider.get(StdCursorKind::Hand)?.0;

        if self.input_ops.grab_pointer(mask, Some(cursor_handle))? {
            self.interaction = Some(X11Interaction {
                win,
                current_x: geom.x,
                current_y: geom.y,
                current_w: geom.w,
                current_h: geom.h,
                start_geom: geom,
                start_root_x: rx,
                start_root_y: ry,
                action: InteractionAction::Move,
            });
        } else if Self::debug_drag_enabled() {
            log::info!("[drag] begin_move grab_pointer failed win={:?}", win);
        }
        Ok(())
    }

    // [实现] 追踪式拖拽:只抓取指针汇报运动,不移动窗口
    fn begin_track(
        &mut self,
        win: WindowId,
        intent: InteractionAction,
    ) -> Result<bool, BackendError> {
        let (geom, (rx, ry)) =
            super::interaction_start::query(&*self.conn, self.ids.x11(win)?, self.root_x11)?;
        if Self::debug_drag_enabled() {
            log::info!(
                "[drag] begin_track win={:?} intent={:?} geom={:?} pointer=({:.1},{:.1})",
                win,
                intent,
                geom,
                rx,
                ry
            );
        }

        let cursor_kind = intent.cursor_kind();
        self.cursor_provider.get(cursor_kind)?; // 预加载
        self.input_ops.set_cursor(cursor_kind)?;
        let cursor_handle = self.cursor_provider.get(cursor_kind)?.0;
        let mask = (EventMaskBits::BUTTON_RELEASE | EventMaskBits::POINTER_MOTION).bits();

        if self.input_ops.grab_pointer(mask, Some(cursor_handle))? {
            self.interaction = Some(X11Interaction {
                win,
                current_x: geom.x,
                current_y: geom.y,
                current_w: geom.w,
                current_h: geom.h,
                start_geom: geom,
                start_root_x: rx,
                start_root_y: ry,
                action: InteractionAction::Track,
            });
            return Ok(true);
        }
        if Self::debug_drag_enabled() {
            log::info!("[drag] begin_track grab_pointer failed win={:?}", win);
        }
        Ok(false)
    }

    // [实现] 开始调整大小
    fn begin_resize(&mut self, win: WindowId, edge: ResizeEdge) -> Result<(), BackendError> {
        let (geom, (rx, ry)) =
            super::interaction_start::query(&*self.conn, self.ids.x11(win)?, self.root_x11)?;

        if Self::debug_drag_enabled() {
            log::info!(
                "[drag] begin_resize win={:?} edge={:?} geom={:?}",
                win,
                edge,
                geom
            );
        }

        // Do not warp pointer: resizemouse already picked an edge based on current cursor.
        let cursor_kind = InteractionAction::Resize(edge).cursor_kind();

        self.cursor_provider.get(cursor_kind)?; // 预加载
        self.input_ops.set_cursor(cursor_kind)?;
        let cursor_handle = self.cursor_provider.get(cursor_kind)?.0;
        let mask = (EventMaskBits::BUTTON_RELEASE | EventMaskBits::POINTER_MOTION).bits();

        if self.input_ops.grab_pointer(mask, Some(cursor_handle))? {
            self.interaction = Some(X11Interaction {
                win,
                current_x: geom.x,
                current_y: geom.y,
                current_w: geom.w,
                current_h: geom.h,
                start_geom: geom,
                start_root_x: rx,
                start_root_y: ry,
                action: InteractionAction::Resize(edge),
            });
        } else if Self::debug_drag_enabled() {
            log::info!("[drag] begin_resize grab_pointer failed win={:?}", win);
        }
        Ok(())
    }

    // [实现] 处理 Motion
    fn apply_drag_start_motion(
        &mut self,
        win: WindowId,
        press: (f64, f64),
        current: (f64, f64),
        time: u32,
    ) -> Result<(), BackendError> {
        // The tracking grab consumed this event before begin_move/resize.
        // A failed promotion must leave a track-only grab motionless.
        if let Some(state) = self.interaction.as_mut()
            && state.win == win
            && !matches!(state.action, InteractionAction::Track)
        {
            (state.start_root_x, state.start_root_y) = press;
            self.handle_motion(current.0, current.1, time)?;
        }
        Ok(())
    }

    fn handle_motion(&mut self, x: f64, y: f64, _time: u32) -> Result<bool, BackendError> {
        if let Some(ref mut state) = self.interaction {
            let dx = (x - state.start_root_x) as i32;
            let dy = (y - state.start_root_y) as i32;

            match state.action {
                InteractionAction::Move => {
                    let (new_x, new_y) = interactive_move_origin(state.start_geom, dx, dy);
                    if Self::debug_drag_enabled() {
                        log::debug!(
                            "[drag] motion(move) win={:?} start=({},{}) dxdy=({},{}) -> pos=({},{}) keep_size=({}x{})",
                            state.win,
                            state.start_geom.x,
                            state.start_geom.y,
                            dx,
                            dy,
                            new_x,
                            new_y,
                            state.start_geom.w,
                            state.start_geom.h
                        );
                    }
                    state.current_x = new_x;
                    state.current_y = new_y;
                    self.window_ops.set_position(state.win, new_x, new_y)?;
                }
                InteractionAction::Resize(edge) => {
                    let geometry = interactive_resize_geometry(state.start_geom, edge, dx, dy);

                    if Self::debug_drag_enabled() {
                        log::debug!(
                            "[drag] motion(resize) win={:?} edge={:?} start=({},{},{}x{}) dxdy=({},{}) -> geometry=({},{},{}x{}) border={}",
                            state.win,
                            edge,
                            state.start_geom.x,
                            state.start_geom.y,
                            state.start_geom.w,
                            state.start_geom.h,
                            dx,
                            dy,
                            geometry.x,
                            geometry.y,
                            geometry.w,
                            geometry.h,
                            geometry.border
                        );
                    }

                    state.current_x = geometry.x;
                    state.current_y = geometry.y;
                    state.current_w = geometry.w;
                    state.current_h = geometry.h;
                    self.window_ops.configure(
                        state.win,
                        geometry.x,
                        geometry.y,
                        geometry.w,
                        geometry.h,
                        geometry.border,
                    )?;
                }
                // 追踪模式:窗口不动,Jwm 拿根坐标决定何时升级/如何预览。
                InteractionAction::Track => {}
            }
            // 告诉 Jwm 这个事件被处理了
            return Ok(true);
        }
        Ok(false)
    }

    fn interaction_geometry(&self) -> Option<(WindowId, i32, i32, u32, u32)> {
        let state = self.interaction.as_ref()?;
        Some((
            state.win,
            state.current_x,
            state.current_y,
            state.current_w,
            state.current_h,
        ))
    }

    fn interaction_action(&self) -> Option<InteractionAction> {
        self.interaction.as_ref().map(|s| s.action)
    }

    // [实现] 处理 ButtonRelease
    fn handle_button_release(&mut self, _time: u32) -> Result<bool, BackendError> {
        if self.interaction.is_some() {
            if Self::debug_drag_enabled() {
                if let Some(state) = self.interaction.as_ref() {
                    log::info!(
                        "[drag] end_interaction win={:?} action={:?}",
                        state.win,
                        state.action
                    );
                } else {
                    log::info!("[drag] end_interaction");
                }
            }
            self.input_ops.ungrab_pointer()?;
            self.input_ops.set_cursor(StdCursorKind::LeftPtr)?;
            self.interaction = None;
            return Ok(true);
        }
        Ok(false)
    }
    fn cursor_provider(&mut self) -> &mut dyn CursorProvider {
        &mut *self.cursor_provider
    }
    fn color_allocator(&mut self) -> &mut dyn ColorAllocator {
        &mut *self.color_allocator
    }

    fn run(&mut self, handler: &mut dyn EventHandler) -> Result<(), BackendError> {
        let async_update_notifier = handler.async_update_notifier();
        if let Some(clipboard) = self.clipboard.as_ref() {
            clipboard.set_update_notifier(async_update_notifier);
        }
        let mut event_loop: EventLoop<X11rbLoopData> = EventLoop::try_new()?;
        let loop_signal = event_loop.get_signal();
        self.compositor_loop_signal = Some(loop_signal.clone());
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_event_loop_signal(loop_signal);
        }
        let handle = event_loop.handle();

        // Native XI2.4 gesture stream, independent of the WM transport.
        // Failure is nonfatal: ordinary pointer/keyboard handling stays intact.
        match crate::backend::x11::gesture_input::GestureEventSource::new(&self.gesture_host) {
            Ok(source) => {
                if let Err(error) = handle.insert_source(source, |event, _, data| {
                    data.compositor_frame_consumed_this_dispatch = false;
                    if let Err(error) = data.handler.handle_event(data.backend, event) {
                        log::error!("Error handling touchpad gesture: {error:?}");
                    }
                }) {
                    let message = error.to_string();
                    // InsertError owns the source. Drop its connection before
                    // logging, releasing any grab activated during setup.
                    drop(error);
                    log::warn!("Touchpad swipe input unavailable: {message}");
                }
            }
            Err(error) => log::warn!("Touchpad swipe input unavailable: {error}"),
        }

        // 1. 注册 X11 事件源
        let mut x11_source = if let Some(src) = self._init_event_source.take() {
            src
        } else {
            X11EventSource::new(
                self.conn.clone(),
                self.atoms.clone(),
                self.screen.root,
                Arc::clone(&self.event_overlay_x11),
                self.ids.clone(),
                self.managed_unmaps.clone(),
                self.pointer_drain.clone(),
            )
        };
        x11_source.xkb_keyboard = self.key_ops.text_layouts.keyboard;

        handle
            .insert_source(x11_source, |event, _, data| {
                data.compositor_frame_consumed_this_dispatch = false;
                let destroyed_window = match &event {
                    BackendEvent::WindowDestroyed(win) => Some(*win),
                    _ => None,
                };
                // Compositor hooks: track window lifecycle and damage
                data.backend.compositor_handle_event(&event);
                // Systray intercept: handle tray-related events internally
                if data.backend.systray_handle_event(&event) {
                    data.backend.cleanup_destroyed_window(destroyed_window);
                    return;
                }
                let event = data.backend.enrich_event_with_output(event);
                if let Err(e) = data.handler.handle_event(data.backend, event) {
                    log::error!("Error handling X11 event: {:?}", e);
                }
                data.backend.cleanup_destroyed_window(destroyed_window);
            })
            .map_err(|e| BackendError::Message(format!("Failed to insert X11 source: {}", e)))?;

        // 2. 注册 Signals
        let signals = Signals::new(&[Signal::SIGCHLD])?;
        handle
            .insert_source(signals, |event, _, data| {
                if event.signal() == Signal::SIGCHLD {
                    data.compositor_frame_consumed_this_dispatch = false;
                    if let Err(e) = data.handler.handle_event(
                        data.backend,
                        crate::backend::api::BackendEvent::ChildProcessExited,
                    ) {
                        log::error!("Error handling SIGCHLD: {:?}", e);
                    }
                }
            })
            .map_err(|e| BackendError::Message(format!("Failed to insert Signal source: {}", e)))?;

        // 3. Register the handler's stable external-I/O readiness hub. IPC
        // listener/client membership changes behind this one epoll fd.
        let handler_readiness_registered = match handler.duplicate_update_readiness_fd() {
            Some(readiness_fd) => match handle.insert_source(
                Generic::new(readiness_fd, Interest::READ, Mode::Level),
                |_, _, data| {
                    data.update_requested = true;
                    Ok(PostAction::Continue)
                },
            ) {
                Ok(_) => true,
                Err(error) => {
                    log::warn!(
                        "Failed to insert handler readiness source: {error}. Falling back to timer polling."
                    );
                    false
                }
            },
            None => false,
        };

        // 4. 注册 Timer
        // Timer 绝对不是 Send/Sync 的，必须转 String
        let update_timer = Dispatcher::new(
            Timer::from_duration(scheduling::IDLE_UPDATE_INTERVAL),
            move |deadline, _, data: &mut X11rbLoopData<'_>| {
                data.update_requested = false;
                data.update_ran_this_dispatch = true;
                let compositor_pending_before_update = data.backend.compositor_needs_render();
                match data.handler.update(data.backend) {
                    Ok(()) => {
                        data.compositor_frame_consumed_this_dispatch =
                            compositor_pending_before_update;
                    }
                    Err(e) => {
                        data.compositor_frame_consumed_this_dispatch = false;
                        log::error!("Error in update loop: {:?}", e);
                    }
                }
                if data.handler.should_exit() {
                    data.should_exit = true;
                }
                let frame_interval = data
                    .backend
                    .pending_frame_interval(data.handler.needs_tick());
                let handler_wakeup = data.handler.next_wakeup();
                let idle_poll_required = scheduling::idle_poll_required(
                    data.backend.has_compositor(),
                    data.handler_readiness_registered,
                    data.handler.async_update_readiness_healthy(),
                );
                TimeoutAction::ToInstant(scheduling::next_update_deadline(
                    deadline,
                    std::time::Instant::now(),
                    frame_interval,
                    idle_poll_required,
                    handler_wakeup,
                ))
            },
        );
        let update_timer_token = handle
            .register_dispatcher(update_timer.clone())
            .map_err(|e| BackendError::Message(format!("Failed to insert Timer source: {}", e)))?;

        // 5. 注册 inotify 配置文件监听
        //
        // 监听父目录而非配置文件本身:编辑器普遍以"写临时文件 + rename 覆盖"的
        // 原子保存方式落盘,这会使针对文件 inode 的 watch 收到 IN_IGNORED 而被
        // 内核自动移除,此后热重载静默失效。目录 inode 稳定,可持续捕获保存事件。
        // Generic 源拥有 Inotify(实现 AsFd),回调中用 read_events() 解析并按
        // 文件名过滤,避免目录内其它文件的无关事件。
        let setup_inotify = || -> Result<(), BackendError> {
            use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

            let config_path = crate::config::Config::get_default_config_path();
            let watch_dir = config_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| config_path.clone());
            let config_file_name = config_path.file_name().map(|n| n.to_os_string());

            let inotify = Inotify::init(InitFlags::IN_NONBLOCK)
                .map_err(|e| BackendError::Message(format!("Failed to init inotify: {}", e)))?;

            inotify
                .add_watch(
                    &watch_dir,
                    AddWatchFlags::IN_CLOSE_WRITE
                        | AddWatchFlags::IN_MOVED_TO
                        | AddWatchFlags::IN_CREATE,
                )
                .map_err(|e| {
                    BackendError::Message(format!(
                        "Failed to watch config dir {:?}: {}",
                        watch_dir, e
                    ))
                })?;

            handle
                .insert_source(
                    calloop::generic::Generic::new(
                        inotify,
                        calloop::Interest::READ,
                        calloop::Mode::Level,
                    ),
                    move |_, inotify, data| {
                        let events = inotify.read_events().unwrap_or_default();
                        // 仅当配置文件本身发生写入/移入时才触发重载。
                        let relevant =
                            events.iter().any(|ev| match (&config_file_name, &ev.name) {
                                (Some(want), Some(got)) => got == want,
                                // 无文件名(理论上不应出现在目录 watch)时保守地触发一次。
                                _ => true,
                            });
                        if relevant {
                            data.compositor_frame_consumed_this_dispatch = false;
                            if let Err(e) = data.handler.handle_event(
                                data.backend,
                                crate::backend::api::BackendEvent::ConfigChanged,
                            ) {
                                log::error!("Error handling ConfigChanged: {:?}", e);
                            }
                        }
                        Ok(calloop::PostAction::Continue)
                    },
                )
                .map_err(|e| {
                    BackendError::Message(format!("Failed to insert inotify source: {}", e))
                })?;

            Ok(())
        };

        if let Err(e) = setup_inotify() {
            log::warn!(
                "Failed to set up config file watching: {}. Falling back to polling.",
                e
            );
        } else {
            log::info!("Config file hot-reload enabled via inotify");
        }

        // 6. 运行事件循环
        let mut loop_data = X11rbLoopData {
            backend: self,
            handler,
            should_exit: false,
            compositor_frame_consumed_this_dispatch: false,
            update_requested: false,
            update_ran_this_dispatch: false,
            handler_readiness_registered,
        };
        loop {
            loop_data.compositor_frame_consumed_this_dispatch = false;
            loop_data.update_ran_this_dispatch = false;
            // Core handler work (layout animation, overview, deferred grabs)
            // and continuous compositor work follow the RandR frame clock.
            // Ordinary X damage still renders immediately after dispatch, so
            // it needs no millisecond poll. Recording contributes its own
            // deadline when the loop is otherwise idle.
            let timeout = scheduling::dispatch_timeout(
                loop_data
                    .backend
                    .pending_frame_interval(loop_data.handler.needs_tick()),
                loop_data.backend.compositor_frame_deadline(),
            );
            event_loop
                .dispatch(timeout, &mut loop_data)
                .map_err(|e| BackendError::Other(Box::new(e)))?;

            let mut post_update_anchor = None;
            if loop_data.update_requested && !loop_data.update_ran_this_dispatch {
                loop_data.update_requested = false;
                loop_data.update_ran_this_dispatch = true;
                post_update_anchor = Some(std::time::Instant::now());
                let compositor_pending_before_update = loop_data.backend.compositor_needs_render();
                match loop_data.handler.update(loop_data.backend) {
                    Ok(()) => {
                        loop_data.compositor_frame_consumed_this_dispatch =
                            compositor_pending_before_update;
                    }
                    Err(error) => {
                        loop_data.compositor_frame_consumed_this_dispatch = false;
                        log::error!("Error in readiness-driven update: {error:?}");
                    }
                }
                if loop_data.handler.should_exit() {
                    loop_data.should_exit = true;
                }
            }
            loop_data.update_requested = false;

            // Immediate compositor render: after processing X events (including
            // DamageNotify), render without waiting for the 20ms timer.
            // This dramatically reduces visual latency for rapidly-updating
            // overlay windows (e.g. flameshot screenshot selection).
            if !loop_data.should_exit && !loop_data.compositor_frame_consumed_this_dispatch {
                loop_data
                    .handler
                    .render_compositor_immediate(loop_data.backend);
            }

            // Benchmark auto-exit: check if benchmark completed
            if loop_data.backend.benchmark_auto_exit {
                if loop_data.backend.compositor_benchmark_is_complete() {
                    if let Some(report) = loop_data.backend.compositor_benchmark_report() {
                        println!("{}", report);
                    }
                    // Once: a resumed run loop must not print it and leave again.
                    loop_data.backend.benchmark_auto_exit = false;
                    loop_data.should_exit = true;
                }
            }

            if !loop_data.should_exit {
                let now = std::time::Instant::now();
                let frame_interval = loop_data
                    .backend
                    .pending_frame_interval(loop_data.handler.needs_tick());
                let handler_wakeup = loop_data.handler.next_wakeup();
                let idle_poll_required = scheduling::idle_poll_required(
                    loop_data.backend.has_compositor(),
                    loop_data.handler_readiness_registered,
                    loop_data.handler.async_update_readiness_healthy(),
                );
                let candidate = post_update_anchor.map_or_else(
                    || {
                        scheduling::requested_update_deadline(
                            now,
                            frame_interval,
                            idle_poll_required,
                            handler_wakeup,
                        )
                    },
                    |anchor| {
                        scheduling::next_update_deadline(
                            anchor,
                            now,
                            frame_interval,
                            idle_poll_required,
                            handler_wakeup,
                        )
                    },
                );
                let current = update_timer.as_source_ref().current_deadline();
                let reset_after_update = post_update_anchor.is_some();
                if let Some(deadline) =
                    scheduling::timer_rearm_deadline(current, candidate, reset_after_update)
                {
                    {
                        update_timer.as_source_mut().set_deadline(deadline);
                    }
                    handle
                        .update(&update_timer_token)
                        .map_err(|error| BackendError::Other(Box::new(error)))?;
                }
            }

            if loop_data.should_exit {
                break;
            }
        }

        Ok(())
    }
}

mod ids {
    use crate::backend::common_define::WindowId;
    use crate::backend::error::BackendError;
    use crate::sync_ext::RwLockExt;
    use std::collections::HashMap;
    use std::sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    };

    #[derive(Clone, Default)]
    pub(super) struct X11IdRegistry {
        next: Arc<AtomicU64>,
        x11_to_wid: Arc<RwLock<HashMap<u32, WindowId>>>,
        wid_to_x11: Arc<RwLock<HashMap<WindowId, u32>>>,
        // Preserve raw events drained by native resize fences for the event
        // source, in server order. Total retained work is bounded to 256.
        deferred_raw: Arc<std::sync::Mutex<std::collections::VecDeque<x11rb::protocol::Event>>>,
        resize_uncertain: Arc<std::sync::atomic::AtomicBool>,
        native_loss_watch: Arc<std::sync::Mutex<Option<super::native_loss::Watch>>>,
        mapped_lifecycle: Arc<AtomicU64>,
    }

    impl X11IdRegistry {
        pub(super) fn new(start: u64) -> Self {
            Self {
                next: Arc::new(AtomicU64::new(start)),
                x11_to_wid: Arc::new(RwLock::new(HashMap::new())),
                wid_to_x11: Arc::new(RwLock::new(HashMap::new())),
                deferred_raw: Default::default(),
                resize_uncertain: Default::default(),
                native_loss_watch: Default::default(),
                mapped_lifecycle: Default::default(),
            }
        }

        pub(super) fn has_native_loss_watch(&self) -> bool {
            self.native_loss_watch.lock().unwrap().is_some()
        }

        pub(super) fn locatable_native_loss_window(
            &self,
            binding_id: &str,
            xid: u32,
            generation: u64,
        ) -> Option<WindowId> {
            let watch = self.native_loss_watch.lock().unwrap();
            let watch = watch.as_ref().filter(|watch| {
                watch.binding_id == binding_id
                    && watch.xid == xid
                    && watch.window.raw() == generation
                    && !watch.destruction_observed
            })?;
            (self.existing_window(xid) == Some(watch.window)).then_some(watch.window)
        }

        pub(super) fn arm_native_loss_watch(&self, watch: super::native_loss::Watch) {
            *self.native_loss_watch.lock().unwrap() = Some(watch);
        }

        pub(super) fn disarm_native_loss_watch(&self, binding_id: &str) {
            let mut watch = self.native_loss_watch.lock().unwrap();
            if watch
                .as_ref()
                .is_some_and(|watch| watch.binding_id == binding_id)
            {
                *watch = None;
            }
        }

        /// Return false for a synthetic destroy of the exact guarded window.
        pub(super) fn observe_native_loss_destroy(
            &self,
            xid: u32,
            native_delivery: bool,
            synthetic: bool,
        ) -> bool {
            let mut watch = self.native_loss_watch.lock().unwrap();
            if let Some(watch) = watch.as_mut().filter(|watch| watch.xid == xid) {
                let window = self.existing_window(xid);
                if window == Some(watch.window) {
                    if synthetic {
                        return false;
                    }
                    watch.observe_destroy(xid, window, native_delivery, false);
                }
            }
            true
        }

        pub(super) fn take_native_loss_destroy(&self, window: WindowId) -> Option<(u32, u64)> {
            let mut watch = self.native_loss_watch.lock().unwrap();
            if watch
                .as_ref()
                .is_some_and(|watch| watch.destruction_observed && watch.window == window)
            {
                return watch.take().map(|watch| (watch.xid, window.raw()));
            }
            None
        }

        pub(super) fn remember_mapped_lifecycle(&self, event: &crate::backend::api::BackendEvent) {
            use crate::backend::api::BackendEvent;
            let window = match event {
                BackendEvent::WindowCreated(window)
                | BackendEvent::WindowMapped(window)
                | BackendEvent::WindowDestroyed(window)
                | BackendEvent::WindowUnmapped { window, .. }
                | BackendEvent::WindowManagerUnmapped { window, .. } => *window,
                _ => return,
            };
            self.mapped_lifecycle.store(window.raw(), Ordering::Release);
        }

        pub(super) fn finish_mapped_lifecycle(&self) {
            self.mapped_lifecycle.store(0, Ordering::Release);
        }

        pub(super) fn fence_native_loss<C: x11rb::connection::Connection>(
            &self,
            conn: &C,
            xid: u32,
            window: WindowId,
        ) -> Result<(), BackendError> {
            if self.native_loss_lifecycle_uncertain(xid, window) {
                return Err(BackendError::Message(
                    "native loss window lifecycle is pending".into(),
                ));
            }
            // The checked GrabServer orders the real server lifecycle before
            // this decision. Preserve both deferred and fresh events for the
            // ordinary event source; never install on an ambiguous generation.
            let mut queued = self.deferred_raw.lock().unwrap();
            if Self::drain_resize_events(&mut queued, xid, || {
                conn.poll_for_event().map_err(BackendError::from)
            })? {
                return Err(BackendError::Message(
                    "native loss window lifecycle is pending".into(),
                ));
            }
            Ok(())
        }

        fn native_loss_lifecycle_uncertain(&self, xid: u32, window: WindowId) -> bool {
            self.resize_uncertain.load(Ordering::Acquire)
                || self.mapped_lifecycle.load(Ordering::Acquire) == window.raw()
                || self.existing_window(xid) != Some(window)
        }

        fn lifecycle_window(event: &x11rb::protocol::Event) -> Option<u32> {
            use x11rb::protocol::Event;
            match event {
                Event::UnmapNotify(e) => Some(e.window),
                Event::ReparentNotify(e) => Some(e.window),
                Event::DestroyNotify(e) => Some(e.window),
                _ => None,
            }
        }
        pub(super) fn poll_resize_safe_raw<C: x11rb::connection::Connection>(
            &self,
            conn: &C,
        ) -> Result<Option<x11rb::protocol::Event>, x11rb::errors::ConnectionError> {
            use x11rb::protocol::xproto::ConnectionExt as _;
            let deferred = self.deferred_raw.lock().unwrap().pop_front();
            let event = match deferred {
                Some(event) => Some(event),
                None => match conn.poll_for_event() {
                    Ok(event) => event,
                    Err(error) => {
                        self.resize_uncertain.store(true, Ordering::Release);
                        return Err(error);
                    }
                },
            };
            if let Some(window) = event.as_ref().and_then(Self::lifecycle_window) {
                // Before normalization, including ignored Reparent events.
                let invalidation = (|| -> Result<(), BackendError> {
                    let atom = conn
                        .intern_atom(true, b"_JWM_REMOTE_RESIZE_CHALLENGE")?
                        .reply()?
                        .atom;
                    if atom != 0 {
                        match conn.delete_property(window, atom)?.check() {
                            Ok(()) => {}
                            Err(x11rb::errors::ReplyError::X11Error(error))
                                if error.error_kind == x11rb::protocol::ErrorKind::Window => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                    Ok(())
                })();
                if invalidation.is_err() {
                    // Preserve the event, but never grant a resize after an
                    // uncertain failure to invalidate a lifetime challenge.
                    self.resize_uncertain.store(true, Ordering::Release);
                }
            }
            Ok(event)
        }
        /// Caller holds GrabServer after its checked roundtrip. Exhaustion,
        /// uncertain history or connection failure can only deny the resize.
        pub(super) fn fence_resize_lifecycle<C: x11rb::connection::Connection>(
            &self,
            conn: &C,
            target: u32,
            atom: u32,
        ) -> Result<(), BackendError> {
            use x11rb::protocol::xproto::ConnectionExt as _;
            if self.resize_uncertain.load(Ordering::Acquire) {
                return Err(BackendError::Message(
                    "resize lifecycle history uncertain".into(),
                ));
            }
            let mut queued = self.deferred_raw.lock().unwrap();
            match Self::drain_resize_events(&mut queued, target, || {
                conn.poll_for_event().map_err(BackendError::from)
            }) {
                Ok(false) => Ok(()),
                outcome => {
                    if outcome.is_err() {
                        self.resize_uncertain.store(true, Ordering::Release);
                    }
                    let invalidation = (|| -> Result<(), BackendError> {
                        match conn.delete_property(target, atom)?.check() {
                            Ok(()) => Ok(()),
                            Err(x11rb::errors::ReplyError::X11Error(error))
                                if error.error_kind == x11rb::protocol::ErrorKind::Window =>
                            {
                                Ok(())
                            }
                            Err(error) => Err(error.into()),
                        }
                    })();
                    if let Err(error) = invalidation {
                        self.resize_uncertain.store(true, Ordering::Release);
                        return Err(error);
                    }
                    match outcome {
                        Err(error) => Err(error),
                        _ => Err(BackendError::Message(
                            "resize window lifecycle expired".into(),
                        )),
                    }
                }
            }
        }
        fn drain_resize_events(
            queued: &mut std::collections::VecDeque<x11rb::protocol::Event>,
            target: u32,
            mut poll: impl FnMut() -> Result<Option<x11rb::protocol::Event>, BackendError>,
        ) -> Result<bool, BackendError> {
            const LIMIT: usize = 256;
            let mut invalid = queued
                .iter()
                .any(|event| Self::lifecycle_window(event) == Some(target));
            while queued.len() < LIMIT {
                match poll()? {
                    Some(event) => {
                        invalid |= Self::lifecycle_window(&event) == Some(target);
                        queued.push_back(event);
                    }
                    None => return Ok(invalid),
                }
            }
            // Do not consume an event we cannot retain, even at the exact
            // boundary where the native queue might happen to be empty.
            Err(BackendError::Message(
                "resize lifecycle queue budget exhausted".into(),
            ))
        }

        /// X11 window(u32) intern  WindowId
        pub(super) fn intern(&self, x11: u32) -> WindowId {
            if let Some(id) = self.x11_to_wid.read_safe().get(&x11).copied() {
                return id;
            }
            // 
            let mut w = self.x11_to_wid.write_safe();
            if let Some(id) = w.get(&x11).copied() {
                return id;
            }

            let id = WindowId::from_raw(self.next.fetch_add(1, Ordering::Relaxed));
            w.insert(x11, id);
            self.wid_to_x11.write_safe().insert(id, x11);
            id
        }

        pub(super) fn x11(&self, id: WindowId) -> Result<u32, BackendError> {
            self.wid_to_x11
                .read_safe()
                .get(&id)
                .copied()
                .ok_or(BackendError::NotFound("WindowId not mapped to X11 window"))
        }

        /// Resolve only a native XID that this backend instance has already
        /// discovered. Handoff payloads must never allocate registry entries.
        pub(super) fn existing_window(&self, x11: u32) -> Option<WindowId> {
            self.x11_to_wid.read_safe().get(&x11).copied()
        }

        pub(super) fn remove_x11(&self, x11: u32) {
            if let Some(id) = self.x11_to_wid.write_safe().remove(&x11) {
                self.wid_to_x11.write_safe().remove(&id);
            }
        }

        /// Return a snapshot of all known (x11_window, WindowId) pairs.
        pub(super) fn all_x11_windows(&self) -> Vec<(u32, WindowId)> {
            self.x11_to_wid
                .read_safe()
                .iter()
                .map(|(&x, &w)| (x, w))
                .collect()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn unmap(window: u32) -> x11rb::protocol::Event {
            x11rb::protocol::Event::UnmapNotify(x11rb::protocol::xproto::UnmapNotifyEvent {
                response_type: 18,
                sequence: 0,
                event: 1,
                window,
                from_configure: false,
            })
        }
        #[test]
        fn native_loss_enrollment_refuses_prefetched_and_recycled_generations() {
            use crate::backend::api::BackendEvent;
            let ids = X11IdRegistry::new(1);
            let original = ids.intern(5);
            assert!(!ids.native_loss_lifecycle_uncertain(5, original));
            ids.remember_mapped_lifecycle(&BackendEvent::WindowDestroyed(original));
            assert!(ids.native_loss_lifecycle_uncertain(5, original));
            ids.remove_x11(5);
            ids.finish_mapped_lifecycle();
            let recycled = ids.intern(5);
            assert_ne!(original, recycled);
            assert!(ids.native_loss_lifecycle_uncertain(5, original));
            assert!(!ids.native_loss_lifecycle_uncertain(5, recycled));
        }

        #[test]
        fn previous_owner_locator_requires_the_observed_live_window_generation() {
            let ids = X11IdRegistry::new(1);
            let window = ids.intern(5);
            ids.arm_native_loss_watch(super::super::native_loss::Watch {
                binding_id: "old-owner".into(),
                xid: 5,
                window,
                destruction_observed: false,
            });
            let locate = |generation| ids.locatable_native_loss_window("old-owner", 5, generation);
            assert_eq!(locate(window.raw()), Some(window));
            assert_eq!(
                ids.locatable_native_loss_window("other-owner", 5, window.raw()),
                None
            );
            assert!(!ids.observe_native_loss_destroy(5, false, true));
            assert_eq!(locate(window.raw()), Some(window));
            assert!(ids.observe_native_loss_destroy(5, true, false));
            assert_eq!(locate(window.raw()), None);
            ids.remove_x11(5);
            let recycled = ids.intern(5);
            assert_ne!(window, recycled);
            assert_eq!(locate(recycled.raw()), None);
        }
        #[test]
        fn resize_history_fence_preserves_order_and_existing_lifetime_events() {
            let mut queue = std::collections::VecDeque::from([unmap(5)]);
            let mut incoming = std::collections::VecDeque::from([unmap(8), unmap(9)]);
            assert!(
                X11IdRegistry::drain_resize_events(&mut queue, 5, || Ok(incoming.pop_front()))
                    .unwrap()
            );
            assert_eq!(
                queue
                    .iter()
                    .map(X11IdRegistry::lifecycle_window)
                    .collect::<Vec<_>>(),
                [Some(5), Some(8), Some(9)]
            );
        }
        #[test]
        fn resize_history_fence_budget_does_not_consume_unretainable_event() {
            let mut queue = std::collections::VecDeque::new();
            let mut polled = 0;
            assert!(
                X11IdRegistry::drain_resize_events(&mut queue, 5, || {
                    polled += 1;
                    Ok(Some(unmap(8)))
                })
                .is_err()
            );
            assert_eq!(polled, 256);
            assert_eq!(queue.len(), 256);
            assert!(
                X11IdRegistry::drain_resize_events(&mut queue, 5, || panic!(
                    "full queue must not poll"
                ))
                .is_err()
            );
        }
        #[test]
        fn resize_history_fence_error_retains_already_polled_raw_events() {
            let mut queue = std::collections::VecDeque::new();
            let mut polled = 0;
            assert!(
                X11IdRegistry::drain_resize_events(&mut queue, 5, || {
                    polled += 1;
                    if polled == 1 {
                        Ok(Some(unmap(8)))
                    } else {
                        Err(BackendError::Message("disconnect".into()))
                    }
                })
                .is_err()
            );
            assert_eq!(queue.len(), 1);
        }

        #[test]
        fn native_lookup_survives_reordered_interning_without_allocating_unknown_xids() {
            let root = 0x100;
            let target = 0x200;
            let other = 0x300;

            let old = X11IdRegistry::new(1);
            old.intern(root);
            let old_target = old.intern(target);
            old.intern(other);

            let fresh = X11IdRegistry::new(1);
            fresh.intern(root);
            fresh.intern(other);
            let fresh_target = fresh.intern(target);

            assert_ne!(old_target, fresh_target);
            assert_eq!(fresh.existing_window(target), Some(fresh_target));
            assert_eq!(fresh.existing_window(0x400), None);
            assert_eq!(
                fresh.intern(0x500).raw(),
                4,
                "lookup must not consume an id"
            );
        }
    }
}

mod adapter {
    use crate::backend::common_define::MouseButton;
    use crate::backend::common_define::{EventMaskBits, Mods};
    use x11rb::protocol::xproto::{ButtonIndex, EventMask, KeyButMask};

    pub(super) fn mods_from_x11(mask: KeyButMask, numlock_mask: KeyButMask) -> Mods {
        let mut m = Mods::empty();
        let raw = mask.bits();

        if raw & KeyButMask::SHIFT.bits() != 0 {
            m |= Mods::SHIFT;
        }
        if raw & KeyButMask::CONTROL.bits() != 0 {
            m |= Mods::CONTROL;
        }
        if raw & KeyButMask::MOD1.bits() != 0 {
            m |= Mods::ALT;
        }
        if raw & KeyButMask::MOD2.bits() != 0 {
            // If NumLock is mapped to Mod2, don't treat it as a regular modifier.
            if !numlock_mask.contains(KeyButMask::MOD2) {
                m |= Mods::MOD2;
            }
        }
        if raw & KeyButMask::MOD3.bits() != 0 {
            if !numlock_mask.contains(KeyButMask::MOD3) {
                m |= Mods::MOD3;
            }
        }
        if raw & KeyButMask::MOD4.bits() != 0 {
            m |= Mods::SUPER;
        }
        if raw & KeyButMask::MOD5.bits() != 0 {
            if !numlock_mask.contains(KeyButMask::MOD5) {
                m |= Mods::MOD5;
            }
        }
        if raw & KeyButMask::LOCK.bits() != 0 {
            m |= Mods::CAPS;
        }
        if raw & numlock_mask.bits() != 0 {
            m |= Mods::NUMLOCK;
        }
        m
    }

    pub(super) fn mods_to_x11(mods: Mods, numlock_mask: KeyButMask) -> KeyButMask {
        let mut m = KeyButMask::default();
        if mods.contains(Mods::SHIFT) {
            m |= KeyButMask::SHIFT;
        }
        if mods.contains(Mods::CONTROL) {
            m |= KeyButMask::CONTROL;
        }
        if mods.contains(Mods::ALT) {
            m |= KeyButMask::MOD1;
        }
        if mods.contains(Mods::MOD2) {
            m |= KeyButMask::MOD2;
        }
        if mods.contains(Mods::MOD3) {
            m |= KeyButMask::MOD3;
        }
        if mods.contains(Mods::SUPER) {
            m |= KeyButMask::MOD4;
        }
        if mods.contains(Mods::MOD5) {
            m |= KeyButMask::MOD5;
        }
        if mods.contains(Mods::CAPS) {
            m |= KeyButMask::LOCK;
        }
        if mods.contains(Mods::NUMLOCK) {
            m |= numlock_mask;
        }
        m
    }

    #[allow(dead_code)]
    pub(super) fn button_from_x11(detail: u8) -> MouseButton {
        MouseButton::from_u8(detail)
    }

    #[allow(dead_code)]
    pub(super) fn button_to_x11(btn: MouseButton) -> ButtonIndex {
        ButtonIndex::from(btn.to_u8())
    }

    pub(super) fn event_mask_from_generic(bits: u32) -> EventMask {
        let mut m = EventMask::default();
        if (bits & EventMaskBits::BUTTON_PRESS.bits()) != 0 {
            m |= EventMask::BUTTON_PRESS;
        }
        if (bits & EventMaskBits::BUTTON_RELEASE.bits()) != 0 {
            m |= EventMask::BUTTON_RELEASE;
        }
        if (bits & EventMaskBits::POINTER_MOTION.bits()) != 0 {
            m |= EventMask::POINTER_MOTION;
        }
        if (bits & EventMaskBits::ENTER_WINDOW.bits()) != 0 {
            m |= EventMask::ENTER_WINDOW;
        }
        if (bits & EventMaskBits::LEAVE_WINDOW.bits()) != 0 {
            m |= EventMask::LEAVE_WINDOW;
        }
        if (bits & EventMaskBits::PROPERTY_CHANGE.bits()) != 0 {
            m |= EventMask::PROPERTY_CHANGE;
        }
        if (bits & EventMaskBits::STRUCTURE_NOTIFY.bits()) != 0 {
            m |= EventMask::STRUCTURE_NOTIFY;
        }
        if (bits & EventMaskBits::SUBSTRUCTURE_REDIRECT.bits()) != 0 {
            m |= EventMask::SUBSTRUCTURE_REDIRECT;
        }
        if (bits & EventMaskBits::FOCUS_CHANGE.bits()) != 0 {
            m |= EventMask::FOCUS_CHANGE;
        }
        if (bits & EventMaskBits::SUBSTRUCTURE_NOTIFY.bits()) != 0 {
            m |= EventMask::SUBSTRUCTURE_NOTIFY;
        }
        if (bits & EventMaskBits::KEY_RELEASE.bits()) != 0 {
            m |= EventMask::KEY_RELEASE;
        }
        if (bits & EventMaskBits::BUTTON_MOTION.bits()) != 0 {
            m |= EventMask::BUTTON_MOTION;
        }
        m
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn button_motion_bit_maps_to_the_x11_mask() {
            let mapped = event_mask_from_generic(EventMaskBits::BUTTON_MOTION.bits());
            assert!(mapped.contains(EventMask::BUTTON_MOTION));
            assert!(!mapped.contains(EventMask::POINTER_MOTION));
        }
    }
}

mod color {
    use crate::backend::api::ColorAllocator;
    use crate::backend::common_define::{ArgbColor, ColorScheme, Pixel, SchemeType};
    use crate::backend::error::BackendError;
    use std::collections::HashMap;
    use std::sync::Arc;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::Colormap;

    pub(super) struct X11ColorAllocator<C: Connection> {
        conn: Arc<C>,
        colormap: Colormap,

        pixel_cache: HashMap<u32, Pixel>,
        schemes: HashMap<SchemeType, ColorScheme>,
    }

    impl<C: Connection> X11ColorAllocator<C> {
        pub(super) fn new(conn: Arc<C>, colormap: Colormap) -> Self {
            Self {
                conn,
                colormap,
                pixel_cache: HashMap::new(),
                schemes: HashMap::new(),
            }
        }

        fn ensure_pixel(&mut self, color: ArgbColor) -> Result<Pixel, BackendError> {
            if let Some(p) = self.pixel_cache.get(&color.value).copied() {
                return Ok(p);
            }
            let (_, r, g, b) = color.components();
            let pix = self.alloc_rgb(r, g, b)?;
            self.pixel_cache.insert(color.value, pix);
            Ok(pix)
        }

        fn alloc_rgb(&mut self, r: u8, g: u8, b: u8) -> Result<Pixel, BackendError> {
            use x11rb::protocol::xproto::ConnectionExt;
            let reply = (*self.conn)
                .alloc_color(
                    self.colormap,
                    (r as u16) << 8,
                    (g as u16) << 8,
                    (b as u16) << 8,
                )?
                .reply()?;
            Ok(Pixel(reply.pixel))
        }

        fn free_pixels(&mut self, pixels: &[Pixel]) -> Result<(), BackendError> {
            if pixels.is_empty() {
                return Ok(());
            }
            use x11rb::protocol::xproto::ConnectionExt;
            let raw: Vec<u32> = pixels.iter().map(|p| p.0).collect();
            (*self.conn).free_colors(self.colormap, 0, &raw)?;
            Ok(())
        }
    }

    impl<C: Connection + Send + Sync + 'static> ColorAllocator for X11ColorAllocator<C> {
        fn set_scheme(&mut self, t: SchemeType, s: ColorScheme) {
            self.schemes.insert(t, s);
        }

        fn get_border_pixel_of(&mut self, t: SchemeType) -> Result<Pixel, BackendError> {
            let s = self
                .schemes
                .get(&t)
                .ok_or(BackendError::NotFound("scheme not found"))?
                .clone();
            self.ensure_pixel(s.border)
        }

        fn allocate_schemes_pixels(&mut self) -> Result<(), BackendError> {
            let mut colors: Vec<ArgbColor> = Vec::new();
            for s in self.schemes.values() {
                colors.push(s.fg);
                colors.push(s.bg);
                colors.push(s.border);
            }
            colors.sort_by_key(|c| c.value);
            colors.dedup();
            for c in colors {
                let _ = self.ensure_pixel(c)?;
            }
            Ok(())
        }

        fn free_all_theme_pixels(&mut self) -> Result<(), BackendError> {
            if self.pixel_cache.is_empty() {
                return Ok(());
            }
            let pixels: Vec<Pixel> = self.pixel_cache.values().copied().collect();
            self.free_pixels(&pixels)?;
            self.pixel_cache.clear();
            Ok(())
        }
    }
}

mod cursor {
    use super::ids::X11IdRegistry;
    use crate::backend::api::CursorProvider;
    use crate::backend::common_define::{CursorHandle, StdCursorKind, WindowId};
    use crate::backend::error::BackendError;
    use crate::backend::xcursor_theme::{ResolvedCursor, XcursorImages};
    use std::collections::HashMap;
    use std::sync::Arc;
    use x11rb::connection::Connection;
    use x11rb::protocol::render::{
        self, ConnectionExt as RenderConnectionExt, PictType, Pictformat,
    };
    use x11rb::protocol::xproto::*;

    #[allow(dead_code)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(super) enum X11StdCursor {
        XCursor = 0,
        Arrow = 2,
        BasedArrowDown = 4,
        BasedArrowUp = 6,
        Boat = 8,
        Bogosity = 10,
        BottomLeftCorner = 12,
        BottomRightCorner = 14,
        BottomSide = 16,
        BottomTee = 18,
        BoxSpiral = 20,
        CenterPtr = 22,
        Circle = 24,
        Clock = 26,
        CoffeeMug = 28,
        Cross = 30,
        CrossReverse = 32,
        Crosshair = 34,
        DiamondCross = 36,
        Dot = 38,
        Dotbox = 40,
        DoubleArrow = 42,
        DraftLarge = 44,
        DraftSmall = 46,
        DrapedBox = 48,
        Exchange = 50,
        Fleur = 52,
        Gobbler = 54,
        Gumby = 56,
        Hand1 = 58,
        Hand2 = 60,
        Heart = 62,
        Icon = 64,
        IronCross = 66,
        LeftPtr = 68,
        LeftSide = 70,
        LeftTee = 72,
        Leftbutton = 74,
        LlAngle = 76,
        LrAngle = 78,
        Man = 80,
        Middlebutton = 82,
        Mouse = 84,
        Pencil = 86,
        Pirate = 88,
        Plus = 90,
        QuestionArrow = 92,
        RightPtr = 94,
        RightSide = 96,
        RightTee = 98,
        Rightbutton = 100,
        RtlLogo = 102,
        Sailboat = 104,
        SbDownArrow = 106,
        SbHDoubleArrow = 108,
        SbLeftArrow = 110,
        SbRightArrow = 112,
        SbUpArrow = 114,
        SbVDoubleArrow = 116,
        Shuttle = 118,
        Sizing = 120,
        Spider = 122,
        Spraycan = 124,
        Star = 126,
        Target = 128,
        Tcross = 130,
        TopLeftArrow = 132,
        TopLeftCorner = 134,
        TopRightCorner = 136,
        TopSide = 138,
        TopTee = 140,
        Trek = 142,
        UlAngle = 144,
        Umbrella = 146,
        UrAngle = 148,
        Watch = 150,
        Xterm = 152,
    }

    impl X11StdCursor {
        pub(super) fn create(
            &self,
            conn: &impl Connection,
            font: Font,
        ) -> Result<Cursor, BackendError> {
            let cursor_id = conn.generate_id()?;
            let glyph = *self as u16;
            conn.create_glyph_cursor(
                cursor_id,
                font,
                font,
                glyph,
                glyph + 1,
                0,
                0,
                0, // 
                65535,
                65535,
                65535, // 
            )?;
            Ok(cursor_id)
        }

        #[allow(dead_code)]
        pub(super) fn create_colored(
            &self,
            conn: &impl Connection,
            font: Font,
            fg_r: u16,
            fg_g: u16,
            fg_b: u16,
            bg_r: u16,
            bg_g: u16,
            bg_b: u16,
        ) -> Result<Cursor, BackendError> {
            let cursor_id = conn.generate_id()?;
            let glyph = *self as u16;
            conn.create_glyph_cursor(
                cursor_id,
                font,
                font,
                glyph,
                glyph + 1,
                fg_r,
                fg_g,
                fg_b,
                bg_r,
                bg_g,
                bg_b,
            )?;
            Ok(cursor_id)
        }

        #[allow(dead_code)]
        pub(super) fn description(&self) -> &'static str {
            match self {
                Self::XCursor => "Default X cursor",
                Self::Arrow => "Standard arrow",
                Self::BasedArrowDown => "Down arrow",
                Self::BasedArrowUp => "Up arrow",
                Self::Boat => "Boat shape",
                Self::Bogosity => "Error/invalid indicator",
                Self::BottomLeftCorner => "Bottom-left corner resize",
                Self::BottomRightCorner => "Bottom-right corner resize",
                Self::BottomSide => "Bottom side resize",
                Self::BottomTee => "Bottom T shape",
                Self::BoxSpiral => "Box spiral",
                Self::CenterPtr => "Center pointer",
                Self::Circle => "Circle",
                Self::Clock => "Clock/waiting",
                Self::CoffeeMug => "Coffee mug",
                Self::Cross => "Cross",
                Self::CrossReverse => "Reverse cross",
                Self::Crosshair => "Crosshair",
                Self::DiamondCross => "Diamond cross",
                Self::Dot => "Dot",
                Self::Dotbox => "Dotted box",
                Self::DoubleArrow => "Double arrow",
                Self::DraftLarge => "Large draft",
                Self::DraftSmall => "Small draft",
                Self::DrapedBox => "Draped box",
                Self::Exchange => "Exchange",
                Self::Fleur => "Four-way move",
                Self::Gobbler => "Pac-man",
                Self::Gumby => "Gumby character",
                Self::Hand1 => "Hand pointer 1",
                Self::Hand2 => "Hand pointer 2",
                Self::Heart => "Heart shape",
                Self::Icon => "Icon",
                Self::IronCross => "Iron cross",
                Self::LeftPtr => "Left pointer (standard)",
                Self::LeftSide => "Left side resize",
                Self::LeftTee => "Left T shape",
                Self::Leftbutton => "Left button",
                Self::LlAngle => "Lower-left angle",
                Self::LrAngle => "Lower-right angle",
                Self::Man => "Man figure",
                Self::Middlebutton => "Middle button",
                Self::Mouse => "Mouse",
                Self::Pencil => "Pencil",
                Self::Pirate => "Pirate",
                Self::Plus => "Plus sign",
                Self::QuestionArrow => "Question arrow",
                Self::RightPtr => "Right pointer",
                Self::RightSide => "Right side resize",
                Self::RightTee => "Right T shape",
                Self::Rightbutton => "Right button",
                Self::RtlLogo => "RTL logo",
                Self::Sailboat => "Sailboat",
                Self::SbDownArrow => "Scrollbar down arrow",
                Self::SbHDoubleArrow => "Horizontal double arrow",
                Self::SbLeftArrow => "Scrollbar left arrow",
                Self::SbRightArrow => "Scrollbar right arrow",
                Self::SbUpArrow => "Scrollbar up arrow",
                Self::SbVDoubleArrow => "Vertical double arrow",
                Self::Shuttle => "Shuttle",
                Self::Sizing => "Sizing",
                Self::Spider => "Spider",
                Self::Spraycan => "Spray can",
                Self::Star => "Star",
                Self::Target => "Target",
                Self::Tcross => "T cross",
                Self::TopLeftArrow => "Top-left arrow",
                Self::TopLeftCorner => "Top-left corner resize",
                Self::TopRightCorner => "Top-right corner resize",
                Self::TopSide => "Top side resize",
                Self::TopTee => "Top T shape",
                Self::Trek => "Star Trek",
                Self::UlAngle => "Upper-left angle",
                Self::Umbrella => "Umbrella",
                Self::UrAngle => "Upper-right angle",
                Self::Watch => "Watch/waiting",
                Self::Xterm => "Text cursor",
            }
        }

        #[allow(dead_code)]
        pub(super) fn common_cursors() -> &'static [X11StdCursor] {
            &[
                Self::LeftPtr,           // 
                Self::Hand1,             // 
                Self::Xterm,             // 
                Self::Watch,             // 
                Self::Crosshair,         // 
                Self::Fleur,             // 
                Self::SbHDoubleArrow,    // 
                Self::SbVDoubleArrow,    // 
                Self::TopLeftCorner,     // 
                Self::TopRightCorner,    // 
                Self::BottomLeftCorner,  // 
                Self::BottomRightCorner, // 
                Self::Sizing,            // 
            ]
        }

        #[allow(dead_code)]
        pub(super) fn all_cursors() -> &'static [X11StdCursor] {
            &[
                Self::XCursor,
                Self::Arrow,
                Self::BasedArrowDown,
                Self::BasedArrowUp,
                Self::Boat,
                Self::Bogosity,
                Self::BottomLeftCorner,
                Self::BottomRightCorner,
                Self::BottomSide,
                Self::BottomTee,
                Self::BoxSpiral,
                Self::CenterPtr,
                Self::Circle,
                Self::Clock,
                Self::CoffeeMug,
                Self::Cross,
                Self::CrossReverse,
                Self::Crosshair,
                Self::DiamondCross,
                Self::Dot,
                Self::Dotbox,
                Self::DoubleArrow,
                Self::DraftLarge,
                Self::DraftSmall,
                Self::DrapedBox,
                Self::Exchange,
                Self::Fleur,
                Self::Gobbler,
                Self::Gumby,
                Self::Hand1,
                Self::Hand2,
                Self::Heart,
                Self::Icon,
                Self::IronCross,
                Self::LeftPtr,
                Self::LeftSide,
                Self::LeftTee,
                Self::Leftbutton,
                Self::LlAngle,
                Self::LrAngle,
                Self::Man,
                Self::Middlebutton,
                Self::Mouse,
                Self::Pencil,
                Self::Pirate,
                Self::Plus,
                Self::QuestionArrow,
                Self::RightPtr,
                Self::RightSide,
                Self::RightTee,
                Self::Rightbutton,
                Self::RtlLogo,
                Self::Sailboat,
                Self::SbDownArrow,
                Self::SbHDoubleArrow,
                Self::SbLeftArrow,
                Self::SbRightArrow,
                Self::SbUpArrow,
                Self::SbVDoubleArrow,
                Self::Shuttle,
                Self::Sizing,
                Self::Spider,
                Self::Spraycan,
                Self::Star,
                Self::Target,
                Self::Tcross,
                Self::TopLeftArrow,
                Self::TopLeftCorner,
                Self::TopRightCorner,
                Self::TopSide,
                Self::TopTee,
                Self::Trek,
                Self::UlAngle,
                Self::Umbrella,
                Self::UrAngle,
                Self::Watch,
                Self::Xterm,
            ]
        }
    }

    pub(super) struct X11CursorProvider<C: Connection> {
        conn: Arc<C>,
        /// A drawable on the target screen used to allocate the ARGB pixmaps.
        root: u32,
        /// Legacy core "cursor" font, used as a fallback when the Xcursor theme
        /// has no image for a given kind (or RENDER is unavailable).
        cursor_font: Font,
        /// XRENDER a8r8g8b8 picture format id; `None` disables themed cursors.
        argb_format: Option<Pictformat>,
        /// Whether the server's image byte order is LSB-first (the common case).
        lsb_first: bool,
        /// Live Xcursor theme/size loader shared with the other backends.
        images: XcursorImages,
        cache: HashMap<StdCursorKind, Cursor>,
        ids: X11IdRegistry,
    }

    impl<C: Connection> X11CursorProvider<C> {
        pub(super) fn new(
            conn: Arc<C>,
            root: u32,
            ids: X11IdRegistry,
        ) -> Result<Self, BackendError> {
            use x11rb::protocol::xproto::ConnectionExt;
            let font = conn.generate_id()?;
            conn.open_font(font, b"cursor")?;
            let lsb_first = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
            let argb_format = Self::query_argb_format(&*conn);
            if argb_format.is_none() {
                log::info!(
                    "[cursor] XRENDER ARGB32 format unavailable; using legacy glyph cursors"
                );
            }
            let images = XcursorImages::from_config();
            log::info!(
                "[cursor] x11rb theme={:?} size={}px",
                images.theme_name(),
                images.size()
            );
            Ok(Self {
                conn,
                root,
                cursor_font: font,
                argb_format,
                lsb_first,
                images,
                cache: HashMap::new(),
                ids,
            })
        }

        /// Locate the standard a8r8g8b8 (premultiplied) picture format, if the
        /// RENDER extension is present.
        fn query_argb_format(conn: &C) -> Option<Pictformat> {
            let reply = conn.render_query_pict_formats().ok()?.reply().ok()?;
            reply
                .formats
                .iter()
                .find(|f| {
                    f.type_ == PictType::DIRECT
                        && f.depth == 32
                        && f.direct.alpha_mask == 0xff
                        && f.direct.alpha_shift == 24
                        && f.direct.red_shift == 16
                        && f.direct.green_shift == 8
                        && f.direct.blue_shift == 0
                })
                .map(|f| f.id)
        }

        /// Build a themed ARGB cursor for `kind`, or `None` to fall back to the
        /// glyph font (no RENDER, no theme image, or an upload error).
        fn build_themed_cursor(&mut self, kind: StdCursorKind) -> Option<Cursor> {
            let format = self.argb_format?;
            let img = self.images.resolve(kind, 1)?;
            match self.upload_cursor(format, &img) {
                Ok(cursor) => Some(cursor),
                Err(e) => {
                    log::warn!(
                        "[cursor] themed upload failed for {kind:?}: {e}; using glyph fallback"
                    );
                    None
                }
            }
        }

        /// Upload a resolved ARGB image as an XRENDER cursor and return its id.
        fn upload_cursor(
            &self,
            format: Pictformat,
            img: &ResolvedCursor,
        ) -> Result<Cursor, BackendError> {
            use x11rb::protocol::xproto::ConnectionExt;
            let conn = &*self.conn;
            let w = img.width as u16;
            let h = img.height as u16;

            // The image is little-endian ARGB ([B,G,R,A]); on an MSB-first
            // server each pixel must be byte-reversed to [A,R,G,B].
            let data: std::borrow::Cow<'_, [u8]> = if self.lsb_first {
                std::borrow::Cow::Borrowed(&img.pixels_argb_le)
            } else {
                let mut swapped = img.pixels_argb_le.clone();
                for px in swapped.chunks_exact_mut(4) {
                    px.reverse();
                }
                std::borrow::Cow::Owned(swapped)
            };

            let pixmap = conn.generate_id()?;
            conn.create_pixmap(32, pixmap, self.root, w, h)?;

            let gc = conn.generate_id()?;
            conn.create_gc(gc, pixmap, &CreateGCAux::new())?;
            conn.put_image(ImageFormat::Z_PIXMAP, pixmap, gc, w, h, 0, 0, 0, 32, &data)?;
            conn.free_gc(gc)?;

            let picture = conn.generate_id()?;
            conn.render_create_picture(picture, pixmap, format, &render::CreatePictureAux::new())?;

            let cursor = conn.generate_id()?;
            conn.render_create_cursor(cursor, picture, img.xhot as u16, img.yhot as u16)?;

            conn.render_free_picture(picture)?;
            conn.free_pixmap(pixmap)?;
            Ok(cursor)
        }

        fn map_kind(kind: StdCursorKind) -> X11StdCursor {
            match kind {
                StdCursorKind::LeftPtr => X11StdCursor::LeftPtr,
                StdCursorKind::Hand => X11StdCursor::Hand1,
                StdCursorKind::XTerm => X11StdCursor::Xterm,
                StdCursorKind::Watch => X11StdCursor::Watch,
                StdCursorKind::Crosshair => X11StdCursor::Crosshair,
                StdCursorKind::Fleur => X11StdCursor::Fleur,
                StdCursorKind::HDoubleArrow => X11StdCursor::SbHDoubleArrow,
                StdCursorKind::VDoubleArrow => X11StdCursor::SbVDoubleArrow,
                StdCursorKind::TopLeftCorner => X11StdCursor::TopLeftCorner,
                StdCursorKind::TopRightCorner => X11StdCursor::TopRightCorner,
                StdCursorKind::BottomLeftCorner => X11StdCursor::BottomLeftCorner,
                StdCursorKind::BottomRightCorner => X11StdCursor::BottomRightCorner,
                StdCursorKind::Sizing => X11StdCursor::Sizing,
            }
        }
    }

    impl<C: Connection + Send + Sync + 'static> CursorProvider for X11CursorProvider<C> {
        fn preload_common(&mut self) -> Result<(), BackendError> {
            for kind in [
                StdCursorKind::LeftPtr,
                StdCursorKind::Hand,
                StdCursorKind::XTerm,
                StdCursorKind::Watch,
                StdCursorKind::Crosshair,
                StdCursorKind::Fleur,
                StdCursorKind::HDoubleArrow,
                StdCursorKind::VDoubleArrow,
                StdCursorKind::TopLeftCorner,
                StdCursorKind::TopRightCorner,
                StdCursorKind::BottomLeftCorner,
                StdCursorKind::BottomRightCorner,
                StdCursorKind::Sizing,
            ] {
                let _ = self.get(kind)?;
            }
            Ok(())
        }

        fn get(&mut self, kind: StdCursorKind) -> Result<CursorHandle, BackendError> {
            if let Some(&c) = self.cache.get(&kind) {
                return Ok(CursorHandle(c as u64));
            }
            let cursor = match self.build_themed_cursor(kind) {
                Some(c) => c,
                None => Self::map_kind(kind).create(&*self.conn, self.cursor_font)?,
            };
            self.cache.insert(kind, cursor);
            Ok(CursorHandle(cursor as u64))
        }

        fn reload_theme(&mut self) -> Result<bool, BackendError> {
            use x11rb::protocol::xproto::ConnectionExt;
            if !self.images.reload_from_config() {
                return Ok(false);
            }
            // Drop cursors built from the previous theme/size; they are rebuilt
            // lazily on the next get(). Freeing a cursor still installed on a
            // window is safe — the server keeps displaying it until replaced.
            for &cursor in self.cache.values() {
                let _ = (*self.conn).free_cursor(cursor);
            }
            self.cache.clear();
            log::info!(
                "[cursor] x11rb reloaded theme={:?} size={}px",
                self.images.theme_name(),
                self.images.size()
            );
            Ok(true)
        }

        fn apply(&mut self, window: WindowId, kind: StdCursorKind) -> Result<(), BackendError> {
            use x11rb::protocol::xproto::ConnectionExt;
            let c = match self.get(kind) {
                Ok(h) => h.0 as u32,
                Err(e) => return Err(e),
            };
            (*self.conn).change_window_attributes(
                self.ids.x11(window)?,
                &ChangeWindowAttributesAux::new().cursor(c),
            )?;
            Ok(())
        }

        fn cleanup(&mut self) -> Result<(), BackendError> {
            use x11rb::protocol::xproto::ConnectionExt;
            for &cursor in self.cache.values() {
                let _ = (*self.conn).free_cursor(cursor);
            }
            let _ = (*self.conn).close_font(self.cursor_font);
            Ok(())
        }
    }
}

mod event_source {
    use super::PointerEventDrain;
    use std::collections::VecDeque;
    use std::os::unix::io::{AsRawFd, BorrowedFd};
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };
    use x11rb::errors::ConnectionError;
    use x11rb::protocol::{ErrorKind, Event as XEvent, xproto};
    use x11rb::rust_connection::RustConnection;
    use x11rb::x11_utils::X11Error;

    use super::ids::X11IdRegistry;
    use crate::backend::api::{BackendEvent, NetWmAction, NetWmState};
    use crate::backend::api::{HitTarget, NotifyMode};
    use crate::backend::error::BackendError;
    use crate::backend::x11::wm::key_repeat::{ClassicKeyRepeat, KeyIdentity, RawKeyEvent};
    use crate::backend::x11::wm::managed_unmap::{ManagedUnmapDisposition, SharedManagedUnmaps};
    use crate::backend::x11::wm::map_notify::{MapNotification, MapNotifications};
    use crate::backend::x11::wm::pointer_motion::coalesce_pointer_motion;
    use crate::backend::x11::wm::title_updates::{TitleUpdates, title_key};
    use crate::backend::x11::wm::{
        ClientMessageAtoms, ClientMessageKind, PropertyKindAtoms, ProtocolErrorClass,
        classify_client_message, expand_net_wm_state_requests, forwards_property_notify,
        net_wm_state_from_atom, property_kind_from_atom, protocol_error_log_level,
        stack_mode_from_index, unclassified_client_message_event,
        window_changes_from_configure_request_parts,
    };
    use crate::backend::x11rb::Atoms;
    use crate::sync_ext::MutexExt;

    use calloop::{EventSource, Interest, Mode, Poll, PostAction, Readiness, Token, TokenFactory};

    /// Bound both raw x11rb polling and mapped-event dispatch so a continuous
    /// producer cannot monopolize one calloop iteration.  A level-readable fd
    /// or before_sleep's synthetic readiness resumes the remaining queue.
    const X11_EVENT_RAW_POLL_LIMIT: usize = 64;
    const X11_EVENT_DISPATCH_LIMIT: usize = 64;

    fn is_background_event_window(root_x11: u32, overlay: u32, event_window: u32) -> bool {
        event_window == root_x11 || (overlay != 0 && overlay == event_window)
    }

    /// Classify before mapping: even an otherwise ignored event breaks the
    /// adjacency required by classic X11 release/press autorepeat.
    fn raw_key_event(event: &XEvent) -> RawKeyEvent {
        let identity = |event: &xproto::KeyPressEvent| KeyIdentity {
            keycode: event.detail,
            time: event.time,
            event: event.event,
            root: event.root,
            synthetic: event.response_type & 0x80 != 0,
        };
        match event {
            XEvent::KeyPress(event) => RawKeyEvent::Press(identity(event)),
            XEvent::KeyRelease(event) => RawKeyEvent::Release(identity(event)),
            _ => RawKeyEvent::Other,
        }
    }

    fn raw_map_notification(event: &XEvent) -> Option<MapNotification> {
        let XEvent::MapNotify(event) = event else {
            return None;
        };
        Some(MapNotification {
            window: event.window,
            delivery: event.event,
            sequence: event.sequence,
            override_redirect: event.override_redirect,
            synthetic: event.response_type & 0x80 != 0,
        })
    }

    #[derive(Debug, PartialEq, Eq)]
    enum X11RawPoll<T> {
        Event(T),
        Ignored,
        Empty,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum X11BoundedPoll<T> {
        Event(T),
        Empty,
        BudgetExhausted,
    }

    /// Poll raw events until one maps, the queue is empty, or this dispatch's
    /// raw-attempt budget is spent.  Ignored events consume budget as well;
    /// otherwise an endless stream of unmapped extension events can starve
    /// timers just as effectively as mapped events can.
    fn poll_mapped_event_with_budget<T, E>(
        raw_attempts_remaining: &mut usize,
        mut poll_raw: impl FnMut() -> Result<X11RawPoll<T>, E>,
    ) -> Result<X11BoundedPoll<T>, E> {
        while *raw_attempts_remaining > 0 {
            *raw_attempts_remaining -= 1;
            match poll_raw()? {
                X11RawPoll::Event(event) => return Ok(X11BoundedPoll::Event(event)),
                X11RawPoll::Ignored => {}
                X11RawPoll::Empty => return Ok(X11BoundedPoll::Empty),
            }
        }

        Ok(X11BoundedPoll::BudgetExhausted)
    }

    /// The log level for an asynchronous X protocol error, graded by the
    /// rule the xcb transport shares; see [`protocol_error_log_level`].
    fn async_protocol_error_level(error: &X11Error) -> log::Level {
        let class = match error.error_kind {
            ErrorKind::Window => ProtocolErrorClass::Window,
            ErrorKind::Drawable => ProtocolErrorClass::Drawable,
            ErrorKind::Pixmap => ProtocolErrorClass::Pixmap,
            ErrorKind::DamageBadDamage => ProtocolErrorClass::Damage,
            ErrorKind::Match => ProtocolErrorClass::Match,
            _ => ProtocolErrorClass::Other,
        };
        protocol_error_log_level(class, error.major_opcode)
    }

    pub(super) struct X11EventSource {
        conn: Arc<RustConnection>,
        pub(super) xkb_keyboard: Option<u8>,
        atoms: Atoms,
        root_x11: u32,
        overlay_x11: Arc<AtomicU32>,
        ids: X11IdRegistry,
        managed_unmaps: SharedManagedUnmaps,
        pointer_drain: Arc<PointerEventDrain>,
        key_repeat: ClassicKeyRepeat,
        map_notifications: MapNotifications,
        title_updates: TitleUpdates<(BackendEvent, bool)>,
        // Events produced beyond the single one returned by map_event (e.g. a
        // _NET_WM_STATE ClientMessage carrying two state atoms). Drained first.
        // The bool retains a raw motion's left-button bit across before_sleep
        // prefetch, before conversion discards its X11 state field.
        pending: VecDeque<(BackendEvent, bool)>,
        // Token used to turn an event already buffered inside x11rb into a
        // synthetic calloop readiness notification before the loop sleeps.
        wake_token: Option<Token>,
    }

    impl X11EventSource {
        pub(super) fn new(
            conn: Arc<RustConnection>,
            atoms: Atoms,
            root_x11: u32,
            overlay_x11: Arc<AtomicU32>,
            ids: X11IdRegistry,
            managed_unmaps: SharedManagedUnmaps,
            pointer_drain: Arc<PointerEventDrain>,
        ) -> Self {
            Self {
                conn,
                xkb_keyboard: None,
                atoms,
                root_x11,
                overlay_x11,
                ids,
                managed_unmaps,
                pointer_drain,
                key_repeat: ClassicKeyRepeat::default(),
                map_notifications: MapNotifications::new(root_x11),
                title_updates: TitleUpdates::default(),
                pending: VecDeque::new(),
                wake_token: None,
            }
        }

        fn hit_target_from_pointer_event(&self, event_window: u32, child: u32) -> HitTarget {
            let overlay = self.overlay_x11.load(Ordering::Acquire);
            let event_is_background =
                is_background_event_window(self.root_x11, overlay, event_window);
            if event_is_background && child != 0 && (overlay == 0 || overlay != child) {
                HitTarget::Surface(self.ids.intern(child))
            } else if event_is_background {
                HitTarget::Background { output: None }
            } else {
                HitTarget::Surface(self.ids.intern(event_window))
            }
        }

        fn property_kind_atoms(&self) -> PropertyKindAtoms<u32> {
            PropertyKindAtoms {
                wm_transient_for: self.atoms.WM_TRANSIENT_FOR,
                wm_normal_hints: u32::from(xproto::AtomEnum::WM_NORMAL_HINTS),
                wm_hints: u32::from(xproto::AtomEnum::WM_HINTS),
                wm_name: u32::from(xproto::AtomEnum::WM_NAME),
                net_wm_name: self.atoms._NET_WM_NAME,
                wm_class: u32::from(xproto::AtomEnum::WM_CLASS),
                net_wm_window_type: self.atoms._NET_WM_WINDOW_TYPE,
                wm_protocols: self.atoms.WM_PROTOCOLS,
                net_wm_strut: self.atoms._NET_WM_STRUT,
                net_wm_strut_partial: self.atoms._NET_WM_STRUT_PARTIAL,
                motif_wm_hints: self.atoms._MOTIF_WM_HINTS,
                gtk_frame_extents: self.atoms._GTK_FRAME_EXTENTS,
                net_wm_bypass_compositor: self.atoms._NET_WM_BYPASS_COMPOSITOR,
                jwm_remote_capture_owner: self.atoms._JWM_REMOTE_CAPTURE_OWNER,
                net_wm_opaque_region: self.atoms._NET_WM_OPAQUE_REGION,
                net_wm_icon: self.atoms._NET_WM_ICON,
                net_wm_user_time: self.atoms._NET_WM_USER_TIME,
            }
        }

        fn client_message_atoms(&self) -> ClientMessageAtoms<u32> {
            ClientMessageAtoms {
                net_wm_state: self.atoms._NET_WM_STATE,
                net_active_window: self.atoms._NET_ACTIVE_WINDOW,
                net_close_window: self.atoms._NET_CLOSE_WINDOW,
                net_wm_moveresize: self.atoms._NET_WM_MOVERESIZE,
                wm_protocols: self.atoms.WM_PROTOCOLS,
                net_wm_ping: self.atoms._NET_WM_PING,
                wm_change_state: self.atoms.WM_CHANGE_STATE,
            }
        }

        fn atom_to_net_wm_state(&self, atom: u32) -> Option<NetWmState> {
            net_wm_state_from_atom(atom, self.net_wm_state_atoms())
        }

        fn net_wm_state_atoms(&self) -> crate::backend::x11::wm::NetWmStateAtoms<u32> {
            crate::backend::x11::wm::NetWmStateAtoms {
                fullscreen: self.atoms._NET_WM_STATE_FULLSCREEN,
                maximized_vert: self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
                maximized_horz: self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                hidden: self.atoms._NET_WM_STATE_HIDDEN,
                above: self.atoms._NET_WM_STATE_ABOVE,
                below: self.atoms._NET_WM_STATE_BELOW,
                demands_attention: self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                sticky: self.atoms._NET_WM_STATE_STICKY,
                skip_taskbar: self.atoms._NET_WM_STATE_SKIP_TASKBAR,
                skip_pager: self.atoms._NET_WM_STATE_SKIP_PAGER,
            }
        }

        fn map_event(&mut self, ev: XEvent) -> Option<BackendEvent> {
            let repeat = self.key_repeat.observe(raw_key_event(&ev));
            if self.map_notifications.duplicate(raw_map_notification(&ev)) {
                return None;
            }
            match ev {
                XEvent::ButtonPress(e) => {
                    log::debug!(
                        "[X11] ButtonPress: event=0x{:x} child=0x{:x} root=0x{:x} root_xy=({},{}) detail={}",
                        e.event,
                        e.child,
                        self.root_x11,
                        e.root_x,
                        e.root_y,
                        e.detail
                    );
                    Some(BackendEvent::ButtonPress {
                        target: self.hit_target_from_pointer_event(e.event, e.child),
                        state: e.state.bits(),
                        detail: e.detail,
                        time: e.time,
                        root_x: e.root_x as f64,
                        root_y: e.root_y as f64,
                    })
                }
                XEvent::MotionNotify(e) => Some(BackendEvent::MotionNotify {
                    target: self.hit_target_from_pointer_event(e.event, e.child),
                    root_x: e.root_x as f64,
                    root_y: e.root_y as f64,
                    time: e.time,
                }),
                XEvent::ButtonRelease(e) => Some(BackendEvent::ButtonRelease {
                    target: self.hit_target_from_pointer_event(e.event, e.child),
                    detail: e.detail,
                    time: e.time,
                    root_x: e.root_x as f64,
                    root_y: e.root_y as f64,
                }),
                XEvent::RandrScreenChangeNotify(_) => Some(BackendEvent::ScreenLayoutChanged),
                XEvent::RandrNotify(_) => Some(BackendEvent::ScreenLayoutChanged),
                XEvent::KeyPress(e) => Some(BackendEvent::KeyPress {
                    repeat,
                    keycode: e.detail,
                    state: e.state.bits(),
                    time: e.time,
                }),
                XEvent::KeyRelease(e) => Some(BackendEvent::KeyRelease {
                    keycode: e.detail,
                    state_after: None,
                    time: e.time,
                }),
                XEvent::MapRequest(e) => {
                    Some(BackendEvent::WindowCreated(self.ids.intern(e.window)))
                }
                XEvent::MapNotify(e) => Some(BackendEvent::WindowMapped(self.ids.intern(e.window))),
                XEvent::UnmapNotify(e) => match self.managed_unmaps.lock_safe().classify(
                    self.root_x11,
                    e.window,
                    e.event,
                    e.sequence,
                    e.response_type & 0x80 != 0,
                    e.from_configure,
                ) {
                    ManagedUnmapDisposition::ManagerOwned(reason) => {
                        Some(BackendEvent::WindowManagerUnmapped {
                            window: self.ids.intern(e.window),
                            reason,
                        })
                    }
                    ManagedUnmapDisposition::ManagerDuplicate => None,
                    ManagedUnmapDisposition::External => Some(BackendEvent::WindowUnmapped {
                        window: self.ids.intern(e.window),
                        from_configure: e.from_configure,
                    }),
                },
                XEvent::DestroyNotify(e) => {
                    if !self.ids.observe_native_loss_destroy(
                        e.window,
                        e.event == self.root_x11 || e.event == e.window,
                        e.response_type & 0x80 != 0,
                    ) {
                        return None;
                    }
                    self.managed_unmaps.lock_safe().clear(e.window);
                    // Keep the registry entry alive until the compositor,
                    // systray and JWM have all consumed this event.  In
                    // particular, compositor_event_ops resolves WindowId back
                    // to the raw X11 window while producing RemoveWindow.
                    Some(BackendEvent::WindowDestroyed(self.ids.intern(e.window)))
                }
                XEvent::ConfigureNotify(e) => Some(BackendEvent::WindowConfigured {
                    window: self.ids.intern(e.window),
                    x: e.x as i32,
                    y: e.y as i32,
                    width: e.width as u32,
                    height: e.height as u32,
                    border_width: e.border_width as u32,
                }),
                XEvent::EnterNotify(e) => {
                    let mode = match e.mode {
                        xproto::NotifyMode::NORMAL => NotifyMode::Normal,
                        xproto::NotifyMode::GRAB => NotifyMode::Grab,
                        xproto::NotifyMode::UNGRAB => NotifyMode::Ungrab,
                        _ => NotifyMode::Grab,
                    };
                    Some(BackendEvent::EnterNotify {
                        window: self.ids.intern(e.event),
                        subwindow: if e.child != 0 {
                            Some(self.ids.intern(e.child))
                        } else {
                            None
                        },
                        mode,
                        root_x: e.root_x as f64,
                        root_y: e.root_y as f64,
                    })
                }
                XEvent::LeaveNotify(e) => {
                    let mode = match e.mode {
                        xproto::NotifyMode::NORMAL => NotifyMode::Normal,
                        xproto::NotifyMode::GRAB => NotifyMode::Grab,
                        xproto::NotifyMode::UNGRAB => NotifyMode::Ungrab,
                        _ => NotifyMode::Grab,
                    };
                    Some(BackendEvent::LeaveNotify {
                        window: self.ids.intern(e.event),
                        mode,
                    })
                }
                XEvent::FocusIn(e) => Some(BackendEvent::FocusIn {
                    window: self.ids.intern(e.event),
                }),
                XEvent::FocusOut(e) => Some(BackendEvent::FocusOut {
                    window: self.ids.intern(e.event),
                }),
                XEvent::ConfigureRequest(e) => {
                    let changes = window_changes_from_configure_request_parts(
                        e.value_mask
                            .contains(xproto::ConfigWindow::X)
                            .then_some(e.x as i32),
                        e.value_mask
                            .contains(xproto::ConfigWindow::Y)
                            .then_some(e.y as i32),
                        e.value_mask
                            .contains(xproto::ConfigWindow::WIDTH)
                            .then_some(e.width as u32),
                        e.value_mask
                            .contains(xproto::ConfigWindow::HEIGHT)
                            .then_some(e.height as u32),
                        e.value_mask
                            .contains(xproto::ConfigWindow::BORDER_WIDTH)
                            .then_some(e.border_width as u32),
                        e.value_mask
                            .contains(xproto::ConfigWindow::SIBLING)
                            .then_some(self.ids.intern(e.sibling)),
                        e.value_mask
                            .contains(xproto::ConfigWindow::STACK_MODE)
                            .then(|| {
                                stack_mode_from_index(match e.stack_mode {
                                    xproto::StackMode::ABOVE => 0,
                                    xproto::StackMode::BELOW => 1,
                                    xproto::StackMode::TOP_IF => 2,
                                    xproto::StackMode::BOTTOM_IF => 3,
                                    xproto::StackMode::OPPOSITE => 4,
                                    _ => 255,
                                })
                            })
                            .flatten(),
                    );
                    Some(BackendEvent::ConfigureRequest {
                        window: self.ids.intern(e.window),
                        mask_bits: e.value_mask.bits(),
                        changes,
                    })
                }
                XEvent::PropertyNotify(e) => {
                    let kind = property_kind_from_atom(e.atom, self.property_kind_atoms());
                    if !forwards_property_notify(e.state == xproto::Property::DELETE.into(), kind) {
                        return None;
                    }
                    Some(BackendEvent::PropertyChanged {
                        window: self.ids.intern(e.window),
                        kind,
                    })
                }
                XEvent::ClientMessage(e) => {
                    // A ClientMessage names whatever XID its sender wrote into
                    // it, and no DestroyNotify ever evicts a window that never
                    // existed: interning here would let one client grow the
                    // id table without bound. A message about a window this
                    // backend has never seen cannot be acted on anyway, so it
                    // is dropped instead. (The tray selection window is
                    // interned when the selection is acquired.)
                    let window = self.ids.existing_window(e.window)?;
                    let data32 = e.data.as_data32();
                    let data = [
                        data32.first().copied().unwrap_or(0),
                        data32.get(1).copied().unwrap_or(0),
                        data32.get(2).copied().unwrap_or(0),
                        data32.get(3).copied().unwrap_or(0),
                        data32.get(4).copied().unwrap_or(0),
                    ];
                    match classify_client_message(
                        e.type_,
                        e.format,
                        data,
                        self.client_message_atoms(),
                    ) {
                        ClientMessageKind::WindowState {
                            action,
                            first,
                            second,
                            source,
                        } => {
                            let mut events = expand_net_wm_state_requests(
                                window,
                                action,
                                first,
                                second,
                                source,
                                |atom| self.atom_to_net_wm_state(atom),
                            );
                            if events.is_empty() {
                                Some(BackendEvent::ClientMessage {
                                    window,
                                    type_: e.type_,
                                    data,
                                    format: e.format,
                                })
                            } else {
                                for event in events.drain(1..) {
                                    self.pending.push_back((event, false));
                                }
                                events.into_iter().next()
                            }
                        }
                        ClientMessageKind::ActiveWindow => {
                            Some(BackendEvent::ActiveWindowMessage { window })
                        }
                        ClientMessageKind::CloseWindow => {
                            Some(BackendEvent::CloseWindowRequest { window })
                        }
                        ClientMessageKind::MoveResize { direction, button } => {
                            // Drop a request whose button is no longer (or was
                            // never) down: the drag would hold the pointer
                            // grab until some later click.
                            let mask = x11rb::protocol::xproto::ConnectionExt::query_pointer(
                                &*self.conn,
                                self.root_x11,
                            )
                            .ok()
                            .and_then(|cookie| cookie.reply().ok())
                            .map_or(0, |reply| reply.mask.bits() as u16);
                            crate::backend::x11::wm::moveresize_button_held(direction, button, mask)
                                .then_some(BackendEvent::MoveResizeRequest {
                                    window,
                                    direction,
                                    button,
                                })
                        }
                        // The pinged window travels in the payload, addressed
                        // to the root: resolve it the same non-allocating way.
                        ClientMessageKind::PingResponse { window } => self
                            .ids
                            .existing_window(window)
                            .map(|window| BackendEvent::PingResponse { window }),
                        // An iconify request is a minimise request; it reaches
                        // the window manager as the same state change a pager's
                        // `_NET_WM_STATE_HIDDEN` would, so both arrive at one
                        // handler.
                        ClientMessageKind::Iconify => Some(BackendEvent::WindowStateRequest {
                            window,
                            action: NetWmAction::Add,
                            state: NetWmState::Hidden,
                        }),
                        // A pager's desktop switch arrives here; see
                        // `unclassified_client_message_event`.
                        ClientMessageKind::Other => Some(unclassified_client_message_event(
                            window,
                            e.window == self.root_x11,
                            e.type_,
                            e.format,
                            data,
                            self.atoms._NET_CURRENT_DESKTOP,
                            crate::config::CONFIG.load().tags_length() as u32,
                        )),
                    }
                }
                XEvent::MappingNotify(_) if self.xkb_keyboard.is_none() => {
                    Some(BackendEvent::MappingNotify)
                }
                XEvent::XkbMapNotify(e) if self.xkb_keyboard == Some(e.device_id) => {
                    Some(BackendEvent::MappingNotify)
                }
                XEvent::XkbNewKeyboardNotify(e) if self.xkb_keyboard == Some(e.device_id) => {
                    Some(BackendEvent::MappingNotify)
                }
                XEvent::Expose(e) => Some(BackendEvent::Expose {
                    window: self.ids.intern(e.window),
                }),
                XEvent::DamageNotify(e) => Some(BackendEvent::DamageNotify {
                    drawable: self.ids.intern(e.drawable),
                }),
                XEvent::PresentCompleteNotify(e) => Some(BackendEvent::PresentComplete {
                    window: self.ids.intern(e.window),
                    serial: e.serial,
                    msc: e.msc,
                    ust: e.ust,
                }),
                XEvent::PresentIdleNotify(e) => Some(BackendEvent::PresentIdle {
                    window: self.ids.intern(e.window),
                    serial: e.serial,
                    pixmap: e.pixmap,
                }),
                XEvent::ShapeNotify(e) if e.shape_kind == x11rb::protocol::shape::SK::BOUNDING => {
                    Some(BackendEvent::ShapeChanged {
                        window: self.ids.intern(e.affected_window),
                        shaped: e.shaped,
                    })
                }
                // Unchecked requests report failure only here. Log it rather
                // than drop it, so a bad request leaves a trace to debug.
                XEvent::Error(error) => {
                    log::log!(
                        async_protocol_error_level(&error),
                        "X11 async protocol error (continuing): {:?} request={} major={} minor={} bad_value=0x{:x} sequence={}",
                        error.error_kind,
                        error.request_name.unwrap_or("unknown"),
                        error.major_opcode,
                        error.minor_opcode,
                        error.bad_value,
                        error.sequence
                    );
                    None
                }
                XEvent::Unknown(_) => None,
                _ => None,
            }
        }

        fn poll_event(
            &mut self,
            raw_attempts_remaining: &mut usize,
        ) -> Result<X11BoundedPoll<(BackendEvent, bool)>, ConnectionError> {
            if let Some(event) = self.pending.pop_front() {
                self.ids.remember_mapped_lifecycle(&event.0);
                return Ok(X11BoundedPoll::Event(event));
            }

            let result = poll_mapped_event_with_budget(
                raw_attempts_remaining,
                || -> Result<X11RawPoll<(BackendEvent, bool)>, ConnectionError> {
                    let Some(event) = self.ids.poll_resize_safe_raw(self.conn.as_ref())? else {
                        return Ok(X11RawPoll::Empty);
                    };
                    let key = match &event {
                        XEvent::PropertyNotify(event) => title_key(
                            event.window,
                            event.atom,
                            event.state == xproto::Property::NEW_VALUE,
                            event.response_type & 0x80 != 0,
                            self.atoms._NET_WM_NAME,
                            u32::from(xproto::AtomEnum::WM_NAME),
                        ),
                        _ => None,
                    };
                    let left_button_held = matches!(
                        &event,
                        XEvent::MotionNotify(motion) if motion.state.bits() & (1 << 8) != 0
                    );
                    let event = self.map_event(event).map(|event| (event, left_button_held));
                    let [previous, current] = self.title_updates.push(event, key);
                    Ok(match (previous, current) {
                        (Some(previous), Some(current)) => {
                            // Preserve lifecycle/ClientMessage order, including a
                            // secondary event already queued by map_event.
                            self.ids.remember_mapped_lifecycle(&current.0);
                            self.pending.push_front(current);
                            X11RawPoll::Event(previous)
                        }
                        (Some(event), None) | (None, Some(event)) => X11RawPoll::Event(event),
                        (None, None) => X11RawPoll::Ignored,
                    })
                },
            )?;
            let result = match result {
                X11BoundedPoll::Empty | X11BoundedPoll::BudgetExhausted => self
                    .title_updates
                    .finish()
                    .map(X11BoundedPoll::Event)
                    .unwrap_or(result),
                _ => result,
            };
            if let X11BoundedPoll::Event((event, _)) = &result {
                self.ids.remember_mapped_lifecycle(event);
            }
            Ok(result)
        }

        fn prefetch_before_sleep(&mut self) -> Result<bool, ConnectionError> {
            let mut raw_attempts_remaining = X11_EVENT_RAW_POLL_LIMIT;
            self.prefetch_with_budget(&mut raw_attempts_remaining)
        }

        fn prefetch_with_budget(
            &mut self,
            raw_attempts_remaining: &mut usize,
        ) -> Result<bool, ConnectionError> {
            if !self.pending.is_empty() {
                return Ok(true);
            }

            match self.poll_event(raw_attempts_remaining)? {
                X11BoundedPoll::Event(event) => {
                    // map_event may have appended the second half of a two-atom
                    // _NET_WM_STATE request.  Put the first event back at the
                    // front so dispatch order remains identical to socket reads.
                    self.pending.push_front(event);
                    Ok(true)
                }
                X11BoundedPoll::Empty => Ok(false),
                // We consumed only ignored raw events up to the fairness limit.
                // Ask calloop for an immediate bounded continuation rather than
                // either spinning here or sleeping on an already-drained fd.
                X11BoundedPoll::BudgetExhausted => Ok(true),
            }
        }
    }

    impl EventSource for X11EventSource {
        type Event = BackendEvent;
        type Metadata = ();
        type Ret = ();
        type Error = BackendError;

        const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true;

        fn process_events<F>(
            &mut self,
            _readiness: Readiness,
            _token: Token,
            mut callback: F,
        ) -> Result<PostAction, Self::Error>
        where
            F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
        {
            // Batch events and coalesce motion events for better performance
            let mut pending_motion: Option<BackendEvent> = None;
            let mut raw_attempts_remaining = X11_EVENT_RAW_POLL_LIMIT;

            for _ in 0..X11_EVENT_DISPATCH_LIMIT {
                match self.poll_event(&mut raw_attempts_remaining) {
                    Ok(X11BoundedPoll::Event((event, left_button_held))) => {
                        match &event {
                            BackendEvent::MotionNotify { .. } => {
                                // Hover still coalesces, but held-left excursions
                                // must survive or an out-and-back drag becomes a
                                // planet click. Raw/dispatch fairness stays bounded;
                                // rendering independently merges poses at 60 Hz.
                                for motion in coalesce_pointer_motion(
                                    &mut pending_motion,
                                    event,
                                    left_button_held,
                                )
                                .into_iter()
                                .flatten()
                                {
                                    callback(motion, &mut ());
                                }
                            }
                            _ => {
                                // For non-motion events, first flush any pending motion
                                if let Some(m) = pending_motion.take() {
                                    callback(m, &mut ());
                                }
                                let lifecycle = matches!(
                                    event,
                                    BackendEvent::WindowCreated(_)
                                        | BackendEvent::WindowMapped(_)
                                        | BackendEvent::WindowDestroyed(_)
                                        | BackendEvent::WindowUnmapped { .. }
                                        | BackendEvent::WindowManagerUnmapped { .. }
                                );
                                callback(event, &mut ());
                                if lifecycle {
                                    self.ids.finish_mapped_lifecycle();
                                }
                            }
                        }
                    }
                    Ok(X11BoundedPoll::Empty | X11BoundedPoll::BudgetExhausted) => break,
                    Err(e) => {
                        log::error!("X11 poll error: {:?}", e);
                        let err_msg = format!("X11 poll error: {}", e);
                        return Err(BackendError::from(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            err_msg,
                        )));
                    }
                }
            }
            // Flush coalesced motion both when the queue empties and when a
            // fairness budget ends the batch.
            if let Some(m) = pending_motion.take() {
                callback(m, &mut ());
            }
            // Motion callbacks can themselves perform round trips. Fence only
            // after rechecking with the remainder of this dispatch's raw budget.
            if self.pointer_drain.requested() {
                let empty = !self.prefetch_with_budget(&mut raw_attempts_remaining)?;
                if let Some(token) = self.pointer_drain.complete_if_empty(empty) {
                    callback(BackendEvent::PointerEventsDrained { token }, &mut ());
                }
            }
            Ok(PostAction::Continue)
        }

        fn before_sleep(&mut self) -> calloop::Result<Option<(Readiness, Token)>> {
            if !self
                .prefetch_before_sleep()
                .map_err(|error| calloop::Error::OtherError(Box::new(error)))?
                && !self.pointer_drain.requested()
            {
                return Ok(None);
            }

            let token = self.wake_token.ok_or(calloop::Error::InvalidToken)?;
            Ok(Some((Readiness::EMPTY, token)))
        }

        fn register(
            &mut self,
            poll: &mut Poll,
            token_factory: &mut TokenFactory,
        ) -> calloop::Result<()> {
            let raw_fd = self.conn.stream().as_raw_fd();
            let token = token_factory.token();
            self.wake_token = Some(token);
            unsafe {
                let fd = BorrowedFd::borrow_raw(raw_fd);
                poll.register(fd, Interest::READ, Mode::Level, token)
            }
        }

        fn reregister(
            &mut self,
            poll: &mut Poll,
            token_factory: &mut TokenFactory,
        ) -> calloop::Result<()> {
            let raw_fd = self.conn.stream().as_raw_fd();
            let token = token_factory.token();
            self.wake_token = Some(token);
            let fd = unsafe { BorrowedFd::borrow_raw(raw_fd) };
            poll.reregister(fd, Interest::READ, Mode::Level, token)
        }

        fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
            let raw_fd = self.conn.stream().as_raw_fd();
            let fd = unsafe { BorrowedFd::borrow_raw(raw_fd) };
            poll.unregister(fd)?;
            self.wake_token = None;
            Ok(())
        }
    }

    #[cfg(test)]
    mod key_repeat_tests {
        use super::{ClassicKeyRepeat, KeyIdentity, RawKeyEvent, XEvent, raw_key_event, xproto};

        fn key_event(press: bool, identity: KeyIdentity) -> XEvent {
            let event = xproto::KeyPressEvent {
                response_type: (if press { 2 } else { 3 })
                    | if identity.synthetic { 0x80 } else { 0 },
                detail: identity.keycode,
                time: identity.time,
                event: identity.event,
                root: identity.root,
                ..Default::default()
            };
            if press {
                XEvent::KeyPress(event)
            } else {
                XEvent::KeyRelease(event)
            }
        }

        fn identity() -> KeyIdentity {
            KeyIdentity {
                keycode: 38,
                time: 1234,
                event: 10,
                root: 1,
                synthetic: false,
            }
        }

        #[test]
        fn adapter_preserves_all_identity_fields_and_send_event_bit() {
            let RawKeyEvent::Press(key) = raw_key_event(&key_event(
                true,
                KeyIdentity {
                    synthetic: true,
                    ..identity()
                },
            )) else {
                panic!("expected a raw key press");
            };
            assert_eq!(
                (key.keycode, key.time, key.event, key.root),
                (38, 1234, 10, 1)
            );
            assert!(key.synthetic);
        }

        #[test]
        fn adjacent_server_release_press_repeats_but_press_alone_does_not() {
            let mut repeat = ClassicKeyRepeat::default();
            assert!(!repeat.observe(raw_key_event(&key_event(true, identity()))));
            assert!(!repeat.observe(raw_key_event(&key_event(false, identity()))));
            assert!(repeat.observe(raw_key_event(&key_event(true, identity()))));
            assert!(!repeat.observe(raw_key_event(&key_event(true, identity()))));
        }

        #[test]
        fn each_identity_mismatch_and_synthetic_event_prevents_repeat() {
            for changed in [
                KeyIdentity {
                    keycode: 39,
                    ..identity()
                },
                KeyIdentity {
                    time: 1235,
                    ..identity()
                },
                KeyIdentity {
                    event: 11,
                    ..identity()
                },
                KeyIdentity {
                    root: 2,
                    ..identity()
                },
                KeyIdentity {
                    synthetic: true,
                    ..identity()
                },
            ] {
                let mut repeat = ClassicKeyRepeat::default();
                assert!(!repeat.observe(raw_key_event(&key_event(false, identity()))));
                assert!(!repeat.observe(raw_key_event(&key_event(true, changed))));
            }
            let mut repeat = ClassicKeyRepeat::default();
            assert!(!repeat.observe(raw_key_event(&key_event(
                false,
                KeyIdentity {
                    synthetic: true,
                    ..identity()
                },
            ))));
            assert!(!repeat.observe(raw_key_event(&key_event(true, identity()))));
        }

        #[test]
        fn ignored_focus_and_unmap_events_break_raw_adjacency() {
            for intervening in [
                XEvent::FocusOut(xproto::FocusOutEvent::default()),
                XEvent::UnmapNotify(xproto::UnmapNotifyEvent::default()),
                XEvent::Unknown(vec![0; 32]),
            ] {
                let mut repeat = ClassicKeyRepeat::default();
                assert!(!repeat.observe(raw_key_event(&key_event(false, identity()))));
                assert!(!repeat.observe(raw_key_event(&intervening)));
                assert!(!repeat.observe(raw_key_event(&key_event(true, identity()))));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{
            ErrorKind, X11_EVENT_RAW_POLL_LIMIT, X11BoundedPoll, X11Error, X11RawPoll,
            async_protocol_error_level, forwards_property_notify, is_background_event_window,
            poll_mapped_event_with_budget, xproto,
        };
        use crate::backend::api::PropertyKind;
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicU32, Ordering};

        #[test]
        fn native_title_notifications_preserve_refresh_boundaries() {
            use super::super::ids::X11IdRegistry;
            use super::{Atoms, BackendEvent, PointerEventDrain, X11EventSource};
            use std::sync::Arc;
            use x11rb::{
                connection::Connection, protocol::xproto::ConnectionExt,
                wrapper::ConnectionExt as _,
            };
            let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (connection, screen) = x11rb::connect(Some(server.name())).unwrap();
            let conn = Arc::new(connection);
            let root = conn.setup().roots[screen].root;
            let atoms = Atoms::new(&*conn).unwrap().reply().unwrap();
            let title = atoms._NET_WM_NAME;
            let utf8 = atoms.UTF8_STRING;
            conn.change_window_attributes(
                root,
                &xproto::ChangeWindowAttributesAux::new()
                    .event_mask(xproto::EventMask::SUBSTRUCTURE_NOTIFY),
            )
            .unwrap()
            .check()
            .unwrap();
            let windows = [conn.generate_id().unwrap(), conn.generate_id().unwrap()];
            for window in windows {
                conn.create_window(
                    0,
                    window,
                    root,
                    0,
                    0,
                    40,
                    50,
                    0,
                    xproto::WindowClass::INPUT_OUTPUT,
                    0,
                    &xproto::CreateWindowAux::new().event_mask(xproto::EventMask::PROPERTY_CHANGE),
                )
                .unwrap()
                .check()
                .unwrap();
            }
            let window = windows[0];
            for index in 0..20 {
                conn.change_property8(
                    xproto::PropMode::REPLACE,
                    window,
                    title,
                    utf8,
                    format!("terminal-{index}").as_bytes(),
                )
                .unwrap();
            }
            conn.get_input_focus().unwrap().reply().unwrap();
            let ids = X11IdRegistry::new(1);
            let source = X11EventSource::new(
                conn.clone(),
                atoms,
                root,
                Arc::new(AtomicU32::new(0)),
                ids.clone(),
                Default::default(),
                Arc::new(PointerEventDrain::default()),
            );
            let mut event_loop = calloop::EventLoop::<Vec<Vec<u8>>>::try_new().unwrap();
            let read = conn.clone();
            let order = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let observed_order = order.clone();
            event_loop
                .handle()
                .insert_source(source, move |event, _, values| {
                    if let BackendEvent::PropertyChanged { window, kind } = event {
                        let native = ids.x11(window).unwrap();
                        let is_title = kind == PropertyKind::Title;
                        observed_order.borrow_mut().push(is_title.then_some(native));
                        if is_title {
                            values.push(
                                read.get_property(false, native, title, utf8, 0, 1024)
                                    .unwrap()
                                    .reply()
                                    .unwrap()
                                    .value,
                            );
                        }
                    }
                })
                .unwrap();
            let mut values = Vec::new();
            event_loop
                .dispatch(std::time::Duration::ZERO, &mut values)
                .unwrap();
            eprintln!(
                "X11RB 20 consecutive native title writes caused {} title reads",
                values.len()
            );
            assert_eq!(
                values.len(),
                2,
                "first title refresh and final burst value are preserved"
            );
            assert!(values.iter().all(|value| value == b"terminal-19"));
            order.borrow_mut().clear();
            crate::backend::x11::wm::title_updates::native_boundaries(
                server.name(),
                root,
                windows,
                title,
                utf8,
                || {
                    event_loop
                        .dispatch(std::time::Duration::ZERO, &mut values)
                        .unwrap();
                    std::mem::take(&mut *order.borrow_mut())
                },
            );
        }

        #[test]
        fn native_map_notifications_have_structure_and_parent_deliveries() {
            use super::super::ids::X11IdRegistry;
            use super::{Atoms, BackendEvent, PointerEventDrain, X11EventSource};
            use std::sync::Arc;
            use x11rb::connection::Connection;
            use x11rb::protocol::{
                Event,
                xproto::{ConnectionExt, EventMask},
            };
            let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (connection, screen) = x11rb::connect(Some(server.name())).unwrap();
            let conn = Arc::new(connection);
            let root = conn.setup().roots[screen].root;
            conn.change_window_attributes(
                root,
                &xproto::ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
            )
            .unwrap()
            .check()
            .unwrap();
            let window = conn.generate_id().unwrap();
            conn.create_window(
                0,
                window,
                root,
                5,
                6,
                40,
                50,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                0,
                &xproto::CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )
            .unwrap()
            .check()
            .unwrap();
            while conn.poll_for_event().unwrap().is_some() {}
            conn.map_window(window).unwrap().check().unwrap();
            let mut raw = Vec::new();
            while let Some(event) = conn.poll_for_event().unwrap() {
                if let Event::MapNotify(map) = &event {
                    assert_eq!(map.window, window);
                    raw.push(event);
                }
            }
            assert_eq!(
                raw.len(),
                2,
                "root and client subscriptions each deliver MapNotify"
            );
            let deliveries: Vec<_> = raw
                .iter()
                .map(|event| {
                    let Event::MapNotify(map) = event else {
                        unreachable!()
                    };
                    (map.event, map.sequence, map.response_type)
                })
                .collect();
            assert!(deliveries.iter().any(|&(event, _, _)| event == root));
            assert!(deliveries.iter().any(|&(event, _, _)| event == window));
            assert_eq!(deliveries[0].1, deliveries[1].1);
            let mut source = X11EventSource::new(
                conn.clone(),
                Atoms::new(&*conn).unwrap().reply().unwrap(),
                root,
                Arc::new(AtomicU32::new(0)),
                X11IdRegistry::new(1),
                Default::default(),
                Arc::new(PointerEventDrain::default()),
            );
            let mapped = raw
                .into_iter()
                .filter_map(|event| source.map_event(event))
                .filter(|event| matches!(event, BackendEvent::WindowMapped(_)))
                .count();
            eprintln!(
                "X11RB native MapNotify deliveries {deliveries:?}, translated WindowMapped {mapped}"
            );
            assert_eq!(mapped, 1, "one mapping reaches compositor and policy once");
            conn.unmap_window(window).unwrap().check().unwrap();
            conn.map_window(window).unwrap().check().unwrap();
            let mut remapped = 0;
            while let Some(event) = conn.poll_for_event().unwrap() {
                remapped += usize::from(matches!(
                    source.map_event(event),
                    Some(BackendEvent::WindowMapped(_))
                ));
            }
            assert_eq!(remapped, 1, "unmap/remap starts a new mapping lifetime");
            for delivery in [window, root] {
                conn.send_event(
                    false,
                    root,
                    EventMask::SUBSTRUCTURE_NOTIFY,
                    xproto::MapNotifyEvent {
                        response_type: xproto::MAP_NOTIFY_EVENT,
                        sequence: 0,
                        event: delivery,
                        window,
                        override_redirect: false,
                    },
                )
                .unwrap()
                .check()
                .unwrap();
            }
            let mut synthetic = 0;
            while let Some(event) = conn.poll_for_event().unwrap() {
                if let Event::MapNotify(map) = &event {
                    assert_ne!(map.response_type & 0x80, 0, "SendEvent remains synthetic");
                }
                synthetic += usize::from(matches!(
                    source.map_event(event),
                    Some(BackendEvent::WindowMapped(_))
                ));
            }
            assert_eq!(synthetic, 2, "synthetic maps must retain both deliveries");
        }

        #[test]
        fn native_pointer_queue_fence_preserves_release_payloads_and_reply_prefetch() {
            use super::super::ids::X11IdRegistry;
            use super::{Atoms, BackendEvent, PointerEventDrain, X11EventSource};
            use crate::backend::api::HitTarget;
            use std::sync::Arc;
            use std::time::Duration;
            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{ConnectionExt, EventMask};

            #[derive(Default)]
            struct Observed {
                releases: Vec<BackendEvent>,
                fences: Vec<(u64, usize)>,
                inject_on_motion: bool,
                injected_token: Option<u64>,
            }

            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (conn, screen) = x11rb::connect(Some(x11.name())).unwrap();
            let conn = Arc::new(conn);
            let root = conn.setup().roots[screen].root;
            conn.change_window_attributes(
                root,
                &xproto::ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION),
            )
            .unwrap()
            .check()
            .unwrap();
            let atoms = Atoms::new(&*conn).unwrap().reply().unwrap();
            let drain = Arc::new(PointerEventDrain::default());
            let source = X11EventSource::new(
                conn.clone(),
                atoms,
                root,
                Arc::new(AtomicU32::new(0)),
                X11IdRegistry::new(1),
                Default::default(),
                drain.clone(),
            );
            let mut event_loop = calloop::EventLoop::<Observed>::try_new().unwrap();
            let callback_conn = conn.clone();
            let callback_drain = drain.clone();
            event_loop
                .handle()
                .insert_source(source, move |event, _, observed| {
                    match event {
                        release @ BackendEvent::ButtonRelease { .. } => {
                            observed.releases.push(release)
                        }
                        BackendEvent::PointerEventsDrained { token } => {
                            observed.fences.push((token, observed.releases.len()));
                        }
                        BackendEvent::MotionNotify { .. } if observed.inject_on_motion => {
                            observed.inject_on_motion = false;
                            let release = xproto::ButtonReleaseEvent {
                                response_type: xproto::BUTTON_RELEASE_EVENT,
                                detail: 3,
                                root,
                                event: root,
                                root_x: -17,
                                root_y: 213,
                                time: 9999,
                                same_screen: true,
                                ..Default::default()
                            };
                            callback_conn
                                .send_event(false, root, EventMask::BUTTON_RELEASE, release)
                                .unwrap();
                            // This callback's synchronous reply moves the release
                            // into x11rb after the source observed an empty queue.
                            callback_conn.get_input_focus().unwrap().reply().unwrap();
                            observed.injected_token = Some(callback_drain.request());
                        }
                        _ => {}
                    }
                })
                .map_err(|error| error.error)
                .unwrap();

            for index in 0..65_u32 {
                conn.send_event(
                    false,
                    root,
                    EventMask::BUTTON_RELEASE,
                    xproto::ButtonReleaseEvent {
                        response_type: xproto::BUTTON_RELEASE_EVENT,
                        detail: (index % 3 + 1) as u8,
                        root,
                        event: root,
                        root_x: index as i16 - 200,
                        root_y: 317,
                        time: 1000 + index,
                        same_screen: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            conn.get_input_focus().unwrap().reply().unwrap();
            let token = drain.request();
            let mut observed = Observed::default();
            event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
            assert_eq!(observed.releases.len(), 64, "one bounded native dispatch");
            assert!(
                observed.fences.is_empty(),
                "budget exhaustion is not a drain"
            );
            event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
            assert_eq!(observed.fences, [(token, 65)]);
            for (index, release) in observed.releases.iter().enumerate() {
                assert!(matches!(release, BackendEvent::ButtonRelease {
                    target: HitTarget::Background { .. }, detail, time, root_x, root_y
                } if *detail == (index % 3 + 1) as u8 && *time == 1000 + index as u32
                    && *root_x == index as f64 - 200.0 && *root_y == 317.0));
            }

            observed = Observed {
                inject_on_motion: true,
                ..Default::default()
            };
            conn.send_event(
                false,
                root,
                EventMask::POINTER_MOTION,
                xproto::MotionNotifyEvent {
                    response_type: xproto::MOTION_NOTIFY_EVENT,
                    root,
                    event: root,
                    root_x: 30,
                    root_y: 40,
                    same_screen: true,
                    ..Default::default()
                },
            )
            .unwrap();
            conn.get_input_focus().unwrap().reply().unwrap();
            event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
            assert!(observed.injected_token.is_some());
            assert!(observed.releases.is_empty() && observed.fences.is_empty());
            event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
            assert_eq!(observed.fences, [(observed.injected_token.unwrap(), 1)]);
            assert!(matches!(
                observed.releases[0],
                BackendEvent::ButtonRelease {
                    detail: 3,
                    time: 9999,
                    root_x: -17.0,
                    root_y: 213.0,
                    ..
                }
            ));
        }

        #[test]
        fn native_left_drag_excursions_survive_coalescing_prefetch_and_a_full_batch() {
            use super::super::ids::X11IdRegistry;
            use super::{Atoms, BackendEvent, PointerEventDrain, X11EventSource};
            use std::sync::Arc;
            use std::time::Duration;
            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{ConnectionExt, EventMask};

            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (conn, screen) = x11rb::connect(Some(x11.name())).unwrap();
            let conn = Arc::new(conn);
            let root = conn.setup().roots[screen].root;
            conn.change_window_attributes(
                root,
                &xproto::ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::POINTER_MOTION | EventMask::BUTTON_RELEASE),
            )
            .unwrap()
            .check()
            .unwrap();
            let atoms = Atoms::new(&*conn).unwrap().reply().unwrap();
            let mut source = X11EventSource::new(
                conn.clone(),
                atoms,
                root,
                Arc::new(AtomicU32::new(0)),
                X11IdRegistry::new(1),
                Default::default(),
                Arc::new(PointerEventDrain::default()),
            );
            // At index 32 the pointer makes a large excursion, then returns
            // before release. Coalescing held motion would erase this evidence.
            for index in 0..65_u32 {
                conn.send_event(
                    false,
                    root,
                    EventMask::POINTER_MOTION,
                    xproto::MotionNotifyEvent {
                        response_type: xproto::MOTION_NOTIFY_EVENT,
                        root,
                        event: root,
                        root_x: if index == 32 { 300 } else { 100 },
                        root_y: 100,
                        time: 1000 + index,
                        state: xproto::KeyButMask::BUTTON1,
                        same_screen: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            conn.send_event(
                false,
                root,
                EventMask::BUTTON_RELEASE,
                xproto::ButtonReleaseEvent {
                    response_type: xproto::BUTTON_RELEASE_EVENT,
                    root,
                    event: root,
                    detail: 1,
                    root_x: 100,
                    root_y: 100,
                    time: 1065,
                    state: xproto::KeyButMask::BUTTON1,
                    same_screen: true,
                    ..Default::default()
                },
            )
            .unwrap();
            conn.get_input_focus().unwrap().reply().unwrap();
            let mut budget = X11_EVENT_RAW_POLL_LIMIT;
            assert!(source.prefetch_with_budget(&mut budget).unwrap());
            let mut event_loop = calloop::EventLoop::<Vec<BackendEvent>>::try_new().unwrap();
            event_loop
                .handle()
                .insert_source(source, |event, _, observed| observed.push(event))
                .map_err(|error| error.error)
                .unwrap();
            let mut observed = Vec::new();
            event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
            assert_eq!(
                observed.len(),
                64,
                "held motion still obeys native dispatch fairness"
            );
            event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
            assert_eq!(observed.len(), 66);
            for (index, event) in observed[..65].iter().enumerate() {
                assert!(
                    matches!(event, BackendEvent::MotionNotify { root_x, root_y: 100.0, time, .. }
                    if *root_x == if index == 32 { 300.0 } else { 100.0 } && *time == 1000 + index as u32)
                );
            }
            assert!(matches!(
                observed[65],
                BackendEvent::ButtonRelease {
                    detail: 1,
                    time: 1065,
                    ..
                }
            ));

            // Button-up hover retains its existing same-target compression.
            observed.clear();
            for root_x in [100, 300, 100] {
                conn.send_event(
                    false,
                    root,
                    EventMask::POINTER_MOTION,
                    xproto::MotionNotifyEvent {
                        response_type: xproto::MOTION_NOTIFY_EVENT,
                        root,
                        event: root,
                        root_x,
                        root_y: 100,
                        same_screen: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            conn.get_input_focus().unwrap().reply().unwrap();
            event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
            assert_eq!(observed.len(), 1);
            assert!(matches!(
                observed[0],
                BackendEvent::MotionNotify { root_x: 100.0, .. }
            ));
        }

        #[test]
        fn property_deletions_reach_policy_for_kinds_that_act_on_absence() {
            // A dock that deletes `_NET_WM_STRUT_PARTIAL` must release its
            // reservation, and a client that deletes `WM_NORMAL_HINTS` must
            // lose its old min == max constraint; both used to be dropped
            // here, so policy kept the stale values until the window died.
            for kind in [
                PropertyKind::Strut,
                PropertyKind::SizeHints,
                PropertyKind::TransientFor,
                PropertyKind::BypassCompositor,
                PropertyKind::RemoteCapture,
                // A withdrawn frame hint must give the JWM border back; the
                // shared filter forwards both since that fix.
                PropertyKind::MotifHints,
                PropertyKind::GtkFrameExtents,
                PropertyKind::Title,
            ] {
                assert!(
                    forwards_property_notify(true, kind),
                    "deleting a {kind:?} property must reach policy"
                );
            }
            for kind in [
                PropertyKind::Class,
                PropertyKind::Urgency,
                PropertyKind::WindowType,
                PropertyKind::Protocols,
                PropertyKind::OpaqueRegion,
                PropertyKind::NetWmIcon,
                PropertyKind::UserTime,
                PropertyKind::Other,
            ] {
                assert!(
                    !forwards_property_notify(true, kind),
                    "deleting a {kind:?} property stays ignored"
                );
                assert!(
                    forwards_property_notify(false, kind),
                    "a new {kind:?} value always reaches policy"
                );
            }
        }

        /// Both title properties are mutable while a window is managed. A
        /// delete must reach policy so its cached title follows the same
        /// preference and empty-value fallback as the property reader.
        #[test]
        fn native_title_deletions_forward_and_reveal_the_remaining_name() {
            use super::super::ids::X11IdRegistry;
            use super::super::property_ops::X11PropertyOps;
            use super::{Atoms, BackendEvent, X11EventSource, XEvent};
            use crate::backend::api::PropertyOps;
            use std::sync::Arc;
            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{
                AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, WindowClass,
            };
            use x11rb::wrapper::ConnectionExt as _;

            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (conn, screen) = x11rb::connect(Some(x11.name())).unwrap();
            let conn = Arc::new(conn);
            let root = conn.setup().roots[screen].root;
            let atoms = Atoms::new(&*conn).unwrap().reply().unwrap();
            let ids = X11IdRegistry::new(1);
            let window = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                0,
                0,
                40,
                30,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap()
            .check()
            .unwrap();
            let window_id = ids.intern(window);
            let ops = X11PropertyOps::new(Arc::clone(&conn), atoms, ids.clone());
            let mut events = X11EventSource::new(
                Arc::clone(&conn),
                atoms,
                root,
                Arc::new(AtomicU32::new(0)),
                ids,
                Default::default(),
                Default::default(),
            );

            let mut check = |expected: &str| {
                let mut forwarded = false;
                while let Some(event) = conn.poll_for_event().unwrap() {
                    if let XEvent::PropertyNotify(ref property) = event {
                        assert_eq!(property.window, window);
                        assert!(matches!(
                            events.map_event(event),
                            Some(BackendEvent::PropertyChanged {
                                window: changed,
                                kind: PropertyKind::Title,
                            }) if changed == window_id
                        ));
                        forwarded = true;
                    }
                }
                assert!(forwarded, "no title event for {expected:?}");
                assert_eq!(ops.get_title(window_id), expected);
            };
            conn.change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"Fallback",
            )
            .unwrap()
            .check()
            .unwrap();
            check("Fallback");
            for _ in 0..2 {
                conn.change_property8(
                    PropMode::REPLACE,
                    window,
                    atoms._NET_WM_NAME,
                    atoms.UTF8_STRING,
                    b"Preferred",
                )
                .unwrap()
                .check()
                .unwrap();
                check("Preferred");
                conn.delete_property(window, atoms._NET_WM_NAME)
                    .unwrap()
                    .check()
                    .unwrap();
                check("Fallback");
            }
            // An empty decoded preferred name uses the legacy fallback,
            // including a single NUL byte. Keep whitespace and the shared
            // decoder's exactly-one-trailing-NUL behavior unchanged.
            let preferred_cases: &[(&[u8], &str)] = &[
                (b"", ""),
                (b"\0", ""),
                ("Café 東京".as_bytes(), "Café 東京"),
                ("Café 東京\0".as_bytes(), "Café 東京"),
                (b" \t ", " \t "),
                (b"  \0", "  "),
                (b"\0\0", "\0"),
                (b"\0\0\0", "\0\0"),
                (b"tail\0\0", "tail\0"),
            ];
            for &(raw, decoded) in preferred_cases {
                conn.change_property8(
                    PropMode::REPLACE,
                    window,
                    atoms._NET_WM_NAME,
                    atoms.UTF8_STRING,
                    raw,
                )
                .unwrap()
                .check()
                .unwrap();
                check(if decoded.is_empty() {
                    "Fallback"
                } else {
                    decoded
                });
            }
            conn.change_property8(
                PropMode::REPLACE,
                window,
                atoms._NET_WM_NAME,
                atoms.UTF8_STRING,
                b"",
            )
            .unwrap()
            .check()
            .unwrap();
            check("Fallback");
            conn.delete_property(window, AtomEnum::WM_NAME.into())
                .unwrap()
                .check()
                .unwrap();
            check("");
            for &(raw, decoded) in preferred_cases {
                conn.change_property8(
                    PropMode::REPLACE,
                    window,
                    atoms._NET_WM_NAME,
                    atoms.UTF8_STRING,
                    raw,
                )
                .unwrap()
                .check()
                .unwrap();
                check(decoded);
            }
            conn.delete_property(window, atoms._NET_WM_NAME)
                .unwrap()
                .check()
                .unwrap();
            check("");
            conn.destroy_window(window).unwrap().check().unwrap();
        }

        fn protocol_error(error_kind: ErrorKind, major_opcode: u8) -> X11Error {
            X11Error {
                error_kind,
                error_code: 0,
                sequence: 7,
                bad_value: 0x40_0001,
                minor_opcode: 0,
                major_opcode,
                extension_name: None,
                request_name: None,
            }
        }

        #[test]
        fn async_protocol_errors_are_logged_at_a_level_matching_their_cause() {
            // Racing a client that just destroyed or unmapped its window is
            // routine and stays at debug.
            for (kind, opcode) in [
                (ErrorKind::Window, xproto::CHANGE_PROPERTY_REQUEST),
                (ErrorKind::Drawable, xproto::CONFIGURE_WINDOW_REQUEST),
                (ErrorKind::Pixmap, 0),
                (ErrorKind::DamageBadDamage, 0),
                (ErrorKind::Match, xproto::SET_INPUT_FOCUS_REQUEST),
                (ErrorKind::Match, xproto::CONFIGURE_WINDOW_REQUEST),
            ] {
                assert_eq!(
                    async_protocol_error_level(&protocol_error(kind, opcode)),
                    log::Level::Debug,
                    "{kind:?} from request {opcode} is a window race"
                );
            }
            // A malformed request is JWM's own bug and must not be silent.
            for (kind, opcode) in [
                (ErrorKind::Value, xproto::CHANGE_PROPERTY_REQUEST),
                (ErrorKind::Match, xproto::CHANGE_PROPERTY_REQUEST),
                (ErrorKind::Atom, xproto::CHANGE_PROPERTY_REQUEST),
                (ErrorKind::Length, 0),
            ] {
                assert_eq!(
                    async_protocol_error_level(&protocol_error(kind, opcode)),
                    log::Level::Warn,
                    "{kind:?} from request {opcode} is a bad request"
                );
            }
        }

        #[test]
        fn event_hit_testing_observes_runtime_overlay_replacement() {
            let overlay = AtomicU32::new(0);

            let current = overlay.load(Ordering::Acquire);
            assert!(is_background_event_window(0x10, current, 0x10));
            assert!(!is_background_event_window(0x10, current, 0x20));

            overlay.store(0x20, Ordering::Release);
            let current = overlay.load(Ordering::Acquire);
            assert!(is_background_event_window(0x10, current, 0x20));
            assert!(!is_background_event_window(0x10, current, 0x30));

            // A later compositor generation can receive a different XID; the
            // registered event source must follow it without re-registration.
            overlay.store(0x30, Ordering::Release);
            let current = overlay.load(Ordering::Acquire);
            assert!(!is_background_event_window(0x10, current, 0x20));
            assert!(is_background_event_window(0x10, current, 0x30));

            overlay.store(0, Ordering::Release);
            let current = overlay.load(Ordering::Acquire);
            assert!(!is_background_event_window(0x10, current, 0x30));
        }

        #[test]
        fn ignored_x11_events_consume_the_raw_fairness_budget() {
            let mut raw_attempts_remaining = X11_EVENT_RAW_POLL_LIMIT;
            let mut poll_attempts = 0_usize;
            let result: X11BoundedPoll<u32> =
                poll_mapped_event_with_budget(&mut raw_attempts_remaining, || {
                    poll_attempts += 1;
                    Ok::<_, ()>(X11RawPoll::Ignored)
                })
                .expect("the synthetic raw stream has no connection error");

            assert_eq!(result, X11BoundedPoll::BudgetExhausted);
            assert_eq!(poll_attempts, X11_EVENT_RAW_POLL_LIMIT);
            assert_eq!(raw_attempts_remaining, 0);
        }

        #[test]
        fn bounded_x11_poll_stops_at_the_first_mapped_event_in_order() {
            let mut raw_attempts_remaining = X11_EVENT_RAW_POLL_LIMIT;
            let mut raw = VecDeque::from([
                X11RawPoll::Ignored,
                X11RawPoll::Ignored,
                X11RawPoll::Event(7_u32),
                X11RawPoll::Event(8_u32),
            ]);
            let result = poll_mapped_event_with_budget(&mut raw_attempts_remaining, || {
                Ok::<_, ()>(raw.pop_front().unwrap_or(X11RawPoll::Empty))
            })
            .expect("the synthetic raw stream has no connection error");

            assert_eq!(result, X11BoundedPoll::Event(7));
            assert_eq!(raw_attempts_remaining, X11_EVENT_RAW_POLL_LIMIT - 3);
            assert_eq!(raw, VecDeque::from([X11RawPoll::Event(8)]));
        }
    }
}

mod ewmh_facade {
    use super::ids::X11IdRegistry;
    use crate::backend::api::{EwmhFacade, EwmhFeature};
    use crate::backend::common_define::WindowId;
    use crate::backend::error::BackendError;
    use crate::backend::x11::wm::{EwmhFeatureAtoms, atom_for_ewmh_feature};
    use crate::backend::x11rb::Atoms;
    use std::sync::Arc;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::protocol::xproto::CreateWindowAux;
    use x11rb::protocol::xproto::*;
    use x11rb::protocol::xproto::{AtomEnum, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    pub(super) struct X11EwmhFacade<C: Connection> {
        conn: Arc<C>,
        root: WindowId,
        atoms: Atoms,
        ids: X11IdRegistry,
    }

    impl<C: Connection + Send + Sync + 'static> X11EwmhFacade<C> {
        pub(super) fn new(conn: Arc<C>, root: WindowId, atoms: Atoms, ids: X11IdRegistry) -> Self {
            Self {
                conn,
                root,
                atoms,
                ids,
            }
        }
        fn feature_to_atom(&self, f: EwmhFeature) -> u32 {
            atom_for_ewmh_feature(f, self.feature_atoms())
        }

        fn feature_atoms(&self) -> EwmhFeatureAtoms<u32> {
            EwmhFeatureAtoms {
                active_window: self.atoms._NET_ACTIVE_WINDOW,
                supported: self.atoms._NET_SUPPORTED,
                wm_name: self.atoms._NET_WM_NAME,
                wm_state: self.atoms._NET_WM_STATE,
                supporting_wm_check: self.atoms._NET_SUPPORTING_WM_CHECK,
                wm_state_fullscreen: self.atoms._NET_WM_STATE_FULLSCREEN,
                wm_state_maximized_vert: self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
                wm_state_maximized_horz: self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                wm_state_hidden: self.atoms._NET_WM_STATE_HIDDEN,
                wm_state_above: self.atoms._NET_WM_STATE_ABOVE,
                wm_state_below: self.atoms._NET_WM_STATE_BELOW,
                wm_state_demands_attention: self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                wm_state_sticky: self.atoms._NET_WM_STATE_STICKY,
                wm_state_skip_taskbar: self.atoms._NET_WM_STATE_SKIP_TASKBAR,
                wm_state_skip_pager: self.atoms._NET_WM_STATE_SKIP_PAGER,
                client_list: self.atoms._NET_CLIENT_LIST,
                client_list_stacking: self.atoms._NET_CLIENT_LIST_STACKING,
                client_info: self.atoms._NET_CLIENT_INFO,
                wm_window_type: self.atoms._NET_WM_WINDOW_TYPE,
                wm_window_type_dialog: self.atoms._NET_WM_WINDOW_TYPE_DIALOG,
                current_desktop: self.atoms._NET_CURRENT_DESKTOP,
                number_of_desktops: self.atoms._NET_NUMBER_OF_DESKTOPS,
                desktop_names: self.atoms._NET_DESKTOP_NAMES,
                desktop_viewport: self.atoms._NET_DESKTOP_VIEWPORT,
                wm_moveresize: self.atoms._NET_WM_MOVERESIZE,
                frame_extents: self.atoms._NET_FRAME_EXTENTS,
                wm_allowed_actions: self.atoms._NET_WM_ALLOWED_ACTIONS,
                workarea: self.atoms._NET_WORKAREA,
                close_window: self.atoms._NET_CLOSE_WINDOW,
                restack_window: self.atoms._NET_RESTACK_WINDOW,
                wm_ping: self.atoms._NET_WM_PING,
                wm_user_time: self.atoms._NET_WM_USER_TIME,
                wm_icon: self.atoms._NET_WM_ICON,
                wm_bypass_compositor: self.atoms._NET_WM_BYPASS_COMPOSITOR,
                wm_opaque_region: self.atoms._NET_WM_OPAQUE_REGION,
            }
        }
    }

    impl<C: Connection + Send + Sync + 'static> EwmhFacade for X11EwmhFacade<C> {
        fn declare_supported(&self, features: &[EwmhFeature]) -> Result<(), BackendError> {
            let atoms: Vec<u32> = features.iter().map(|f| self.feature_to_atom(*f)).collect();
            let r = self.ids.x11(self.root)?;
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    r,
                    self.atoms._NET_SUPPORTED,
                    AtomEnum::ATOM,
                    &atoms,
                )?
                .check()?;
            Ok(())
        }

        fn reset_root_properties(&self) -> Result<(), BackendError> {
            for &prop in [
                self.atoms._NET_ACTIVE_WINDOW,
                self.atoms._NET_CLIENT_LIST,
                self.atoms._NET_SUPPORTED,
                self.atoms._NET_CLIENT_LIST_STACKING,
                self.atoms._NET_SUPPORTING_WM_CHECK,
                self.atoms._NET_CURRENT_DESKTOP,
                self.atoms._NET_NUMBER_OF_DESKTOPS,
                self.atoms._NET_DESKTOP_NAMES,
                self.atoms._NET_DESKTOP_VIEWPORT,
            ]
            .iter()
            {
                let r = self.ids.x11(self.root)?;
                let _ = self.conn.delete_property(r, prop);
            }
            Ok(())
        }
        fn setup_supporting_wm_check(&self, wm_name: &str) -> Result<WindowId, BackendError> {
            let frame_win = self.conn.generate_id()?;
            let aux = CreateWindowAux::new()
                .event_mask(EventMask::EXPOSURE | EventMask::KEY_PRESS)
                .override_redirect(1);
            let r = self.ids.x11(self.root)?;
            self.conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                frame_win,
                r,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &aux,
            )?;
            self.conn.change_property32(
                PropMode::REPLACE,
                frame_win,
                self.atoms._NET_SUPPORTING_WM_CHECK,
                AtomEnum::WINDOW,
                &[frame_win],
            )?;
            // WM_NAME (legacy STRING)
            x11rb::wrapper::ConnectionExt::change_property8(
                &*self.conn,
                PropMode::REPLACE,
                frame_win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                wm_name.as_bytes(),
            )?;
            // _NET_WM_NAME (UTF8) — EWMH-compliant pagers read the WM name from
            // the check window via this property, not the legacy WM_NAME.
            x11rb::wrapper::ConnectionExt::change_property8(
                &*self.conn,
                PropMode::REPLACE,
                frame_win,
                self.atoms._NET_WM_NAME,
                self.atoms.UTF8_STRING,
                wm_name.as_bytes(),
            )?;
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_SUPPORTING_WM_CHECK,
                AtomEnum::WINDOW,
                &[frame_win],
            )?;
            Ok(self.ids.intern(frame_win))
        }

        fn set_active_window(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let r = self.ids.x11(self.root)?;
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_ACTIVE_WINDOW,
                AtomEnum::WINDOW,
                &[w],
            )?;
            Ok(())
        }

        fn clear_active_window(&self) -> Result<(), BackendError> {
            let r = self.ids.x11(self.root)?;
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_ACTIVE_WINDOW,
                AtomEnum::WINDOW,
                &[x11rb::NONE],
            )?;
            Ok(())
        }

        fn set_client_list(&self, list: &[WindowId]) -> Result<(), BackendError> {
            let r = self.ids.x11(self.root)?;
            let raw: Vec<u32> = list.iter().filter_map(|&w| self.ids.x11(w).ok()).collect();
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_CLIENT_LIST,
                AtomEnum::WINDOW,
                &raw,
            )?;
            Ok(())
        }

        fn set_client_list_stacking(&self, list: &[WindowId]) -> Result<(), BackendError> {
            let r = self.ids.x11(self.root)?;
            let raw: Vec<u32> = list.iter().filter_map(|&w| self.ids.x11(w).ok()).collect();
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_CLIENT_LIST_STACKING,
                AtomEnum::WINDOW,
                &raw,
            )?;
            Ok(())
        }

        fn set_desktop_info(
            &self,
            current: u32,
            total: u32,
            names: &[&str],
        ) -> Result<(), BackendError> {
            let r = self.ids.x11(self.root)?;

            // _NET_NUMBER_OF_DESKTOPS
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_NUMBER_OF_DESKTOPS,
                AtomEnum::CARDINAL,
                &[total],
            )?;

            // _NET_CURRENT_DESKTOP
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_CURRENT_DESKTOP,
                AtomEnum::CARDINAL,
                &[current],
            )?;

            // _NET_DESKTOP_NAMES (null-separated UTF8 strings)
            let name_bytes = crate::backend::ewmh_properties::desktop_names(names);
            x11rb::wrapper::ConnectionExt::change_property8(
                &*self.conn,
                PropMode::REPLACE,
                r,
                self.atoms._NET_DESKTOP_NAMES,
                self.atoms.UTF8_STRING,
                &name_bytes,
            )?;

            // _NET_DESKTOP_VIEWPORT (all zeros for single-screen virtual desktops)
            let viewports = crate::backend::ewmh_properties::desktop_viewports(total);
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_DESKTOP_VIEWPORT,
                AtomEnum::CARDINAL,
                &viewports,
            )?;

            Ok(())
        }

        fn set_workarea(&self, areas: &[(i32, i32, u32, u32)]) -> Result<(), BackendError> {
            let r = self.ids.x11(self.root)?;
            let data = crate::backend::ewmh_properties::workarea_values(areas);
            self.conn.change_property32(
                PropMode::REPLACE,
                r,
                self.atoms._NET_WORKAREA,
                AtomEnum::CARDINAL,
                &data,
            )?;
            Ok(())
        }
    }
}

mod input_ops {
    use super::PointerEventDrain;
    use crate::backend::error::BackendError;
    use std::sync::Arc;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;

    use super::ids::X11IdRegistry;
    use crate::backend::api::AllowMode;
    use crate::backend::api::InputOps as InputOpsTrait;
    use crate::backend::common_define::StdCursorKind;
    use crate::backend::common_define::WindowId;

    fn capture_grab_event_mask() -> EventMask {
        // Capture consumes every delivered coordinate rather than querying
        // the pointer after a motion hint. Adding POINTER_MOTION_HINT here
        // lets X11 stop reporting motion after the first hover/drag event.
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION
    }

    pub(super) struct X11InputOps<C: Connection> {
        conn: Arc<C>,
        root_x11: u32,
        ids: X11IdRegistry,
        pointer_drain: Arc<PointerEventDrain>,
    }

    impl<C: Connection> Clone for X11InputOps<C> {
        fn clone(&self) -> Self {
            Self {
                conn: self.conn.clone(),
                root_x11: self.root_x11,
                ids: self.ids.clone(),
                pointer_drain: self.pointer_drain.clone(),
            }
        }
    }

    impl<C: Connection + Send + Sync + 'static> X11InputOps<C> {
        pub(super) fn new(
            conn: Arc<C>,
            root_x11: u32,
            ids: X11IdRegistry,
            pointer_drain: Arc<PointerEventDrain>,
        ) -> Self {
            Self {
                conn,
                root_x11,
                ids,
                pointer_drain,
            }
        }

        fn map_allow_mode(mode: AllowMode) -> Allow {
            match mode {
                AllowMode::AsyncPointer => Allow::ASYNC_POINTER,
                AllowMode::ReplayPointer => Allow::REPLAY_POINTER,
                AllowMode::SyncPointer => Allow::SYNC_POINTER,
                AllowMode::AsyncKeyboard => Allow::ASYNC_KEYBOARD,
                AllowMode::SyncKeyboard => Allow::SYNC_KEYBOARD,
                AllowMode::ReplayKeyboard => Allow::REPLAY_KEYBOARD,
                AllowMode::AsyncBoth => Allow::ASYNC_BOTH,
                AllowMode::SyncBoth => Allow::SYNC_BOTH,
            }
        }

        pub(super) fn allow_events_raw(&self, mode: Allow, time: u32) -> Result<(), BackendError> {
            self.conn.allow_events(mode, time)?;
            Ok(())
        }

        pub(super) fn query_pointer(&self) -> Result<QueryPointerReply, BackendError> {
            Ok(self.conn.query_pointer(self.root_x11)?.reply()?)
        }

        #[allow(dead_code)]
        pub(super) fn flush(&self) -> Result<(), BackendError> {
            self.conn.flush()?;
            Ok(())
        }
    }

    impl<C: Connection + Send + Sync + 'static> InputOpsTrait for X11InputOps<C> {
        fn request_pointer_event_drain(&self) -> Option<u64> {
            Some(self.pointer_drain.request())
        }
        fn get_pointer_position(&self) -> Result<(f64, f64), BackendError> {
            let reply = self.query_pointer()?;
            // X11  f64
            Ok((reply.root_x as f64, reply.root_y as f64))
        }

        fn window_under_pointer(&self) -> Result<Option<WindowId>, BackendError> {
            let reply = self.query_pointer()?;
            Ok((reply.child != 0).then(|| self.ids.intern(reply.child)))
        }

        fn grab_pointer(&self, mask_bits: u32, cursor: Option<u64>) -> Result<bool, BackendError> {
            let cursor_id = cursor.map(|c| c as u32).unwrap_or(0);
            //  Grab Pointer  ButtonRelease  Motion
            let mask = if mask_bits != 0 {
                // mask_bits uses EventMaskBits (custom bit layout), must convert
                // to X11 EventMask via the adapter — the bit positions differ.
                super::adapter::event_mask_from_generic(mask_bits)
            } else {
                EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION
            };

            let reply = self
                .conn
                .grab_pointer(
                    false,
                    self.root_x11,
                    mask,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    0u32, // None confine_to
                    cursor_id,
                    0u32, // Current time
                )?
                .reply()?;

            Ok(reply.status == GrabStatus::SUCCESS)
        }

        fn update_grab_cursor(&self, cursor: Option<u64>) -> Result<(), BackendError> {
            let cursor_id = Cursor::from(cursor.unwrap_or(0) as u32);
            self.conn
                .change_active_pointer_grab(cursor_id, 0u32, capture_grab_event_mask())?;
            Ok(())
        }

        fn set_cursor(&self, _kind: StdCursorKind) -> Result<(), BackendError> {
            Ok(())
        }

        fn ungrab_pointer(&self) -> Result<(), BackendError> {
            self.conn.ungrab_pointer(0u32)?;
            Ok(())
        }

        fn allow_events(&self, mode: AllowMode, time: u32) -> Result<(), BackendError> {
            let allow = Self::map_allow_mode(mode);
            self.allow_events_raw(allow, time)
        }

        fn query_pointer_root(&self) -> Result<(i32, i32, u16, u16), BackendError> {
            let reply = self.query_pointer()?;
            Ok((
                reply.root_x as i32,
                reply.root_y as i32,
                reply.mask.bits() as u16,
                0,
            ))
        }

        fn warp_pointer(&self, x: f64, y: f64) -> Result<(), BackendError> {
            self.conn
                .warp_pointer(0u32, self.root_x11, 0, 0, 0, 0, x as i16, y as i16)?
                .check()?;
            Ok(())
        }

        fn warp_pointer_to_window(
            &self,
            win: WindowId,
            x: i16,
            y: i16,
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn.warp_pointer(0u32, w, 0, 0, 0, 0, x, y)?;
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::backend::common_define::EventMaskBits;
        use x11rb::protocol::Event;
        use x11rb::protocol::xtest::ConnectionExt as _;
        use x11rb::rust_connection::RustConnection;

        #[test]
        fn root_pointer_warp_round_trip() {
            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let display = x11.name();
            let (conn, screen) = x11rb::connect(Some(display)).unwrap();
            let root = conn.setup().roots[screen].root;
            let ops = X11InputOps::new(
                Arc::new(conn),
                root,
                X11IdRegistry::new(1),
                Default::default(),
            );
            let previous = ops.get_pointer_position().unwrap();
            for point in [(40.0, 50.0), (160.0, 120.0)] {
                ops.warp_pointer(point.0, point.1).unwrap();
                assert_eq!(ops.get_pointer_position().unwrap(), point);
            }
            ops.warp_pointer(previous.0, previous.1).unwrap();
        }

        #[test]
        fn capture_cursor_updates_keep_continuous_pointer_motion() {
            let mask = capture_grab_event_mask();
            assert!(mask.contains(EventMask::BUTTON_PRESS));
            assert!(mask.contains(EventMask::BUTTON_RELEASE));
            assert!(mask.contains(EventMask::POINTER_MOTION));
            assert!(!mask.contains(EventMask::POINTER_MOTION_HINT));
        }

        /// A private server keeps synthetic input off the user's desktop.
        #[test]
        fn capture_cursor_updates_deliver_repeated_motion() {
            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let display = x11.name();
            let (conn, screen) = RustConnection::connect(Some(display)).unwrap();
            let conn = Arc::new(conn);
            let root = conn.setup().roots[screen].root;
            assert!(conn.setup().roots[screen].width_in_pixels >= 128);
            assert!(conn.setup().roots[screen].height_in_pixels >= 128);
            let (driver, _) = RustConnection::connect(Some(display)).unwrap();
            driver.xtest_get_version(2, 2).unwrap().reply().unwrap();
            // Even an assertion failure must not leave a synthetic button
            // held or a pointer grab behind on the test server.
            struct Cleanup<'a> {
                conn: &'a RustConnection,
                driver: &'a RustConnection,
                root: u32,
            }
            impl Drop for Cleanup<'_> {
                fn drop(&mut self) {
                    let _ = self.driver.xtest_fake_input(
                        BUTTON_RELEASE_EVENT,
                        1,
                        0,
                        self.root,
                        0,
                        0,
                        0,
                    );
                    let _ = self.driver.flush();
                    let _ = self.conn.ungrab_pointer(0u32);
                    let _ = self.conn.flush();
                }
            }
            let _cleanup = Cleanup {
                conn: conn.as_ref(),
                driver: &driver,
                root,
            };
            driver
                .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, 10, 10, 0)
                .unwrap()
                .check()
                .unwrap();
            let ops = X11InputOps::new(
                conn.clone(),
                root,
                X11IdRegistry::new(1),
                Default::default(),
            );
            let mask = (EventMaskBits::BUTTON_PRESS
                | EventMaskBits::BUTTON_RELEASE
                | EventMaskBits::POINTER_MOTION)
                .bits();
            assert!(ops.grab_pointer(mask, None).unwrap());

            for pressed in [false, true] {
                ops.update_grab_cursor(None).unwrap();
                conn.get_input_focus().unwrap().reply().unwrap();
                if pressed {
                    driver
                        .xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, root, 0, 0, 0)
                        .unwrap()
                        .check()
                        .unwrap();
                }
                for coordinate in [40, 60, 80] {
                    driver
                        .xtest_fake_input(
                            MOTION_NOTIFY_EVENT,
                            0,
                            0,
                            root,
                            coordinate,
                            coordinate,
                            0,
                        )
                        .unwrap()
                        .check()
                        .unwrap();
                    // A round trip drains the motion batch without a
                    // QueryPointer, which would mask the hint regression.
                    conn.get_input_focus().unwrap().reply().unwrap();
                    let mut motion = None;
                    while let Some(event) = conn.poll_for_event().unwrap() {
                        if let Event::MotionNotify(event) = event {
                            motion = Some(event);
                        }
                    }
                    let motion = motion.expect("each motion batch must reach the capture grab");
                    assert_eq!((motion.root_x, motion.root_y), (coordinate, coordinate));
                    assert_ne!(motion.detail, Motion::HINT);
                }
            }
        }
    }
}

mod key_ops {
    use crate::backend::x11::text_layouts::{TextLayouts, x11rb_text};
    use crate::sync_ext::MutexExt;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex;

    use log::warn;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;

    use super::adapter::mods_to_x11;
    use super::ids::X11IdRegistry;
    use crate::backend::api::KeyOps;
    use crate::backend::common_define::WindowId;
    use crate::backend::common_define::{KeySym, Mods};
    use crate::backend::error::BackendError;
    use crate::backend::x11::wm::key_grabs::{
        GrabBinding, GrabRequests, InstalledGrabs, NativeGrab, ResolvedGrabs,
    };
    use crate::backend::x11::wm::lock_modifier_combinations;

    struct X11GrabRequests<'a, C: Connection>(&'a C);

    impl<C: Connection> GrabRequests for X11GrabRequests<'_, C> {
        type Error = BackendError;

        fn grab(&mut self, key: NativeGrab, binding: GrabBinding) -> Result<bool, BackendError> {
            let result = self
                .0
                .grab_key(
                    false,
                    key.root,
                    ModMask::from(key.modifiers),
                    key.keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .check();
            match result {
                Ok(()) => Ok(true),
                Err(error) if binding.critical => Err(BackendError::Message(format!(
                    "Eva key grab failed: {error}"
                ))),
                Err(x11rb::errors::ReplyError::X11Error(error)) => {
                    warn!(
                        "X11 grab_key failed (keysym=0x{:x}, keycode={}, mods=0x{:x}): {:?}",
                        binding.keysym, key.keycode, key.modifiers, error
                    );
                    Ok(false)
                }
                Err(error) => Err(error.into()),
            }
        }

        fn ungrab(&mut self, key: NativeGrab) -> Result<(), BackendError> {
            self.0
                .ungrab_key(key.keycode, key.root, ModMask::from(key.modifiers))?
                .check()?;
            Ok(())
        }

        fn clear_root(&mut self, root: u32) -> Result<(), BackendError> {
            self.0.ungrab_key(Grab::ANY, root, ModMask::ANY)?.check()?;
            Ok(())
        }
    }

    pub(super) struct X11KeyOps<C: Connection> {
        conn: Arc<C>,
        pub(super) text_layouts: TextLayouts,
        cache: HashMap<u8, u32>,
        numlock_mask: Arc<Mutex<u16>>,
        ids: X11IdRegistry,
        /// Cached full keyboard mapping (keysyms array + keysyms_per_keycode)
        /// Populated on first use, invalidated by clear_cache().
        full_keymap: Option<(Vec<u32>, u8, u8)>, // (keysyms, per_keycode, min_keycode)
        passive_grabs: Mutex<InstalledGrabs>,
    }

    impl<C: Connection> X11KeyOps<C> {
        pub(super) fn new(conn: Arc<C>, numlock_mask: Arc<Mutex<u16>>, ids: X11IdRegistry) -> Self {
            let mut ops = Self {
                conn: conn.clone(),
                text_layouts: x11rb_text::subscribe(conn.as_ref()).unwrap_or_default(),
                cache: HashMap::new(),
                numlock_mask,
                ids,
                full_keymap: None,
                passive_grabs: Mutex::new(InstalledGrabs::default()),
            };
            let _ = ops.detect_and_store_numlock();
            ops
        }

        /// Ensure the full keyboard mapping is cached
        fn ensure_keymap_cached(&mut self) -> Result<(&[u32], u8, u8), BackendError> {
            if self.full_keymap.is_none() {
                let setup = self.conn.setup();
                let min = setup.min_keycode;
                let max = setup.max_keycode;
                let mapping = self
                    .conn
                    .get_keyboard_mapping(min, (max - min) + 1)?
                    .reply()?;
                let per = mapping.keysyms_per_keycode;
                self.full_keymap = Some((mapping.keysyms, per, min));

                // Pre-populate the keysym cache for all keycodes
                if let Some(ref km) = self.full_keymap {
                    let per_usize = km.1 as usize;
                    for offset in 0..((km.0.len()) / per_usize.max(1)) {
                        let kc = km.2 + offset as u8;
                        if let Some(&ks) = km.0.get(offset * per_usize) {
                            if ks != 0 {
                                self.cache.insert(kc, ks);
                            }
                        }
                    }
                }
            }
            let km = self
                .full_keymap
                .as_ref()
                .ok_or_else(|| BackendError::Message("keymap not initialized".into()))?;
            Ok((&km.0, km.1, km.2))
        }

        fn detect_and_store_numlock(&mut self) -> Result<(), BackendError> {
            // Populate the keymap cache during initialization so we
            // don't need to query it again later
            let (keysyms, per, min) = self.ensure_keymap_cached()?;
            let per_usize = per as usize;

            const XK_NUM_LOCK: u32 = 0xFF7F;
            let mut numkc: u8 = 0;
            let max = min as usize + keysyms.len() / per_usize.max(1);
            for kc_usize in (min as usize)..max {
                let idx = (kc_usize - min as usize) * per_usize;
                if idx < keysyms.len() {
                    for i in 0..per_usize {
                        if keysyms[idx + i] == XK_NUM_LOCK {
                            numkc = kc_usize as u8;
                            break;
                        }
                    }
                }
                if numkc != 0 {
                    break;
                }
            }

            let mask = if numkc == 0 {
                0
            } else {
                self.find_modifier_mask(numkc)? as u16
            };

            *self.numlock_mask.lock_safe() = mask;
            Ok(())
        }

        fn find_modifier_mask(&self, target_keycode: u8) -> Result<u8, BackendError> {
            let mm = self.conn.get_modifier_mapping()?.reply()?;
            let per = mm.keycodes_per_modifier() as usize;
            for mod_index in 0..8 {
                let start = mod_index * per;
                let end = start + per;
                if end <= mm.keycodes.len() {
                    for &kc in &mm.keycodes[start..end] {
                        if kc == target_keycode && kc != 0 {
                            return Ok(1 << mod_index);
                        }
                    }
                }
            }
            Ok(0)
        }

        fn resolve_key_grabs(
            &self,
            root: WindowId,
            bindings: &[(Mods, KeySym)],
        ) -> Result<ResolvedGrabs, BackendError> {
            let r = self.ids.x11(root)?;
            let numlock = KeyButMask::from(*self.numlock_mask.lock_safe());
            let setup = self.conn.setup();
            let min = setup.min_keycode;
            let max = setup.max_keycode;
            let mapping = self
                .conn
                .get_keyboard_mapping(min, (max - min) + 1)?
                .reply()?;
            let per = usize::from(mapping.keysyms_per_keycode).max(1);
            let mut desired = ResolvedGrabs::new(r);
            for &(mods, keysym) in bindings {
                let critical = (keysym == crate::backend::common_define::keys::KEY_Escape
                    && mods.is_empty())
                    || (keysym == crate::backend::common_define::keys::KEY_Return
                        && mods == (Mods::ALT | Mods::CONTROL));
                let base = mods_to_x11(mods, numlock);
                let combos = lock_modifier_combinations(base, KeyButMask::LOCK, numlock);
                for (offset, keysyms) in mapping.keysyms.chunks(per).enumerate() {
                    if keysyms.first() == Some(&keysym) {
                        for modifiers in combos {
                            desired.add(min + offset as u8, modifiers.bits(), keysym, critical);
                        }
                    }
                }
            }
            Ok(desired)
        }

        fn update_key_grabs(
            &self,
            root: WindowId,
            bindings: &[(Mods, KeySym)],
            replace: bool,
        ) -> Result<(), BackendError> {
            let mut requests = X11GrabRequests(&*self.conn);
            let mut installed = self.passive_grabs.lock_safe();
            if replace {
                installed.replace(&mut requests, |_| self.resolve_key_grabs(root, bindings))?;
            } else {
                installed.add(&mut requests, |_| self.resolve_key_grabs(root, bindings))?;
            }
            self.conn.flush()?;
            Ok(())
        }
    }

    impl<C: Connection + Send + Sync + 'static> KeyOps for X11KeyOps<C> {
        fn clean_mods(&self, raw: u16) -> Mods {
            let numlock = *self.numlock_mask.lock_safe();
            let raw_mask = x11rb::protocol::xproto::KeyButMask::from(raw);
            let numlock_mask = x11rb::protocol::xproto::KeyButMask::from(numlock);
            super::adapter::mods_from_x11(raw_mask, numlock_mask)
        }

        fn clear_key_grabs(&self, root: WindowId) -> Result<(), BackendError> {
            let r = self.ids.x11(root)?;
            self.passive_grabs
                .lock_safe()
                .clear_root(&mut X11GrabRequests(&*self.conn), r)
        }

        fn grab_keys(
            &self,
            root: WindowId,
            bindings: &[(Mods, KeySym)],
        ) -> Result<(), BackendError> {
            self.update_key_grabs(root, bindings, false)
        }

        fn replace_key_grabs(
            &self,
            root: WindowId,
            bindings: &[(Mods, KeySym)],
        ) -> Result<(), BackendError> {
            self.update_key_grabs(root, bindings, true)
        }

        fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
            if let Some(&ks) = self.cache.get(&keycode) {
                return Ok(ks);
            }

            // Ensure full keymap is cached and use it
            let (keysyms, per, min) = self.ensure_keymap_cached()?;
            let per_usize = per as usize;
            if keycode >= min && per_usize > 0 {
                let offset = (keycode - min) as usize;
                if let Some(&ks) = keysyms.get(offset * per_usize) {
                    return Ok(ks);
                }
            }

            Ok(0)
        }

        fn second_level_keysym(&self, keycode: u8) -> Option<KeySym> {
            let (symbols, per, min) = self.full_keymap.as_ref()?;
            if *per < 2 {
                return None;
            }
            let start = usize::from(keycode.checked_sub(*min)?) * usize::from(*per);
            symbols.get(start + 1).copied().filter(|&sym| sym != 0)
        }

        fn mapped_text_keysym(&mut self, keycode: u8, state: u16) -> Option<KeySym> {
            self.text_layouts.symbol(keycode, state)
        }

        fn clear_cache(&mut self) {
            self.cache.clear();
            self.full_keymap = None;
            self.text_layouts
                .refresh(|| x11rb_text::read(self.conn.as_ref()));
            // MappingNotify also covers modifier-map changes (for example
            // `xmodmap -e 'add mod2 = Num_Lock'`). The NumLock mask is shared
            // with button grabs and `clean_mods`, and the key grabs that follow
            // this call read it, so detect it again from the new mapping.
            if let Err(error) = self.detect_and_store_numlock() {
                warn!("could not re-detect the NumLock modifier after a mapping change: {error}");
            }
        }

        fn grab_keyboard(&self, root: WindowId) -> Result<(), BackendError> {
            let r = self.ids.x11(root)?;
            let reply = self
                .conn
                .grab_keyboard(
                    false,
                    r,
                    x11rb::CURRENT_TIME,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .reply()?;
            // A refused grab replies successfully with a non-Success status.
            // Reading it is what makes "never show a pretend lock the keyboard
            // is not actually grabbed for" true rather than aspirational.
            if reply.status != GrabStatus::SUCCESS {
                return Err(BackendError::Message(format!(
                    "keyboard grab refused: {:?}",
                    reply.status
                )));
            }
            self.conn.flush()?;
            Ok(())
        }

        fn modal_key_release_needs_grab(&self) -> bool {
            true
        }

        fn modal_key_still_down(&self, code: u8) -> bool {
            self.conn
                .query_keymap()
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| crate::backend::x11::wm::key_repeat::held(&reply.keys, code))
        }

        fn ungrab_keyboard(&self) -> Result<(), BackendError> {
            self.conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
            self.conn.flush()?;
            Ok(())
        }
    }
}

mod output_ops {
    use crate::backend::api::{OutputInfo, OutputOps, ScreenInfo};
    use crate::backend::common_define::OutputId;
    use crate::backend::x11::wm::{
        DEFAULT_OUTPUT_REFRESH_MHZ, build_output_info, fallback_output, output_at,
    };
    use std::sync::{Arc, Mutex};
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
    use x11rb::protocol::xproto::ConnectionExt as XprotoExt;

    /// Calculate refresh rate in millihertz from a RandR ModeInfo.
    fn calc_refresh_mhz(mode: &randr::ModeInfo) -> u32 {
        crate::backend::x11::wm::mode_refresh_millihz(
            mode.dot_clock,
            mode.htotal,
            mode.vtotal,
            u32::from(mode.mode_flags) & u32::from(randr::ModeFlag::INTERLACE) != 0,
            u32::from(mode.mode_flags) & u32::from(randr::ModeFlag::DOUBLE_SCAN) != 0,
        )
    }

    type OutputSnapshot = (Vec<OutputInfo>, bool);

    pub(super) struct X11OutputOps<C: Connection> {
        conn: Arc<C>,
        root: u32,
        sw: i32,
        sh: i32,
        /// Cached output layout - invalidated on RandR events
        /// Cache the output list and its provenance as a single observation.
        cached_outputs: Arc<Mutex<Option<OutputSnapshot>>>,
        /// VRR-capable outputs: output_id -> true if VRR supported
        vrr_capable_outputs: Arc<Mutex<std::collections::HashMap<u32, bool>>>,
    }

    impl<C: Connection> X11OutputOps<C> {
        pub(super) fn new(conn: Arc<C>, root: u32, sw: i32, sh: i32) -> Self {
            Self {
                conn,
                root,
                sw,
                sh,
                cached_outputs: Arc::new(Mutex::new(None)),
                vrr_capable_outputs: Arc::new(Mutex::new(std::collections::HashMap::new())),
            }
        }

        /// Invalidate output cache - call on RandR events
        fn invalidate_cache(&self) {
            if let Ok(mut cache) = self.cached_outputs.lock() {
                *cache = None;
            }
        }

        /// Check if output supports VRR (Variable Refresh Rate)
        /// Queries for "vrr_capable" property on the output
        fn query_output_vrr_capable(&self, output: u32) -> bool {
            // Try to get VRR property via atom lookup
            if let Ok(atom_cookie) = self.conn.intern_atom(false, b"vrr_capable") {
                if let Ok(atom_reply) = atom_cookie.reply() {
                    let vrr_atom = atom_reply.atom;
                    if vrr_atom > 0 {
                        // Try to read the property
                        if let Ok(prop_cookie) = self.conn.randr_get_output_property(
                            output,
                            vrr_atom,
                            x11rb::protocol::xproto::AtomEnum::ANY,
                            0,     // offset
                            1,     // length (single value)
                            false, // delete
                            false, // pending
                        ) {
                            if let Ok(prop) = prop_cookie.reply() {
                                if prop.format == 8 && prop.num_items > 0 {
                                    if !prop.data.is_empty() {
                                        return prop.data[0] != 0;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            false
        }

        /// Read the connector's EDID blob via RandR and parse HDR Static Metadata.
        fn query_output_edid_hdr(
            &self,
            output: u32,
        ) -> Option<crate::backend::edid::EdidHdrCapabilities> {
            let edid_atom = self
                .conn
                .intern_atom(false, b"EDID")
                .ok()?
                .reply()
                .ok()?
                .atom;
            let prop = self
                .conn
                .randr_get_output_property(output, edid_atom, 0u32, 0, 256, false, false)
                .ok()?
                .reply()
                .ok()?;
            if prop.data.len() < 128 {
                return None;
            }
            crate::backend::edid::parse_edid_hdr_from_bytes(&prop.data)
        }

        /// Check if output supports HDR
        /// Queries for "max_bpc" property on the output (>= 10 indicates HDR support)
        fn query_output_hdr_capable(&self, output: u32) -> bool {
            // Try to get max_bpc property via atom lookup
            if let Ok(atom_cookie) = self.conn.intern_atom(false, b"max_bpc") {
                if let Ok(atom_reply) = atom_cookie.reply() {
                    let max_bpc_atom = atom_reply.atom;
                    if max_bpc_atom > 0 {
                        // Try to read the property
                        if let Ok(prop_cookie) = self.conn.randr_get_output_property(
                            output,
                            max_bpc_atom,
                            x11rb::protocol::xproto::AtomEnum::INTEGER,
                            0,     // offset
                            1,     // length (single value)
                            false, // delete
                            false, // pending
                        ) {
                            if let Ok(prop) = prop_cookie.reply() {
                                // x11rb un-swaps format=32 property data to host
                                // byte order at the connection layer; reading as
                                // little-endian was wrong on big-endian hosts.
                                // RandR's reply has no value32() helper so we
                                // call from_ne_bytes directly (the format=32
                                // codepath that xproto's value32 takes).
                                if prop.format == 32 && prop.data.len() >= 4 {
                                    let value = u32::from_ne_bytes([
                                        prop.data[0],
                                        prop.data[1],
                                        prop.data[2],
                                        prop.data[3],
                                    ]);
                                    return value >= 10;
                                }
                            }
                        }
                    }
                }
            }
            // Fallback: assume HDR capable (let config decide)
            true
        }

        // Keep pointer hit tests on the borrowed layout. Only the enumeration
        // API needs an owned snapshot. Never hold the cache lock over RandR.
        fn with_cached_outputs<R>(&self, read: impl FnOnce(&OutputSnapshot) -> R) -> R {
            if let Ok(cache) = self.cached_outputs.lock()
                && let Some(outputs) = cache.as_ref()
            {
                return read(outputs);
            }

            let outputs = self.query_outputs_internal();
            if let Ok(mut cache) = self.cached_outputs.lock() {
                return read(cache.insert(outputs));
            }
            read(&outputs)
        }

        /// Internal query method (does the actual X11 round-trips)
        fn query_outputs_internal(&self) -> OutputSnapshot {
            // Try RandR 1.5 first (monitors API)
            if let Ok(ver) = self.conn.randr_query_version(1, 5) {
                if let Ok(v) = ver.reply() {
                    if (v.major_version > 1) || (v.major_version == 1 && v.minor_version >= 5) {
                        if let Ok(cookie) = self.conn.randr_get_monitors(self.root, true) {
                            if let Ok(reply) = cookie.reply() {
                                // Pre-fetch screen resources for mode info lookup
                                let modes: Vec<randr::ModeInfo> = self
                                    .conn
                                    .randr_get_screen_resources_current(self.root)
                                    .ok()
                                    .and_then(|c| c.reply().ok())
                                    .map(|r| r.modes)
                                    .unwrap_or_default();

                                let mut out = Vec::with_capacity(4);
                                let mut authoritative = true;
                                for (i, m) in reply.monitors.into_iter().enumerate() {
                                    if m.width > 0 && m.height > 0 {
                                        // Resolve refresh rate: output → output_info → crtc → crtc_info → mode
                                        let refresh = m
                                            .outputs
                                            .first()
                                            .and_then(|&output| {
                                                self.conn
                                                    .randr_get_output_info(output, 0)
                                                    .ok()?
                                                    .reply()
                                                    .ok()
                                            })
                                            .and_then(|oi| {
                                                if oi.crtc == 0 {
                                                    return None;
                                                }
                                                self.conn
                                                    .randr_get_crtc_info(oi.crtc, 0)
                                                    .ok()?
                                                    .reply()
                                                    .ok()
                                            })
                                            .and_then(|ci| {
                                                modes
                                                    .iter()
                                                    .find(|mode| mode.id == ci.mode)
                                                    .map(calc_refresh_mhz)
                                            })
                                            .unwrap_or(DEFAULT_OUTPUT_REFRESH_MHZ);

                                        let (hdr_capable, hdr_metadata) =
                                            if let Some(&first_output) = m.outputs.first() {
                                                let caps = self.query_output_edid_hdr(first_output);
                                                let bpc_capable =
                                                    self.query_output_hdr_capable(first_output);
                                                (bpc_capable || caps.is_some(), caps)
                                            } else {
                                                (false, None)
                                            };

                                        let id = m
                                            .outputs
                                            .first()
                                            .copied()
                                            .map(|output| OutputId(output as u64))
                                            .unwrap_or(OutputId(i as u64));
                                        let name = m
                                            .outputs
                                            .first()
                                            .and_then(|&output| {
                                                self.conn
                                                    .randr_get_output_info(output, 0)
                                                    .ok()?
                                                    .reply()
                                                    .ok()
                                                    .and_then(|info| {
                                                        authoritative &= info.status
                                                            == randr::SetConfig::SUCCESS;
                                                        String::from_utf8(info.name).ok()
                                                    })
                                            })
                                            .filter(|name| !name.is_empty());
                                        authoritative &= name.is_some();
                                        let name = name.unwrap_or_else(|| format!("Monitor-{}", i));

                                        out.push(build_output_info(
                                            id,
                                            name,
                                            m.x as i32,
                                            m.y as i32,
                                            m.width as i32,
                                            m.height as i32,
                                            refresh,
                                            hdr_capable,
                                            hdr_metadata,
                                        ));

                                        // Check for VRR support on this output
                                        if let Some(&first_output) = m.outputs.first() {
                                            if self.query_output_vrr_capable(first_output) {
                                                if let Ok(mut vrr_map) =
                                                    self.vrr_capable_outputs.lock()
                                                {
                                                    vrr_map.insert(first_output, true);
                                                    log::info!(
                                                        "backend: Output {} supports VRR",
                                                        first_output
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                if !out.is_empty() {
                                    return (out, authoritative);
                                }
                            }
                        }
                    }
                }
            }

            self.query_crtc_outputs()
        }

        // Also used when RandR 1.5 is unavailable or reports no monitors.
        fn query_crtc_outputs(&self) -> OutputSnapshot {
            // Fallback: RandR 1.2 CRTC enumeration
            if let Ok(cookie) = self.conn.randr_get_screen_resources_current(self.root) {
                if let Ok(resources) = cookie.reply() {
                    let modes = &resources.modes;
                    let mut out = Vec::with_capacity(4);
                    let mut authoritative = true;
                    for (i, crtc) in resources.crtcs.iter().enumerate() {
                        let Some(ci) = self
                            .conn
                            .randr_get_crtc_info(*crtc, 0)
                            .ok()
                            .and_then(|cookie| cookie.reply().ok())
                        else {
                            // Partial observations are useful to legacy callers,
                            // but missing replies cannot prove monitor removal.
                            authoritative = false;
                            continue;
                        };
                        authoritative &= ci.status == randr::SetConfig::SUCCESS;
                        if ci.width > 0 && ci.height > 0 {
                            let refresh = modes
                                .iter()
                                .find(|m| m.id == ci.mode)
                                .map(calc_refresh_mhz)
                                .unwrap_or(DEFAULT_OUTPUT_REFRESH_MHZ);
                            let first_output = ci.outputs.first().copied();
                            let id = first_output
                                .map(|output| OutputId(output as u64))
                                .unwrap_or(OutputId((*crtc) as u64));
                            let name = first_output
                                .and_then(|output| {
                                    self.conn
                                        .randr_get_output_info(output, 0)
                                        .ok()?
                                        .reply()
                                        .ok()
                                        .and_then(|info| {
                                            authoritative &=
                                                info.status == randr::SetConfig::SUCCESS;
                                            String::from_utf8(info.name).ok()
                                        })
                                })
                                .filter(|name| !name.is_empty());
                            authoritative &= name.is_some();
                            let name = name.unwrap_or_else(|| format!("CRTC-{}", i));
                            let (hdr_capable, hdr_metadata) = if let Some(output) = first_output {
                                let caps = self.query_output_edid_hdr(output);
                                (
                                    self.query_output_hdr_capable(output) || caps.is_some(),
                                    caps,
                                )
                            } else {
                                (false, None)
                            };
                            out.push(build_output_info(
                                id,
                                name,
                                ci.x as i32,
                                ci.y as i32,
                                ci.width as i32,
                                ci.height as i32,
                                refresh,
                                hdr_capable,
                                hdr_metadata,
                            ));
                        }
                    }
                    if !out.is_empty() {
                        return (out, authoritative);
                    }
                }
            }

            // Ultimate fallback: single screen
            (vec![fallback_output("Default", self.sw, self.sh)], false)
        }
    }

    impl<C: Connection + Send + Sync + 'static> OutputOps for X11OutputOps<C> {
        fn screen_info(&self) -> ScreenInfo {
            ScreenInfo {
                width: self.sw,
                height: self.sh,
            }
        }

        fn output_at(&self, x: i32, y: i32) -> Option<OutputId> {
            self.with_cached_outputs(|(outputs, _)| output_at(outputs, x, y))
        }

        fn enumerate_outputs(&self) -> Vec<OutputInfo> {
            self.enumerate_outputs_with_provenance().0
        }

        fn enumerate_outputs_with_provenance(&self) -> OutputSnapshot {
            self.with_cached_outputs(Clone::clone)
        }

        fn invalidate_output_cache(&self) {
            self.invalidate_cache();
        }

        fn set_gamma_ramp(
            &self,
            output: OutputId,
            red: &[u16],
            green: &[u16],
            blue: &[u16],
        ) -> Result<(), crate::backend::error::BackendError> {
            let crtc = self.output_to_crtc(output.0 as u32);
            if let Some(crtc_id) = crtc {
                self.conn
                    .randr_set_crtc_gamma(crtc_id, red, green, blue)
                    .map_err(|e| crate::backend::error::BackendError::Message(e.to_string()))?;
                self.conn
                    .flush()
                    .map_err(|e| crate::backend::error::BackendError::Message(e.to_string()))?;
            }
            Ok(())
        }

        fn get_gamma_ramp(&self, output: OutputId) -> Option<(Vec<u16>, Vec<u16>, Vec<u16>)> {
            let crtc = self.output_to_crtc(output.0 as u32)?;
            let gamma_size = self
                .conn
                .randr_get_crtc_gamma_size(crtc)
                .ok()?
                .reply()
                .ok()?;
            let reply = self.conn.randr_get_crtc_gamma(crtc).ok()?.reply().ok()?;
            let _ = gamma_size;
            Some((
                reply.red.to_vec(),
                reply.green.to_vec(),
                reply.blue.to_vec(),
            ))
        }
    }

    impl<C: Connection + Send + Sync + 'static> X11OutputOps<C> {
        fn output_to_crtc(&self, output_id: u32) -> Option<u32> {
            let resources = self
                .conn
                .randr_get_screen_resources_current(self.root)
                .ok()?
                .reply()
                .ok()?;
            // The CRTC fallback uses the CRTC itself as OutputId when it
            // has no connector. Accept that ID just as the XCB backend does.
            if resources.crtcs.contains(&output_id) {
                return Some(output_id);
            }
            for &output in &resources.outputs {
                if output == output_id {
                    let info = self
                        .conn
                        .randr_get_output_info(output, 0)
                        .ok()?
                        .reply()
                        .ok()?;
                    if info.crtc != 0 {
                        return Some(info.crtc);
                    }
                }
            }
            None
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use x11rb::protocol::xproto::{AtomEnum, PropMode};
        use x11rb::rust_connection::RustConnection;

        #[test]
        fn output_hit_tests_borrow_one_snapshot_until_randr_invalidation() {
            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (conn, screen) = RustConnection::connect(Some(x11.name())).unwrap();
            let root = conn.setup().roots[screen].root;
            let ops = X11OutputOps::new(Arc::new(conn), root, 800, 600);
            let mut left = fallback_output("Left", 640, 480);
            left.id = OutputId(u64::MAX);
            left.x = -640;
            let outputs = vec![left, fallback_output("Right", 800, 600)];
            let storage = outputs.as_ptr();
            *ops.cached_outputs.lock().unwrap() = Some((outputs, false));

            assert_eq!(ops.with_cached_outputs(|(list, _)| list.as_ptr()), storage);
            assert_eq!(ops.output_at(-1, 200), Some(OutputId(u64::MAX)));
            assert_eq!(ops.output_at(0, 200), Some(OutputId(0)));
            assert_eq!(ops.output_at(800, 200), None);
            let (owned, authoritative) = ops.enumerate_outputs_with_provenance();
            assert!(!authoritative);
            assert_ne!(owned.as_ptr(), storage);

            ops.invalidate_output_cache();
            assert!(ops.cached_outputs.lock().unwrap().is_none());
            let id = ops.output_at(0, 0).expect("active Xvfb monitor");
            let fresh = ops.enumerate_outputs();
            assert_eq!(output_at(&fresh, 0, 0), Some(id));
            assert!(fresh.iter().all(|output| output.id != OutputId(u64::MAX)));
        }

        #[test]
        fn randr_refresh_uses_scan_flags_not_sync_polarity() {
            for (mode_flags, expected) in [
                (
                    randr::ModeFlag::HSYNC_POSITIVE | randr::ModeFlag::VSYNC_POSITIVE,
                    60_000,
                ),
                (
                    randr::ModeFlag::HSYNC_NEGATIVE | randr::ModeFlag::VSYNC_NEGATIVE,
                    60_000,
                ),
                (randr::ModeFlag::INTERLACE, 120_000),
                (randr::ModeFlag::DOUBLE_SCAN, 30_000),
            ] {
                let mode = randr::ModeInfo {
                    dot_clock: 148_500_000,
                    htotal: 2200,
                    vtotal: 1125,
                    mode_flags,
                    ..Default::default()
                };
                assert_eq!(calc_refresh_mhz(&mode), expected);
            }
        }

        #[test]
        fn crtc_fallback_preserves_connector_hdr_metadata() {
            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (conn, screen) = RustConnection::connect(Some(x11.name())).unwrap();
            let conn = Arc::new(conn);
            let root = conn.setup().roots[screen].root;
            let ops = X11OutputOps::new(Arc::clone(&conn), root, 800, 600);
            let resources = conn
                .randr_get_screen_resources_current(root)
                .unwrap()
                .reply()
                .unwrap();
            let output = resources.outputs[0];
            let bpc_atom = conn
                .intern_atom(false, b"max_bpc")
                .unwrap()
                .reply()
                .unwrap()
                .atom;
            conn.randr_change_output_property(
                output,
                bpc_atom,
                AtomEnum::INTEGER.into(),
                32,
                PropMode::REPLACE,
                1,
                &8u32.to_ne_bytes(),
            )
            .unwrap()
            .check()
            .unwrap();
            let edid_atom = conn
                .intern_atom(false, b"EDID")
                .unwrap()
                .reply()
                .unwrap()
                .atom;
            let mut edid = [0u8; 256];
            edid[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
            edid[126] = 1;
            // CTA extension with PQ and explicit luminance metadata.
            edid[128..139].copy_from_slice(&[2, 3, 11, 0, 0xe6, 6, 4, 1, 96, 64, 1]);
            conn.randr_change_output_property(
                output,
                edid_atom,
                AtomEnum::INTEGER.into(),
                8,
                PropMode::REPLACE,
                edid.len() as u32,
                &edid,
            )
            .unwrap()
            .check()
            .unwrap();

            let (outputs, authoritative) = ops.query_crtc_outputs();
            assert!(
                authoritative,
                "active RandR output has a real connector name"
            );
            let info = outputs
                .iter()
                .find(|info| info.id == OutputId(output as u64))
                .unwrap();
            assert!(
                info.hdr_capable,
                "EDID capability must survive the CRTC fallback"
            );
            let caps = info
                .hdr_metadata
                .as_ref()
                .expect("fallback lost EDID metadata");
            assert!(caps.supports_pq);
            assert_eq!(caps.max_luminance_nits, 400.0);
            assert_eq!(caps.max_frame_average_nits, 200.0);
        }

        #[test]
        fn gamma_ramps_accept_crtc_fallback_ids() {
            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (conn, screen) = RustConnection::connect(Some(x11.name())).unwrap();
            let conn = Arc::new(conn);
            let root = conn.setup().roots[screen].root;
            let ops = X11OutputOps::new(Arc::clone(&conn), root, 800, 600);
            let resources = conn
                .randr_get_screen_resources_current(root)
                .unwrap()
                .reply()
                .unwrap();
            let crtc = resources.crtcs[0];
            assert_eq!(ops.output_to_crtc(crtc), Some(crtc));
            assert_eq!(ops.output_to_crtc(0), None);
            let connector = resources.outputs[0];
            assert_eq!(ops.output_to_crtc(connector), Some(crtc));
            let gamma = ops
                .get_gamma_ramp(OutputId(crtc as u64))
                .expect("CRTC gamma is readable");
            assert!(!gamma.0.is_empty());
            let ramp = vec![12345; gamma.0.len()];
            ops.set_gamma_ramp(OutputId(crtc as u64), &ramp, &ramp, &ramp)
                .unwrap();
            let updated = ops.get_gamma_ramp(OutputId(crtc as u64)).unwrap();
            assert_eq!(updated, (ramp.clone(), ramp.clone(), ramp));
        }
    }
}

mod property_ops {
    use super::ids::X11IdRegistry;
    use crate::backend::api::{
        AllowedAction, IconData, MaximizeAxes, MinimizedRestoreState, MotifWmHints, NetWmState,
        NormalHints, PropertyOps as PropertyOpsTrait, RestartProperty, StrutPartial, WindowType,
        WmHints,
    };
    use crate::backend::common_define::WindowId;
    use crate::backend::error::BackendError;
    use crate::backend::x11::wm::{
        AllowedActionAtoms, NetWmStateAtoms, WindowTypeAtoms, atom_for_allowed_action,
        atom_for_net_wm_state, decode_text_property,
        floating_restore::{
            FLOATING_RESTORE_V1_LONG_LENGTH, decode_floating_restore_v1, encode_floating_restore_v1,
        },
        maximize_restore::{
            MAXIMIZE_RESTORE_V1_LONG_LENGTH, decode_maximize_restore_v1, encode_maximize_restore_v1,
        },
        minimized_restore::{
            MINIMIZED_RESTORE_V1_LONG_LENGTH, decode_minimized_restore_v1,
            encode_minimized_restore_v1,
        },
        net_wm_ping_message, net_wm_sync_request_message, parse_gtk_frame_extents, parse_icon_data,
        parse_motif_hints, parse_normal_hints, parse_opaque_region, parse_strut,
        parse_strut_partial, parse_wm_class, parse_wm_hints, protocol_supported,
        window_type_from_atom, with_maximize_atoms,
    };
    use crate::backend::x11rb::Atoms;
    use std::sync::Arc;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    use x11rb::wrapper::ConnectionExt as _;
    use x11rb::x11_utils::Serialize;

    // Caps for client-supplied property fetches. A hostile or buggy client can
    // set an arbitrarily large property on its own windows; reading without a
    // cap pulls it wholesale into the WM's address space. Each cap is generous
    // for legitimate use but bounds the worst case:
    //   - Icon: 16 MB worth of u32 (~one 2048×2048 icon, or several 256×256).
    //   - Opaque region: 1 M u32 = 256 K rects = 4 MB.
    //   - Text property (UTF-8 / Latin-1, format=8): 256 KB. EWMH titles are
    //     conventionally well under 4 KB.
    //   - Atom list (e.g. _NET_WM_STATE): 4 K atoms = 16 KB. There aren't that
    //     many distinct states per window in practice.
    pub(super) use crate::backend::ewmh_properties::MAX_ICON_ITEMS_U32;
    pub(super) use crate::backend::ewmh_properties::MAX_OPAQUE_REGION_ITEMS_U32;
    pub(super) const MAX_TEXT_PROPERTY_BYTES: u32 = 256 * 1024;
    pub(super) const MAX_ATOM_LIST_ITEMS: u32 = 4096;

    /// Decode a `_NET_WM_STATE` reply for a read-modify-write that will
    /// REPLACE the property.
    ///
    /// - Absent, or not an ATOM list: `Some(vec![])`. The WM owns the property
    ///   once it manages the window, so the next write rewrites a client's
    ///   wrong-typed value as a well-formed ATOM list; refusing it would make
    ///   every later maximize/fullscreen/minimize publish for the window fail.
    /// - A complete ATOM list: `Some(atoms)`.
    /// - An ATOM list that cannot be read whole (wrong format, a length that
    ///   does not match the reply, bytes left over, more than
    ///   `MAX_ATOM_LIST_ITEMS`): `None`, because writing back only the part
    ///   that was read would drop the client's remaining states.
    pub(super) fn decode_net_wm_state_list(
        actual_type: u32,
        atom_type: u32,
        format: u8,
        value_len: u32,
        bytes_after: u32,
        values: &[u32],
    ) -> Option<Vec<u32>> {
        // A GetProperty for the wrong type (NONE included) answers with the
        // stored type and no value, so there is nothing of the client's to
        // keep.
        if actual_type != atom_type {
            return Some(Vec::new());
        }
        let len = u32::try_from(values.len()).ok()?;
        (format == 32 && value_len == len && bytes_after == 0 && len <= MAX_ATOM_LIST_ITEMS)
            .then(|| values.to_vec())
    }

    pub(super) struct X11PropertyOps<C: Connection> {
        conn: Arc<C>,
        atoms: Atoms,
        ids: X11IdRegistry,
    }

    impl<C: Connection> X11PropertyOps<C> {
        pub(super) fn new(conn: Arc<C>, atoms: Atoms, ids: X11IdRegistry) -> Self {
            Self { conn, atoms, ids }
        }
    }

    impl<C: Connection + Send + Sync + 'static> X11PropertyOps<C> {
        fn get_text_property(&self, win: WindowId, atom: Atom) -> Option<String> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                // GetProperty lengths count 32-bit units, not bytes.
                .get_property(
                    false,
                    w,
                    atom,
                    AtomEnum::ANY,
                    0,
                    MAX_TEXT_PROPERTY_BYTES / 4,
                )
                .ok()?
                .reply()
                .ok()?;

            if reply.value.is_empty() || reply.format != 8 {
                return None;
            }

            decode_text_property(
                &reply.value,
                reply.type_,
                self.atoms.UTF8_STRING,
                u32::from(AtomEnum::STRING),
            )
        }

        /// Read `_NET_WM_STATE` through [`decode_net_wm_state_list`]: `None`
        /// for an ATOM list that cannot be read whole. A failed reply is an
        /// error.
        fn read_net_wm_state_list(&self, win: WindowId) -> Result<Option<Vec<u32>>, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._NET_WM_STATE,
                    AtomEnum::ATOM,
                    0,
                    MAX_ATOM_LIST_ITEMS,
                )?
                .reply()?;
            let values: Vec<u32> = reply.value32().into_iter().flatten().collect();
            Ok(decode_net_wm_state_list(
                reply.type_,
                u32::from(AtomEnum::ATOM),
                reply.format,
                reply.value_len,
                reply.bytes_after,
                &values,
            ))
        }

        /// The state list a read-modify-write replaces. A list that cannot be
        /// read whole is an error, as on xcb: REPLACE-ing it with the part
        /// that was read would drop the client's remaining states.
        fn get_net_wm_state_atoms(&self, win: WindowId) -> Result<Vec<u32>, BackendError> {
            self.read_net_wm_state_list(win)?
                .ok_or_else(|| BackendError::Message("malformed _NET_WM_STATE".into()))
        }

        fn set_net_wm_state_atoms(&self, win: WindowId, atoms: &[u32]) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    w,
                    self.atoms._NET_WM_STATE,
                    AtomEnum::ATOM,
                    atoms,
                )?
                .check()?;
            Ok(())
        }

        fn add_net_wm_state_atom(&self, win: WindowId, atom: u32) -> Result<(), BackendError> {
            let mut states = self.get_net_wm_state_atoms(win)?;
            if !states.contains(&atom) {
                states.push(atom);
                self.set_net_wm_state_atoms(win, &states)?;
            }
            Ok(())
        }

        fn remove_net_wm_state_atom(&self, win: WindowId, atom: u32) -> Result<(), BackendError> {
            let mut states = self.get_net_wm_state_atoms(win)?;
            let len_before = states.len();
            states.retain(|&a| a != atom);
            if states.len() != len_before {
                self.set_net_wm_state_atoms(win, &states)?;
            }
            Ok(())
        }

        fn window_type_atoms(&self) -> WindowTypeAtoms<u32> {
            WindowTypeAtoms {
                desktop: self.atoms._NET_WM_WINDOW_TYPE_DESKTOP,
                dock: self.atoms._NET_WM_WINDOW_TYPE_DOCK,
                toolbar: self.atoms._NET_WM_WINDOW_TYPE_TOOLBAR,
                menu: self.atoms._NET_WM_WINDOW_TYPE_MENU,
                utility: self.atoms._NET_WM_WINDOW_TYPE_UTILITY,
                splash: self.atoms._NET_WM_WINDOW_TYPE_SPLASH,
                dialog: self.atoms._NET_WM_WINDOW_TYPE_DIALOG,
                dropdown_menu: self.atoms._NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
                popup_menu: self.atoms._NET_WM_WINDOW_TYPE_POPUP_MENU,
                tooltip: self.atoms._NET_WM_WINDOW_TYPE_TOOLTIP,
                notification: self.atoms._NET_WM_WINDOW_TYPE_NOTIFICATION,
                combo: self.atoms._NET_WM_WINDOW_TYPE_COMBO,
                dnd: self.atoms._NET_WM_WINDOW_TYPE_DND,
            }
        }

        fn net_wm_state_atoms(&self) -> NetWmStateAtoms<u32> {
            NetWmStateAtoms {
                fullscreen: self.atoms._NET_WM_STATE_FULLSCREEN,
                maximized_vert: self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
                maximized_horz: self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                hidden: self.atoms._NET_WM_STATE_HIDDEN,
                above: self.atoms._NET_WM_STATE_ABOVE,
                below: self.atoms._NET_WM_STATE_BELOW,
                demands_attention: self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                sticky: self.atoms._NET_WM_STATE_STICKY,
                skip_taskbar: self.atoms._NET_WM_STATE_SKIP_TASKBAR,
                skip_pager: self.atoms._NET_WM_STATE_SKIP_PAGER,
            }
        }

        fn allowed_action_atoms(&self) -> AllowedActionAtoms<u32> {
            AllowedActionAtoms {
                move_: self.atoms._NET_WM_ACTION_MOVE,
                resize: self.atoms._NET_WM_ACTION_RESIZE,
                minimize: self.atoms._NET_WM_ACTION_MINIMIZE,
                maximize_horz: self.atoms._NET_WM_ACTION_MAXIMIZE_HORZ,
                maximize_vert: self.atoms._NET_WM_ACTION_MAXIMIZE_VERT,
                fullscreen: self.atoms._NET_WM_ACTION_FULLSCREEN,
                close: self.atoms._NET_WM_ACTION_CLOSE,
                stick: self.atoms._NET_WM_ACTION_STICK,
                above: self.atoms._NET_WM_ACTION_ABOVE,
                below: self.atoms._NET_WM_ACTION_BELOW,
            }
        }
    }

    impl<C: Connection + Send + Sync + 'static> PropertyOpsTrait for X11PropertyOps<C> {
        fn remote_resize_challenge(&self, win: WindowId) -> Result<Option<[u8; 32]>, BackendError> {
            let wid = self.ids.x11(win)?;
            let atom = self
                .conn
                .intern_atom(true, b"_JWM_REMOTE_RESIZE_CHALLENGE")?
                .reply()?
                .atom;
            if atom == 0 {
                return Ok(None);
            }
            self.conn.grab_server()?.check()?;
            let result = (|| -> Result<Option<[u8; 32]>, BackendError> {
                self.ids
                    .fence_resize_lifecycle(self.conn.as_ref(), wid, atom)?;
                let tree = self.conn.query_tree(wid)?.reply()?;
                if tree.parent != tree.root {
                    return Ok(None);
                }
                let reply = self
                    .conn
                    .get_property(false, wid, atom, AtomEnum::STRING, 0, 8)?
                    .reply()?;
                if reply.type_ != u32::from(AtomEnum::STRING)
                    || reply.format != 8
                    || reply.bytes_after != 0
                    || reply.length != 8
                {
                    return Ok(None);
                }
                Ok(reply.value.as_slice().try_into().ok())
            })();
            let release = self
                .conn
                .ungrab_server()
                .map_err(BackendError::from)
                .and_then(|cookie| cookie.check().map_err(BackendError::from));
            let flush = self.conn.flush().map_err(BackendError::from);
            match result {
                Ok(value) => {
                    release?;
                    flush?;
                    Ok(value)
                }
                Err(error) => {
                    let _ = release;
                    let _ = flush;
                    Err(error)
                }
            }
        }

        fn get_restart_property(
            &self,
            win: WindowId,
            property: RestartProperty,
        ) -> Result<Option<Vec<u8>>, BackendError> {
            let atom = match property {
                RestartProperty::Snapshot => self.atoms._JWM_RESTART_STATE_V1,
                RestartProperty::ClientGeneration => self.atoms._JWM_RESTART_GENERATION_V1,
            };
            let reply = self
                .conn
                .get_property(
                    false,
                    self.ids.x11(win)?,
                    atom,
                    AtomEnum::STRING,
                    0,
                    property.maximum_bytes().div_ceil(4) as u32,
                )?
                .reply()?;
            Ok(property
                .valid_reply(
                    reply.type_ == u32::from(AtomEnum::STRING),
                    reply.format,
                    reply.length,
                    reply.bytes_after,
                    &reply.value,
                )
                .then_some(reply.value))
        }

        fn set_restart_property(
            &self,
            win: WindowId,
            property: RestartProperty,
            value: &[u8],
        ) -> Result<(), BackendError> {
            if !property.valid_write(value, self.conn.maximum_request_bytes()) {
                return Err(BackendError::Message(
                    "invalid or oversized X11 restart property".into(),
                ));
            }
            let atom = match property {
                RestartProperty::Snapshot => self.atoms._JWM_RESTART_STATE_V1,
                RestartProperty::ClientGeneration => self.atoms._JWM_RESTART_GENERATION_V1,
            };
            self.conn
                .change_property8(
                    PropMode::REPLACE,
                    self.ids.x11(win)?,
                    atom,
                    AtomEnum::STRING,
                    value,
                )?
                .check()?;
            Ok(())
        }

        fn clear_restart_property(
            &self,
            win: WindowId,
            property: RestartProperty,
        ) -> Result<(), BackendError> {
            let atom = match property {
                RestartProperty::Snapshot => self.atoms._JWM_RESTART_STATE_V1,
                RestartProperty::ClientGeneration => self.atoms._JWM_RESTART_GENERATION_V1,
            };
            self.conn
                .delete_property(self.ids.x11(win)?, atom)?
                .check()?;
            Ok(())
        }

        fn get_title(&self, win: WindowId) -> String {
            // A terminator-only UTF8_STRING is empty after decoding, just
            // like a zero-byte property. Match XCB's legacy-name fallback.
            if let Some(title) = self
                .get_text_property(win, self.atoms._NET_WM_NAME)
                .filter(|title| !title.is_empty())
            {
                return title;
            }
            if let Some(title) = self.get_text_property(win, AtomEnum::WM_NAME.into()) {
                return title;
            }
            "".to_string()
        }

        fn get_class(&self, win: WindowId) -> (String, String) {
            let w = match self.ids.x11(win) {
                Ok(w) => w,
                Err(_) => return (String::new(), String::new()),
            };
            let reply =
                match self
                    .conn
                    .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
                {
                    Ok(cookie) => cookie.reply().ok(),
                    Err(_) => None,
                };

            if let Some(reply) = reply {
                if reply.type_ == u32::from(AtomEnum::STRING) && reply.format == 8 {
                    if !reply.value.is_empty() {
                        return parse_wm_class(&reply.value);
                    }
                }
            }
            (String::new(), String::new())
        }

        fn get_window_types(&self, win: WindowId) -> Vec<WindowType> {
            let w = match self.ids.x11(win) {
                Ok(w) => w,
                Err(_) => return Vec::new(),
            };
            let mut result = Vec::new();
            if let Ok(reply) = self.conn.get_property(
                false,
                w,
                self.atoms._NET_WM_WINDOW_TYPE,
                AtomEnum::ATOM,
                0,
                MAX_ATOM_LIST_ITEMS,
            ) {
                if let Ok(rep) = reply.reply() {
                    if rep.format == 32 {
                        for atom in rep.value32().into_iter().flatten() {
                            let wt = window_type_from_atom(atom, self.window_type_atoms());
                            if wt != WindowType::Unknown {
                                result.push(wt);
                            }
                        }
                    }
                }
            }
            if result.is_empty() {
                // EWMH: a window with WM_TRANSIENT_FOR but no explicit type is a
                // DIALOG (not DND, which was a copy-paste bug that mislabeled every
                // typeless transient as a drag-and-drop surface).
                if self.transient_for(win).is_some() {
                    result.push(WindowType::Dialog);
                } else {
                    result.push(WindowType::Normal);
                }
            }
            result
        }

        fn is_fullscreen(&self, win: WindowId) -> bool {
            // The flag query, not the rewrite reader, so both transports
            // decode the list the same way and a failed reply reads as unset.
            self.has_net_wm_state_flag(win, NetWmState::Fullscreen)
                .unwrap_or(false)
        }

        fn set_fullscreen_state(&self, win: WindowId, on: bool) -> Result<(), BackendError> {
            if on {
                self.add_net_wm_state_atom(win, self.atoms._NET_WM_STATE_FULLSCREEN)
            } else {
                self.remove_net_wm_state_atom(win, self.atoms._NET_WM_STATE_FULLSCREEN)
            }
        }

        fn get_wm_hints(&self, win: WindowId) -> Option<WmHints> {
            let w = self.ids.x11(win).ok()?;
            let prop = self
                .conn
                .get_property(false, w, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, 0, 20)
                .ok()?
                .reply()
                .ok()?;
            let values: Vec<u32> = prop.value32()?.collect();
            parse_wm_hints(&values)
        }

        fn set_urgent_hint(&self, win: WindowId, urgent: bool) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(false, w, AtomEnum::WM_HINTS, AtomEnum::WM_HINTS, 0, 20)?
                .reply()?;
            let values: Vec<u32> = reply.value32().into_iter().flatten().collect();
            let data = crate::backend::x11::wm::wm_hints_with_urgency(
                reply.type_,
                AtomEnum::WM_HINTS.into(),
                reply.format,
                reply.bytes_after,
                &values,
                urgent,
            )
            .ok_or_else(|| {
                BackendError::Message(
                    "incomplete or malformed WM_HINTS; refusing replacement".into(),
                )
            })?;
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    w,
                    AtomEnum::WM_HINTS,
                    AtomEnum::WM_HINTS,
                    &data,
                )?
                .check()?;
            Ok(())
        }

        fn transient_for(&self, win: WindowId) -> Option<WindowId> {
            let w = self.ids.x11(win).ok()?;
            let r = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms.WM_TRANSIENT_FOR,
                    AtomEnum::WINDOW,
                    0,
                    1,
                )
                .ok()?
                .reply()
                .ok()?;

            if r.format == 32 {
                if let Some(t) = r.value32()?.next() {
                    if t != 0 && t != w {
                        return Some(self.ids.intern(t));
                    }
                }
            }
            None
        }

        fn fetch_normal_hints(&self, win: WindowId) -> Result<Option<NormalHints>, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    0,
                    18,
                )?
                .reply()?;
            if reply.format != 32 {
                return Ok(None);
            }
            let values: Vec<u32> = reply.value32().into_iter().flatten().collect();
            Ok(parse_normal_hints(&values))
        }

        fn set_window_strut_top(
            &self,
            win: WindowId,
            top: u32,
            start_x: u32,
            end_x: u32,
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let strut = [0, 0, top, 0];
            self.conn.change_property32(
                PropMode::REPLACE,
                w,
                self.atoms._NET_WM_STRUT,
                AtomEnum::CARDINAL,
                &strut,
            )?;
            let partial = [0, 0, top, 0, 0, 0, 0, 0, start_x, end_x, 0, 0];
            self.conn.change_property32(
                PropMode::REPLACE,
                w,
                self.atoms._NET_WM_STRUT_PARTIAL,
                AtomEnum::CARDINAL,
                &partial,
            )?;
            Ok(())
        }

        fn set_window_type_dock(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn.change_property32(
                PropMode::REPLACE,
                w,
                self.atoms._NET_WM_WINDOW_TYPE,
                AtomEnum::ATOM,
                &[self.atoms._NET_WM_WINDOW_TYPE_DOCK],
            )?;
            Ok(())
        }

        fn set_window_strut(&self, win: WindowId, partial: &[u32; 12]) -> Result<(), BackendError> {
            let window = self.ids.x11(win)?;
            self.conn.change_property32(
                PropMode::REPLACE,
                window,
                self.atoms._NET_WM_STRUT,
                AtomEnum::CARDINAL,
                &partial[..4],
            )?;
            self.conn.change_property32(
                PropMode::REPLACE,
                window,
                self.atoms._NET_WM_STRUT_PARTIAL,
                AtomEnum::CARDINAL,
                partial,
            )?;
            Ok(())
        }

        fn clear_window_strut(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let _ = self.conn.delete_property(w, self.atoms._NET_WM_STRUT);
            let _ = self
                .conn
                .delete_property(w, self.atoms._NET_WM_STRUT_PARTIAL);
            Ok(())
        }

        fn get_window_strut_partial(&self, win: WindowId) -> Option<StrutPartial> {
            let w = self.ids.x11(win).ok()?;
            // Try _NET_WM_STRUT_PARTIAL first (12 CARDINAL values)
            if let Ok(reply) = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._NET_WM_STRUT_PARTIAL,
                    AtomEnum::CARDINAL,
                    0,
                    12,
                )
                .ok()?
                .reply()
            {
                if reply.format == 32 {
                    let vals: Vec<u32> = reply.value32()?.collect();
                    if let Some(strut) = parse_strut_partial(&vals) {
                        return Some(strut);
                    }
                }
            }
            // Fallback: _NET_WM_STRUT (4 CARDINAL values, no start/end ranges)
            if let Ok(reply) = self
                .conn
                .get_property(false, w, self.atoms._NET_WM_STRUT, AtomEnum::CARDINAL, 0, 4)
                .ok()?
                .reply()
            {
                if reply.format == 32 {
                    let vals: Vec<u32> = reply.value32()?.collect();
                    if let Some(strut) = parse_strut(&vals) {
                        return Some(strut);
                    }
                }
            }
            None
        }

        fn set_client_info_props(
            &self,
            win: WindowId,
            tags: u32,
            monitor_num: u32,
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let data = [tags, monitor_num];
            self.conn.change_property32(
                PropMode::REPLACE,
                w,
                self.atoms._NET_CLIENT_INFO,
                AtomEnum::CARDINAL,
                &data,
            )?;
            Ok(())
        }

        fn get_wm_state(&self, win: WindowId) -> Result<i64, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(false, w, self.atoms.WM_STATE, self.atoms.WM_STATE, 0, 2)?
                .reply()?;
            if reply.format != 32 {
                return Ok(-1);
            }
            Ok(reply
                .value32()
                .into_iter()
                .flatten()
                .next()
                .map(|v| v as i64)
                .unwrap_or(-1))
        }

        fn set_wm_state(&self, win: WindowId, state: i64) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let data: [u32; 2] = [state as u32, 0];
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    w,
                    self.atoms.WM_STATE,
                    self.atoms.WM_STATE,
                    &data,
                )?
                .check()?;
            Ok(())
        }

        fn get_minimized_restore_state(
            &self,
            win: WindowId,
        ) -> Result<Option<MinimizedRestoreState>, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._JWM_MINIMIZED_RESTORE_V1,
                    AtomEnum::CARDINAL,
                    0,
                    MINIMIZED_RESTORE_V1_LONG_LENGTH,
                )?
                .reply()?;
            let words: Vec<u32> = reply.value32().into_iter().flatten().collect();
            Ok(decode_minimized_restore_v1(
                reply.type_,
                u32::from(AtomEnum::CARDINAL),
                reply.format,
                reply.bytes_after,
                &words,
            ))
        }

        fn set_minimized_restore_state(
            &self,
            win: WindowId,
            state: MinimizedRestoreState,
        ) -> Result<(), BackendError> {
            let words = encode_minimized_restore_v1(state).ok_or_else(|| {
                BackendError::Message("invalid minimized restore state".to_string())
            })?;
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    self.ids.x11(win)?,
                    self.atoms._JWM_MINIMIZED_RESTORE_V1,
                    AtomEnum::CARDINAL,
                    &words,
                )?
                .check()?;
            Ok(())
        }

        fn clear_minimized_restore_state(&self, win: WindowId) -> Result<(), BackendError> {
            self.conn
                .delete_property(self.ids.x11(win)?, self.atoms._JWM_MINIMIZED_RESTORE_V1)?
                .check()?;
            Ok(())
        }

        fn get_maximize_restore_state(
            &self,
            win: WindowId,
        ) -> Result<Option<crate::backend::api::MaximizeRestoreState>, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._JWM_MAXIMIZE_RESTORE_V1,
                    AtomEnum::CARDINAL,
                    0,
                    MAXIMIZE_RESTORE_V1_LONG_LENGTH,
                )?
                .reply()?;
            let words: Vec<u32> = reply.value32().into_iter().flatten().collect();
            Ok(decode_maximize_restore_v1(
                reply.type_,
                u32::from(AtomEnum::CARDINAL),
                reply.format,
                reply.bytes_after,
                &words,
            ))
        }

        fn set_maximize_restore_state(
            &self,
            win: WindowId,
            state: crate::backend::api::MaximizeRestoreState,
        ) -> Result<(), BackendError> {
            let words = encode_maximize_restore_v1(state).ok_or_else(|| {
                BackendError::Message("invalid maximize restore state".to_string())
            })?;
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    self.ids.x11(win)?,
                    self.atoms._JWM_MAXIMIZE_RESTORE_V1,
                    AtomEnum::CARDINAL,
                    &words,
                )?
                .check()?;
            Ok(())
        }

        fn clear_maximize_restore_state(&self, win: WindowId) -> Result<(), BackendError> {
            self.conn
                .delete_property(self.ids.x11(win)?, self.atoms._JWM_MAXIMIZE_RESTORE_V1)?
                .check()?;
            Ok(())
        }

        fn get_floating_restore_state(
            &self,
            win: WindowId,
        ) -> Result<Option<crate::backend::api::FloatingRestoreState>, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._JWM_FLOATING_V1,
                    AtomEnum::CARDINAL,
                    0,
                    FLOATING_RESTORE_V1_LONG_LENGTH,
                )?
                .reply()?;
            let words: Vec<u32> = reply.value32().into_iter().flatten().collect();
            Ok(decode_floating_restore_v1(
                reply.type_,
                u32::from(AtomEnum::CARDINAL),
                reply.format,
                reply.bytes_after,
                &words,
            ))
        }

        fn set_floating_restore_state(
            &self,
            win: WindowId,
            state: crate::backend::api::FloatingRestoreState,
        ) -> Result<(), BackendError> {
            let words = encode_floating_restore_v1(state).ok_or_else(|| {
                BackendError::Message("invalid floating restore state".to_string())
            })?;
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    self.ids.x11(win)?,
                    self.atoms._JWM_FLOATING_V1,
                    AtomEnum::CARDINAL,
                    &words,
                )?
                .check()?;
            Ok(())
        }

        fn clear_floating_restore_state(&self, win: WindowId) -> Result<(), BackendError> {
            self.conn
                .delete_property(self.ids.x11(win)?, self.atoms._JWM_FLOATING_V1)?
                .check()?;
            Ok(())
        }

        fn get_window_pid(&self, win: WindowId) -> Option<u32> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                .get_property(false, w, self.atoms._NET_WM_PID, AtomEnum::CARDINAL, 0, 1)
                .ok()?
                .reply()
                .ok()?;

            if reply.format == 32 {
                reply.value32()?.next()
            } else {
                None
            }
        }

        fn set_net_wm_state_flag(
            &self,
            win: WindowId,
            state: NetWmState,
            on: bool,
        ) -> Result<(), BackendError> {
            let atom = self.net_wm_state_to_atom(state);
            if on {
                self.add_net_wm_state_atom(win, atom)
            } else {
                self.remove_net_wm_state_atom(win, atom)
            }
        }

        fn initial_net_wm_state(
            &self,
            win: WindowId,
        ) -> Result<crate::backend::api::InitialNetWmState, BackendError> {
            let states = self.read_net_wm_state_list(win)?.unwrap_or_default();
            crate::backend::api::InitialNetWmState::read(|flag| {
                Ok(states.contains(&self.net_wm_state_to_atom(flag)))
            })
        }

        fn has_net_wm_state_flag(
            &self,
            win: WindowId,
            state: NetWmState,
        ) -> Result<bool, BackendError> {
            let atom = self.net_wm_state_to_atom(state);
            // A query, not a rewrite: a list that cannot be read whole holds
            // no flag we can vouch for, as on xcb. Failing here instead would
            // make manage refuse the window.
            Ok(self
                .read_net_wm_state_list(win)?
                .is_some_and(|states| states.contains(&atom)))
        }

        /// Both axes in one checked read-modify-write: two per-axis writes
        /// would let a pager observe the half-maximized state in between, and
        /// a republish of unchanged state sends no PropertyNotify at all.
        fn set_maximized_state(
            &self,
            win: WindowId,
            axes: MaximizeAxes,
        ) -> Result<(), BackendError> {
            let vert = self.net_wm_state_to_atom(NetWmState::MaximizedVert);
            let horz = self.net_wm_state_to_atom(NetWmState::MaximizedHorz);
            let current = self.get_net_wm_state_atoms(win)?;
            let next = with_maximize_atoms(&current, vert, horz, axes);
            if next != current {
                self.set_net_wm_state_atoms(win, &next)?;
            }
            Ok(())
        }

        fn set_frame_extents(
            &self,
            win: WindowId,
            left: u32,
            right: u32,
            top: u32,
            bottom: u32,
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn.change_property32(
                PropMode::REPLACE,
                w,
                self.atoms._NET_FRAME_EXTENTS,
                AtomEnum::CARDINAL,
                &[left, right, top, bottom],
            )?;
            Ok(())
        }

        fn set_allowed_actions(
            &self,
            win: WindowId,
            actions: &[AllowedAction],
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let atoms: Vec<u32> = actions
                .iter()
                .map(|a| self.allowed_action_to_atom(*a))
                .collect();
            self.conn.change_property32(
                PropMode::REPLACE,
                w,
                self.atoms._NET_WM_ALLOWED_ACTIONS,
                AtomEnum::ATOM,
                &atoms,
            )?;
            Ok(())
        }

        fn send_ping(&self, win: WindowId, timestamp: u32) -> Result<bool, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(false, w, self.atoms.WM_PROTOCOLS, AtomEnum::ATOM, 0, 1024)?
                .reply()?;
            let supports_ping = reply.value32().into_iter().flatten().collect::<Vec<_>>();
            if protocol_supported(&supports_ping, self.atoms._NET_WM_PING) {
                let event = ClientMessageEvent::new(
                    32,
                    w,
                    self.atoms.WM_PROTOCOLS,
                    net_wm_ping_message(self.atoms._NET_WM_PING, timestamp, w),
                );
                self.conn
                    .send_event(false, w, EventMask::NO_EVENT, event.serialize())?;
                self.conn.flush()?;
                return Ok(true);
            }
            Ok(false)
        }

        fn get_user_time(&self, win: WindowId) -> Option<u32> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._NET_WM_USER_TIME,
                    AtomEnum::CARDINAL,
                    0,
                    1,
                )
                .ok()?
                .reply()
                .ok()?;
            if reply.format == 32 {
                reply.value32()?.next()
            } else {
                None
            }
        }

        fn get_net_wm_icon(&self, win: WindowId) -> Option<Vec<IconData>> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._NET_WM_ICON,
                    AtomEnum::CARDINAL,
                    0,
                    MAX_ICON_ITEMS_U32,
                )
                .ok()?
                .reply()
                .ok()?;
            if reply.format != 32 {
                return None;
            }
            let data: Vec<u32> = reply.value32()?.collect();
            parse_icon_data(&data)
        }

        fn get_bypass_compositor(&self, win: WindowId) -> Option<u32> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._NET_WM_BYPASS_COMPOSITOR,
                    AtomEnum::CARDINAL,
                    0,
                    1,
                )
                .ok()?
                .reply()
                .ok()?;
            if reply.format == 32 {
                reply.value32()?.next()
            } else {
                None
            }
        }

        fn get_opaque_region(&self, win: WindowId) -> Option<Vec<(i32, i32, u32, u32)>> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._NET_WM_OPAQUE_REGION,
                    AtomEnum::CARDINAL,
                    0,
                    MAX_OPAQUE_REGION_ITEMS_U32,
                )
                .ok()?
                .reply()
                .ok()?;
            if reply.format != 32 {
                return None;
            }
            let data: Vec<u32> = reply.value32()?.collect();
            parse_opaque_region(&data)
        }

        fn get_motif_hints(&self, win: WindowId) -> Option<MotifWmHints> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                .get_property(false, w, self.atoms._MOTIF_WM_HINTS, AtomEnum::ANY, 0, 5)
                .ok()?
                .reply()
                .ok()?;
            if reply.format != 32 {
                return None;
            }
            let data: Vec<u32> = reply.value32()?.collect();
            parse_motif_hints(&data)
        }

        fn get_gtk_frame_extents(&self, win: WindowId) -> Option<[u32; 4]> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._GTK_FRAME_EXTENTS,
                    AtomEnum::CARDINAL,
                    0,
                    4,
                )
                .ok()?
                .reply()
                .ok()?;
            if reply.format != 32 {
                return None;
            }
            let data: Vec<u32> = reply.value32()?.collect();
            parse_gtk_frame_extents(&data)
        }

        fn get_sync_counter(&self, win: WindowId) -> Option<u32> {
            let w = self.ids.x11(win).ok()?;
            let reply = self
                .conn
                .get_property(
                    false,
                    w,
                    self.atoms._NET_WM_SYNC_REQUEST_COUNTER,
                    AtomEnum::CARDINAL,
                    0,
                    1,
                )
                .ok()?
                .reply()
                .ok()?;
            if reply.format != 32 {
                return None;
            }
            let data: Vec<u32> = reply.value32()?.collect();
            data.first().copied()
        }

        fn send_sync_request(
            &self,
            win: WindowId,
            _counter: u32,
            value: u64,
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let event = ClientMessageEvent::new(
                32,
                w,
                self.atoms.WM_PROTOCOLS,
                net_wm_sync_request_message(
                    self.atoms._NET_WM_SYNC_REQUEST,
                    x11rb::CURRENT_TIME,
                    value,
                ),
            );
            self.conn
                .send_event(false, w, EventMask::NO_EVENT, event.serialize())?;
            self.conn.flush()?;
            Ok(())
        }
    }

    impl<C: Connection + Send + Sync + 'static> X11PropertyOps<C> {
        fn net_wm_state_to_atom(&self, state: NetWmState) -> u32 {
            atom_for_net_wm_state(state, self.net_wm_state_atoms())
        }

        fn allowed_action_to_atom(&self, action: AllowedAction) -> u32 {
            atom_for_allowed_action(action, self.allowed_action_atoms())
        }
    }
}

mod window_ops {
    use super::adapter::{event_mask_from_generic, mods_to_x11};
    use super::ids::X11IdRegistry;
    use crate::backend::api::{
        CloseResult, Geometry, ManagedUnmapReason, WindowAttributes, WindowOps,
    };
    use crate::backend::api::{StackMode, WindowChanges};
    use crate::backend::common_define::{Mods, Pixel, WindowId};
    use crate::backend::error::BackendError;
    use crate::backend::x11::wm::managed_unmap::SharedManagedUnmaps;
    use crate::backend::x11::wm::{
        lock_modifier_combinations, protocol_supported, restack_window_changes,
        wm_delete_window_message,
    };
    use crate::backend::x11rb::Atoms;
    use crate::backend::x11rb::batch::X11RequestBatcher;
    use crate::sync_ext::MutexExt;
    use log::debug;
    use std::sync::Arc;
    use std::sync::Mutex;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    use x11rb::x11_utils::Serialize;

    pub(super) struct X11WindowOps<C: Connection> {
        conn: Arc<C>,
        atoms: Atoms,
        numlock_mask: Arc<Mutex<u16>>,
        root_x11: u32,
        ids: X11IdRegistry,
        batcher: X11RequestBatcher,
        managed_unmaps: SharedManagedUnmaps,
    }

    impl<C: Connection> X11WindowOps<C> {
        pub(super) fn new(
            conn: Arc<C>,
            atoms: Atoms,
            numlock_mask: Arc<Mutex<u16>>,
            root_x11: u32,
            ids: X11IdRegistry,
            managed_unmaps: SharedManagedUnmaps,
        ) -> Self {
            Self {
                conn,
                atoms,
                numlock_mask,
                root_x11,
                ids,
                batcher: X11RequestBatcher::new(),
                managed_unmaps,
            }
        }

        fn send_configure_notify_internal(
            &self,
            win: WindowId,
            x: i16,
            y: i16,
            width: u16,
            height: u16,
            border: u16,
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let event = ConfigureNotifyEvent {
                response_type: CONFIGURE_NOTIFY_EVENT,
                sequence: 0,
                event: w,
                window: w,
                x,
                y,
                width,
                height,
                border_width: border,
                above_sibling: 0,
                override_redirect: false,
            };
            self.conn
                .send_event(false, w, EventMask::STRUCTURE_NOTIFY, event)?;
            self.batcher.mark_op(&*self.conn)?;
            Ok(())
        }
    }

    impl<C: Connection + Send + Sync + 'static> WindowOps for X11WindowOps<C> {
        fn configure_remote_resize(
            &self,
            win: WindowId,
            challenge: [u8; 32],
            expected: Geometry,
            target: Geometry,
        ) -> Result<(), BackendError> {
            if target.x != expected.x
                || target.y != expected.y
                || target.border != expected.border
                || target.border != 0
                || target.w == 0
                || target.h == 0
                || target.w > 16384
                || target.h > 16384
                || u64::from(target.w) * u64::from(target.h) > 64 * 1024 * 1024
            {
                return Err(BackendError::Message(
                    "remote resize cannot move/redecorate a window or exceed capture limits".into(),
                ));
            }
            let wid = self.ids.x11(win)?;
            let atom = self
                .conn
                .intern_atom(true, b"_JWM_REMOTE_RESIZE_CHALLENGE")?
                .reply()?
                .atom;
            if atom == 0 {
                return Err(BackendError::Message("resize challenge missing".into()));
            }
            self.conn.grab_server()?.check()?;
            let result = (|| -> Result<(), BackendError> {
                self.ids
                    .fence_resize_lifecycle(self.conn.as_ref(), wid, atom)?;
                let proof = self
                    .conn
                    .get_property(false, wid, atom, AtomEnum::STRING, 0, 8)?
                    .reply()?;
                let attrs = self.conn.get_window_attributes(wid)?.reply()?;
                let geometry = self.conn.get_geometry(wid)?.reply()?;
                let tree = self.conn.query_tree(wid)?.reply()?;
                if proof.type_ != u32::from(AtomEnum::STRING)
                    || proof.format != 8
                    || proof.bytes_after != 0
                    || proof.length != 8
                    || proof.value.as_slice() != challenge
                    || tree.parent != tree.root
                    || attrs.override_redirect
                    || attrs.class != WindowClass::INPUT_OUTPUT
                    || attrs.map_state != MapState::VIEWABLE
                    || (
                        i32::from(geometry.x),
                        i32::from(geometry.y),
                        u32::from(geometry.width),
                        u32::from(geometry.height),
                        u32::from(geometry.border_width),
                    ) != (
                        expected.x,
                        expected.y,
                        expected.w,
                        expected.h,
                        expected.border,
                    )
                {
                    return Err(BackendError::Message(
                        "resize instance or geometry fence failed".into(),
                    ));
                }
                let aux = ConfigureWindowAux::new()
                    .x(target.x)
                    .y(target.y)
                    .width(target.w)
                    .height(target.h)
                    .border_width(target.border);
                self.conn.configure_window(wid, &aux)?.check()?;
                self.send_configure_notify_internal(
                    win,
                    target.x as i16,
                    target.y as i16,
                    target.w as u16,
                    target.h as u16,
                    target.border as u16,
                )?;
                Ok(())
            })();
            // Submit and flush UngrabServer even on an earlier checked error.
            let release = self
                .conn
                .ungrab_server()
                .map_err(BackendError::from)
                .and_then(|cookie| cookie.check().map_err(BackendError::from));
            let flush = self.conn.flush().map_err(BackendError::from);
            result.and(release).and(flush)
        }

        fn set_position(&self, win: WindowId, x: i32, y: i32) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            if super::drag_trace_enabled() {
                debug!("[drag] x11 set_position win={:?} x={} y={}", win, x, y);
            }
            let aux = ConfigureWindowAux::new().x(x).y(y);
            self.conn.configure_window(w, &aux)?;
            Ok(())
        }

        fn configure(
            &self,
            win: WindowId,
            x: i32,
            y: i32,
            w: u32,
            h: u32,
            border: u32,
        ) -> Result<(), BackendError> {
            let wid = self.ids.x11(win)?;

            if super::drag_trace_enabled() {
                debug!(
                    "[drag] x11 configure win={:?} x={} y={} w={} h={} border={}",
                    win, x, y, w, h, border
                );
            }

            // 1. 
            let aux = ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(w)
                .height(h)
                .border_width(border);
            self.conn.configure_window(wid, &aux)?;

            // 2.  ConfigureNotify (ICCCM )
            self.send_configure_notify_internal(
                win,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                border as u16,
            )?;

            Ok(())
        }

        fn set_decoration_style(
            &self,
            win: WindowId,
            border_width: u32,
            border_color: Pixel,
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            // 
            let aux_attr = ChangeWindowAttributesAux::new().border_pixel(border_color.0);
            self.conn.change_window_attributes(w, &aux_attr)?;
            // 
            let aux_conf = ConfigureWindowAux::new().border_width(border_width);
            self.conn.configure_window(w, &aux_conf)?;
            Ok(())
        }

        fn raise_window(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let aux =
                ConfigureWindowAux::new().stack_mode(x11rb::protocol::xproto::StackMode::ABOVE);
            self.conn.configure_window(w, &aux)?;
            Ok(())
        }

        fn restack_windows(&self, windows: &[WindowId]) -> Result<(), BackendError> {
            for (window, changes) in restack_window_changes(windows) {
                if self.ids.x11(window).is_ok() {
                    self.apply_window_changes(window, changes)?;
                }
            }
            Ok(())
        }

        fn close_window(&self, win: WindowId) -> Result<CloseResult, BackendError> {
            let w = self.ids.x11(win)?;
            let protocols = {
                let reply = self
                    .conn
                    .get_property(false, w, self.atoms.WM_PROTOCOLS, AtomEnum::ATOM, 0, 1024)?
                    .reply()?;
                reply.value32().into_iter().flatten().collect::<Vec<_>>()
            };

            if protocol_supported(&protocols, self.atoms.WM_DELETE_WINDOW) {
                let event = ClientMessageEvent::new(
                    32,
                    w,
                    self.atoms.WM_PROTOCOLS,
                    wm_delete_window_message(self.atoms.WM_DELETE_WINDOW),
                );
                self.conn.send_event(
                    false,
                    w,
                    EventMask::NO_EVENT,
                    event.serialize(), // 
                )?;
                // 
                self.conn.flush()?;
                return Ok(CloseResult::Graceful);
            }

            self.conn.kill_client(w)?;
            Ok(CloseResult::Forced)
        }

        fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError> {
            let tree = self.conn.query_tree(self.root_x11)?.reply()?;
            Ok(tree.children.iter().map(|&w| self.ids.intern(w)).collect())
        }

        fn change_event_mask(&self, win: WindowId, mask: u32) -> Result<(), BackendError> {
            debug!("[change_event_mask]");
            let w = self.ids.x11(win)?;
            let x_mask = event_mask_from_generic(mask);
            let aux = ChangeWindowAttributesAux::new().event_mask(x_mask);
            let cookie = self.conn.change_window_attributes(w, &aux)?;
            // Root redirection is exclusive. Startup must reject a competing
            // WM before publishing our EWMH properties; an async BadAccess is
            // too late. Keep ordinary per-client subscriptions asynchronous.
            if x_mask.contains(EventMask::SUBSTRUCTURE_REDIRECT) {
                cookie.check()?;
            }
            Ok(())
        }

        fn release_client_events(&self, win: WindowId) -> Result<bool, BackendError> {
            let window = self.ids.x11(win)?;
            let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
            // Destruction also delivers UnmapNotify. Check the first cleanup
            // request without adding a round trip to ordinary subscriptions.
            match self.conn.change_window_attributes(window, &aux)?.check() {
                Ok(()) => Ok(true),
                Err(x11rb::errors::ReplyError::X11Error(error))
                    if error.error_kind == x11rb::protocol::ErrorKind::Window
                        && error.bad_value == window =>
                {
                    Ok(false)
                }
                Err(error) => Err(error.into()),
            }
        }

        fn add_event_mask(&self, win: WindowId, mask: u32) -> Result<(), BackendError> {
            let window = self.ids.x11(win)?;
            let attributes = self.conn.get_window_attributes(window)?.reply()?;
            let events = attributes.your_event_mask | event_mask_from_generic(mask);
            self.conn
                .change_window_attributes(
                    window,
                    &ChangeWindowAttributesAux::new().event_mask(events),
                )?
                .check()?;
            Ok(())
        }

        fn grab_button_any_anymod(
            &self,
            win: WindowId,
            event_mask_bits: u32,
        ) -> Result<(), BackendError> {
            let x_mask = event_mask_from_generic(event_mask_bits);
            let w = self.ids.x11(win)?;
            log::debug!(
                "[grab_button_any_anymod] WindowId={:?} -> X11 window=0x{:x}",
                win,
                w
            );
            self.conn.grab_button(
                false,
                w,
                x_mask,
                // Freeze this focus click until shared dispatch replays it or consumes it.
                GrabMode::SYNC,
                GrabMode::ASYNC,
                0u32,
                0u32,
                ButtonIndex::ANY,
                ModMask::ANY.into(),
            )?;
            Ok(())
        }

        fn grab_button(
            &self,
            win: WindowId,
            button: u8,
            event_mask_bits: u32,
            mods: Mods,
        ) -> Result<(), BackendError> {
            let x_mask = event_mask_from_generic(event_mask_bits);
            let bi = ButtonIndex::from(button);
            let numlock_val = *self.numlock_mask.lock_safe();
            let numlock_obj = KeyButMask::from(numlock_val);
            let x_mods = mods_to_x11(mods, numlock_obj);
            let w = self.ids.x11(win)?;
            let combos = lock_modifier_combinations(x_mods, KeyButMask::LOCK, numlock_obj);
            for combo in combos {
                self.conn.grab_button(
                    false,
                    w,
                    x_mask,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    0u32,
                    0u32,
                    bi,
                    ModMask::from(combo.bits()),
                )?;
            }
            Ok(())
        }

        fn map_window(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn.map_window(w)?.check()?;
            Ok(())
        }

        fn apply_window_changes(
            &self,
            win: WindowId,
            changes: WindowChanges,
        ) -> Result<(), BackendError> {
            let mut aux = ConfigureWindowAux::new();
            if let Some(x) = changes.x {
                aux = aux.x(x);
            }
            if let Some(y) = changes.y {
                aux = aux.y(y);
            }
            if let Some(w) = changes.width {
                aux = aux.width(w);
            }
            if let Some(h) = changes.height {
                aux = aux.height(h);
            }
            if let Some(b) = changes.border_width {
                aux = aux.border_width(b);
            }
            if let Some(sibling) = changes.sibling {
                aux = aux.sibling(self.ids.x11(sibling)?);
            }
            if let Some(mode) = changes.stack_mode {
                let x_mode = match mode {
                    StackMode::Above => x11rb::protocol::xproto::StackMode::ABOVE,
                    StackMode::Below => x11rb::protocol::xproto::StackMode::BELOW,
                    StackMode::TopIf => x11rb::protocol::xproto::StackMode::TOP_IF,
                    StackMode::BottomIf => x11rb::protocol::xproto::StackMode::BOTTOM_IF,
                    StackMode::Opposite => x11rb::protocol::xproto::StackMode::OPPOSITE,
                };
                aux = aux.stack_mode(x_mode);
            }

            let w = self.ids.x11(win)?;
            self.conn.configure_window(w, &aux)?;
            Ok(())
        }

        fn set_input_focus_root(&self) -> Result<(), BackendError> {
            self.conn.set_input_focus(
                InputFocus::POINTER_ROOT,
                self.root_x11,
                x11rb::CURRENT_TIME,
            )?;
            Ok(())
        }

        fn unmap_window(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn.unmap_window(w)?;
            Ok(())
        }

        fn unmap_managed_window(
            &self,
            win: WindowId,
            reason: ManagedUnmapReason,
        ) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            let mut managed_unmaps = self.managed_unmaps.lock_safe();
            managed_unmaps
                .ensure_capacity(w)
                .map_err(|error| BackendError::Other(Box::new(error)))?;
            let cookie = self.conn.unmap_window(w)?;
            let sequence = cookie.sequence_number();
            cookie.check()?;
            managed_unmaps
                .record(w, sequence, reason)
                .expect("managed-unmap capacity changed while holding its lock");
            Ok(())
        }

        fn set_input_focus(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn
                .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME)?;
            Ok(())
        }

        fn supports_take_focus(&self, win: WindowId) -> Result<bool, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(false, w, self.atoms.WM_PROTOCOLS, AtomEnum::ATOM, 0, 1024)?
                .reply()?;
            let protocols = reply.value32().into_iter().flatten().collect::<Vec<_>>();
            Ok(protocol_supported(&protocols, self.atoms.WM_TAKE_FOCUS))
        }

        fn send_take_focus(&self, win: WindowId) -> Result<bool, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self
                .conn
                .get_property(false, w, self.atoms.WM_PROTOCOLS, AtomEnum::ATOM, 0, 1024)?
                .reply()?;
            let protocols = reply.value32().into_iter().flatten().collect::<Vec<_>>();
            if protocol_supported(&protocols, self.atoms.WM_TAKE_FOCUS) {
                crate::backend::x11rb::focus::send(
                    &*self.conn,
                    w,
                    self.atoms.WM_PROTOCOLS,
                    self.atoms.WM_TAKE_FOCUS,
                )?;
                return Ok(true);
            }
            Ok(false)
        }

        fn get_geometry(&self, win: WindowId) -> Result<Geometry, BackendError> {
            let w = self.ids.x11(win)?;
            let reply = self.conn.get_geometry(w)?.reply()?;
            Ok(Geometry {
                x: reply.x as i32,
                y: reply.y as i32,
                w: reply.width as u32,
                h: reply.height as u32,
                border: reply.border_width as u32,
            })
        }

        fn flush(&self) -> Result<(), BackendError> {
            self.batcher.flush(&*self.conn)?;
            Ok(())
        }

        fn kill_client(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn.kill_client(w)?;
            Ok(())
        }

        fn get_window_attributes(&self, win: WindowId) -> Result<WindowAttributes, BackendError> {
            let w = self.ids.x11(win)?;
            let r = self.conn.get_window_attributes(w)?.reply()?;
            Ok(WindowAttributes {
                override_redirect: r.override_redirect,
                map_state_viewable: r.map_state == MapState::VIEWABLE,
            })
        }

        fn get_tree_child(&self, win: WindowId) -> Result<Vec<WindowId>, BackendError> {
            let w = self.ids.x11(win)?;
            let tree_reply = self.conn.query_tree(w)?.reply()?;
            Ok(tree_reply
                .children
                .iter()
                .map(|&c| self.ids.intern(c))
                .collect())
        }

        fn ungrab_all_buttons(&self, win: WindowId) -> Result<(), BackendError> {
            let w = self.ids.x11(win)?;
            self.conn
                .ungrab_button(ButtonIndex::ANY, w, ModMask::ANY.into())?;
            Ok(())
        }

        fn shape_select_input(&self, win: WindowId) -> Result<(), BackendError> {
            use x11rb::protocol::shape;
            let w = self.ids.x11(win)?;
            shape::select_input(&*self.conn, w, true)?;
            Ok(())
        }

        fn get_window_shaped(&self, win: WindowId) -> bool {
            use x11rb::protocol::shape;
            let w = match self.ids.x11(win) {
                Ok(w) => w,
                Err(_) => return false,
            };
            match shape::query_extents(&*self.conn, w) {
                Ok(cookie) => match cookie.reply() {
                    Ok(reply) => reply.bounding_shaped,
                    Err(_) => false,
                },
                Err(_) => false,
            }
        }
    }
    #[cfg(test)]
    mod parity_tests {
        use super::*;
        use crate::backend::common_define::EventMaskBits;

        #[test]
        fn competing_window_manager_redirect_is_rejected() {
            let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let display = x11.name();
            let (owner, screen) = x11rb::connect(Some(display)).unwrap();
            let root = owner.setup().roots[screen].root;
            owner
                .change_window_attributes(
                    root,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT),
                )
                .unwrap()
                .check()
                .unwrap();
            let (contender, _) = x11rb::connect(Some(display)).unwrap();
            let ids = X11IdRegistry::new(1);
            let root_id = ids.intern(root);
            let atoms = Atoms::new(&contender).unwrap().reply().unwrap();
            let ops = X11WindowOps::new(
                Arc::new(contender),
                atoms,
                Arc::new(Mutex::new(0)),
                root,
                ids,
                Default::default(),
            );
            let mask = EventMaskBits::SUBSTRUCTURE_REDIRECT.bits();
            assert!(
                ops.change_event_mask(root_id, mask).is_err(),
                "exclusive root ownership must fail synchronously before registration"
            );
            owner
                .change_window_attributes(
                    root,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
                )
                .unwrap()
                .check()
                .unwrap();
            ops.change_event_mask(root_id, mask).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SigchldBlockedForSpawns, drag_trace_flag};
    use nix::sys::signal::{SigSet, Signal as NixSignal};

    const SRC: &str = include_str!("backend.rs");

    /// This file without this test module, so a needle written below can
    /// only be found in production code. The marker is assembled from two
    /// halves so neither this comment nor the helper is its last occurrence.
    fn production_source() -> &'static str {
        let marker = concat!("#[cfg(", "test)]");
        let start = SRC
            .rfind(marker)
            .expect("this test module carries the cfg(test) marker");
        &SRC[..start]
    }

    /// The brace-balanced body of the first item whose header contains
    /// `needle`.
    fn body_after<'a>(src: &'a str, needle: &str) -> &'a str {
        let start = src
            .find(needle)
            .unwrap_or_else(|| panic!("missing `{needle}`"));
        let body_start = src[start..]
            .find('{')
            .map(|idx| start + idx + 1)
            .unwrap_or_else(|| panic!("missing body for `{needle}`"));
        let mut depth = 1usize;
        for (offset, ch) in src[body_start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &src[body_start..body_start + offset];
                    }
                }
                _ => {}
            }
        }
        panic!("unbalanced body for `{needle}`")
    }

    #[test]
    fn keymap_cache_clears_redetect_the_numlock_modifier() {
        // MappingNotify reaches the key ops as `clear_cache` right before
        // the key grabs are rebuilt. The NumLock mask those grabs, button
        // grabs and `clean_mods` share was only ever detected at startup, so
        // moving Num_Lock to another modifier left every grab without the
        // NumLock variant and bindings dead while NumLock was on.
        let key_ops = body_after(
            production_source(),
            "impl<C: Connection + Send + Sync + 'static> KeyOps for X11KeyOps<C>",
        );
        let clear_cache = body_after(key_ops, "fn clear_cache(&mut self)");
        assert!(
            clear_cache.contains("self.detect_and_store_numlock()"),
            "clearing the keymap cache must detect the NumLock modifier again"
        );
    }

    #[test]
    fn drag_tracing_is_opt_in_behind_one_shared_switch() {
        assert!(
            !drag_trace_flag(None),
            "unset JWM_DEBUG_DRAG must leave tracing off"
        );
        for value in ["", "0", "false", "yes", "2"] {
            assert!(
                !drag_trace_flag(Some(value)),
                "`{value}` must not enable tracing"
            );
        }
        for value in ["1", "true", "TRUE", "True"] {
            assert!(
                drag_trace_flag(Some(value)),
                "`{value}` must enable tracing"
            );
        }

        // The window ops once kept a private copy of the reader that
        // defaulted to on; a single reader cannot drift from itself.
        let reader = format!("env::var(\"{}\")", "JWM_DEBUG_DRAG");
        assert_eq!(
            production_source().matches(&reader).count(),
            1,
            "JWM_DEBUG_DRAG must be read in exactly one place"
        );
    }

    #[test]
    fn threads_spawned_under_the_sigchld_guard_inherit_the_block() {
        let caller_blocked = SigSet::thread_get_mask()
            .expect("read the test thread's signal mask")
            .contains(NixSignal::SIGCHLD);

        let spawned_blocked = {
            let _guard = SigchldBlockedForSpawns::new();
            std::thread::spawn(|| {
                SigSet::thread_get_mask().map(|mask| mask.contains(NixSignal::SIGCHLD))
            })
            .join()
            .expect("the probe thread does not panic")
            .expect("read the probe thread's signal mask")
        };
        assert!(
            spawned_blocked,
            "a thread spawned under the guard must not be able to take SIGCHLD"
        );

        let restored = SigSet::thread_get_mask()
            .expect("read the test thread's signal mask")
            .contains(NixSignal::SIGCHLD);
        assert_eq!(
            restored, caller_blocked,
            "dropping the guard must restore the caller's own mask"
        );
    }

    #[test]
    fn backend_construction_blocks_sigchld_before_spawning_worker_threads() {
        // calloop's signalfd only sees SIGCHLD while every other thread keeps
        // it blocked. The compositor and clipboard threads are started
        // by the constructor, long before `run` creates the signal source.
        let new = body_after(
            production_source(),
            "pub fn new() -> Result<Self, BackendError>",
        );
        let position = |needle: &str| {
            new.find(needle)
                .unwrap_or_else(|| panic!("the constructor no longer contains `{needle}`"))
        };
        let guard = position("SigchldBlockedForSpawns::new()");
        for spawner in [
            "super::compositor::Compositor::new(",
            "clipboard_x11::Clipboard::start(",
        ] {
            assert!(
                guard < position(spawner),
                "SIGCHLD must be blocked before `{spawner}` can start a thread"
            );
        }
    }

    #[test]
    fn map_event_forwards_property_deletions_and_logs_protocol_errors() {
        let source = production_source();
        let property_arm = body_after(source, "XEvent::PropertyNotify(e) =>");
        assert!(
            property_arm.contains("forwards_property_notify("),
            "PropertyNotify translation must use the shared deletion allow-list"
        );
        let error_arm = body_after(source, "XEvent::Error(error) =>");
        assert!(
            error_arm.contains("async_protocol_error_level(&error)"),
            "asynchronous protocol errors must be logged, not dropped"
        );
    }

    #[test]
    fn net_wm_state_rewrite_treats_wrong_typed_lists_as_absent_and_refuses_partial_ones() {
        use super::property_ops::{MAX_ATOM_LIST_ITEMS, decode_net_wm_state_list};
        const NONE: u32 = 0;
        const ATOM: u32 = 4;
        const CARDINAL: u32 = 6;
        let values = [0x22, 0x77];

        assert_eq!(
            decode_net_wm_state_list(NONE, ATOM, 0, 0, 0, &[]),
            Some(vec![]),
            "a window without _NET_WM_STATE holds no states"
        );
        // Regression: a CARDINAL-typed list (e.g. `xprop -f _NET_WM_STATE
        // 32c`) answers GetProperty(type=ATOM) with format 32, no value and
        // the whole list in bytes_after. It is not an EWMH state list, so the
        // next write replaces it with a well-formed one instead of refusing
        // every later maximize/fullscreen/minimize for the window.
        assert_eq!(
            decode_net_wm_state_list(CARDINAL, ATOM, 32, 0, 8, &[]),
            Some(vec![])
        );
        assert_eq!(
            decode_net_wm_state_list(ATOM, ATOM, 32, 0, 0, &[]),
            Some(vec![])
        );
        assert_eq!(
            decode_net_wm_state_list(ATOM, ATOM, 32, 2, 0, &values),
            Some(values.to_vec())
        );
        // Regression: past MAX_ATOM_LIST_ITEMS x11rb kept the first atoms and
        // REPLACE dropped the rest, where xcb refuses the write.
        let capped: Vec<u32> = (0..MAX_ATOM_LIST_ITEMS).collect();
        assert_eq!(
            decode_net_wm_state_list(ATOM, ATOM, 32, MAX_ATOM_LIST_ITEMS, 4, &capped),
            None,
            "a list longer than the read cap must not be written back cut short"
        );
        for (format, value_len, bytes_after, label) in [
            (32, 2, 4, "a truncated list"),
            (8, 2, 0, "a byte-format list"),
            (32, 1, 0, "a mismatched reply length"),
        ] {
            assert_eq!(
                decode_net_wm_state_list(ATOM, ATOM, format, value_len, bytes_after, &values),
                None,
                "{label} must not be written back as the client's state list"
            );
        }

        // The rewrite reads through the decoder and fails on a refused list;
        // a flag query reads the same list but never fails manage over it.
        let source = production_source();
        let reader = body_after(source, "fn read_net_wm_state_list(");
        assert!(reader.contains("decode_net_wm_state_list("));
        let rewrite = body_after(source, "fn get_net_wm_state_atoms(");
        assert!(rewrite.contains("read_net_wm_state_list(") && rewrite.contains("ok_or_else"));
        let query = body_after(source, "fn has_net_wm_state_flag(");
        assert!(
            query.contains("read_net_wm_state_list(") && !query.contains("get_net_wm_state_atoms("),
            "a malformed list must read as unset, not abort manage"
        );
        // Regression: `is_fullscreen` read through the strict rewrite reader,
        // so a list xcb decoded as fullscreen read as windowed here. It is a
        // query and goes through the same flag decoder as xcb's.
        let fullscreen = body_after(source, "fn is_fullscreen(");
        assert!(
            fullscreen.contains("has_net_wm_state_flag(")
                && !fullscreen.contains("get_net_wm_state_atoms(")
                && !fullscreen.contains("read_net_wm_state_list("),
            "is_fullscreen must answer through has_net_wm_state_flag"
        );
    }
}

#[cfg(test)]
mod root_wallpaper_ownership_tests {
    use super::*;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt, CreateWindowAux, PropMode, WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;

    #[test]
    fn native_root_wallpaper_does_not_kill_unproven_property_owners() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = x11rb::connect(Some(x11.name())).unwrap();
        let (foreign, _) = x11rb::connect(Some(x11.name())).unwrap();
        let root = conn.setup().roots[screen].root;
        let depth = conn.setup().roots[screen].root_depth;
        let atoms = Atoms::new(&conn).unwrap().reply().unwrap();
        let own_window = conn.generate_id().unwrap();
        let foreign_window = foreign.generate_id().unwrap();
        for (connection, window) in [(&conn, own_window), (&foreign, foreign_window)] {
            connection
                .create_window(
                    0,
                    window,
                    root,
                    0,
                    0,
                    16,
                    16,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new(),
                )
                .unwrap()
                .check()
                .unwrap();
        }
        for stale in [own_window, foreign_window] {
            conn.change_property32(
                PropMode::REPLACE,
                root,
                atoms._XROOTPMAP_ID,
                AtomEnum::PIXMAP,
                &[stale],
            )
            .unwrap()
            .check()
            .unwrap();
            conn.change_property32(
                PropMode::REPLACE,
                root,
                atoms.ESETROOT_PMAP_ID,
                AtomEnum::PIXMAP,
                &[stale],
            )
            .unwrap()
            .check()
            .unwrap();
            let first = conn.generate_id().unwrap();
            conn.create_pixmap(depth, first, root, 2, 2)
                .unwrap()
                .check()
                .unwrap();
            let mut tracked = None;
            commit_owned_root_pixmap(
                &conn,
                root,
                [atoms._XROOTPMAP_ID, atoms.ESETROOT_PMAP_ID],
                &mut tracked,
                first,
            )
            .unwrap();
            // Publishing an old/reused window XID must leave both clients alive.
            conn.get_geometry(own_window).unwrap().reply().unwrap();
            foreign
                .get_geometry(foreign_window)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(tracked, Some(first));
            commit_owned_root_pixmap(
                &conn,
                root,
                [atoms._XROOTPMAP_ID, atoms.ESETROOT_PMAP_ID],
                &mut tracked,
                first,
            )
            .unwrap();
            conn.get_geometry(first).unwrap().reply().unwrap();
            let replacement = conn.generate_id().unwrap();
            conn.create_pixmap(depth, replacement, root, 2, 2)
                .unwrap()
                .check()
                .unwrap();
            commit_owned_root_pixmap(
                &conn,
                root,
                [atoms._XROOTPMAP_ID, atoms.ESETROOT_PMAP_ID],
                &mut tracked,
                replacement,
            )
            .unwrap();
            assert!(
                conn.get_geometry(first).unwrap().reply().is_err(),
                "only our tracked old pixmap is freed"
            );
            conn.get_geometry(replacement).unwrap().reply().unwrap();
            foreign.get_input_focus().unwrap().reply().unwrap();
            conn.free_pixmap(replacement).unwrap().check().unwrap();
        }
    }
}

#[cfg(test)]
mod window_type_limit_tests {
    use super::*;
    use crate::backend::api::PropertyOps;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt, CreateWindowAux, PropMode, WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;

    #[test]
    fn client_window_type_lists_use_the_existing_atom_budget() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = x11rb::connect(Some(x11.name())).unwrap();
        let root = conn.setup().roots[screen].root;
        let conn = Arc::new(conn);
        let atoms = Atoms::new(&*conn).unwrap().reply().unwrap();
        let window = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            40,
            30,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        let ids = ids::X11IdRegistry::new(1);
        let window_id = ids.intern(window);
        let ops = property_ops::X11PropertyOps::new(conn.clone(), atoms, ids);
        let limit = property_ops::MAX_ATOM_LIST_ITEMS as usize;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &vec![atoms._NET_WM_WINDOW_TYPE_DIALOG; limit + 1],
        )
        .unwrap()
        .check()
        .unwrap();
        let types = ops.get_window_types(window_id);
        assert_eq!(types.len(), limit);
        assert!(
            types
                .iter()
                .all(|kind| *kind == crate::backend::api::WindowType::Dialog)
        );
        conn.destroy_window(window).unwrap().check().unwrap();
    }
}
