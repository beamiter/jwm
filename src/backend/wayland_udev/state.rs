use crate::backend::api::{
    BackendEvent, Geometry, LayerSurfaceInfo, MaximizeAxes, NetWmAction, NetWmState, PropertyKind,
    WindowType,
};
use crate::backend::common_define::WindowId;
use crate::backend::error::BackendError;
use crate::sync_ext::MutexExt;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{debug, info, warn};

/// One monotonic clock for ordinary and compensating wl_surface.frame
/// callbacks. Use dispatch time because CRTCs can finish out of order.
pub(crate) fn frame_callback_time() -> Duration {
    use smithay::utils::{Clock, Monotonic};
    Clock::<Monotonic>::new().now().into()
}

/// Match Smithay's ordinary frame callback timestamps: low 32 bits of the
/// millisecond clock, wrapping naturally every 2^32 ms rather than freezing.
fn frame_callback_timestamp(time: Duration) -> u32 {
    time.as_millis() as u32
}

/// A timer is only a request to assemble an idle frame. Smithay retains
/// ownership of the callbacks, including while another CRTC has them queued.
#[derive(Default)]
pub(crate) struct IdleFrameCallbacks {
    // The nested backends share this state, but have their own frame loops.
    pub(crate) enabled: bool,
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) builtin_locked: bool,
    pub(crate) pending: HashMap<ObjectId, IdleFrameRequest>,
}

#[cfg_attr(not(feature = "backend-wayland-udev"), allow(dead_code))]
pub(crate) struct IdleFrameRequest {
    pub(crate) surface: Weak<WlSurface>,
    pub(crate) since: Instant,
    pub(crate) last: Weak<WlCallback>,
}

impl IdleFrameCallbacks {
    fn arm(&mut self, surface: &WlSurface, last: Weak<WlCallback>) {
        // A burst on this surface shares one deadline. A previous callback
        // already sent by a different head must not backdate the next one.
        if let Some(request) = self.pending.get_mut(&surface.id())
            && request.last.is_alive()
        {
            request.last = last;
            return;
        }
        self.pending.insert(
            surface.id(),
            IdleFrameRequest {
                surface: surface.downgrade(),
                since: Instant::now(),
                last,
            },
        );
    }
}

fn popup_key_delivery_candidate(known: bool, forwarded: bool, locked: bool) -> bool {
    known && forwarded && !locked
}

fn popup_chain_serial_authorized(
    nested: bool,
    current_serial: Option<u32>,
    requested: u32,
) -> bool {
    nested && current_serial == Some(requested)
}

fn popup_input_authorized(continuation: bool, pointer: bool, touch: bool, keyboard: bool) -> bool {
    continuation || pointer || touch || keyboard
}

// A serial is authority only for a recent key actually forwarded to this client.
// A live nested popup chain has its own, separately bounded grab lifetime.
struct RecentPopupKeys<C> {
    entries: std::collections::VecDeque<PopupKeyPress<C>>,
}

struct PopupKeyPress<C> {
    serial: u32,
    client: C,
    at: Instant,
    release: PopupKeyRelease,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PopupKeyRelease {
    Pending { keycode: u32 },
    Delivered { serial: u32 },
    Cancelled,
}

impl<C> Default for RecentPopupKeys<C> {
    fn default() -> Self {
        Self {
            entries: Default::default(),
        }
    }
}

impl<C: PartialEq> RecentPopupKeys<C> {
    const MAX_ENTRIES: usize = 16;
    const MAX_AGE: Duration = Duration::from_secs(5);

    // GTK can open a menu on key-up. Either serial consumes the same press
    // exactly once, with the original deadline and no extra history slot.
    fn observe(
        &mut self,
        keycode: u32,
        pressed: bool,
        serial: u32,
        client: Option<C>,
        now: Instant,
    ) {
        self.expire(now);
        if let Some(press) = self
            .entries
            .iter_mut()
            .find(|press| press.release == PopupKeyRelease::Pending { keycode })
        {
            press.release = if !pressed && client.as_ref() == Some(&press.client) {
                PopupKeyRelease::Delivered { serial }
            } else {
                PopupKeyRelease::Cancelled
            };
        }
        if !pressed {
            return;
        }
        let Some(client) = client else { return };
        while self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(PopupKeyPress {
            serial,
            client,
            at: now,
            release: PopupKeyRelease::Pending { keycode },
        });
    }

    fn focus_changed(&mut self) {
        for press in &mut self.entries {
            press.release = PopupKeyRelease::Cancelled;
        }
    }

    fn expire(&mut self, now: Instant) {
        self.entries
            .retain(|press| now.saturating_duration_since(press.at) <= Self::MAX_AGE);
    }

    fn consume(&mut self, serial: u32, client: &C, now: Instant) -> bool {
        self.expire(now);
        let Some(index) = self.entries.iter().position(|press| {
            &press.client == client
                && (press.serial == serial
                    || press.release == PopupKeyRelease::Delivered { serial })
        }) else {
            return false;
        };
        self.entries.remove(index);
        true
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var_os(name).as_deref() == Some(std::ffi::OsStr::new("1"))
}

fn optional_global_enabled(config_enabled: bool, flag_name: &str) -> bool {
    config_enabled || env_flag("JWM_OPTIONAL_GLOBALS") || env_flag(flag_name)
}

use smithay::delegate_dispatch2;
use smithay::xwayland::{X11Wm, X11Surface, XwmHandler, XWaylandClientData, xwm::{Reorder, ResizeEdge as XwmResizeEdge, XwmId, WmWindowProperty}};
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::input::keyboard::XkbConfig;
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::calloop::channel::Sender;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason, ObjectId};
use smithay::reexports::wayland_server::protocol::wl_callback::WlCallback;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::{Client, DisplayHandle, Resource, Weak};
use smithay::utils::{
    Logical, Point, Rectangle, Serial, SERIAL_COUNTER as SCOUNTER,
};
use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output,
    utils::under_from_surface_tree, LayerSurface as DesktopLayerSurface, PopupKind,
    WindowSurfaceType, PopupManager, PopupGrab, PopupKeyboardGrab, PopupUngrabStrategy,
};
use smithay::output::Output;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::Format as DmabufFormat;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    get_parent, with_states, with_surface_tree_downward, BufferAssignment, CompositorClientState,
    CompositorHandler, CompositorState, SurfaceAttributes, TraversalAction,
};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::shell::wlr_layer::{Anchor, Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler, WlrLayerShellState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, SurfaceCachedState, ToplevelState, ToplevelSurface,
    XdgShellHandler, XdgShellState,
};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::output::OutputHandler;
use smithay::wayland::selection::{SelectionHandler, SelectionTarget, SelectionSource};
use smithay::wayland::selection::data_device::{
    DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
    clear_data_device_selection, current_data_device_selection_userdata,
    request_data_device_client_selection, set_data_device_focus, set_data_device_selection,
};
use smithay::input::dnd::{DnDGrab, DndGrabHandler, GrabType, Source, DndTarget};
use smithay::input::pointer::Focus;
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState,
    clear_primary_selection, current_primary_selection_userdata,
    request_primary_client_selection, set_primary_focus, set_primary_selection,
};
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::text_input::TextInputManagerState;
use smithay::wayland::input_method::{InputMethodHandler, InputMethodManagerState, PopupSurface as ImPopupSurface};
use smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState;
use smithay::wayland::xdg_activation::{XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData};
use smithay::wayland::pointer_constraints::{
    PointerConstraint, PointerConstraintsHandler, PointerConstraintsState, with_pointer_constraint,
};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::session_lock::{SessionLockHandler, SessionLockManagerState, SessionLocker, LockSurface};
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1;
use smithay::wayland::idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState};
use smithay::wayland::idle_notify::IdleNotifierState;
use smithay::wayland::fractional_scale::{with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::presentation::{PresentationFeedbackCachedState, PresentationState};
use smithay::wayland::pointer_gestures::PointerGesturesState;
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::content_type::ContentTypeState;
use smithay::wayland::alpha_modifier::AlphaModifierState;
use smithay::wayland::background_effect::{BackgroundEffectState, ExtBackgroundEffectHandler};
use smithay::wayland::foreign_toplevel_list::{ForeignToplevelListState, ForeignToplevelListHandler, ForeignToplevelHandle};
use smithay::wayland::tablet_manager::TabletManagerState;
use smithay::wayland::fifo::FifoManagerState;
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor, KeyboardShortcutsInhibitorSeat,
};
use smithay::wayland::security_context::SecurityContextState;
use smithay::wayland::commit_timing::{CommitTimerStateUserData, CommitTimingManagerState};
use smithay::wayland::shell::xdg::dialog::{XdgDialogState, XdgDialogHandler, ToplevelDialogHint};
use smithay::wayland::xdg_foreign::{XdgForeignState, XdgForeignHandler};
use smithay::wayland::xdg_system_bell::{XdgSystemBellState, XdgSystemBellHandler};
use smithay::wayland::pointer_warp::{PointerWarpManager, PointerWarpHandler};
use smithay::wayland::xwayland_keyboard_grab::{XWaylandKeyboardGrabState, XWaylandKeyboardGrabHandler};
use smithay::wayland::drm_syncobj::{DrmSyncobjState, DrmSyncobjHandler};
use smithay::wayland::xdg_toplevel_icon::{XdgToplevelIconManager, XdgToplevelIconHandler};
use smithay::wayland::xdg_toplevel_tag::{XdgToplevelTagManager, XdgToplevelTagHandler};
use smithay::wayland::selection::wlr_data_control::{DataControlState, DataControlHandler};
use smithay::wayland::selection::ext_data_control::{
    DataControlState as ExtDataControlState,
    DataControlHandler as ExtDataControlHandler,
};
use smithay::wayland::shell::kde::decoration::{KdeDecorationHandler, KdeDecorationState};
use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::Mode as KdeMode;
use smithay::input::pointer::PointerHandle;

const INITIAL_CONFIGURE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long an xdg-activation token may still activate a surface.
const XDG_ACTIVATION_TOKEN_LIFETIME: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub struct JwmClientState {
    pub compositor_state: CompositorClientState,
    /// Set for clients that connected through a wp_security_context listener
    /// (Flatpak/sandbox). `None` for normal clients on the main socket.
    pub security_context: Option<smithay::wayland::security_context::SecurityContext>,
}

pub use crate::backend::wayland_udev::output_management::PendingOutputAck;

/// Whether `client` connected through a wp_security_context listener
/// (Flatpak and other sandboxes). Clients with other client data, such as
/// Xwayland, are never sandboxed.
pub(crate) fn client_is_sandboxed(client: &Client) -> bool {
    client
        .get_data::<JwmClientState>()
        .is_some_and(|data| data.security_context.is_some())
}

/// Global filter for privileged protocols: visible to every client except a
/// sandboxed one.
fn client_is_unsandboxed(client: &Client) -> bool {
    !client_is_sandboxed(client)
}

impl ClientData for JwmClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        log::info!("[udev/wayland] client disconnected: id={client_id:?} reason={reason:?}");
    }
}

#[derive(Debug, Clone)]
pub struct DndIcon {
    pub surface: WlSurface,
    pub offset: Point<i32, Logical>,
}

pub use crate::backend::gesture_swipe::GestureSwipeTracker;

#[derive(Debug, Default, Clone)]
pub struct CaptureCounters {
    pub screencopy_queued_total: u64,
    pub screencopy_failed_total: u64,
    pub screencopy_fulfilled_total: u64,
    pub screencopy_render_failed_total: u64,
    pub image_copy_sessions_total: u64,
    pub image_copy_queued_total: u64,
    pub image_copy_failed_total: u64,
    pub image_copy_fulfilled_total: u64,
    pub image_copy_render_failed_total: u64,
    pub image_copy_output_queued_total: u64,
    pub image_copy_toplevel_queued_total: u64,
    pub last_queued_unix_ms: Option<u64>,
    pub last_fulfilled_unix_ms: Option<u64>,
    pub last_failed_unix_ms: Option<u64>,
    pub last_failure_reason: Option<String>,
}

impl CaptureCounters {
    fn now_unix_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    pub fn note_screencopy_queued(&mut self) {
        self.screencopy_queued_total = self.screencopy_queued_total.saturating_add(1);
        self.last_queued_unix_ms = Some(Self::now_unix_ms());
    }

    pub fn note_screencopy_failed(&mut self, reason: impl Into<String>) {
        self.screencopy_failed_total = self.screencopy_failed_total.saturating_add(1);
        self.note_failed(reason);
    }

    pub fn note_screencopy_fulfilled(&mut self) {
        self.screencopy_fulfilled_total = self.screencopy_fulfilled_total.saturating_add(1);
        self.last_fulfilled_unix_ms = Some(Self::now_unix_ms());
    }

    pub fn note_screencopy_render_failed(&mut self, reason: impl Into<String>) {
        self.screencopy_render_failed_total = self.screencopy_render_failed_total.saturating_add(1);
        self.note_failed(reason);
    }

    pub fn note_image_copy_session(&mut self) {
        self.image_copy_sessions_total = self.image_copy_sessions_total.saturating_add(1);
    }

    pub fn note_image_copy_queued(&mut self, source: &str) {
        self.image_copy_queued_total = self.image_copy_queued_total.saturating_add(1);
        match source {
            "output" => {
                self.image_copy_output_queued_total =
                    self.image_copy_output_queued_total.saturating_add(1);
            }
            "toplevel" => {
                self.image_copy_toplevel_queued_total =
                    self.image_copy_toplevel_queued_total.saturating_add(1);
            }
            _ => {}
        }
        self.last_queued_unix_ms = Some(Self::now_unix_ms());
    }

    pub fn note_image_copy_failed(&mut self, reason: impl Into<String>) {
        self.image_copy_failed_total = self.image_copy_failed_total.saturating_add(1);
        self.note_failed(reason);
    }

    pub fn note_image_copy_fulfilled(&mut self) {
        self.image_copy_fulfilled_total = self.image_copy_fulfilled_total.saturating_add(1);
        self.last_fulfilled_unix_ms = Some(Self::now_unix_ms());
    }

    pub fn note_image_copy_render_failed(&mut self, reason: impl Into<String>) {
        self.image_copy_render_failed_total = self.image_copy_render_failed_total.saturating_add(1);
        self.note_failed(reason);
    }

    fn note_failed(&mut self, reason: impl Into<String>) {
        self.last_failed_unix_ms = Some(Self::now_unix_ms());
        self.last_failure_reason = Some(reason.into());
    }
}

/// While a role is withdrawn there is no policy client to receive requests.
/// Keep only the final requested modes until its next buffer is admitted.
#[derive(Default)]
struct NativeRemap {
    await_initial_commit: bool,
    maximized: bool,
    fullscreen: bool,
    fullscreen_output: Option<WlOutput>,
    minimized: bool,
}

const INITIAL_TOPLEVEL_GEOMETRY: Geometry = Geometry {
    x: 0,
    y: 0,
    w: 800,
    h: 600,
    border: 0,
};

/// The topmost input surface and the action JWM may take on its behalf.
/// An xdg popup owns its events. Only queries about the whole window tree
/// (constraints, drag targets, etc.) should see it as part of its parent.
#[derive(Default)]
pub(crate) struct SeatHit {
    pub window: Option<WindowId>,
    pub popup_parent: Option<WindowId>,
    pub focus: Option<(WlSurface, Point<f64, Logical>)>,
}

impl SeatHit {
    fn surface(window: Option<WindowId>, surface: WlSurface, origin: Point<f64, Logical>) -> Self {
        Self {
            window,
            popup_parent: None,
            focus: Some((surface, origin)),
        }
    }
}

pub struct JwmWaylandState {
    pub display_handle: DisplayHandle,
    /// Payloads copied by clients, waiting to be drained into the history. Filled
    /// by the reader threads started after `SelectionHandler::new_selection`, in
    /// the order the reads finish, each tagged with the capture generation
    /// its read started under.
    pub clipboard_captured: std::sync::Arc<
        std::sync::Mutex<Vec<(u64, crate::backend::clipboard_offer::CapturedClipboard)>>,
    >,
    /// Generation of the newest clipboard ownership change, assigned before
    /// deferring its read so an older worker cannot overtake a pending copy.
    clipboard_capture_generation: u64,
    /// Newest generation already delivered or retired by an ownership change.
    clipboard_delivered_generation: u64,
    /// Entry JWM is currently offering as the selection source, if any.
    /// `send_selection` writes this; a client taking the selection clears it.
    pub(crate) clipboard_offered: Option<crate::backend::clipboard_offer::ClipboardOffer>,
    /// MIME types of a selection to read on the next tick.
    ///
    /// `new_selection` fires *before* smithay stores the new selection on the
    /// seat, so asking for it from inside the handler always answers
    /// `NoSelection`. The request is deferred by one turn of the event loop.
    pub clipboard_pending: Option<Vec<String>>,
    pub(crate) clipboard_notifier: Option<crate::backend::update_notifier::AsyncUpdateNotifier>,
    pub loop_handle: smithay::reexports::calloop::LoopHandle<'static, JwmWaylandState>,
    pub pending_events: Arc<Mutex<std::collections::VecDeque<BackendEvent>>>,

    /// Window ids that left the live compositor scene through unmap or surface
    /// destruction. Drained each frame by the udev backend to start a safe
    /// close/genie retirement and evict side-map state.
    pub compositor_dead_windows: Vec<u64>,

    pub pointer_location: Point<f64, Logical>,
    pub(crate) pointer_image: smithay::input::pointer::CursorImageStatus,
    /// Pointer location requested by pointer-warp/cursor-position-hint.
    /// The udev backend drains this after calloop dispatch and mirrors it into
    /// its shared input state, which drives WM hit testing and cursor rendering.
    pub pending_pointer_warp: Option<Point<f64, Logical>>,
    pub needs_redraw: bool,
    /// Undamaged frame requests still needing a KMS assembly pass.
    pub(crate) idle_frame_callbacks: IdleFrameCallbacks,
    /// Only a matched DRM completion can arm this hint. Keep root-buffer
    /// damage separate so it can never erase concurrent scene damage.
    pub(crate) scanout_hint: Option<u64>,
    pub(crate) scanout_repaint: Option<WindowId>,

    pub dnd_icon: Option<DndIcon>,

    pub output_manager_state: OutputManagerState,

    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub seat_state: SeatState<JwmWaylandState>,
    pub seat: Seat<JwmWaylandState>,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub viewporter_state: ViewporterState,

    pub dmabuf_state: DmabufState,
    pub dmabuf_global: Option<DmabufGlobal>,
    #[cfg(test)]
    pub(crate) reject_test_dmabuf_import: bool,
    /// DRM device node (dev_t) backing the renderer, and the renderable dmabuf
    /// formats. Captured when the dmabuf global is created so the
    /// ext-image-copy-capture session can advertise dmabuf buffers to clients.
    pub dmabuf_main_device: Option<libc::dev_t>,
    pub dmabuf_render_formats: Vec<DmabufFormat>,

    pub layer_shell_state: WlrLayerShellState,

    pub xdg_activation_state: XdgActivationState,

    // --- SOTA protocol state ---
    pub pointer_constraints_state: PointerConstraintsState,
    pub relative_pointer_state: RelativePointerManagerState,
    pub session_lock_state: SessionLockManagerState,
    pub idle_inhibit_state: IdleInhibitManagerState,
    pub idle_notifier_state: IdleNotifierState<JwmWaylandState>,
    pub fractional_scale_state: FractionalScaleManagerState,
    pub cursor_shape_state: CursorShapeManagerState,
    pub presentation_state: PresentationState,
    /// Exact output submissions from an earlier VT tenure can never prove
    /// presentation after pause/resume. None permanently disables evidence
    /// after generation exhaustion instead of permitting an ABA wraparound.
    #[cfg_attr(not(feature = "backend-wayland-udev"), allow(dead_code))]
    pub(crate) presentation_generation: Option<u64>,
    pub pointer_gestures_state: PointerGesturesState,
    pub single_pixel_buffer_state: SinglePixelBufferState,
    pub content_type_state: ContentTypeState,
    pub alpha_modifier_state: AlphaModifierState,
    pub foreign_toplevel_list_state: ForeignToplevelListState,
    pub tablet_manager_state: TabletManagerState,
    pub fifo_state: FifoManagerState,
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    pub security_context_state: SecurityContextState,
    pub commit_timing_state: CommitTimingManagerState,
    pub xdg_dialog_state: XdgDialogState,
    pub xdg_foreign_state: XdgForeignState,
    pub xdg_system_bell_state: XdgSystemBellState,
    pub pointer_warp_state: PointerWarpManager,
    pub xwayland_keyboard_grab_state: XWaylandKeyboardGrabState,
    pub drm_syncobj_state: Option<DrmSyncobjState>,
    pub data_control_state: DataControlState,
    pub ext_data_control_state: ExtDataControlState,
    pub kde_decoration_state: KdeDecorationState,

    /// Live idle inhibitors per surface. A count, not a set: two inhibitors
    /// on one surface must not clear each other. Smithay reports only an
    /// explicit inhibitor destroy, so `CompositorHandler::destroyed` drops a
    /// dead surface's entry (client crash or surface destroyed first).
    pub idle_inhibiting_surfaces: HashMap<ObjectId, IdleInhibitor>,
    /// When input last arrived, for the session idle policy. Kept beside the
    /// idle notifier because both are fed from the same libinput callback.
    pub last_input: std::time::Instant,
    /// The latest local pointer event awaiting a completed compositor pass.
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) pending_pointer_dispatch: Option<std::time::Instant>,
    /// Whether this backend can verify a locked frame before acknowledging a lock.
    /// Nested X11 disables this until host Present completion preserves serial/mode.
    pub(crate) session_lock_supported: bool,
    pub session_locked: bool,
    /// Monotonic lock generation. A repeat armed before a fast lock/unlock
    /// cycle must not resume after the lock disappears.
    pub session_lock_epoch: u64,
    /// Whether JWM's own modal UI owns the keyboard: its lock card and other
    /// shell panels, an interactive screenshot or long-screenshot capture, or
    /// an inactive session. Physical keys are kept from clients then; the
    /// backend mirrors the condition here before serving client requests,
    /// because virtual keyboards bypass the physical key filter.
    pub(crate) virtual_input_blocked: bool,
    /// Outputs covered by a per-monitor lock shade, in desktop-global logical
    /// coordinates. A shade hides its output from input as well as from the
    /// eye: hit testing finds no client, layer surface or popup inside it, so
    /// presses, scrolling and touch cannot reach whatever is invisible
    /// underneath and a click cannot move the keyboard there. The session
    /// lock, which owns every output, still takes precedence.
    monitor_shades: Vec<Rectangle<i32, Logical>>,
    /// Per-output session lock surfaces. Key: Smithay output name.
    /// Populated on `SessionLockHandler::new_surface`, drained on unlock or
    /// destruction. Used to know whether the lock client has a presence on a
    /// given output and (later) to render only those surfaces while locked.
    pub lock_surfaces: HashMap<String, LockSurface>,
    /// A lock request whose `locked` event is owed until every output shows
    /// locked content. See [`JwmWaylandState::note_locked_frame_presented`].
    pending_session_lock: Option<PendingSessionLock>,
    /// The lock object that was sent `locked` and may unlock the session.
    /// Kept after its client dies (Smithay's `LockStatus::Defunct`), which is
    /// the only state in which another client may take the lock over.
    active_session_lock: Option<ExtSessionLockV1>,
    pub foreign_toplevel_handles: HashMap<WindowId, ForeignToplevelHandle>,

    pub(crate) scroll_routes: crate::backend::scroll::ScrollRoutes<WlSurface>,

    /// Touchpad swipe-gesture tracker. When `intercept` is true, the WM is
    /// "consuming" the in-progress swipe and forwarding nothing to clients.
    pub gesture_swipe: GestureSwipeTracker,
    pub gesture_swipe_device: Option<String>,
    pub gesture_swipe_id: u64,
    pub gesture_pinch_device: Option<String>,
    pub gesture_pinch_scale: f64,
    pub gesture_hold_device: Option<String>,

    /// XWayland shell state (for associating X11 windows with wl_surfaces).
    pub xwayland_shell_state: XWaylandShellState,

    /// The X11 WM instance (set after XWayland becomes ready).
    pub x11_wm: Option<X11Wm>,
    /// Published only after the WM handshake. Clear DISPLAY on disconnect.
    x11_environment: Option<crate::child_environment::ChildEnvironment>,
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) x11_feedback:
        Option<crate::backend::wayland_udev::xwayland_feedback::XWaylandFeedback>,
    pub(super) xwm_desktop: super::properties::XwmDesktop,

    /// Map from X11Surface window_id -> our WindowId.
    pub x11_surface_to_window: HashMap<u32, WindowId>,

    /// Map from our WindowId -> X11Surface (for property queries etc.).
    pub x11_surfaces: HashMap<WindowId, X11Surface>,
    /// Only nonrectangular or input-shaped X11 clients have entries.
    pub(super) x11_shapes: HashMap<WindowId, super::shape::WindowShape>,

    /// XWayland may associate a `wl_surface` with an X11 window before we allocate a `WindowId`.
    /// Stash the association so we can wire it up once `map_window_request`/`mapped_override_redirect_window`
    /// allocates the window.
    pub pending_x11_wl_surfaces: HashMap<u32, WlSurface>,

    /// Map from our WindowId -> the X11 window's content `wl_surface`, resolved manually for the
    /// legacy `WL_SURFACE_ID` association path (XWayland < 23.1). smithay only auto-associates via
    /// the modern xwayland_shell protocol, so for old XWayland `X11Surface::wl_surface()` stays
    /// `None` and we track the surface here instead.
    pub x11_wl_surfaces: HashMap<WindowId, WlSurface>,

    /// KMS-backed outputs currently available for mapping layer surfaces.
    pub outputs: Vec<Output>,

    /// Confirmed KMS output power modes and per-output protocol controls.
    #[cfg(any(feature = "backend-wayland-udev", test))]
    pub(crate) output_power: crate::backend::wayland_udev::output_power::OutputPowerState,

    /// Runtime bind counters for JWM-owned Wayland globals. Smithay-managed
    /// core globals are not counted here; this tracks the custom desktop,
    /// capture, color, power, and control protocols we implement directly.
    pub protocol_bind_counts: HashMap<&'static str, crate::backend::api::ProtocolBindStatus>,

    /// FIFO of pending `wlr-output-configuration::Apply` acks waiting for the
    /// udev backend to finish their modeset. Drained in order matching
    /// `BackendEvent::OutputConfigure` entries in `pending_events`.
    pub pending_output_acks: std::collections::VecDeque<PendingOutputAck>,

    /// Output names a client has soft-disabled via wlr-output-management
    /// `disable_head`. We do not currently tear the DrmOutput down; instead the
    /// output is advertised as disabled to clients and the compositor skips
    /// frame submission for it. Re-enabled by an Apply that enables the head.
    pub soft_disabled_outputs: HashSet<String>,

    /// Most recent wlr-output-management Apply/Test request rejected during
    /// protocol validation, kept for `jwm-tool wayland-status` diagnostics.
    pub last_output_management_rejection:
        Option<crate::backend::api::OutputManagementRejectedConfig>,

    /// Hardware gamma LUT size per output name, queried from the CRTC.
    /// Used by wlr-gamma-control to advertise the correct ramp size.
    pub gamma_sizes: HashMap<String, u32>,

    pub next_window_raw: u64,
    pub toplevels: HashMap<WindowId, ToplevelSurface>,
    // The create request carries the layer before the first wl_surface.commit.
    pub layer_surfaces: HashMap<WindowId, (WlSurface, Layer)>,
    pub surface_to_window: HashMap<ObjectId, WindowId>,
    /// Monotonic per-window generation advanced by commits on the root
    /// surface or any of its subsurfaces. The udev renderer uses this to avoid
    /// retrying a hidden minimized-surface import on every unrelated frame.
    surface_commit_epochs: HashMap<WindowId, u64>,

    pub pending_initial_configure: HashSet<WindowId>,
    /// An xdg_wm_base pong identifies a client, while the policy tracks
    /// individual windows. Remember only probes that were actually sent.
    pub(crate) pending_xdg_pings: HashSet<WindowId>,
    pub(crate) xdg_size_hints: HashMap<WindowId, crate::backend::api::NormalHints>,
    /// Reports the first real buffer size of native child dialogs even when
    /// the WM previously marked their window IDs as mapped.
    pub(crate) initial_dialog_buffer_reported: HashSet<WindowId>,
    pending_size_reconfigure: HashMap<WindowId, ((u32, u32), Instant)>,

    pub popups: HashMap<ObjectId, PopupSurface>,
    pub popup_order: Vec<ObjectId>,
    popup_manager: PopupManager,
    active_popup_grab: Option<PopupGrab<Self>>,
    recent_popup_keys: RecentPopupKeys<ClientId>,
    popup_click: Option<popup_click::PopupClick>,

    pub im_popups: Vec<ImPopupSurface>,
    pub(crate) ime_pointer_regions: Mutex<Vec<super::ime::ImePointerRegion>>,
    pub(crate) ime_pressed_buttons: HashSet<u32>,
    virtual_keyboards:
        HashMap<smithay::wayland::virtual_keyboard::VirtualKeyboardDevice, VirtualKeyboardDelivery>,
    ime_keys: HashMap<u32, virtual_keyboard::ImeKey>,
    pub im_client_id: Option<ObjectId>,
    /// Input method popups have no xdg app ID. Cache the peer's executable
    /// basename once per connection for compositor class rules.
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) im_popup_class: String,
    /// (popup surface, failure kind) pairs `im_popup_positions` has already
    /// warned about; the warn-once contract lives with that function. `Mutex`
    /// because the position query — and therefore the gate — only has `&self`.
    im_popup_warned: Mutex<HashSet<(ObjectId, ImPopupWarn)>>,

    pub active_toplevel: Option<WindowId>,
    // The Wayland seat targets wl_surface. Keep its X focus counterpart
    // separate from the policy selection (e.g. a keyboard-interactive layer).
    x11_keyboard_focus: Option<WindowId>,
    pending_x11_keyboard_focus: Option<WindowId>,
    layer_keyboard_restore: HashMap<ObjectId, WlSurface>,
    pub popup_grab_toplevel: Option<WindowId>,
    pub popup_grab_prev_kbd_focus: Option<WlSurface>,
    pub output_rects: Vec<Rectangle<i32, Logical>>,

    pub window_geometry: HashMap<WindowId, Geometry>,
    /// Nested-only drawable copy. Never consulted for input coordinates.
    pub(crate) terminal_exit_visual: Option<(WindowId, Geometry)>,
    pub window_stack: Vec<WindowId>,

    pub mapped_windows: HashSet<WindowId>,
    /// Windows deliberately hidden by the window manager while their client
    /// surface remains alive. A later buffer commit must not map one again
    /// behind JWM's back.
    manager_unmapped_windows: HashSet<WindowId>,
    /// A native role can survive a null buffer or a temporarily disabled
    /// output. Policy drops its client on withdrawal and needs a new
    /// MapRequest when the same role becomes visible again.
    withdrawn_native_windows: HashMap<WindowId, NativeRemap>,
    pub window_title: HashMap<WindowId, String>,
    pub window_app_id: HashMap<WindowId, String>,
    pub window_activation_app_id: HashMap<WindowId, String>,
    pub window_is_fullscreen: HashMap<WindowId, bool>,
    /// Maximize state accepted by shared policy; only non-NONE entries.
    pub(crate) window_maximized: HashMap<WindowId, MaximizeAxes>,
    /// Iconic state requested by policy. A window on a different tag may
    /// also be unmapped by the manager, without having been minimized.
    xdg_minimized: HashSet<WindowId>,
    /// xdg toplevels still owed a configure for a maximize or fullscreen request.
    pub(crate) xdg_state_reply_owed: HashSet<WindowId>,
    pub window_type_overrides: HashMap<WindowId, Vec<WindowType>>,

    pub window_layer_info: HashMap<WindowId, LayerSurfaceInfo>,

    pub(crate) native_colors: super::properties::WaylandColors,
    /// Resolved RGBA for native server-side borders.
    pub window_border_color: HashMap<WindowId, [f32; 4]>,

    /// Shared queue for pending wlr-screencopy copy requests (filled by screencopy Dispatch,
    /// drained during KMS render).
    pub screencopy_pending:
        Option<crate::backend::wayland_udev::screencopy::PendingScreencopyQueue>,

    /// Per-surface tearing hint map (from wp-tearing-control-v1).
    pub tearing_hints: Option<crate::backend::wayland_udev::tearing_control::TearingHintMap>,

    /// ext-workspace-v1 state for taskbar integration.
    pub workspace_state: Option<crate::backend::wayland_udev::workspace_protocol::WorkspaceState>,

    /// Pending ext-image-copy-capture frames (drained during render, like screencopy).
    pub image_capture_pending:
        Option<crate::backend::wayland_udev::image_copy_capture::PendingImageCaptureQueue>,
    /// Live ext-image-copy-capture sessions of each captured window, stopped
    /// when the window is retired (see `retire_window_geometry`).
    pub(crate) remote_pointer: crate::backend::wayland_udev::remote_pointer::RemotePointerState,
    pub(crate) remote_text: crate::backend::wayland_udev::remote_text::RemoteTextState,
    pub(crate) viewer_handoff: crate::backend::wayland_udev::viewer_handoff::HandoffState,
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) owner_location: crate::backend::wayland_udev::owner_location::OwnerLocationState,
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) remote_desktop: crate::backend::wayland_udev::remote_desktop::Desktop,
    pub(crate) remote_control: crate::backend::wayland_udev::remote_control::RemoteControlState,
    pub(crate) remote_popup: crate::backend::wayland_udev::remote_popup::RemotePopupState,
    pub(crate) remote_keyboard: crate::backend::wayland_udev::remote_keyboard::RemoteKeyboardState,
    pub(crate) toplevel_capture_authorities:
        crate::backend::wayland_udev::image_copy_capture::ToplevelCaptureAuthorities,
    pub(crate) toplevel_capture_sessions:
        crate::backend::wayland_udev::image_copy_capture::ToplevelCaptureSessions,

    /// Runtime counters for capture protocols. These are protocol-dispatch
    /// counters (queued/rejected), separate from the render-drain queue depth.
    pub capture_counters: Arc<Mutex<CaptureCounters>>,

    /// wlr-foreign-toplevel-management state (taskbar window list + control).
    pub foreign_toplevel_mgmt:
        Option<crate::backend::wayland_udev::foreign_toplevel_management::ForeignToplevelMgmtState>,

    /// wp-color-management-v1 state (per-surface image description registry).
    pub color_manager: Option<crate::backend::wayland_udev::color_management::ColorManagerState>,

    /// Bound wlr-output-management managers and the head state they were
    /// last sent. `None` where the global is not advertised.
    pub output_management:
        Option<crate::backend::wayland_udev::output_management::OutputManagementState>,

    /// Which wlr-gamma-control control holds each output. The backend fails
    /// the controls a layout change made stale through it.
    pub(crate) gamma_owners: Option<crate::backend::wayland_udev::gamma_control::GammaOwners>,

    /// Wakes the backend's client flush for events queued outside a request
    /// dispatch or a render (a timer callback, for instance).
    client_flush_tx: Sender<()>,
    client_flush_pending: Arc<AtomicBool>,
}

/// How long a session lock may wait for every output to present a locked
/// frame before it is confirmed anyway. A presenting output needs a frame or
/// two (tens of milliseconds, a modeset included); the bound only matters
/// when an output cannot present at all (a stuck page flip, a device whose
/// delivery is blocked) and keeps `swaylock -f && systemctl suspend` from
/// waiting forever.
pub(crate) const SESSION_LOCK_CONFIRM_DEADLINE: Duration = Duration::from_secs(1);

/// An ext-session-lock request whose `locked` event is still owed.
///
/// ext-session-lock-v1 allows `locked` only once no unlocked content is
/// visible any more, so the confirmation waits for a locked frame (black
/// shield, lock surface on top) to reach every output that was showing
/// content when the lock was requested.
struct PendingSessionLock {
    locker: SessionLocker,
    /// `session_lock_epoch` of this request. A frame rendered for an older
    /// lock does not pay this one.
    epoch: u64,
    /// Outputs that still owe a presented locked frame.
    owed_outputs: HashSet<String>,
}

pub use super::ime::ImPopupAnchor;

/// The live idle inhibitors of one surface, with the surface itself so the
/// visibility check can find the window it belongs to.
#[derive(Debug)]
pub struct IdleInhibitor {
    surface: WlSurface,
    count: usize,
}

/// Whether any part of a window is on an output and not behind a locked
/// monitor's shade. Windows on hidden tags and minimized ones sit off every
/// output.
fn window_shows_on_an_output(
    window: Rectangle<i32, Logical>,
    outputs: &[Rectangle<i32, Logical>],
    shades: &[Rectangle<i32, Logical>],
) -> bool {
    outputs
        .iter()
        .filter_map(|output| output.intersection(window))
        .any(|shown| !shades.iter().any(|shade| shade.contains_rect(shown)))
}

// This file is also compiled through a compatibility module; only the shared
// udev state instance receives WindowOps callbacks in that build.
#[allow(dead_code)]
fn apply_manager_mapping_state(
    mapped_windows: &mut HashSet<WindowId>,
    manager_unmapped_windows: &mut HashSet<WindowId>,
    win: WindowId,
    mapped: bool,
) {
    if mapped {
        manager_unmapped_windows.remove(&win);
        mapped_windows.insert(win);
    } else {
        manager_unmapped_windows.insert(win);
        mapped_windows.remove(&win);
    }
}

fn manager_allows_surface_map(manager_unmapped_windows: &HashSet<WindowId>, win: WindowId) -> bool {
    !manager_unmapped_windows.contains(&win)
}

fn claim_initial_configure_fallback(pending: &mut HashSet<WindowId>, win: WindowId) -> bool {
    pending.remove(&win)
}

fn take_window_mapping_state(
    mapped_windows: &mut HashSet<WindowId>,
    manager_unmapped_windows: &mut HashSet<WindowId>,
    win: WindowId,
) -> bool {
    let was_manager_unmapped = manager_unmapped_windows.remove(&win);
    let was_mapped = mapped_windows.remove(&win);
    was_manager_unmapped || was_mapped
}

/// The distinct ways `im_popup_positions` can fail to place a popup. Part of
/// the warn-once key, so a popup that degrades from one failure into the next
/// warns once for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ImPopupWarn {
    NoParent,
    ParentUnmapped,
    NoGeometry,
}

/// Warn-once gate for `im_popup_positions`. Records `key` among this call's
/// failures and reports whether a warn is due — only when the previous call
/// had not already failed the same way. The caller swaps its warned set for
/// the recorded failures after the pass, so a failure that clears, or a popup
/// that goes away, warns again on its next occurrence, while one that
/// persists warns once instead of once per frame.
fn ime_popup_warn_due<K>(warned: &HashSet<K>, failing: &mut HashSet<K>, key: K) -> bool
where
    K: Eq + std::hash::Hash,
{
    let due = !warned.contains(&key);
    failing.insert(key);
    due
}

fn next_presentation_generation(generation: Option<u64>) -> Option<u64> {
    generation.and_then(|generation| generation.checked_add(1))
}

impl JwmWaylandState {
    #[cfg_attr(not(feature = "backend-wayland-udev"), allow(dead_code))]
    pub(crate) fn invalidate_presentation_generation(&mut self) {
        self.scanout_hint = None;
        if self.scanout_repaint.take().is_some() {
            self.needs_redraw = true;
        }
        self.presentation_generation = next_presentation_generation(self.presentation_generation);
    }

    #[allow(dead_code)]
    pub(crate) fn set_manager_window_mapped(&mut self, win: WindowId, mapped: bool) {
        if mapped && self.withdrawn_native_windows.contains_key(&win) {
            return;
        }
        if !mapped {
            self.cancel_unmapped_click(win);
            self.forget_x11_focus(win);
        }
        if self.mapped_windows.contains(&win) != mapped
            || self.manager_unmapped_windows.contains(&win) == mapped
        {
            self.invalidate_presentation_generation();
        }
        if !mapped
            && crate::backend::wayland_udev::image_copy_capture::stop_toplevel_capture_sessions(
                self, win,
            )
        {
            self.request_client_flush();
        }
        apply_manager_mapping_state(
            &mut self.mapped_windows,
            &mut self.manager_unmapped_windows,
            win,
            mapped,
        );
        self.needs_redraw = true;
    }

    fn manager_allows_surface_map(&self, win: WindowId) -> bool {
        manager_allows_surface_map(&self.manager_unmapped_windows, win)
    }

    fn withdraw_native_window(&mut self, win: WindowId) {
        if self.withdrawn_native_windows.contains_key(&win) {
            return;
        }
        let is_xdg = self.toplevels.contains_key(&win);
        self.withdrawn_native_windows.insert(
            win,
            NativeRemap {
                await_initial_commit: is_xdg,
                ..Default::default()
            },
        );
        self.take_window_mapping(win);
        if is_xdg {
            // Smithay resets its role on a null-buffer commit. Discard the
            // matching JWM properties before the next role is adopted. WM
            // hiding/minimizing keeps the buffer and never comes through here.
            // The seat may already belong to a popup, lock surface or another
            // window even while policy still marks this toplevel active.
            if self
                .seat
                .get_keyboard()
                .and_then(|keyboard| keyboard.current_focus())
                .as_ref()
                == Some(self.toplevels[&win].wl_surface())
            {
                self.set_keyboard_focus(None, SCOUNTER.next_serial());
            }
            if self.active_toplevel == Some(win) {
                self.set_active_toplevel(None);
            }
            self.pending_initial_configure.remove(&win);
            self.pending_size_reconfigure.remove(&win);
            self.initial_dialog_buffer_reported.remove(&win);
            self.pending_xdg_pings.remove(&win);
            self.xdg_state_reply_owed.remove(&win);
            self.window_maximized.remove(&win);
            self.xdg_minimized.remove(&win);
            self.window_is_fullscreen.insert(win, false);
            self.window_activation_app_id.remove(&win);
            self.window_type_overrides.remove(&win);
            self.window_border_color.remove(&win);
            self.window_geometry.insert(win, INITIAL_TOPLEVEL_GEOMETRY);
            self.window_title.remove(&win);
            self.window_app_id.remove(&win);
            self.xdg_size_hints.remove(&win);
            with_states(self.toplevels[&win].wl_surface(), |states| {
                let mut cache = states.cached_state.get::<SurfaceCachedState>();
                // The limits belong to xdg_toplevel. Window geometry
                // belongs to the surviving xdg_surface.
                cache.current().min_size = Default::default();
                cache.current().max_size = Default::default();
                cache.pending().min_size = Default::default();
                cache.pending().max_size = Default::default();
            });
            // ext-foreign-toplevel-list keeps a stable per-role identifier.
            // A taskbar controls an individual managed lifetime instead.
            if let Some(handle) = self.foreign_toplevel_handles.get(&win) {
                handle.send_title("");
                handle.send_app_id("");
                handle.send_done();
            }
            if let Some(ftm) = &self.foreign_toplevel_mgmt {
                ftm.remove_window(win);
            }
        }
        self.forget_surface_commit_epoch(win);
        self.compositor_dead_windows.push(win.raw());
        self.push_event(BackendEvent::WindowUnmapped {
            window: win,
            from_configure: false,
        });
        self.needs_redraw = true;
    }

    fn map_native_buffer(&mut self, win: WindowId) {
        self.invalidate_presentation_generation();
        self.mapped_windows.insert(win);
        if let Some(remap) = self.withdrawn_native_windows.remove(&win)
            && (self.foreign_toplevel_handles.contains_key(&win)
                || self.layer_surfaces.contains_key(&win))
        {
            if self.toplevels.contains_key(&win) {
                self.announce_native_taskbar_window(win);
            }
            self.push_event(BackendEvent::WindowCreated(win));
            if remap.maximized {
                self.request_window_maximize(win, true);
            }
            if remap.fullscreen {
                self.request_xdg_fullscreen(win, remap.fullscreen_output);
            }
            if remap.minimized {
                self.request_window_state(win, NetWmState::Hidden, true);
            }
        }
        self.push_event(BackendEvent::WindowMapped(win));
        self.needs_redraw = true;
    }

    fn take_window_mapping(&mut self, win: WindowId) -> bool {
        self.cancel_unmapped_click(win);
        // Invalidate before mutation: per-window commit counters may reset on
        // unmap, so checking only current mapped state cannot detect an ABA.
        self.invalidate_presentation_generation();
        if crate::backend::wayland_udev::image_copy_capture::stop_toplevel_capture_sessions(
            self, win,
        ) {
            self.request_client_flush();
        }
        take_window_mapping_state(
            &mut self.mapped_windows,
            &mut self.manager_unmapped_windows,
            win,
        )
    }

    /// Retire a Wayland window after the caller removes its surface mapping.
    /// Both role destruction and abrupt wl_surface destruction must close the
    /// same published handles, even when the wl_surface outlives its role.
    fn remove_wayland_window(&mut self, win: WindowId) {
        #[cfg(feature = "backend-wayland-udev")]
        self.owner_location.forget_window(win);
        self.forget_surface_commit_epoch(win);
        self.take_window_mapping(win);
        self.toplevels.remove(&win);
        self.layer_surfaces.remove(&win);
        self.withdrawn_native_windows.remove(&win);
        self.pending_initial_configure.remove(&win);
        self.pending_xdg_pings.remove(&win);
        self.xdg_size_hints.remove(&win);
        self.initial_dialog_buffer_reported.remove(&win);
        self.pending_size_reconfigure.remove(&win);
        self.retire_window_geometry(win);
        self.window_stack.retain(|w| *w != win);
        self.window_title.remove(&win);
        self.window_app_id.remove(&win);
        self.window_activation_app_id.remove(&win);
        self.window_is_fullscreen.remove(&win);
        self.window_maximized.remove(&win);
        self.xdg_minimized.remove(&win);
        self.xdg_state_reply_owed.remove(&win);
        self.window_type_overrides.remove(&win);
        self.window_layer_info.remove(&win);
        self.window_border_color.remove(&win);

        if let Some(handle) = self.foreign_toplevel_handles.remove(&win) {
            self.foreign_toplevel_list_state.remove_toplevel(&handle);
        }
        if let Some(ref ftm) = self.foreign_toplevel_mgmt {
            ftm.remove_window(win);
        }

        self.compositor_dead_windows.push(win.raw());
        self.push_event(BackendEvent::WindowDestroyed(win));
        self.needs_redraw = true;
    }

    /// Drop `win`'s geometry, the liveness key of its capture sessions, and
    /// stop those sessions with it, so a paused portal or OBS stream hears
    /// `stopped` now rather than on its next `create_frame`. Every path that
    /// retires a window (a closed Wayland window, an unmapped or destroyed
    /// X11 one) goes through here, so a new one cannot forget the sessions.
    fn retire_window_geometry(&mut self, win: WindowId) {
        self.window_geometry.remove(&win);
        if self.terminal_exit_visual.is_some_and(|(id, _)| id == win) {
            self.terminal_exit_visual = None;
        }
        if crate::backend::wayland_udev::image_copy_capture::stop_toplevel_capture_sessions(
            self, win,
        ) {
            self.request_client_flush();
        }
    }

    fn request_window_state(&mut self, window: WindowId, state: NetWmState, on: bool) {
        self.push_event(BackendEvent::WindowStateRequest {
            window,
            action: if on {
                NetWmAction::Add
            } else {
                NetWmAction::Remove
            },
            state,
        });
    }

    fn request_x11_state(&mut self, x11_id: u32, state: NetWmState, on: bool) {
        if let Some(window) = self.x11_surface_to_window.get(&x11_id).copied() {
            self.request_window_state(window, state, on);
        }
    }

    /// xdg-shell and the fallback paired XWM callbacks name both axes.
    /// Raw EWMH messages use the shared per-axis decoder instead.
    fn request_window_maximize(&mut self, window: WindowId, on: bool) {
        self.push_event(BackendEvent::WindowMaximizeRequest {
            window,
            action: if on {
                NetWmAction::Add
            } else {
                NetWmAction::Remove
            },
            axes: MaximizeAxes::BOTH,
            source: crate::backend::api::EwmhSourceIndication::Unspecified,
        });
    }

    fn request_x11_maximize(&mut self, x11_id: u32, on: bool) {
        if let Some(window) = self.x11_surface_to_window.get(&x11_id).copied() {
            self.request_window_maximize(window, on);
        }
    }

    /// xdg-shell requires a configure in reply to setting or unsetting
    /// maximize and fullscreen, even when the compositor refuses. The reply is owed
    /// instead of sent: policy's own configure (carrying the accepted state
    /// and size together) pays it, and `flush_owed_xdg_state_replies` pays
    /// whatever policy dropped. Sending here would announce a size the
    /// client must not adopt before policy has decided.
    fn xdg_state_request_window(&mut self, surface: &ToplevelSurface) -> Option<WindowId> {
        let Some(&window) = self.surface_to_window.get(&surface.wl_surface().id()) else {
            surface.send_configure();
            return None;
        };
        // A remapping client gets its reply at the next initial commit.
        // Flushing it earlier would prematurely restart the handshake.
        if self
            .withdrawn_native_windows
            .get(&window)
            .is_none_or(|remap| !remap.await_initial_commit)
        {
            self.xdg_state_reply_owed.insert(window);
        }
        Some(window)
    }

    fn xdg_maximize_request(&mut self, surface: &ToplevelSurface, on: bool) {
        if let Some(window) = self.xdg_state_request_window(surface) {
            if let Some(remap) = self.withdrawn_native_windows.get_mut(&window) {
                remap.maximized = on;
            } else {
                self.request_window_maximize(window, on);
            }
        }
    }

    fn request_xdg_fullscreen(&mut self, window: WindowId, output: Option<WlOutput>) {
        if let Some(output_name) = self.fullscreen_output_hint(output) {
            self.push_event(BackendEvent::FullscreenOnOutput {
                window,
                output_name,
            });
        } else {
            self.request_window_state(window, NetWmState::Fullscreen, true);
        }
    }

    /// A client may still hold a wl_output from before hotplug or a VT
    /// switch. Match the live object before passing its name to policy.
    pub(crate) fn fullscreen_output_hint(&self, output: Option<WlOutput>) -> Option<String> {
        let output = Output::from_resource(&output?)?;
        if self.session_locked || !self.outputs.contains(&output) || output.current_mode().is_none()
        {
            return None;
        }
        let name = output.name();
        (!name.is_empty() && !self.soft_disabled_outputs.contains(&name)).then_some(name)
    }

    fn request_x11_minimized(&mut self, x11_id: u32, minimized: bool) {
        // Shared policy owns the Dock entry, animation and restore placement.
        self.request_x11_state(x11_id, NetWmState::Hidden, minimized);
    }

    fn request_window_activation(&mut self, window: WindowId) {
        self.push_event(BackendEvent::ActiveWindowMessage { window });
    }

    fn request_x11_activation(&mut self, x11_id: u32) {
        if let Some(window) = self.x11_surface_to_window.get(&x11_id).copied() {
            self.request_window_activation(window);
        }
    }

    pub(crate) fn set_x11_net_state(
        &mut self,
        win: WindowId,
        flag: NetWmState,
        on: bool,
    ) -> Result<(), BackendError> {
        let Some(surface) = self.x11_surfaces.get(&win) else {
            return Ok(());
        };
        let result = match flag {
            NetWmState::Hidden => surface.set_hidden(on),
            NetWmState::Above => surface.set_above(on),
            NetWmState::Below => surface.set_below(on),
            NetWmState::Sticky => surface.set_sticky(on),
            NetWmState::DemandsAttention => surface.set_demands_attention(on),
            NetWmState::SkipTaskbar => surface.set_skip_taskbar(on),
            NetWmState::SkipPager => surface.set_skip_pager(on),
            _ => return Ok(()),
        };
        result.map_err(|error| BackendError::Other(Box::new(error)))
    }

    pub(crate) fn has_x11_net_state(&self, win: WindowId, flag: NetWmState) -> bool {
        self.x11_surfaces
            .get(&win)
            .is_some_and(|surface| match flag {
                NetWmState::Hidden => surface.is_hidden(),
                NetWmState::Fullscreen => surface.is_fullscreen(),
                NetWmState::Above => surface.is_above(),
                NetWmState::Below => surface.is_below(),
                NetWmState::MaximizedVert => surface.maximized_axes().1,
                NetWmState::MaximizedHorz => surface.maximized_axes().0,
                NetWmState::Sticky => surface.is_sticky(),
                NetWmState::DemandsAttention => surface.demands_attention(),
                NetWmState::SkipTaskbar => surface.is_skip_taskbar(),
                NetWmState::SkipPager => surface.is_skip_pager(),
            })
    }

    /// Publish immediately to taskbars. For a native request the following
    /// policy resize carries both the accepted state and the matching size.
    pub(crate) fn set_window_fullscreen(&mut self, win: WindowId, on: bool) {
        if self.withdrawn_native_windows.contains_key(&win) {
            return;
        }
        self.window_is_fullscreen.insert(win, on);
        self.update_foreign_toplevel_fullscreen(win, on);
        if let Some(toplevel) = self.toplevels.get(&win) {
            toplevel.with_pending_state(|s| {
                if on {
                    Self::set_toplevel_tiled_state(s, false);
                    s.states.set(xdg_toplevel::State::Fullscreen);
                } else {
                    s.states.unset(xdg_toplevel::State::Fullscreen);
                    s.fullscreen_output = None;
                }
            });
            if !self.xdg_state_reply_owed.contains(&win) {
                toplevel.send_configure();
            }
        } else if let Some(x11) = self.x11_surfaces.get(&win) {
            let _ = x11.set_fullscreen(on);
        }
    }

    /// Publish the maximize state shared policy accepted for `win`.
    ///
    /// XWayland publishes both independent axes in one property write.
    /// An xdg toplevel only has `State::Maximized` staged:
    /// nothing is sent here, because the caller's following
    /// `WindowOps::configure` must deliver the state and the new size in ONE
    /// configure. Dual-axis maximize also clears `Tiled*` so clients do not
    /// see edge-tile chrome hints under a work-area fill; single-axis leaves
    /// `Tiled*` alone (xdg has no Maximized bit for that case).
    /// wlr-foreign-toplevel keeps both axes and reports `Maximized` only for
    /// the pair; axes turn off before others turn on so a taskbar never sees
    /// a transient pair while one axis is swapped.
    pub(crate) fn set_window_maximized(
        &mut self,
        win: WindowId,
        axes: MaximizeAxes,
    ) -> Result<(), BackendError> {
        if self.withdrawn_native_windows.contains_key(&win) {
            return Ok(());
        }
        let maximized = axes.both();
        if let Some(surface) = self.x11_surfaces.get(&win)
            && surface.maximized_axes() != (axes.horz, axes.vert)
        {
            // Fail before any other write so policy's rollback starts from a
            // backend that still matches the previous published state.
            surface
                .set_maximized_axes(axes.horz, axes.vert)
                .map_err(|error| BackendError::Other(Box::new(error)))?;
        }
        if let Some(toplevel) = self.toplevels.get(&win) {
            toplevel.with_pending_state(|s| {
                if maximized {
                    s.states.set(xdg_toplevel::State::Maximized);
                    // Maximized owns the surface; drop edge-tile hints so the
                    // same configure that carries Maximized never also lists
                    // TiledLeft/Right/Top/Bottom.
                    Self::set_toplevel_tiled_state(s, false);
                } else {
                    s.states.unset(xdg_toplevel::State::Maximized);
                }
            });
        }
        let writes = [
            (NetWmState::MaximizedVert, axes.vert),
            (NetWmState::MaximizedHorz, axes.horz),
        ];
        for turning_on in [false, true] {
            for (flag, on) in writes {
                if on == turning_on {
                    self.update_foreign_toplevel_net_state(win, flag, on);
                }
            }
        }
        if axes.any() {
            self.window_maximized.insert(win, axes);
        } else {
            self.window_maximized.remove(&win);
        }
        Ok(())
    }

    /// Per-atom `_NET_WM_STATE` write shared by every Wayland backend's
    /// `PropertyOps::set_net_wm_state_flag`. A maximize axis is merged with
    /// the other published axis and goes through `set_window_maximized`, so a
    /// legacy per-axis caller cannot desynchronise the xdg, XWayland and wlr
    /// views of one window.
    pub(crate) fn set_window_net_state(
        &mut self,
        win: WindowId,
        flag: NetWmState,
        on: bool,
    ) -> Result<(), BackendError> {
        if self.withdrawn_native_windows.contains_key(&win) {
            return Ok(());
        }
        if flag == NetWmState::Fullscreen {
            self.set_window_fullscreen(win, on);
            return Ok(());
        }
        if MaximizeAxes::from_net_wm_state(flag).is_some() {
            let current = self.published_maximize_axes(win);
            return self.set_window_maximized(win, current.with_net_wm_state(flag, on));
        }
        self.set_x11_net_state(win, flag, on)?;
        if flag == NetWmState::Hidden
            && let Some(toplevel) = self.toplevels.get(&win)
        {
            // ICCCM and EWMH both publish iconification. Only the first
            // change should cause an xdg configure.
            let changed = if on {
                self.xdg_minimized.insert(win)
            } else {
                self.xdg_minimized.remove(&win)
            };
            if changed && toplevel.xdg_toplevel().version() >= 6 {
                let coalesce =
                    toplevel.has_pending_changes() || self.xdg_state_reply_owed.contains(&win);
                toplevel.with_pending_state(|pending| {
                    if on {
                        pending.states.set(xdg_toplevel::State::Suspended);
                    } else {
                        pending.states.unset(xdg_toplevel::State::Suspended);
                    }
                });
                if !coalesce {
                    toplevel.send_pending_configure();
                }
            }
        }
        self.update_foreign_toplevel_net_state(win, flag, on);
        Ok(())
    }

    /// Per-atom `_NET_WM_STATE` read shared by every Wayland backend's
    /// `PropertyOps::has_net_wm_state_flag`. Maximize axes come from the
    /// policy cache (xdg has no per-axis state to read back); without an
    /// entry, XWayland's own atoms answer, so adoption still sees a state the
    /// client set before it was managed.
    pub(crate) fn has_window_net_state(&self, win: WindowId, flag: NetWmState) -> bool {
        let cached = match flag {
            NetWmState::Fullscreen if self.toplevels.contains_key(&win) => {
                self.window_is_fullscreen.get(&win).copied()
            }
            NetWmState::Hidden if self.toplevels.contains_key(&win) => {
                Some(self.xdg_minimized.contains(&win))
            }
            NetWmState::MaximizedVert => self.window_maximized.get(&win).map(|axes| axes.vert),
            NetWmState::MaximizedHorz => self.window_maximized.get(&win).map(|axes| axes.horz),
            NetWmState::Below if self.layer_surfaces.contains_key(&win) => {
                Some(self.is_lower_layer(win))
            }
            _ => None,
        };
        cached.unwrap_or_else(|| self.has_x11_net_state(win, flag))
    }

    /// Axes currently published for `win`: the policy cache, or XWayland's
    /// own pair for a window policy has not maximized yet.
    fn published_maximize_axes(&self, win: WindowId) -> MaximizeAxes {
        MaximizeAxes::new(
            self.has_window_net_state(win, NetWmState::MaximizedVert),
            self.has_window_net_state(win, NetWmState::MaximizedHorz),
        )
    }

    /// Send the configure for an xdg toplevel whose pending state policy just
    /// staged. This is the only send path of `WindowOps::configure`, so it is
    /// also where a maximize or fullscreen reply owed to the client is
    /// paid: an owed window always gets a full configure, even when the
    /// pending state equals what was last sent (a refusal or a no-op).
    /// Otherwise `always` (explicit nested configures) or a missing initial
    /// configure forces a send. Udev and nested animation frames only send
    /// real changes in the remaining cases. Returns whether a
    /// configure went out; `false` for windows that are not xdg toplevels.
    pub(crate) fn send_toplevel_configure(&mut self, win: WindowId, always: bool) -> bool {
        // Take the mark before borrowing the toplevel: the reply is paid by
        // this configure whatever it carries.
        let owed = self.xdg_state_reply_owed.remove(&win);
        let Some(toplevel) = self.try_lookup_toplevel(win) else {
            return false;
        };
        if always || owed || !toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
            true
        } else {
            toplevel.send_pending_configure().is_some()
        }
    }

    /// Answer the xdg state requests that shared policy dropped
    /// without configuring the window (unknown to policy, or a request that
    /// raced its destruction). Run loops call this right after draining the
    /// pending events, so policy has already had its chance to reply through
    /// `send_toplevel_configure`. Returns whether any configure was sent.
    pub(crate) fn flush_owed_xdg_state_replies(&mut self) -> bool {
        if self.xdg_state_reply_owed.is_empty() {
            return false;
        }
        let mut sent = false;
        for win in std::mem::take(&mut self.xdg_state_reply_owed) {
            if let Some(toplevel) = self.toplevels.get(&win) {
                toplevel.send_configure();
                sent = true;
            }
        }
        sent
    }

    #[cfg(feature = "backend-wayland-nested")]
    pub(crate) fn set_nested_terminal_exit(
        &mut self,
        visual: Option<(WindowId, Geometry)>,
    ) -> bool {
        if visual.is_none() && self.terminal_exit_visual.is_none() {
            return false;
        }
        let newly_hidden = visual
            .map(|(win, _)| win)
            .filter(|win| self.terminal_exit_visual.is_none_or(|(old, _)| old != *win));
        self.terminal_exit_visual = visual;
        self.needs_redraw = true;
        if let Some(win) = newly_hidden {
            self.dismiss_popups_for_toplevel(win);
        }
        if let Some(win) = newly_hidden
            && let Some(pointer) = self.seat.get_pointer()
            && pointer.current_focus().is_some_and(|surface| {
                self.committed_surface_window(&surface) == Some(win)
                    || self.popups.values().any(|popup| {
                        popup.wl_surface() == &surface
                            && self.popup_root_toplevel(popup, 0) == Some(win)
                    })
            })
        {
            let serial = SCOUNTER.next_serial();
            let time = smithay::backend::input::InputTime::from_millis(0);
            if let Some(surface) = pointer.current_focus() {
                with_pointer_constraint(&surface, &pointer, |constraint| {
                    if let Some(constraint) = constraint {
                        constraint.deactivate();
                    }
                });
            }
            pointer.unset_grab(self, serial, time);
            let location = self.pointer_location;
            let focus = self
                .surface_under(location)
                .map(|(_, surface, origin)| (surface, origin));
            crate::backend::wayland_scroll::motion(
                &pointer,
                self,
                focus,
                &smithay::input::pointer::MotionEvent {
                    location,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
        }
        true
    }

    #[cfg(feature = "backend-wayland-nested")]
    pub(crate) fn nested_drawing_order(&self) -> Vec<WindowId> {
        let terminal = self
            .terminal_exit_visual
            .filter(|(win, _)| self.mapped_windows.contains(win))
            .filter(|_| !self.session_locked && self.monitor_shades.is_empty())
            .map(|(win, _)| win);
        crate::backend::wayland::terminal_visual::drawing_order(
            &self.window_stack,
            terminal,
            |win| {
                self.layer_surfaces.contains_key(&win)
                    || self
                        .x11_surfaces
                        .get(&win)
                        .is_some_and(|surface| surface.is_override_redirect())
                    || self
                        .window_type_overrides
                        .get(&win)
                        .is_some_and(|types| types.contains(&WindowType::Dock))
            },
        )
    }

    #[cfg(feature = "backend-wayland-nested")]
    pub(crate) fn nested_drawing_geometry(&self, win: WindowId) -> Option<Geometry> {
        if !self.session_locked
            && self.monitor_shades.is_empty()
            && let Some((id, geometry)) = self.terminal_exit_visual
            && id == win
        {
            return Some(geometry);
        }
        self.window_geometry.get(&win).copied()
    }

    pub(crate) fn raise_window(&mut self, win: WindowId) -> Result<(), BackendError> {
        if self.window_stack.last() == Some(&win) {
            return Ok(());
        }
        if let Some(surface) = self.x11_surfaces.get(&win).cloned() {
            let xwm = self.x11_wm.as_mut().ok_or_else(|| {
                BackendError::Message("XWayland surface has no active X11 window manager".into())
            })?;
            xwm.raise_window(&surface)
                .map_err(|error| BackendError::Other(Box::new(error)))?;
        }
        if let Some(pos) = self.window_stack.iter().position(|window| *window == win) {
            self.window_stack.remove(pos);
            self.window_stack.push(win);
            self.invalidate_presentation_generation();
            self.needs_redraw = true;
        }
        Ok(())
    }

    /// Return the latest commit generation observed for a window's surface
    /// tree. `None` is possible for legacy XWayland association paths whose
    /// first commit predated the WindowId mapping; callers must retain a
    /// bounded fallback retry for that case.
    // The compatibility path `backend::wayland_udev::state` re-exports this
    // module, so both public paths name the same state type.
    #[allow(dead_code)]
    pub(crate) fn surface_commit_epoch(&self, win: WindowId) -> Option<u64> {
        self.surface_commit_epochs.get(&win).copied()
    }

    fn committed_surface_window(&self, surface: &WlSurface) -> Option<WindowId> {
        let mut candidate = Some(surface.clone());
        // Wayland surface trees cannot contain cycles. Keep a defensive bound
        // so malformed internal state can never turn a client commit into an
        // unbounded walk.
        for _ in 0..64 {
            let current = candidate?;
            if let Some(win) = self.surface_to_window.get(&current.id()).copied() {
                return Some(win);
            }
            candidate = get_parent(&current);
        }
        None
    }

    fn note_surface_tree_commit(&mut self, surface: &WlSurface) {
        let Some(win) = self.committed_surface_window(surface) else {
            return;
        };
        let epoch = self.surface_commit_epochs.entry(win).or_default();
        *epoch = epoch.saturating_add(1);
    }

    fn forget_surface_commit_epoch(&mut self, win: WindowId) {
        self.surface_commit_epochs.remove(&win);
    }

    /// WM positions describe the outer frame. XWayland and subsurfaces see
    /// the client area in compositor coordinates, including the border offset.
    pub(crate) fn position_window(&mut self, win: WindowId, x: i32, y: i32) {
        if let Some(geo) = self.window_geometry.get_mut(&win) {
            geo.x = x.saturating_add(geo.border as i32);
            geo.y = y.saturating_add(geo.border as i32);
            let geometry = *geo;
            self.configure_x11_geometry(win, geometry);
            if self.outputs.len() > 1 {
                self.refresh_window_scale(win);
            }
            self.reconstrain_popups_for_toplevel(win);
            self.needs_redraw = true;
            self.request_client_flush();
        }
    }

    fn configure_x11_geometry(&self, win: WindowId, geometry: Geometry) {
        if let Some(x11) = self.x11_surfaces.get(&win) {
            let Geometry { x, y, w, h, .. } = geometry;
            let _ = x11.configure(Some(smithay::utils::Rectangle::new(
                (x, y).into(),
                (w as i32, h as i32).into(),
            )));
        }
    }

    pub(crate) fn configure_policy_window(
        &mut self,
        win: WindowId,
        mut geometry: Geometry,
        force: bool,
    ) {
        // Cleanup of the old policy client can race the new handshake.
        // Only the client's next empty commit may initiate its configure.
        if self.withdrawn_native_windows.contains_key(&win) && self.toplevels.contains_key(&win) {
            return;
        }
        let Geometry { w, h, border, .. } = geometry;
        crate::backend::wayland_udev::image_copy_capture::toplevel_capture_geometry_changing(
            self, win, w, h,
        );
        geometry.x = geometry.x.saturating_add(border as i32);
        geometry.y = geometry.y.saturating_add(border as i32);
        self.window_geometry.insert(win, geometry);
        self.pending_initial_configure.remove(&win);

        // The placeholder is only a request for the dialog's first natural
        // size. A later explicit resize to 800×600 must still reach it.
        let choose_natural_size = !self.initial_dialog_buffer_reported.contains(&win)
            && w == 800
            && h == 600
            && self.is_dialog_like_toplevel(win);
        let tiled = self.should_advertise_tiled(win);
        if let Some(toplevel) = self.try_lookup_toplevel(win) {
            toplevel.with_pending_state(|s| {
                s.size = (!choose_natural_size).then_some((w as i32, h as i32).into());
                Self::set_toplevel_tiled_state(s, tiled);
            });
        }
        // Even a translation must pay a pending maximize reply. Otherwise
        // avoid asking native clients to repaint on each animation frame.
        self.send_toplevel_configure(win, force);
        self.configure_x11_geometry(win, geometry);
        if self.outputs.len() > 1 {
            self.refresh_window_scale(win);
        }
        self.reconstrain_popups_for_toplevel(win);
        self.needs_redraw = true;
        self.request_client_flush();
    }

    pub(crate) fn set_toplevel_tiled_state(state: &mut ToplevelState, tiled: bool) {
        let edges = [
            xdg_toplevel::State::TiledLeft,
            xdg_toplevel::State::TiledRight,
            xdg_toplevel::State::TiledTop,
            xdg_toplevel::State::TiledBottom,
        ];
        for edge in edges {
            if tiled {
                state.states.set(edge);
            } else {
                state.states.unset(edge);
            }
        }
    }

    /// Whether configure / focus / size-enforce paths should advertise the
    /// four `Tiled*` edge states. Dialogs, dual-axis maximized windows, and
    /// fullscreen surfaces own their chrome differently; re-asserting
    /// `Tiled*` under those modes confuses GTK/Qt CSD heuristics.
    pub(crate) fn should_advertise_tiled(&self, win: WindowId) -> bool {
        if self.is_dialog_like_toplevel(win) {
            return false;
        }
        if self
            .window_maximized
            .get(&win)
            .is_some_and(|axes| axes.both())
        {
            return false;
        }
        if self
            .window_is_fullscreen
            .get(&win)
            .copied()
            .unwrap_or(false)
        {
            return false;
        }
        true
    }

    pub(crate) fn surface_window_geometry_loc(&self, surface: &WlSurface) -> Point<i32, Logical> {
        // xdg_surface.set_window_geometry sets this. When non-zero, the compositor must shift the
        // wl_surface buffer origin by -loc so the window-geometry aligns with the WM's x/y.
        self.surface_window_geometry_rect(surface)
            .map_or_else(Point::default, |r| r.loc)
    }

    pub(crate) fn surface_window_geometry_rect(
        &self,
        surface: &WlSurface,
    ) -> Option<Rectangle<i32, Logical>> {
        with_states(surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            cached.current().geometry
        })
    }

    pub(crate) fn is_explicit_native_modeless_dialog(&self, win: WindowId) -> bool {
        let Some(toplevel) = self.toplevels.get(&win) else {
            return false;
        };
        with_states(toplevel.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .is_some_and(|data| {
                    let role = data.lock().unwrap();
                    role.parent.is_some() && matches!(role.dialog_hint, ToplevelDialogHint::Dialog)
                })
        })
    }

    pub(crate) fn is_dialog_like_toplevel(&self, win: WindowId) -> bool {
        let has_parent = self
            .toplevels
            .get(&win)
            .and_then(|toplevel| toplevel.parent())
            .is_some();
        if has_parent {
            return true;
        }

        let has_dialog_hint = self
            .window_type_overrides
            .get(&win)
            .is_some_and(|types| types.contains(&WindowType::Dialog));

        let Some(app_id) = self.window_app_id.get(&win) else {
            return false;
        };
        if app_id.is_empty() {
            return false;
        }

        let has_same_app_peer = self.mapped_windows.iter().any(|peer| {
            *peer != win
                && self
                    .window_app_id
                    .get(peer)
                    .is_some_and(|peer_app_id| peer_app_id.eq_ignore_ascii_case(app_id))
        });
        if has_dialog_hint && Self::should_honor_dialog_hint(has_parent) {
            return true;
        }

        let Some(activation_app_id) = self.window_activation_app_id.get(&win) else {
            return false;
        };
        if !activation_app_id.eq_ignore_ascii_case(app_id) {
            return false;
        }

        has_same_app_peer
    }

    fn should_honor_dialog_hint(has_parent: bool) -> bool {
        // Some toolkits mark independent first windows as xdg-dialog-v1 dialogs.
        // Without an explicit parent, the hint is too weak: forge/frost expose
        // it on normal independent terminals, so repeated launches must tile.
        has_parent
    }

    fn toplevel_buffer_origin(&self, win: WindowId) -> Option<Point<i32, Logical>> {
        let geo = self.window_geometry.get(&win).copied()?;
        let surface = self.surface_for_window(win)?;
        let offset = self.surface_window_geometry_loc(&surface);
        Some((geo.x - offset.x, geo.y - offset.y).into())
    }

    /// A popup's global rectangle starts at its window geometry. The buffer
    /// can extend beyond that geometry to include client-side shadows.
    pub(crate) fn popup_buffer_origin(
        &self,
        surface: &WlSurface,
        rect: Rectangle<i32, Logical>,
    ) -> Point<i32, Logical> {
        rect.loc - self.surface_window_geometry_loc(surface)
    }

    pub fn ensure_dmabuf_global(
        &mut self,
        display_handle: &DisplayHandle,
        formats: impl IntoIterator<Item = DmabufFormat>,
    ) {
        if self.dmabuf_global.is_some() {
            return;
        }

        let global = self
            .dmabuf_state
            .create_global::<JwmWaylandState>(display_handle, formats);
        self.dmabuf_global = Some(global);
        info!("[udev/wayland] linux-dmabuf global created");
    }

    pub fn ensure_dmabuf_global_with_feedback(
        &mut self,
        display_handle: &DisplayHandle,
        render_formats: impl IntoIterator<Item = DmabufFormat>,
        scanout_formats: impl IntoIterator<Item = DmabufFormat>,
        main_device: libc::dev_t,
    ) {
        use smithay::wayland::dmabuf::DmabufFeedbackBuilder;
        use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;

        let render_fmts: Vec<DmabufFormat> = render_formats.into_iter().collect();
        let scanout_fmts: Vec<DmabufFormat> = scanout_formats.into_iter().collect();

        // Stash for ext-image-copy-capture dmabuf advertising. Keep this fresh
        // across KMS rebuilds even when the Wayland global already exists.
        self.dmabuf_main_device = Some(main_device);
        self.dmabuf_render_formats = render_fmts.clone();

        if self.dmabuf_global.is_some() {
            return;
        }

        match DmabufFeedbackBuilder::new(main_device, render_fmts.iter().copied())
            .add_preference_tranche(
                main_device,
                TrancheFlags::Scanout,
                scanout_fmts.iter().copied(),
                4u32..=6,
            )
            .build()
        {
            Ok(default_feedback) => {
                let global = self
                    .dmabuf_state
                    .create_global_with_default_feedback::<JwmWaylandState>(
                        display_handle,
                        &default_feedback,
                    );
                self.dmabuf_global = Some(global);
                info!(
                    "[udev/wayland] linux-dmabuf global created with feedback (render={}, scanout={})",
                    render_fmts.len(),
                    scanout_fmts.len()
                );
            }
            Err(e) => {
                warn!(
                    "[udev/wayland] dmabuf feedback build failed: {e:?}, falling back to basic global"
                );
                let global = self
                    .dmabuf_state
                    .create_global::<JwmWaylandState>(display_handle, render_fmts);
                self.dmabuf_global = Some(global);
            }
        }
    }
}

delegate_dispatch2!(JwmWaylandState);

// ---------------------------------------------------------------------------
// Pointer Constraints Handler – pointer lock/confine for games
// ---------------------------------------------------------------------------
impl PointerConstraintsHandler for JwmWaylandState {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        if crate::backend::wayland_udev::remote_control::defer_drag_confinement(
            self, surface, pointer,
        ) {
            return;
        }
        crate::backend::wayland_udev::remote_popup::revoke(
            self,
            crate::backend::wayland_udev::remote_popup::SEAT,
        );
        crate::backend::wayland_udev::remote_pointer::revoke(
            self,
            crate::backend::wayland_udev::remote_pointer::SEAT,
        );
        if pointer.current_focus().as_ref() == Some(surface) {
            self.sync_stationary_constraint(surface, pointer);
        }
    }

    fn remove_constraint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        _constraint_remove: smithay::wayland::pointer_constraints::ConstraintRemove,
    ) {
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        crate::backend::wayland_udev::remote_popup::revoke(
            self,
            crate::backend::wayland_udev::remote_popup::SEAT,
        );
        crate::backend::wayland_udev::remote_pointer::revoke(
            self,
            crate::backend::wayland_udev::remote_pointer::SEAT,
        );
        if self.session_locked
            || pointer.current_focus().as_ref() != Some(surface)
            || !with_pointer_constraint(surface, pointer, |c| c.is_some_and(|c| c.is_active()))
        {
            return;
        }
        if let Some(win) = self.surface_to_window.get(&surface.id()).copied() {
            if let Some(geo) = self.window_geometry.get(&win) {
                self.pointer_location =
                    (geo.x as f64 + location.x, geo.y as f64 + location.y).into();
                self.pending_pointer_warp = Some(self.pointer_location);
                self.needs_redraw = true;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Session Lock Handler – screen locker support
// ---------------------------------------------------------------------------
impl SessionLockHandler for JwmWaylandState {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        // Dropping an unconfirmed SessionLocker sends `finished` and marks its
        // surfaces done. Refuse before touching an existing owner's state.
        if !self.session_lock_supported {
            warn!("[wayland] refused session lock: backend cannot verify locked presentation");
            return;
        }
        info!("[udev/wayland] session lock requested");
        // Smithay hands over every request, even while another client holds
        // the lock. Confirming it would make this client the owner, whose
        // `unlock_and_destroy` Smithay then accepts: any client could unlock
        // a live swaylock without its password. Only one live locker exists;
        // dropping `confirmation` refuses the newcomer with `finished` and
        // stops Smithay from routing its lock surfaces to `new_surface`.
        if self.session_lock_owner_alive() {
            warn!("[udev/wayland] refused a session lock: another locker is alive");
            return;
        }
        // The previous locker died without unlocking (`LockStatus::Defunct`)
        // or gave its request up: the spec lets a new client take over
        // without an `unlock`. Drop stale surfaces so the new locker owns
        // every output cleanly.
        self.invalidate_presentation_generation();
        self.active_session_lock = None;
        self.lock_surfaces.clear();
        #[cfg(feature = "backend-wayland-udev")]
        crate::backend::wayland_udev::remote_desktop::revoke(self);
        self.session_locked = true;
        #[cfg(feature = "backend-wayland-udev")]
        {
            self.pending_pointer_dispatch = None;
        }
        crate::backend::wayland_udev::image_copy_capture::stop_all_toplevel_capture_sessions(self);
        self.ime_keys.clear();
        self.session_lock_epoch = self.session_lock_epoch.wrapping_add(1);
        self.revoke_unlocked_input();
        self.discard_locked_wm_input();
        self.needs_redraw = true;

        // `locked` is owed only once no unlocked content is visible: the
        // render loops report each output's first presented locked frame.
        // A pending request replaced here was abandoned, so its `finished`
        // reaches no one.
        let epoch = self.session_lock_epoch;
        let owed_outputs = self
            .outputs
            .iter()
            .map(Output::name)
            .filter(|name| !self.soft_disabled_outputs.contains(name))
            .collect();
        self.pending_session_lock = Some(PendingSessionLock {
            locker: confirmation,
            epoch,
            owed_outputs,
        });
        // Diagnose a slow output, but never confirm without evidence that
        // every live output has actually stopped showing unlocked content.
        let deadline = Timer::from_duration(SESSION_LOCK_CONFIRM_DEADLINE);
        if let Err(error) = self
            .loop_handle
            .insert_source(deadline, move |_, _, state| {
                state.confirm_session_lock_after_deadline(epoch);
                TimeoutAction::Drop
            })
        {
            warn!("[udev/wayland] could not arm the session lock deadline: {error}");
            self.confirm_session_lock_after_deadline(epoch);
            return;
        }
        // No output to wait for: nothing unlocked can be on screen.
        self.settle_pending_session_lock();
    }

    fn unlock(&mut self) {
        info!("[udev/wayland] session unlocked");
        self.invalidate_presentation_generation();
        self.session_locked = false;
        self.lock_surfaces.clear();
        self.active_session_lock = None;
        // A request still waiting for its first locked frame is refused with
        // `finished`: the session it wanted to lock is gone.
        self.pending_session_lock = None;
        self.needs_redraw = true;
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        // Find the matching Output to learn its size; default to (0,0) which
        // tells the client to pick its own size. ext-session-lock configures
        // in surface-local (logical) units, the same rectangle `surface_under`
        // hit-tests and the renderer scales, not the physical mode size.
        let output = Output::from_resource(&output);
        let output_name = output
            .as_ref()
            .map(|o| o.name())
            .unwrap_or_else(|| "unknown".to_string());
        let (w, h) = output
            .and_then(|o| {
                let mode = o.current_mode()?;
                Some(output_logical_size(
                    mode.size,
                    o.current_scale().fractional_scale(),
                    o.current_transform(),
                ))
            })
            .map(|size| (size.w.max(0) as u32, size.h.max(0) as u32))
            .unwrap_or((0, 0));

        // Configure the surface to the output size.
        surface.with_pending_state(|state| {
            state.size = Some((w, h).into());
        });
        surface.send_configure();

        info!(
            "[udev/wayland] session lock surface registered ({}x{})",
            w, h
        );
        self.lock_surfaces.insert(output_name, surface);
        self.needs_redraw = true;
    }
}

impl JwmWaylandState {
    /// Drop pre-lock input ownership before accepting any more input. A
    /// missing or crashed locker surface must leave the seat unfocused.
    fn revoke_unlocked_input(&mut self) {
        self.pending_x11_keyboard_focus = None;
        let mode = crate::backend::scroll::ScrollMode::Locked(self.session_lock_epoch);
        crate::backend::wayland_scroll::set_mode(self, mode);
        self.recent_popup_keys.entries.clear();
        self.cancel_popup_click();
        if let Some(mut grab) = self.active_popup_grab.take() {
            grab.ungrab(PopupUngrabStrategy::All);
        }
        let serial = SCOUNTER.next_serial();
        let time = smithay::backend::input::InputTime::from_millis(0);
        self.popup_grab_toplevel = None;
        self.popup_grab_prev_kbd_focus = None;
        self.pending_pointer_warp = None;
        self.gesture_swipe = Default::default();
        self.gesture_swipe_device = None;
        self.gesture_swipe_id = 0;
        self.gesture_pinch_device = None;
        self.gesture_hold_device = None;
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.unset_grab(self);
            keyboard.set_focus(self, None, serial);
        }
        if let Some(pointer) = self.seat.get_pointer() {
            if let Some(surface) = pointer.current_focus() {
                with_pointer_constraint(&surface, &pointer, |constraint| {
                    if let Some(constraint) = constraint {
                        constraint.deactivate();
                    }
                });
            }
            pointer.unset_grab(self, serial, time);
            let location = self.pointer_location;
            crate::backend::wayland_scroll::motion(
                &pointer,
                self,
                None,
                &smithay::input::pointer::MotionEvent {
                    location,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
        }
        if let Some(touch) = self.seat.get_touch() {
            touch.unset_grab(self);
            touch.cancel(self);
        }
        self.dnd_icon = None;
    }

    fn is_lock_surface(&self, surface: &WlSurface) -> bool {
        if !surface.is_alive() {
            return false;
        }
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        self.lock_surfaces
            .values()
            .any(|lock| lock.alive() && lock.wl_surface() == &root)
    }

    /// Centralize compositor focus changes so late window/popup callbacks
    /// cannot replace the locker's focus with an ordinary client.
    pub(crate) fn remote_keyboard_target_eligible(
        &self,
        authority: &crate::backend::wayland_udev::image_copy_capture::CaptureAuthority,
    ) -> bool {
        // XWayland is one Wayland keyboard client for many X windows. Native
        // surface focus cannot constrain its separate internal X focus.
        !crate::backend::wayland_udev::remote_popup::active(self)
            && self
                .toplevels
                .get(&authority.window)
                .is_some_and(|toplevel| toplevel.wl_surface() == &authority.surface)
            && PopupManager::popups_for_surface(&authority.surface)
                .next()
                .is_none()
    }
    pub(crate) fn remote_keyboard_seat_eligible(&self) -> bool {
        #[cfg(feature = "backend-wayland-udev")]
        if self.remote_desktop.controls_seat() {
            return false;
        }
        !self.session_locked
            && !self.virtual_input_blocked
            && self
                .virtual_keyboards
                .values()
                .all(|delivery| !delivery.has_held())
            && self.im_popups.iter().all(|popup| !popup.alive())
    }
    pub(crate) fn x11_supports_take_focus(&self, win: WindowId) -> bool {
        use smithay::xwayland::xwm::WmInputModel;
        self.x11_surfaces.get(&win).is_some_and(|x11| {
            matches!(
                x11.input_model(),
                WmInputModel::GloballyActive | WmInputModel::LocallyActive
            )
        })
    }

    fn x11_can_receive_focus(&self, win: WindowId) -> bool {
        self.x11_surfaces.get(&win).is_some_and(|x11| {
            !x11.is_override_redirect()
                && !x11.is_frame_iconified()
                && self.mapped_windows.contains(&win)
                && !matches!(
                    x11.input_model(),
                    smithay::xwayland::xwm::WmInputModel::None
                )
        })
    }

    /// A MapRequest can win the race against xwayland_shell association.
    /// Clear the previous seat owner and retain only the latest policy target.
    pub(crate) fn focus_policy_window(&mut self, win: Option<WindowId>) {
        if win.is_some_and(|win| self.withdrawn_native_windows.contains_key(&win)) {
            return;
        }
        self.pending_x11_keyboard_focus = None;
        if self.session_locked {
            return;
        }
        let serial = SCOUNTER.next_serial();
        let Some(win) = win else {
            self.set_keyboard_focus(None, serial);
            return;
        };
        if self.x11_surfaces.contains_key(&win) && !self.x11_can_receive_focus(win) {
            return;
        }
        if let Some(surface) = self.surface_for_window(win) {
            if self
                .im_client_id
                .as_ref()
                .is_some_and(|id| surface.id().same_client_as(id))
                || self.surface_is_behind_monitor_shade(&surface)
            {
                return;
            }
            self.set_keyboard_focus(Some(surface), serial);
        } else if self.x11_surfaces.contains_key(&win) {
            self.set_keyboard_focus(None, serial);
            self.pending_x11_keyboard_focus = Some(win);
        }
    }

    fn finish_x11_keyboard_association(&mut self, win: WindowId, surface: &WlSurface) {
        if self.pending_x11_keyboard_focus != Some(win) {
            return;
        }
        self.pending_x11_keyboard_focus = None;
        if self.active_toplevel == Some(win)
            && self.x11_can_receive_focus(win)
            && !self.session_locked
            && !self.surface_is_behind_monitor_shade(surface)
            && surface.is_alive()
            && self
                .seat
                .get_keyboard()
                .is_some_and(|kbd| kbd.current_focus().is_none())
        {
            self.set_keyboard_focus(Some(surface.clone()), SCOUNTER.next_serial());
            self.request_client_flush();
        }
    }

    fn forget_x11_focus(&mut self, win: WindowId) {
        if self.pending_x11_keyboard_focus == Some(win) {
            self.pending_x11_keyboard_focus = None;
        }
        if self.x11_keyboard_focus == Some(win) {
            self.set_keyboard_focus(None, SCOUNTER.next_serial());
            self.sync_x11_keyboard_focus(None);
        }
    }

    fn sync_x11_keyboard_focus(&mut self, next: Option<WindowId>) {
        let next = next.filter(|win| {
            self.x11_surfaces
                .get(win)
                .is_some_and(|x| !x.is_override_redirect())
        });
        if self.x11_keyboard_focus == next {
            return;
        }
        if let Some(previous) = self.x11_keyboard_focus.take()
            && let Some(surface) = self.x11_surfaces.get(&previous)
        {
            surface.leave_x11_keyboard();
            let _ = surface.set_activated(false);
        }
        if let Some(win) = next
            && let Some(surface) = self.x11_surfaces.get(&win)
            && surface.enter_x11_keyboard()
        {
            self.x11_keyboard_focus = Some(win);
            let _ = surface.set_activated(true);
        }
    }

    pub(crate) fn set_keyboard_focus(&mut self, focus: Option<WlSurface>, serial: Serial) {
        if self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            != focus
        {
            crate::backend::wayland_udev::remote_keyboard::revoke(
                self,
                crate::backend::wayland_udev::remote_keyboard::SEAT,
            );
        }
        if self.session_locked
            && focus
                .as_ref()
                .is_some_and(|surface| !self.is_lock_surface(surface))
        {
            return;
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, focus, serial);
        }
    }

    /// Leave ends client-side repeats without sending synthetic releases to
    /// a different owner. Enter includes only keys still held by other sources.
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) fn reset_vt_keyboard_delivery(&mut self, physical_released: bool) {
        self.recent_popup_keys.entries.clear();
        self.cancel_popup_click();
        self.ime_keys.clear();
        let mut virtual_held = false;
        for delivery in self.virtual_keyboards.values_mut() {
            virtual_held |= delivery.has_held();
            delivery.reset_for_epoch(self.session_lock_epoch);
        }
        if !physical_released && !virtual_held {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let original = keyboard.current_focus();
        let mut restore = original.clone();
        if let Some(mut grab) = self.active_popup_grab.take() {
            let owned_focus = keyboard.has_grab(grab.serial()) && grab.current_grab() == original;
            let root = grab.ungrab(PopupUngrabStrategy::All);
            if owned_focus {
                restore = self.popup_grab_prev_kbd_focus.take().or(root);
            }
        }
        // A late popup_destroyed must not restore a previous owner.
        self.popup_grab_toplevel = None;
        self.popup_grab_prev_kbd_focus = None;
        self.set_keyboard_focus(None, SCOUNTER.next_serial());
        // XWayland grabs can ignore an unfocus request. Only revoke a grab
        // that kept its old recipient, never one that handed off to a new one.
        if original.is_some() && keyboard.current_focus() == original && keyboard.is_grabbed() {
            keyboard.unset_grab(self);
            if keyboard.current_focus() == original {
                self.set_keyboard_focus(None, SCOUNTER.next_serial());
            }
        }
        if keyboard.current_focus().is_none()
            && !crate::backend::wayland_udev::viewer_handoff::quarantined(self)
            && let Some(surface) = restore.filter(|surface| surface.is_alive())
        {
            // set_keyboard_focus also revalidates the lock owner.
            self.set_keyboard_focus(Some(surface), SCOUNTER.next_serial());
        }
    }

    /// A pointer hit may be a subsurface. Keyboard interactivity belongs
    /// to the layer root, and a layer never replaces the active toplevel.
    /// Only a click can grant on-demand keyboard focus.
    pub(crate) fn focus_pointer_target(
        &mut self,
        location: Point<f64, Logical>,
        serial: Serial,
        clicked: bool,
    ) {
        use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;
        let Some((win, surface, _)) = self.surface_under(location) else {
            return;
        };
        if self.session_locked {
            self.set_keyboard_focus(Some(surface), serial);
            return;
        }
        if self
            .im_client_id
            .as_ref()
            .is_some_and(|id| surface.id().same_client_as(id))
        {
            return;
        }
        if let Some(window) = win {
            if self.x11_surfaces.contains_key(&window) && !self.x11_can_receive_focus(window) {
                return;
            }
            // wl_pointer targets the child, but text-input and keyboard
            // focus stay on the role surface that owns its subsurface tree.
            let mut root = surface;
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            self.set_keyboard_focus(Some(root), serial);
            if clicked {
                self.set_active_toplevel(Some(window));
            }
        } else if clicked {
            let layer = self.outputs.iter().find_map(|output| {
                let map = layer_map_for_output(output);
                let layer = map.layer_for_surface(&surface, WindowSurfaceType::ALL)?;
                layer.layer_surface().with_cached_state(|state| {
                    (state.keyboard_interactivity != KeyboardInteractivity::None)
                        .then(|| layer.wl_surface().clone())
                })
            });
            if let Some(root) = layer {
                self.focus_keyboard_layer(root, serial);
            }
        }
    }

    /// The topmost eligible mapped layer owns keyboard input on both hosts.
    /// Keep status bars and edge sensors from swallowing desktop bindings.
    pub(crate) fn exclusive_keyboard_layer(&self) -> Option<WlSurface> {
        use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;
        if self.session_locked || self.layer_surfaces.is_empty() {
            return None;
        }
        let cfg = crate::config::CONFIG.load();
        let bar_name = cfg.status_bar_name();
        for level in [Layer::Overlay, Layer::Top] {
            for output in &self.outputs {
                if !self.soft_disabled_outputs.is_empty()
                    && self.soft_disabled_outputs.contains(&output.name())
                {
                    continue;
                }
                let map = layer_map_for_output(output);
                for layer in map.layers_on(level).rev() {
                    let surface = layer.wl_surface();
                    let Some(win) = self.surface_to_window.get(&surface.id()) else {
                        continue;
                    };
                    if !self.mapped_windows.contains(win)
                        || !surface.is_alive()
                        || self
                            .im_client_id
                            .as_ref()
                            .is_some_and(|id| surface.id().same_client_as(id))
                        || self.surface_is_behind_monitor_shade(surface)
                    {
                        continue;
                    }
                    let name = self.window_title.get(win).map_or("", String::as_str);
                    let app_id = self.window_app_id.get(win).map_or("", String::as_str);
                    let shell = name.starts_with("jwm-shell-");
                    if (!bar_name.is_empty() && (name == bar_name || app_id == bar_name))
                        || (shell && name.ends_with("-sensor"))
                    {
                        continue;
                    }
                    let exclusive = layer.layer_surface().with_cached_state(|state| {
                        let zone: i32 = state.exclusive_zone.into();
                        state.keyboard_interactivity == KeyboardInteractivity::Exclusive
                            && (zone <= 0 || shell)
                    });
                    if exclusive && !layer.geometry().size.is_empty() {
                        return Some(surface.clone());
                    }
                }
            }
        }
        None
    }

    /// Preserve the actual application owner before an explicit layer takes
    /// keyboard focus. The WM's active-toplevel projection may lag this seat.
    pub(crate) fn focus_keyboard_layer(&mut self, surface: WlSurface, serial: Serial) {
        if self.session_locked {
            return;
        }
        let current = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus());
        if current.as_ref() != Some(&surface) {
            let restore = current
                .map(|current| {
                    self.layer_keyboard_restore
                        .get(&current.id())
                        .cloned()
                        .unwrap_or(current)
                })
                .or_else(|| {
                    self.active_toplevel
                        .and_then(|window| self.surface_for_window(window))
                })
                .filter(|previous| previous != &surface && previous.is_alive());
            if let Some(restore) = restore {
                self.layer_keyboard_restore.insert(surface.id(), restore);
            }
        }
        self.set_keyboard_focus(Some(surface), serial);
    }

    /// Returning an explicitly focused layer to hover mode restores its live
    /// previous owner. A different current owner or locker is never stolen.
    fn release_layer_keyboard_focus(&mut self, surface: &WlSurface) {
        let previous = self.layer_keyboard_restore.remove(&surface.id());
        if self.session_locked {
            return;
        }
        let owns_focus = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .as_ref()
            == Some(surface);
        if !owns_focus {
            return;
        }
        let restore = previous
            .filter(|previous| previous != surface && previous.is_alive())
            .or_else(|| {
                self.active_toplevel
                    .and_then(|window| self.surface_for_window(window))
                    .filter(|candidate| candidate != surface && candidate.is_alive())
            });
        self.set_keyboard_focus(restore, SCOUNTER.next_serial());
    }

    /// Wrap only real backend key deliveries, never focus/enter or synthetic
    /// releases. Smithay may absorb a duplicate without running the filter.
    pub(crate) fn keyboard_input_for_popup<F>(
        &mut self,
        keycode: smithay::input::keyboard::Keycode,
        key_state: smithay::backend::input::KeyState,
        serial: Serial,
        time: smithay::backend::input::InputTime,
        filter: F,
    ) where
        F: FnOnce(
            &mut Self,
            &smithay::input::keyboard::ModifiersState,
            smithay::input::keyboard::KeysymHandle<'_>,
        ) -> smithay::input::keyboard::FilterResult<()>,
    {
        use smithay::input::keyboard::FilterResult;
        self.cancel_popup_click();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        // The default handler and our popup grab deliver to current_focus.
        // Check both sides of the filter since it can change grabs.
        let known_grab = |state: &Self| {
            !keyboard.is_grabbed()
                || state
                    .active_popup_grab
                    .as_ref()
                    .is_some_and(|grab| keyboard.has_grab(grab.serial()))
        };
        let known_delivery = known_grab(self);
        let ime_modifiers =
            (!known_delivery || !self.ime_keys.is_empty()).then(|| keyboard.modifier_state());
        let mut duplicate_release = None;
        let mut forwarded = false;
        keyboard.input(
            self,
            keycode,
            key_state,
            serial,
            time,
            |state, mods, key| {
                let result = filter(state, mods, key);
                forwarded = matches!(result, FilterResult::Forward);
                if forwarded
                    && let Some(previous) = ime_modifiers
                    && state.track_ime_key(
                        &keyboard,
                        keycode.into(),
                        key_state,
                        time,
                        (previous.serialized.depressed, mods.serialized.depressed),
                    )
                {
                    duplicate_release = Some(previous != *mods);
                    forwarded = false;
                    FilterResult::Intercept(())
                } else {
                    result
                }
            },
        );
        if let Some(modifiers_changed) = duplicate_release {
            keyboard.retire_forwarded_keys(&[keycode]);
            if modifiers_changed {
                keyboard.advertise_modifier_state(self);
            }
        }
        let recipient = if popup_key_delivery_candidate(
            known_delivery && known_grab(self),
            forwarded,
            self.session_locked,
        ) {
            keyboard
                .current_focus()
                .and_then(|focus| focus.client())
                .filter(|client| keyboard.client_keyboards(client).next().is_some())
                .map(|client| client.id())
        } else {
            None
        };
        self.recent_popup_keys.observe(
            u32::from(keycode),
            key_state == smithay::backend::input::KeyState::Pressed,
            serial.into(),
            recipient,
            Instant::now(),
        );
    }

    /// Return true when the lock owns this key. All backends take this path
    /// before layers, modal UI or WM shortcuts. Recompute even a missing
    /// focus: keeping yesterday's focus when a lock surface is absent leaks
    /// input to an app while the screen is black or the locker is starting.
    pub(crate) fn route_locked_keyboard_input(
        &mut self,
        keycode: smithay::input::keyboard::Keycode,
        key_state: smithay::backend::input::KeyState,
        serial: Serial,
        time: smithay::backend::input::InputTime,
    ) -> bool {
        if !self.session_locked {
            return false;
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            let focus = self
                .surface_under(self.pointer_location)
                .map(|(_, surface, _)| surface);
            keyboard.unset_grab(self);
            self.set_keyboard_focus(focus, serial);
            keyboard.input::<(), _>(self, keycode, key_state, serial, time, |_, _, _| {
                smithay::input::keyboard::FilterResult::Forward
            });
        }
        self.discard_locked_wm_input();
        self.request_client_flush();
        true
    }

    /// Physical input while locked belongs only to the lock client. Keep
    /// structural window/output events, but never run desktop bindings or
    /// click/gesture actions behind its opaque shield.
    pub(crate) fn discard_locked_wm_input(&self) {
        if self.session_locked {
            self.pending_events.lock_safe().retain(|event| {
                !matches!(
                    event,
                    BackendEvent::KeyPress { .. }
                        | BackendEvent::WmKeyboardShortcut { .. }
                        | BackendEvent::KeyRelease { .. }
                        | BackendEvent::ButtonPress { .. }
                        | BackendEvent::ButtonRelease { .. }
                        | BackendEvent::PointerScroll { .. }
                        | BackendEvent::MotionNotify { .. }
                        | BackendEvent::GestureSwipeAction { .. }
                        | BackendEvent::GestureSwipe(_)
                        | BackendEvent::WorkspaceActivate { .. }
                        | BackendEvent::MoveResizeRequest { .. }
                )
            });
        }
    }

    /// Bring the protocol state that follows the output layout up to date.
    /// Backends call it after they republished `outputs`, `gamma_sizes` and
    /// `soft_disabled_outputs` or changed an output's mode, scale or
    /// transform: output-management heads are re-sent, stale gamma controls
    /// are failed, lock surfaces take the new output size, and a pending
    /// session lock stops waiting on outputs that are gone.
    pub(crate) fn refresh_output_dependent_state(&mut self) {
        self.ime_pointer_regions.lock_safe().clear();
        // kanshi and wlr-randr learn about hotplugged heads and about the
        // outcome of their own Apply (the handler refreshes before the ack).
        let heads_changed = self.output_management.as_ref().is_some_and(|management| {
            management.refresh(
                &self.display_handle,
                &self.outputs,
                &self.soft_disabled_outputs,
            )
        });
        if heads_changed {
            self.request_client_flush();
        }
        if crate::backend::wayland_udev::gamma_control::fail_stale_controls(self) > 0 {
            self.request_client_flush();
        }
        self.reconfigure_lock_surfaces();
        if !self.layer_surfaces.is_empty() {
            for output in self.outputs.clone() {
                let mut map = layer_map_for_output(&output);
                if map.arrange() {
                    self.needs_redraw = true;
                    self.request_client_flush();
                }
                // A change of origin alone moves every layer globally,
                // even when the local arrangement stayed the same.
                self.sync_arranged_layers(&output, &map, None);
            }
        }
        self.settle_pending_session_lock();
        for &win in &self.mapped_windows {
            self.refresh_window_scale(win);
        }
        // A rebuilt output (VT switch back, re-plugged monitor) is a new
        // `Output` of the same connector. Workspace groups must follow it, or
        // a taskbar's newly bound wl_output never gets `output_enter`.
        self.publish_workspace_monitors();
    }

    /// Soft-disabled heads keep a wl_output for management and later
    /// re-enabling. They do not own desktop content or workspaces.
    pub(crate) fn output_enabled(&self, output: &Output) -> bool {
        self.soft_disabled_outputs.is_empty()
            || !self.soft_disabled_outputs.contains(&output.name())
    }

    pub(crate) fn workspace_outputs(&self) -> std::borrow::Cow<'_, [Output]> {
        if self.soft_disabled_outputs.is_empty() {
            return std::borrow::Cow::Borrowed(&self.outputs);
        }
        self.outputs
            .iter()
            .filter(|out| self.output_enabled(out))
            .cloned()
            .collect()
    }

    /// Publish JWM's monitors and their active tags to ext-workspace
    /// managers (waybar and other taskbars). `monitors` is the list
    /// `CompositorWorkspaceEffects::compositor_set_monitors` receives after
    /// every monitor or tag change.
    ///
    /// The workspace count is re-read from the configuration each time: a
    /// config reload can change `tags_length`, and the groups taskbars hold
    /// must follow it (the protocol re-sends a group whose count differs)
    /// instead of keeping the count the global was created with.
    pub(crate) fn sync_workspace_monitors(&mut self, monitors: &[(u32, i32, i32, u32, u32, u32)]) {
        let tags_length = crate::config::CONFIG.load().tags_length();
        let sent = self.workspace_state.as_ref().is_some_and(|workspaces| {
            workspaces.set_tags_length(tags_length);
            workspaces.sync_monitors(&self.display_handle, &self.workspace_outputs(), monitors)
        });
        if sent {
            self.request_client_flush();
        }
    }

    /// Re-send the monitors policy last published against the current
    /// outputs, following each to the output of the same connector name.
    /// Unchanged groups send nothing, so repeating it is cheap.
    ///
    /// Not by origin: the backend moves an output (a wlr-randr or kanshi
    /// Apply, a rebuild replaying their positions) before policy hears of
    /// the new layout, so the origins policy last published are stale here.
    /// Matching them would swap two swapped outputs' groups, or retire a
    /// moved output's group, until policy publishes again.
    ///
    /// The one exception is a policy monitor left without a group: it is
    /// matched by origin to an output no group follows, so a hotplugged or
    /// re-plugged connector gets its group on the refresh after the KMS
    /// rebuild (see `WorkspaceState::rebind_outputs`).
    fn publish_workspace_monitors(&self) {
        let tags_length = crate::config::CONFIG.load().tags_length();
        let sent = self.workspace_state.as_ref().is_some_and(|workspaces| {
            workspaces.set_tags_length(tags_length);
            workspaces.rebind_outputs(&self.display_handle, &self.workspace_outputs())
        });
        if sent {
            self.request_client_flush();
        }
    }

    /// Whether a live client holds the session lock or waits for its
    /// `locked` event. A lock object is dead once its client disconnected or
    /// destroyed an unconfirmed request.
    fn session_lock_owner_alive(&self) -> bool {
        self.active_session_lock
            .as_ref()
            .is_some_and(Resource::is_alive)
            || self
                .pending_session_lock
                .as_ref()
                .is_some_and(|pending| pending.locker.ext_session_lock().is_alive())
    }

    /// Whether a session lock request is still waiting for its `locked`
    /// event.
    // Only the DRM/KMS loop polls it; the nested hosts show every output.
    #[cfg(any(test, feature = "backend-wayland-udev"))]
    pub(crate) fn session_lock_confirmation_pending(&self) -> bool {
        self.pending_session_lock.is_some()
    }

    /// A frame rendered while the session was locked (lock generation
    /// `epoch`) reached the screen of `output_name`. Once every output owed
    /// one, the pending lock request is confirmed.
    pub(crate) fn note_locked_frame_presented(&mut self, output_name: &str, epoch: u64) {
        let Some(pending) = self.pending_session_lock.as_mut() else {
            return;
        };
        if pending.epoch != epoch {
            return;
        }
        pending.owed_outputs.remove(output_name);
        self.settle_pending_session_lock();
    }

    /// Stop waiting on owed outputs for which `lit` is false: a backend that
    /// knows an output is powered off, or that none of its content is on
    /// screen, reports it here, since such an output shows nothing unlocked
    /// and will not present a frame to confirm with.
    #[cfg(any(test, feature = "backend-wayland-udev"))]
    pub(crate) fn release_session_lock_outputs(&mut self, mut lit: impl FnMut(&str) -> bool) {
        let Some(pending) = self.pending_session_lock.as_mut() else {
            return;
        };
        pending.owed_outputs.retain(|name| lit(name));
        self.settle_pending_session_lock();
    }

    /// Confirm the pending lock once no output owes a locked frame. Owed
    /// outputs that were unplugged or soft-disabled since are forgiven. A
    /// request whose client already destroyed it is dropped without a
    /// confirmation; the session stays locked, as for a locker that dies
    /// after `locked`, until a new locker takes over.
    fn settle_pending_session_lock(&mut self) {
        let Some(pending) = self.pending_session_lock.as_mut() else {
            return;
        };
        if !pending.locker.ext_session_lock().is_alive() {
            warn!("[udev/wayland] session lock abandoned before it was confirmed");
            self.pending_session_lock = None;
            return;
        }
        let outputs = &self.outputs;
        let soft_disabled = &self.soft_disabled_outputs;
        pending.owed_outputs.retain(|name| {
            !soft_disabled.contains(name) && outputs.iter().any(|output| output.name() == *name)
        });
        if pending.owed_outputs.is_empty() {
            self.confirm_pending_session_lock();
        }
    }

    /// Diagnose a lock that is still waiting for an output. Elapsed time is
    /// not presentation evidence: only a locked frame or a verified dark/gone
    /// output pays its obligation. The session stays fail-closed meanwhile.
    fn confirm_session_lock_after_deadline(&mut self, epoch: u64) {
        let Some(pending) = self.pending_session_lock.as_ref() else {
            return;
        };
        if pending.epoch != epoch {
            return;
        }
        if !pending.locker.ext_session_lock().is_alive() {
            self.settle_pending_session_lock();
            return;
        }
        warn!(
            "[udev/wayland] session lock still waiting for a locked frame on {:?}",
            pending.owed_outputs
        );
        self.settle_pending_session_lock();
    }

    fn confirm_pending_session_lock(&mut self) {
        let Some(pending) = self.pending_session_lock.take() else {
            return;
        };
        info!("[udev/wayland] session lock confirmed");
        self.active_session_lock = Some(pending.locker.ext_session_lock().clone());
        pending.locker.lock();
        self.request_client_flush();
    }

    /// Re-send every lock surface the size of its output. Lock surfaces are
    /// configured once at creation, so a mode, scale or transform change (or
    /// a rebuilt output) while locked left them sized for the old output.
    /// Smithay only sends a configure whose size actually changed.
    pub(crate) fn reconfigure_lock_surfaces(&mut self) {
        if self.lock_surfaces.is_empty() {
            return;
        }
        let mut sent = false;
        for output in &self.outputs {
            let Some(lock_surface) = self.lock_surfaces.get(&output.name()) else {
                continue;
            };
            if !lock_surface.alive() {
                continue;
            }
            let Some(mode) = output.current_mode() else {
                continue;
            };
            let size = output_logical_size(
                mode.size,
                output.current_scale().fractional_scale(),
                output.current_transform(),
            );
            let size = (size.w.max(0) as u32, size.h.max(0) as u32);
            lock_surface.with_pending_state(|state| {
                state.size = Some(size.into());
            });
            lock_surface.send_configure();
            sent = true;
        }
        if sent {
            self.needs_redraw = true;
            self.request_client_flush();
        }
    }

    /// Ask the backend to flush client connections.
    pub(crate) fn request_client_flush(&self) {
        if !self.client_flush_pending.swap(true, Ordering::SeqCst) {
            let _ = self.client_flush_tx.send(());
        }
    }
}

// ---------------------------------------------------------------------------
// Idle Inhibit Handler – video players prevent idle/screensaver
// ---------------------------------------------------------------------------
impl IdleInhibitHandler for JwmWaylandState {
    fn inhibit(&mut self, surface: WlSurface) {
        debug!("[udev/wayland] idle inhibit activated");
        self.idle_inhibiting_surfaces
            .entry(surface.id())
            .or_insert_with(|| IdleInhibitor { surface, count: 0 })
            .count += 1;
        self.sync_idle_inhibited();
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        debug!("[udev/wayland] idle inhibit released");
        let id = surface.id();
        if let Some(inhibitor) = self.idle_inhibiting_surfaces.get_mut(&id) {
            inhibitor.count = inhibitor.count.saturating_sub(1);
            if inhibitor.count == 0 {
                self.idle_inhibiting_surfaces.remove(&id);
            }
        }
        self.sync_idle_inhibited();
    }
}

impl JwmWaylandState {
    /// Drop every inhibitor of a surface that is gone. Smithay never calls
    /// `uninhibit` for an inhibitor that dies with its client or outlives its
    /// surface, so without this idle (auto-lock, DPMS) stays off for good.
    fn forget_idle_inhibiting_surface(&mut self, surface: &ObjectId) {
        if self.idle_inhibiting_surfaces.remove(surface).is_some() {
            self.sync_idle_inhibited();
        }
    }

    /// Tell ext-idle-notify clients (swayidle) whether a client inhibitor
    /// is honoured. Re-run after every event dispatch: tag switches,
    /// minimizing and monitor locks change what is visible without touching
    /// any inhibitor. A no-op while nothing changed.
    pub(crate) fn sync_idle_inhibited(&mut self) {
        self.idle_notifier_state
            .set_is_inhibited(self.idle_inhibited_by_visible_surface());
    }

    /// Whether a client's idle inhibitor is honoured right now.
    ///
    /// idle-inhibit-unstable-v1 inhibits only while the surface is visible,
    /// so a player on a hidden tag, a minimized window or one behind a
    /// locked monitor's shade no longer keeps the screen awake. Inhibitors
    /// JWM cannot tie to a window (layer surfaces, popups) are honoured as
    /// before.
    pub(crate) fn idle_inhibited_by_visible_surface(&self) -> bool {
        self.idle_inhibiting_surfaces
            .values()
            .any(|inhibitor| self.idle_inhibitor_is_visible(&inhibitor.surface))
    }

    fn idle_inhibitor_is_visible(&self, surface: &WlSurface) -> bool {
        if !surface.is_alive() {
            return false;
        }
        let Some(win) = self.committed_surface_window(surface) else {
            return true;
        };
        if !self.mapped_windows.contains(&win) {
            return false;
        }
        let Some(geometry) = self.window_geometry.get(&win) else {
            return false;
        };
        let window = Rectangle::new(
            (geometry.x, geometry.y).into(),
            (geometry.w as i32, geometry.h as i32).into(),
        );
        window_shows_on_an_output(window, &self.output_rects, &self.monitor_shades)
    }
}

// ---------------------------------------------------------------------------
// Fractional Scale Handler
// ---------------------------------------------------------------------------
impl FractionalScaleHandler for JwmWaylandState {
    fn new_fractional_scale(
        &mut self,
        surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        // A client may bind fractional-scale after its surface is already
        // mapped on a secondary output. Never reset it to the first head.
        let window = self.committed_surface_window(&surface).or_else(|| {
            self.popups
                .get(&surface.id())
                .and_then(|popup| self.popup_root_toplevel(popup, 0))
        });
        let scale = self.preferred_scale_for_window(window);
        with_states(&surface, |states| {
            with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(scale);
            });
        });
    }
}

// ---------------------------------------------------------------------------
// Foreign Toplevel List Handler – taskbar/dock integration
// ---------------------------------------------------------------------------
impl ForeignToplevelListHandler for JwmWaylandState {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list_state
    }
}

// ---------------------------------------------------------------------------
// Idle Notifier Handler
// ---------------------------------------------------------------------------
impl smithay::wayland::idle_notify::IdleNotifierHandler for JwmWaylandState {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<JwmWaylandState> {
        &mut self.idle_notifier_state
    }
}

// ---------------------------------------------------------------------------
// Keyboard Shortcuts Inhibit Handler
// ---------------------------------------------------------------------------

/// Whether `inhibitor` may ever become active. Smithay has no filter for this
/// global, so a sandboxed client may create inhibitors, but they never take
/// effect: an active one would swallow JWM's own bindings, including the
/// lock and session keys, while the sandboxed window has focus.
fn may_inhibit_shortcuts(inhibitor: &KeyboardShortcutsInhibitor) -> bool {
    !inhibitor
        .wl_surface()
        .client()
        .is_some_and(|client| client_is_sandboxed(&client))
}

impl smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitHandler
    for JwmWaylandState
{
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        if may_inhibit_shortcuts(&inhibitor)
            && self
                .active_toplevel
                .and_then(|win| self.surface_for_window(win))
                .as_ref()
                .is_some_and(|surface| surface.id() == inhibitor.wl_surface().id())
        {
            inhibitor.activate();
        }
    }

    fn inhibitor_destroyed(&mut self, _inhibitor: KeyboardShortcutsInhibitor) {
        self.needs_redraw = true;
    }
}

// ---------------------------------------------------------------------------
// Tablet Seat Handler – drawing tablet support
// ---------------------------------------------------------------------------
impl smithay::input::tablet::TabletSeatHandler for JwmWaylandState {
    type ToolFocus = WlSurface;

    fn tablet_tool_image(
        &mut self,
        _tool: &smithay::backend::input::TabletToolDescriptor,
        _image: smithay::input::pointer::CursorImageStatus,
    ) {
    }
}

// ---------------------------------------------------------------------------
// Security Context Handler – sandboxed app isolation (Flatpak)
// ---------------------------------------------------------------------------
impl smithay::wayland::security_context::SecurityContextHandler for JwmWaylandState {
    fn context_created(
        &mut self,
        source: smithay::wayland::security_context::SecurityContextListenerSource,
        security_context: smithay::wayland::security_context::SecurityContext,
    ) {
        let res = self
            .loop_handle
            .insert_source(source, move |client_stream, _, data| {
                let client_state = Arc::new(JwmClientState {
                    security_context: Some(security_context.clone()),
                    ..JwmClientState::default()
                });
                if let Err(e) = data
                    .display_handle
                    .insert_client(client_stream, client_state)
                {
                    warn!("[udev/wayland] sandboxed insert_client failed: {e:?}");
                }
            });
        if let Err(e) = res {
            warn!("[udev/wayland] failed to listen on security_context socket: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// wp-commit-timing-v1 – frame-perfect scheduling
// ---------------------------------------------------------------------------
// No handler trait needed – CommitTimingManagerState is purely passive.

// ---------------------------------------------------------------------------
// xdg-dialog-v1 – modal dialog hints
// ---------------------------------------------------------------------------
impl XdgDialogHandler for JwmWaylandState {
    fn dialog_hint_changed(&mut self, toplevel: ToplevelSurface, hint: ToplevelDialogHint) {
        if let Some(win) = self
            .surface_to_window
            .get(&toplevel.wl_surface().id())
            .copied()
        {
            match hint {
                ToplevelDialogHint::Dialog | ToplevelDialogHint::Modal => {
                    self.window_type_overrides
                        .insert(win, vec![WindowType::Dialog]);
                }
                ToplevelDialogHint::Unknown => {
                    self.window_type_overrides.remove(&win);
                }
            }
            info!("[udev/wayland] dialog_hint_changed win={win:?} hint={hint:?}");
            self.push_event(BackendEvent::PropertyChanged {
                window: win,
                kind: PropertyKind::WindowType,
            });
        }
        self.needs_redraw = true;
    }
}

// ---------------------------------------------------------------------------
// xdg-foreign-v2 – cross-client parent/child relationships
// ---------------------------------------------------------------------------
impl XdgForeignHandler for JwmWaylandState {
    fn xdg_foreign_state(&mut self) -> &mut XdgForeignState {
        &mut self.xdg_foreign_state
    }
}

// ---------------------------------------------------------------------------
// xdg-system-bell – audible bell notification
// ---------------------------------------------------------------------------
impl XdgSystemBellHandler for JwmWaylandState {
    fn ring(&mut self, _surface: Option<WlSurface>) {
        // Could trigger a visual bell or system beep
    }
}

// ---------------------------------------------------------------------------
// pointer-warp – programmatic pointer movement
// ---------------------------------------------------------------------------
impl PointerWarpHandler for JwmWaylandState {
    fn warp_pointer(
        &mut self,
        surface: WlSurface,
        _pointer: smithay::reexports::wayland_server::protocol::wl_pointer::WlPointer,
        pos: Point<f64, Logical>,
        serial: Serial,
    ) {
        if self.session_locked {
            return;
        }
        let Some(win) = self.surface_to_window.get(&surface.id()).copied() else {
            return;
        };
        let Some(geometry) = self.window_geometry.get(&win).copied() else {
            return;
        };
        let origin = self
            .toplevel_buffer_origin(win)
            .unwrap_or_else(|| (geometry.x, geometry.y).into());
        let target: Point<f64, Logical> =
            (f64::from(origin.x) + pos.x, f64::from(origin.y) + pos.y).into();
        let window = Rectangle::new(
            (geometry.x, geometry.y).into(),
            (geometry.w as i32, geometry.h as i32).into(),
        );
        let pointer = self.seat.get_pointer();
        let focus_is_requesting_client = pointer
            .as_ref()
            .and_then(PointerHandle::current_focus)
            .and_then(|focus| focus.client())
            .is_some_and(|client| surface.client().as_ref() == Some(&client));
        let last_enter = pointer.as_ref().and_then(PointerHandle::last_enter);
        if !pointer_warp_permitted(
            focus_is_requesting_client,
            last_enter,
            serial,
            target,
            window,
        ) || self.point_in_monitor_shade(target)
        {
            debug!("[udev/wayland] pointer warp to {target:?} refused");
            return;
        }
        self.pointer_location = target;
        self.pending_pointer_warp = Some(target);
        self.needs_redraw = true;
    }
}

// ---------------------------------------------------------------------------
// xwayland-keyboard-grab – better XWayland keyboard handling
// ---------------------------------------------------------------------------
impl XWaylandKeyboardGrabHandler for JwmWaylandState {
    fn keyboard_focus_for_xsurface(
        &self,
        surface: &WlSurface,
    ) -> Option<<Self as SeatHandler>::KeyboardFocus> {
        if self.session_locked {
            return None;
        }
        // Xwayland asks for its own surfaces, which never enter `toplevels`:
        // an associated X11 window's surface is itself the focus to grab.
        let win = self.surface_to_window.get(&surface.id())?;
        if self.x11_surfaces.contains_key(win) || self.x11_wl_surfaces.contains_key(win) {
            return Some(surface.clone());
        }
        self.toplevels.get(win).map(|t| t.wl_surface().clone())
    }
}

// ---------------------------------------------------------------------------
// wp-linux-drm-syncobj-v1 – explicit sync for NVIDIA
// ---------------------------------------------------------------------------
impl DrmSyncobjHandler for JwmWaylandState {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.drm_syncobj_state.as_mut()
    }
}

impl XdgToplevelIconHandler for JwmWaylandState {}

impl XdgToplevelTagHandler for JwmWaylandState {}

impl DataControlHandler for JwmWaylandState {
    fn data_control_state(&mut self) -> &mut DataControlState {
        &mut self.data_control_state
    }
}

impl ExtDataControlHandler for JwmWaylandState {
    fn data_control_state(&mut self) -> &mut ExtDataControlState {
        &mut self.ext_data_control_state
    }
}

impl KdeDecorationHandler for JwmWaylandState {
    fn kde_decoration_state(&self) -> &KdeDecorationState {
        &self.kde_decoration_state
    }
}

// ---------------------------------------------------------------------------
// XDG Activation Handler – allows clients to request surface activation
// ---------------------------------------------------------------------------
/// Marks a client-minted activation token that no recent input event on this
/// seat vouches for.
struct UnverifiedActivationToken;

/// Whether a client-minted activation token carries evidence of user input.
///
/// The token must name an input serial on this seat that is no older than the
/// latest keyboard focus change: a key press or click in the focused client
/// (a launcher, a link in a terminal) or a click on a surface since focus last
/// moved (a notification). With no keyboard focus established yet there is
/// nothing to steal, so any serial on this seat is accepted.
fn activation_token_is_user_initiated(
    serial: Option<Serial>,
    seat_matches: bool,
    last_keyboard_enter: Option<Serial>,
) -> bool {
    let Some(serial) = serial else {
        return false;
    };
    seat_matches && last_keyboard_enter.is_none_or(|enter| serial.is_no_older_than(&enter))
}

/// Whether a `wp_pointer_warp_v1.warp_pointer` request may move the pointer.
///
/// The protocol leaves warps to the compositor but asks it to honour one only
/// from the client holding pointer focus, with the serial of the latest enter
/// event, to a point on the surface. Anything else would let a background
/// client pull the pointer away from where the user is working.
fn pointer_warp_permitted(
    focus_is_requesting_client: bool,
    last_enter: Option<Serial>,
    serial: Serial,
    target: Point<f64, Logical>,
    window: Rectangle<i32, Logical>,
) -> bool {
    focus_is_requesting_client && last_enter == Some(serial) && window.to_f64().contains(target)
}

impl XdgActivationHandler for JwmWaylandState {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        // Smithay keeps every token until the compositor removes it. Tokens
        // that were never used expire here, bounding the pool without a timer.
        self.xdg_activation_state
            .retain_tokens(|_, data| data.timestamp.elapsed() < XDG_ACTIVATION_TOKEN_LIFETIME);
        // A client may mint a token without any user interaction behind it.
        // Such a token still answers with `done` — the client cannot tell —
        // but activating with it only asks for attention, so a background
        // app cannot move the keyboard away from what the user is typing in.
        // Tokens JWM mints itself (`create_external_token`) never pass here.
        let seat_matches = data
            .serial
            .as_ref()
            .and_then(|(_, wl_seat)| Seat::<Self>::from_resource(wl_seat))
            .is_some_and(|seat| seat == self.seat);
        let last_enter = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.last_enter());
        if !activation_token_is_user_initiated(
            data.serial.as_ref().map(|(serial, _)| *serial),
            seat_matches,
            last_enter,
        ) {
            data.user_data
                .insert_if_missing(|| UnverifiedActivationToken);
        }
        true
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        // A token activates once: consume it on every path so it can neither
        // be replayed nor pin its app_id, seat and surface handles.
        self.xdg_activation_state.remove_token(&token);
        if token_data.timestamp.elapsed() < XDG_ACTIVATION_TOKEN_LIFETIME {
            // Find the window that corresponds to this surface and activate it.
            if let Some(&win_id) = self.surface_to_window.get(&surface.id()) {
                debug!(
                    "[xdg_activation] activating window {:?} (app_id={:?})",
                    win_id, token_data.app_id
                );
                if let Some(app_id) = token_data.app_id.as_deref() {
                    self.window_activation_app_id
                        .insert(win_id, app_id.to_string());
                }
                if token_data
                    .user_data
                    .get::<UnverifiedActivationToken>()
                    .is_some()
                {
                    // No input event vouches for this request: flag the
                    // window (urgency, Dock badge) instead of focusing it.
                    self.request_window_state(win_id, NetWmState::DemandsAttention, true);
                    return;
                }
                // Activation is a policy request: revealing another tag,
                // restoring a minimized window, focus and stacking must take
                // the same path as `_NET_ACTIVE_WINDOW` and foreign-toplevel.
                self.request_window_activation(win_id);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// XWayland Shell Handler – associates X11 windows with Wayland surfaces
// ---------------------------------------------------------------------------
impl XWaylandShellHandler for JwmWaylandState {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, wl_surface: WlSurface, window: X11Surface) {
        let x11_id = window.window_id();
        debug!(
            "[xwayland] surface_associated: x11={} wl={:?} title={:?}",
            x11_id,
            wl_surface.id(),
            window.title(),
        );

        if let Some(win_id) = self.x11_surface_to_window.get(&x11_id).copied() {
            self.surface_to_window.insert(wl_surface.id(), win_id);
            self.finish_x11_keyboard_association(win_id, &wl_surface);
            self.needs_redraw = true;
        } else {
            self.pending_x11_wl_surfaces.insert(x11_id, wl_surface);
        }
    }
}

/// Map Smithay's `XwmResizeEdge` onto the `_NET_WM_MOVERESIZE` direction
/// codes used by the shared window-manager policy (0..=7 resize, 8 move).
fn xwm_resize_edge_direction(edge: XwmResizeEdge) -> u32 {
    match edge {
        XwmResizeEdge::TopLeft => 0,
        XwmResizeEdge::Top => 1,
        XwmResizeEdge::TopRight => 2,
        XwmResizeEdge::Right => 3,
        XwmResizeEdge::BottomRight => 4,
        XwmResizeEdge::Bottom => 5,
        XwmResizeEdge::BottomLeft => 6,
        XwmResizeEdge::Left => 7,
    }
}

/// Map an xdg_toplevel resize edge onto the same `_NET_WM_MOVERESIZE` codes.
fn xdg_resize_edge_direction(edge: xdg_toplevel::ResizeEdge) -> Option<u32> {
    match edge {
        xdg_toplevel::ResizeEdge::TopLeft => Some(0),
        xdg_toplevel::ResizeEdge::Top => Some(1),
        xdg_toplevel::ResizeEdge::TopRight => Some(2),
        xdg_toplevel::ResizeEdge::Right => Some(3),
        xdg_toplevel::ResizeEdge::BottomRight => Some(4),
        xdg_toplevel::ResizeEdge::Bottom => Some(5),
        xdg_toplevel::ResizeEdge::BottomLeft => Some(6),
        xdg_toplevel::ResizeEdge::Left => Some(7),
        _ => None,
    }
}

/// Accept an xdg interactive move/resize only when the seat still holds the
/// serial's pointer (or touch) grab — the protocol requires a button press that
/// the compositor owns, and a forged serial must not start a drag.
fn xdg_seat_has_interactive_grab(seat: &Seat<JwmWaylandState>, serial: Serial) -> Option<u32> {
    if let Some(pointer) = seat.get_pointer() {
        if pointer.has_grab(serial) {
            return Some(0);
        }
    }
    if let Some(touch) = seat.get_touch() {
        if touch.has_grab(serial) {
            return Some(0);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// XWM Handler – manages X11 windows running under XWayland
// ---------------------------------------------------------------------------
impl XwmHandler for JwmWaylandState {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.x11_wm.as_mut().expect("X11Wm not yet started")
    }

    fn disconnected(&mut self, xwm: XwmId) {
        if self.x11_wm.as_ref().is_none_or(|wm| wm.id() != xwm) {
            return;
        }
        self.cancel_xwayland_transfers();
        #[cfg(feature = "backend-wayland-udev")]
        self.x11_feedback.take();
        if let Some(environment) = self.x11_environment.take() {
            environment.remove("DISPLAY");
        }
        self.xwayland_selection_cleared(SelectionTarget::Clipboard);
        self.xwayland_selection_cleared(SelectionTarget::Primary);
        // There will be no more X11 DestroyNotify events. Retire each
        // window once, including windows still waiting for a wl_surface.
        // Smithay can still look up the WM from a queued Wayland commit.
        self.pending_x11_wl_surfaces.clear();
        let windows: Vec<_> = self.x11_surfaces.values().cloned().collect();
        for window in windows {
            self.destroyed_window(xwm, window);
        }
    }

    fn new_window(&mut self, _xwm: XwmId, window: X11Surface) {
        debug!(
            "[xwayland] new_window: id={} title={:?} class={:?} override_redirect={}",
            window.window_id(),
            window.title(),
            window.class(),
            window.is_override_redirect(),
        );
    }

    fn new_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        debug!(
            "[xwayland] new_override_redirect_window: id={} class={:?}",
            window.window_id(),
            window.class(),
        );
    }

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let iconic = window.is_hidden();
        info!(
            "[xwayland] map_window_request: id={} title={:?} class={:?} iconic={}",
            window.window_id(),
            window.title(),
            window.class(),
            iconic,
        );

        // Grant the map request. Smithay seeds `_NET_WM_STATE_HIDDEN` before
        // this callback when WmHints initial state is Iconic; `set_mapped`
        // then writes ICCCM IconicState when that atom is present.
        if let Err(e) = window.set_mapped(true) {
            warn!("[xwayland] set_mapped(true) failed: {e:?}");
            return;
        }
        // Re-assert Hidden after map so a client that raced Normal hints
        // still lands Iconic; harmless when already Hidden.
        if iconic && let Err(e) = window.set_hidden(true) {
            warn!("[xwayland] set_hidden(true) for Iconic map failed: {e:?}");
        }

        // Smithay’s geometry() is local to the buffer and omits toolkit
        // margins. last_configure() retains the root-relative X11 rectangle,
        // including the original CreateWindow position before the first map.
        let geo = window.last_configure();
        let w = if geo.size.w > 0 {
            geo.size.w as u32
        } else {
            800
        };
        let h = if geo.size.h > 0 {
            geo.size.h as u32
        } else {
            600
        };
        let _ = window.configure(Some(smithay::utils::Rectangle::new(
            (geo.loc.x, geo.loc.y).into(),
            (w as i32, h as i32).into(),
        )));

        // Allocate a WindowId and track the surface.
        let win_id = self.alloc_window_id();
        let x11_id = window.window_id();
        #[cfg(feature = "backend-wayland-udev")]
        if let Some(feedback) = &mut self.x11_feedback {
            feedback.track(x11_id);
        }
        self.x11_surface_to_window.insert(x11_id, win_id);
        self.x11_surfaces.insert(win_id, window.clone());
        self.watch_x11_shape(win_id, &window);

        if let Some(wl_surface) = self.pending_x11_wl_surfaces.remove(&x11_id) {
            self.surface_to_window.insert(wl_surface.id(), win_id);
        }
        self.window_geometry.insert(
            win_id,
            Geometry {
                x: geo.loc.x,
                y: geo.loc.y,
                w,
                h,
                border: 0,
            },
        );
        self.window_title.insert(win_id, window.title());
        self.window_app_id.insert(win_id, window.class());
        self.window_is_fullscreen
            .insert(win_id, window.is_fullscreen());
        self.window_stack.push(win_id);

        // Managed X11 windows (Steam, Wine) belong in taskbars exactly like
        // xdg toplevels; override-redirect menus and tooltips never do.
        // Unmap/destroy send `closed` through `remove_window`.
        if let Some(ref ftm) = self.foreign_toplevel_mgmt {
            crate::backend::wayland_udev::foreign_toplevel_management::announce_new_toplevel(
                &self.display_handle,
                ftm,
                win_id,
                &window.title(),
                &window.class(),
            );
        }

        // Iconic starts must still be managed (WindowCreated → on_map_request)
        // so JWM can adopt them as minimized; keep them out of the compositor
        // draw set until the manager explicitly maps/restores them.
        // Record the manager's hidden state too: an early buffer commit must
        // not map an Iconic window before JWM processes the creation event.
        self.set_manager_window_mapped(win_id, !iconic);

        self.push_event(BackendEvent::WindowCreated(win_id));
        self.push_event(BackendEvent::WindowMapped(win_id));
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        info!(
            "[xwayland] mapped_override_redirect: id={} class={:?}",
            window.window_id(),
            window.class(),
        );

        // Override-redirect windows (menus, tooltips, etc.) are managed separately.
        let win_id = self.alloc_window_id();
        let x11_id = window.window_id();
        self.x11_surface_to_window.insert(x11_id, win_id);
        self.x11_surfaces.insert(win_id, window.clone());
        self.watch_x11_shape(win_id, &window);

        if let Some(wl_surface) = self.pending_x11_wl_surfaces.remove(&x11_id) {
            self.surface_to_window.insert(wl_surface.id(), win_id);
        }

        let geo = window.last_configure();
        self.window_geometry.insert(
            win_id,
            Geometry {
                x: geo.loc.x,
                y: geo.loc.y,
                w: geo.size.w.max(1) as u32,
                h: geo.size.h.max(1) as u32,
                border: 0,
            },
        );
        self.window_title.insert(win_id, window.title());
        self.window_app_id.insert(win_id, window.class());
        self.window_is_fullscreen.insert(win_id, false);
        self.window_stack.push(win_id);

        self.invalidate_presentation_generation();
        self.mapped_windows.insert(win_id);
        self.needs_redraw = true;

        self.push_event(BackendEvent::WindowCreated(win_id));
        self.push_event(BackendEvent::WindowMapped(win_id));
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let x11_id = window.window_id();
        info!("[xwayland] unmapped_window: id={}", x11_id);

        self.pending_x11_wl_surfaces.remove(&x11_id);
        if let Some(win_id) = self.x11_surface_to_window.remove(&x11_id) {
            #[cfg(feature = "backend-wayland-udev")]
            if !window.is_override_redirect()
                && let Some(feedback) = &mut self.x11_feedback
            {
                feedback.forget(x11_id);
            }
            self.forget_x11_focus(win_id);
            self.forget_surface_commit_epoch(win_id);
            self.x11_surfaces.remove(&win_id);
            self.x11_shapes.remove(&win_id);
            self.x11_wl_surfaces.remove(&win_id);
            let was_managed = self.take_window_mapping(win_id);
            self.surface_to_window.retain(|_, w| *w != win_id);
            self.retire_window_geometry(win_id);
            self.window_stack.retain(|w| *w != win_id);
            self.window_title.remove(&win_id);
            self.window_app_id.remove(&win_id);
            self.window_is_fullscreen.remove(&win_id);
            self.window_maximized.remove(&win_id);
            self.xdg_state_reply_owed.remove(&win_id);
            self.window_border_color.remove(&win_id);
            // A remap allocates a new WindowId and announces it afresh.
            if let Some(ref ftm) = self.foreign_toplevel_mgmt {
                ftm.remove_window(win_id);
            }

            self.needs_redraw = true;

            if was_managed {
                self.compositor_dead_windows.push(win_id.raw());
                self.push_event(BackendEvent::WindowUnmapped {
                    window: win_id,
                    from_configure: false,
                });
            }
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let x11_id = window.window_id();
        info!("[xwayland] destroyed_window: id={}", x11_id);

        self.pending_x11_wl_surfaces.remove(&x11_id);
        if let Some(win_id) = self.x11_surface_to_window.remove(&x11_id) {
            #[cfg(feature = "backend-wayland-udev")]
            if !window.is_override_redirect()
                && let Some(feedback) = &mut self.x11_feedback
            {
                feedback.forget(x11_id);
            }
            self.forget_x11_focus(win_id);
            self.forget_surface_commit_epoch(win_id);
            self.x11_surfaces.remove(&win_id);
            self.x11_shapes.remove(&win_id);
            self.x11_wl_surfaces.remove(&win_id);
            self.take_window_mapping(win_id);
            self.surface_to_window.retain(|_, w| *w != win_id);
            self.retire_window_geometry(win_id);
            self.window_stack.retain(|w| *w != win_id);
            self.window_title.remove(&win_id);
            self.window_app_id.remove(&win_id);
            self.window_is_fullscreen.remove(&win_id);
            self.window_maximized.remove(&win_id);
            self.xdg_state_reply_owed.remove(&win_id);
            self.window_border_color.remove(&win_id);
            if let Some(ref ftm) = self.foreign_toplevel_mgmt {
                ftm.remove_window(win_id);
            }

            self.needs_redraw = true;

            self.compositor_dead_windows.push(win_id.raw());
            self.push_event(BackendEvent::WindowDestroyed(win_id));
        }
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        reorder: Option<Reorder>,
    ) {
        let x11_id = window.window_id();
        debug!(
            "[xwayland] configure_request: id={} x={:?} y={:?} w={:?} h={:?}",
            x11_id, x, y, w, h
        );

        let managed =
            self.x11_surface_to_window
                .get(&x11_id)
                .map(|&win_id| ManagedXwaylandWindow {
                    window: win_id,
                    maximized: self.published_maximize_axes(win_id),
                    configured: self.window_geometry.get(&win_id).copied(),
                });
        match route_xwayland_configure_request(managed, window.last_configure(), x, y, w, h) {
            XwaylandConfigureRoute::Policy {
                window: win_id,
                mut mask_bits,
                mut changes,
            } => {
                if let Some(reorder) = reorder {
                    mask_bits |= self.set_xwayland_reorder(win_id, reorder, &mut changes);
                }
                // Same contract as the X11 backends: policy keeps a tiled or
                // fullscreen client in its slot and replies through
                // WindowOps::configure, which reaches `X11Surface::configure`.
                self.push_event(BackendEvent::ConfigureRequest {
                    window: win_id,
                    changes,
                    mask_bits,
                });
            }
            XwaylandConfigureRoute::Grant(rect) | XwaylandConfigureRoute::Reply(rect) => {
                let _ = window.configure(Some(rect));
            }
        }

        self.needs_redraw = true;
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        let x11_id = window.window_id();
        if let Some(win_id) = self.x11_surface_to_window.get(&x11_id).copied() {
            // X11 reports the client content rectangle. JWM's server-drawn
            // border belongs to policy, not that report: forgetting it turns
            // the next get_geometry/move into an extra border-width offset.
            let border = self
                .window_geometry
                .get(&win_id)
                .map_or(0, |prior| prior.border);
            crate::backend::wayland_udev::image_copy_capture::toplevel_capture_geometry_changing(
                self,
                win_id,
                geometry.size.w.max(1) as u32,
                geometry.size.h.max(1) as u32,
            );
            self.window_geometry.insert(
                win_id,
                Geometry {
                    x: geometry.loc.x,
                    y: geometry.loc.y,
                    w: geometry.size.w.max(1) as u32,
                    h: geometry.size.h.max(1) as u32,
                    border,
                },
            );
        }
        self.needs_redraw = true;
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        button: u32,
        resize_edge: XwmResizeEdge,
    ) {
        // Feed the existing Jwm `_NET_WM_MOVERESIZE` drag pipeline (same
        // direction encoding Smithay already decoded from the client message).
        let x11_id = window.window_id();
        let Some(win_id) = self.x11_surface_to_window.get(&x11_id).copied() else {
            return;
        };
        self.push_event(BackendEvent::MoveResizeRequest {
            window: win_id,
            direction: xwm_resize_edge_direction(resize_edge),
            button,
        });
    }

    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, button: u32) {
        let x11_id = window.window_id();
        let Some(win_id) = self.x11_surface_to_window.get(&x11_id).copied() else {
            return;
        };
        self.push_event(BackendEvent::MoveResizeRequest {
            window: win_id,
            direction: 8, // _NET_WM_MOVERESIZE_MOVE
            button,
        });
    }

    fn net_wm_state_request(
        &mut self,
        _xwm: XwmId,
        window: &X11Surface,
        atoms: &smithay::xwayland::xwm::Atoms,
        data: [u32; 5],
    ) -> bool {
        self.dispatch_xwm_state_request(window.window_id(), atoms, data)
    }

    fn shape_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        kind: smithay::reexports::x11rb::protocol::shape::SK,
        shaped: bool,
    ) {
        self.update_x11_shape(&window, kind, shaped);
    }

    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        let x11_id = window.window_id();
        if let Some(win_id) = self.x11_surface_to_window.get(&x11_id).copied() {
            let kind = match property {
                WmWindowProperty::Title => {
                    let title = window.title();
                    if let Some(ref ftm) = self.foreign_toplevel_mgmt {
                        ftm.update_title(win_id, &title);
                    }
                    self.window_title.insert(win_id, title);
                    PropertyKind::Title
                }
                WmWindowProperty::Class => {
                    let class = window.class();
                    if let Some(ref ftm) = self.foreign_toplevel_mgmt {
                        ftm.update_app_id(win_id, &class);
                    }
                    self.window_app_id.insert(win_id, class);
                    PropertyKind::Class
                }
                WmWindowProperty::MotifHints => PropertyKind::MotifHints,
                WmWindowProperty::Hints => PropertyKind::Urgency,
                WmWindowProperty::NormalHints => PropertyKind::SizeHints,
                WmWindowProperty::TransientFor => PropertyKind::TransientFor,
                WmWindowProperty::WindowType => PropertyKind::WindowType,
                WmWindowProperty::FrameExtents => PropertyKind::GtkFrameExtents,
                WmWindowProperty::Other(atom) => {
                    let atoms = window.atoms();
                    if atom == atoms._NET_WM_STRUT || atom == atoms._NET_WM_STRUT_PARTIAL {
                        PropertyKind::Strut
                    } else if atom == atoms._NET_WM_ICON {
                        PropertyKind::NetWmIcon
                    } else if atom == atoms._NET_WM_USER_TIME {
                        PropertyKind::UserTime
                    } else if atom == atoms._NET_WM_BYPASS_COMPOSITOR {
                        PropertyKind::BypassCompositor
                    } else if atom == atoms._NET_WM_OPAQUE_REGION {
                        PropertyKind::OpaqueRegion
                    } else {
                        return;
                    }
                }
                WmWindowProperty::Protocols => PropertyKind::Protocols,
                _ => return,
            };
            self.push_event(BackendEvent::PropertyChanged {
                window: win_id,
                kind,
            });
        }
    }

    fn additional_supported_atoms(atoms: &smithay::xwayland::xwm::Atoms) -> Vec<u32> {
        vec![
            atoms._NET_SUPPORTED,
            atoms._NET_SUPPORTING_WM_CHECK,
            atoms._NET_WM_NAME,
            atoms._NET_WM_WINDOW_TYPE,
            atoms._NET_WM_WINDOW_TYPE_DIALOG,
            atoms._NET_WM_BYPASS_COMPOSITOR,
            atoms._NET_CLIENT_INFO,
            atoms._NET_NUMBER_OF_DESKTOPS,
            atoms._NET_CURRENT_DESKTOP,
            atoms._NET_DESKTOP_NAMES,
            atoms._NET_DESKTOP_VIEWPORT,
            atoms._NET_WORKAREA,
            atoms._NET_CLOSE_WINDOW,
            atoms._NET_WM_ALLOWED_ACTIONS,
            atoms._NET_FRAME_EXTENTS,
            atoms._NET_WM_STRUT,
            atoms._NET_WM_STRUT_PARTIAL,
            atoms._NET_WM_ICON,
            atoms._NET_WM_USER_TIME,
        ]
    }

    fn current_desktop_request(&mut self, _xwm: XwmId, index: u32) {
        self.request_xwm_desktop(index);
    }

    fn close_window_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(&window) = self.x11_surface_to_window.get(&surface.window_id()) {
            self.push_event(BackendEvent::CloseWindowRequest { window });
        }
    }

    fn ping_acked(&mut self, _xwm: XwmId, surface: X11Surface, _timestamp: u32) {
        if let Some(&window) = self.x11_surface_to_window.get(&surface.window_id()) {
            self.push_event(BackendEvent::PingResponse { window });
        }
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_state(window.window_id(), NetWmState::Fullscreen, true);
    }

    // Smithay raises these only for a `_NET_WM_STATE` message naming the
    // MAXIMIZED_HORZ+VERT pair, already gated on `is_maximized()`.
    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_maximize(window.window_id(), true);
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_maximize(window.window_id(), false);
    }

    fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_minimized(window.window_id(), true);
    }

    fn unminimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_minimized(window.window_id(), false);
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_state(window.window_id(), NetWmState::Fullscreen, false);
    }

    fn active_window_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _timestamp: u32,
        _currently_active_window: Option<X11Surface>,
    ) {
        self.request_x11_activation(window.window_id());
    }

    fn above_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_state(window.window_id(), NetWmState::Above, true);
    }

    fn unabove_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_state(window.window_id(), NetWmState::Above, false);
    }

    fn below_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_state(window.window_id(), NetWmState::Below, true);
    }

    fn unbelow_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.request_x11_state(window.window_id(), NetWmState::Below, false);
    }

    fn allow_selection_access(&mut self, _xwm: XwmId, _selection: SelectionTarget) -> bool {
        // Permit X11 clients to read the Wayland selection. jwm tracks keyboard
        // focus as a bare WlSurface, so we cannot cheaply assert the focused
        // window is X11; allow access so the clipboard bridge works in practice.
        true
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
    ) {
        self.send_selection_to_xwayland(selection, mime_type, fd);
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        self.adopt_xwayland_selection(selection, mime_types);
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        self.xwayland_selection_cleared(selection);
    }
}

// The XwmHandler selection callbacks, kept outside the trait impl because a
// test cannot construct the `XwmId` the trait methods take.
impl JwmWaylandState {
    /// An X11 client asked for the Wayland-side selection.
    fn send_selection_to_xwayland(
        &mut self,
        selection: SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
    ) {
        match selection {
            SelectionTarget::Clipboard => {
                // JWM's own offer is a compositor-owned selection, which
                // `request_data_device_client_selection` refuses; serve it
                // here the way `SelectionHandler::send_selection` does.
                if let Some(offer) = self.clipboard_offered.as_ref() {
                    if let Some(payload) = selection_payload_for_mime(offer, &mime_type) {
                        write_selection_async(payload.to_vec(), fd);
                    }
                    return;
                }
                if let Err(err) = request_data_device_client_selection(&self.seat, mime_type, fd) {
                    warn!("Failed to request Wayland clipboard for Xwayland: {err:?}");
                }
            }
            SelectionTarget::Primary => {
                if let Err(err) = request_primary_client_selection(&self.seat, mime_type, fd) {
                    warn!("Failed to request Wayland primary selection for Xwayland: {err:?}");
                }
            }
        }
    }

    /// An X11 client took the selection.
    fn adopt_xwayland_selection(&mut self, selection: SelectionTarget, mime_types: Vec<String>) {
        match selection {
            SelectionTarget::Clipboard => {
                // Smithay's `set_data_device_selection` does not run
                // `SelectionHandler::new_selection`, so the history entry JWM
                // was offering must be retired here. Otherwise
                // `send_selection` keeps serving it to Wayland pastes.
                if self.clipboard_offered.is_none()
                    && current_data_device_selection_userdata(&self.seat).is_some()
                {
                    // The seat already carries an XWayland proxy. A second
                    // copy must not discard a completed, undrained first one.
                    self.begin_clipboard_selection();
                } else {
                    self.retire_clipboard_selection();
                }
                self.clipboard_offered = None;
                self.capture_xwayland_clipboard(&mime_types);
                set_data_device_selection(&self.display_handle, &self.seat, mime_types, ());
            }
            SelectionTarget::Primary => {
                set_primary_selection(&self.display_handle, &self.seat, mime_types, ());
            }
        }
    }

    /// The X11 client owning the selection went away.
    fn xwayland_selection_cleared(&mut self, selection: SelectionTarget) {
        match selection {
            SelectionTarget::Clipboard => {
                // JWM's offer replaced that X11 owner on the seat; clearing
                // now would drop JWM's live offer, not the X11 selection.
                if self.clipboard_offered.is_some() {
                    return;
                }
                if current_data_device_selection_userdata(&self.seat).is_some() {
                    // The reader checks ownership during transfer. Keep copies
                    // already received if the owner exits before the next tick.
                    self.begin_clipboard_selection();
                    clear_data_device_selection(&self.display_handle, &self.seat);
                }
            }
            SelectionTarget::Primary => {
                if current_primary_selection_userdata(&self.seat).is_some() {
                    clear_primary_selection(&self.display_handle, &self.seat);
                }
            }
        }
    }
}

impl JwmWaylandState {
    pub(crate) fn cancel_xwayland_transfers(&mut self) {
        if let Some(wm) = self.x11_wm.as_mut() {
            wm.cancel_selection_transfers(&self.loop_handle);
        }
    }

    pub fn record_protocol_bind(&mut self, protocol: &'static str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let entry = self
            .protocol_bind_counts
            .entry(protocol)
            .or_insert_with(|| crate::backend::api::ProtocolBindStatus {
                protocol: protocol.to_string(),
                bind_count: 0,
                last_bound_unix_ms: None,
            });
        entry.bind_count = entry.bind_count.saturating_add(1);
        entry.last_bound_unix_ms = Some(now);
    }

    pub(crate) fn publish_xwayland(
        &mut self,
        wm: X11Wm,
        environment: &crate::child_environment::ChildEnvironment,
        display: String,
    ) {
        self.cancel_xwayland_transfers();
        self.x11_wm = Some(wm);
        self.x11_environment = Some(environment.clone());
        if let Err(error) = self.replay_xwm_desktop() {
            log::warn!("[xwayland] failed to publish initial desktop properties: {error}");
        }
        environment.set("DISPLAY", display);
    }

    pub(super) fn published_xwm(&self) -> Option<&X11Wm> {
        self.x11_environment.as_ref()?;
        self.x11_wm.as_ref()
    }

    pub(crate) fn xwayland_status(&self) -> crate::backend::api::XWaylandStatus {
        // Iconic frames can legitimately have no wl_surface until restore.
        let visible_frames = self
            .x11_surfaces
            .iter()
            .filter(|(_, x11)| !x11.is_frame_iconified())
            .map(|(&win, _)| win);
        let mapped = visible_frames.clone().count();
        let associated = visible_frames
            .filter(|&win| {
                self.surface_for_window(win).is_some_and(|surface| {
                    surface.is_alive() && self.surface_to_window.get(&surface.id()) == Some(&win)
                })
            })
            .count();
        crate::backend::api::XWaylandStatus {
            available: true,
            wm_ready: self.x11_environment.is_some(),
            display: self
                .x11_environment
                .as_ref()
                .and_then(|env| env.var("DISPLAY").ok()),
            mapped_window_count: mapped,
            associated_surface_count: associated,
            pending_association_count: mapped - associated,
        }
    }

    pub fn protocol_bind_counts_snapshot(&self) -> Vec<crate::backend::api::ProtocolBindStatus> {
        let mut counts: Vec<_> = self.protocol_bind_counts.values().cloned().collect();
        counts.sort_by(|a, b| a.protocol.cmp(&b.protocol));
        counts
    }

    fn sync_keyboard_shortcuts_inhibitors(
        &mut self,
        previous: Option<WindowId>,
        active: Option<WindowId>,
    ) {
        let active_surface = active.and_then(|win| self.surface_for_window(win));
        if let Some(prev_win) = previous {
            if Some(prev_win) != active {
                if let Some(surface) = self.surface_for_window(prev_win) {
                    if let Some(inhibitor) =
                        self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface)
                    {
                        if inhibitor.is_active() {
                            inhibitor.inactivate();
                        }
                    }
                }
            }
        }

        if let Some(surface) = active_surface {
            if let Some(inhibitor) = self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface) {
                if !inhibitor.is_active() && may_inhibit_shortcuts(&inhibitor) {
                    inhibitor.activate();
                }
            }
        }
    }

    pub fn set_active_toplevel(&mut self, win: Option<WindowId>) {
        if self.active_toplevel == win
            || win.is_some_and(|win| self.withdrawn_native_windows.contains_key(&win))
        {
            return;
        }

        let debug_focus = std::env::var("JWM_DEBUG_FOCUS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        let prev = self.active_toplevel.take();
        self.sync_keyboard_shortcuts_inhibitors(prev, win);
        if let Some(ref foreign_toplevel_mgmt) = self.foreign_toplevel_mgmt {
            use crate::backend::wayland_udev::foreign_toplevel_management::StateFlag;
            if let Some(prev_win) = prev {
                foreign_toplevel_mgmt.update_state(prev_win, StateFlag::Activated, false);
            }
            if let Some(new_win) = win {
                foreign_toplevel_mgmt.update_state(new_win, StateFlag::Activated, true);
            }
        }
        if debug_focus {
            info!("[udev/focus] active_toplevel {:?} -> {:?}", prev, win);
        }

        // A null-buffer commit already reset this role. Deactivation of the
        // previous client must not consume the next initial configure.
        if let Some(prev_win) = prev
            && !self.withdrawn_native_windows.contains_key(&prev_win)
        {
            if let Some(toplevel) = self.toplevels.get(&prev_win).cloned() {
                let size = self
                    .window_geometry
                    .get(&prev_win)
                    .map(|g| (g.w as i32, g.h as i32).into());
                let tiled = self.should_advertise_tiled(prev_win);
                toplevel.with_pending_state(|s| {
                    s.states.unset(xdg_toplevel::State::Activated);
                    // Preserve the configured size. smithay clears s.size after each
                    // send_configure, so omitting this sends configure(0,0) which tells
                    // GTK4 to choose its own natural size — shrinking the status bar.
                    if let Some(sz) = size {
                        s.size = Some(sz);
                    }
                    Self::set_toplevel_tiled_state(s, tiled);
                });
                toplevel.send_pending_configure();
            }
        }

        self.active_toplevel = win;
        // Keyboard navigation can change the active window without sending
        // wl_pointer.leave. A background game must not keep the mouse locked.
        if let Some(pointer) = self.seat.get_pointer()
            && let Some(surface) = pointer.current_focus()
        {
            self.sync_stationary_constraint(&surface, &pointer);
        }
        if let Some(new_win) = win {
            let size = self
                .window_geometry
                .get(&new_win)
                .map(|g| (g.w as i32, g.h as i32).into());
            let tiled = self.should_advertise_tiled(new_win);
            if let Some(toplevel) = self.toplevels.get(&new_win).cloned() {
                toplevel.with_pending_state(|s| {
                    s.states.set(xdg_toplevel::State::Activated);
                    if let Some(sz) = size {
                        s.size = Some(sz);
                    }
                    Self::set_toplevel_tiled_state(s, tiled);
                });
                toplevel.send_pending_configure();
            }
        }
    }

    pub fn update_foreign_toplevel_net_state(
        &mut self,
        win: WindowId,
        state: NetWmState,
        on: bool,
    ) {
        use crate::backend::wayland_udev::foreign_toplevel_management::StateFlag;

        let flag = match state {
            NetWmState::Hidden => StateFlag::Minimized,
            NetWmState::MaximizedHorz => StateFlag::MaximizedHorz,
            NetWmState::MaximizedVert => StateFlag::MaximizedVert,
            _ => return,
        };
        if let Some(ref foreign_toplevel_mgmt) = self.foreign_toplevel_mgmt {
            foreign_toplevel_mgmt.update_state(win, flag, on);
        }
    }

    pub fn update_foreign_toplevel_fullscreen(&mut self, win: WindowId, on: bool) {
        use crate::backend::wayland_udev::foreign_toplevel_management::StateFlag;

        if let Some(ref foreign_toplevel_mgmt) = self.foreign_toplevel_mgmt {
            foreign_toplevel_mgmt.update_state(win, StateFlag::Fullscreen, on);
        }
    }

    pub fn init(
        dh: &DisplayHandle,
        handle: smithay::reexports::calloop::LoopHandle<'static, JwmWaylandState>,
        pending_events: Arc<Mutex<std::collections::VecDeque<BackendEvent>>>,
        flush_tx: Sender<()>,
        flush_pending: Arc<AtomicBool>,
        seat_name: String,
        listen_on_socket: bool,
        frame_capture_supported: bool,
    ) -> Result<(Self, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
        let socket_name = if listen_on_socket {
            let source = ListeningSocketSource::new_auto()?;
            let socket_name = source.socket_name().to_string_lossy().into_owned();
            let accept_flush_tx = flush_tx.clone();
            let accept_flush_pending = flush_pending.clone();
            handle.insert_source(source, move |client_stream, _, data| {
                match data
                    .display_handle
                    .insert_client(client_stream, Arc::new(JwmClientState::default()))
                {
                    Ok(client) => {
                        info!("[udev/wayland] client connected: {client:?}");
                        if !accept_flush_pending.swap(true, Ordering::SeqCst) {
                            let _ = accept_flush_tx.send(());
                        }
                    }
                    Err(e) => {
                        warn!("[udev/wayland] insert_client failed: {e:?}");
                    }
                }
            })?;
            Some(socket_name)
        } else {
            None
        };

        let compositor_state = CompositorState::new::<JwmWaylandState>(dh);
        let shm_state = ShmState::new::<JwmWaylandState>(
            dh,
            vec![wl_shm::Format::Argb8888, wl_shm::Format::Xrgb8888],
        );

        // Toolkits like GTK expect wl_data_device_manager (clipboard/DnD) and often primary
        // selection to be available.
        let data_device_state = DataDeviceState::new::<JwmWaylandState>(dh);
        let primary_selection_state = PrimarySelectionState::new::<JwmWaylandState>(dh);
        // Expose actions implemented by this shell from the first configure.
        // The per-window policy can narrow these as size constraints change.
        let xdg_shell_state = XdgShellState::new_with_capabilities::<JwmWaylandState>(
            dh,
            [
                xdg_toplevel::WmCapabilities::Fullscreen,
                xdg_toplevel::WmCapabilities::Maximize,
                xdg_toplevel::WmCapabilities::Minimize,
            ],
        );
        let xdg_decoration_state = XdgDecorationState::new::<JwmWaylandState>(dh);
        let viewporter_state = ViewporterState::new::<JwmWaylandState>(dh);

        let dmabuf_state = DmabufState::new();

        // Layer surfaces stack above every window and may take exclusive
        // keyboard focus, which lets a sandbox fake a password prompt.
        let layer_shell_state =
            WlrLayerShellState::new_with_filter::<JwmWaylandState, _>(dh, client_is_unsandboxed);
        let xdg_activation_state = XdgActivationState::new::<JwmWaylandState>(dh);

        let xwayland_shell_state = XWaylandShellState::new::<JwmWaylandState>(dh);

        let cfg = crate::config::CONFIG.load();
        let behavior = cfg.behavior();

        // Extra desktop/tooling protocols are useful, but clients enumerate and
        // bind globals before creating toplevels. Keep them individually
        // toggleable while locating early-client native faults.
        // Frame-capture globals are only advertised when the backend can also
        // service them: today only the DRM/KMS frame pipeline drains the
        // pending capture queues. Advertising them on the nested development
        // backends made capture clients (grim etc.) hang forever instead of
        // failing with a clear "protocol not supported" error.
        let screencopy_pending = if frame_capture_supported
            && optional_global_enabled(behavior.wayland_enable_screencopy, "JWM_ENABLE_SCREENCOPY")
        {
            // wlr-screencopy-unstable-v1 – allows grim and similar tools to capture screen content.
            Some(crate::backend::wayland_udev::screencopy::init_screencopy_manager(dh))
        } else {
            None
        };

        let tearing_hints = if optional_global_enabled(
            behavior.wayland_enable_tearing_control,
            "JWM_ENABLE_TEARING_CONTROL",
        ) {
            // wp-tearing-control-v1 – allows games to opt into async page flips.
            Some(crate::backend::wayland_udev::tearing_control::init_tearing_control_manager(dh))
        } else {
            None
        };

        let color_manager = if optional_global_enabled(
            behavior.wayland_enable_color_management,
            "JWM_ENABLE_COLOR_MANAGEMENT",
        ) {
            // wp-color-management-v1 – HDR / color-space surface metadata.
            Some(crate::backend::wayland_udev::color_management::init_color_management(dh))
        } else {
            None
        };

        // Same rule as the capture globals: only the DRM/KMS run loop services
        // `BackendEvent::OutputConfigure` and pops the ack an Apply queues.
        // On the nested backends nothing ever answered an Apply, so
        // wlr-randr/kanshi blocked forever and the ack queue grew per Apply.
        let output_management = if frame_capture_supported
            && optional_global_enabled(
                behavior.wayland_enable_output_management,
                "JWM_ENABLE_OUTPUT_MANAGEMENT",
            ) {
            // wlr-output-management-unstable-v1 – output config for kanshi/wlr-randr.
            Some(crate::backend::wayland_udev::output_management::init_output_management(dh))
        } else {
            None
        };

        // Only the KMS loop applies power requests and confirms the resulting mode.
        #[cfg(any(feature = "backend-wayland-udev", test))]
        if frame_capture_supported
            && optional_global_enabled(
                behavior.wayland_enable_output_power,
                "JWM_ENABLE_OUTPUT_POWER",
            )
        {
            crate::backend::wayland_udev::output_power::init_output_power_management(dh);
        }

        let workspace_state =
            if optional_global_enabled(behavior.wayland_enable_workspace, "JWM_ENABLE_WORKSPACE") {
                // ext-workspace-v1 – workspace/tag state for taskbars (Waybar etc.).
                Some(
                    crate::backend::wayland_udev::workspace_protocol::init_workspace_protocol(
                        dh,
                        cfg.tags_length(),
                    ),
                )
            } else {
                None
            };

        crate::backend::wayland_udev::remote_keyboard::init(dh);
        crate::backend::wayland_udev::remote_pointer::init(dh);
        crate::backend::wayland_udev::remote_control::init(dh);
        crate::backend::wayland_udev::remote_popup::init(dh);
        crate::backend::wayland_udev::remote_text::init(dh);
        let image_capture_pending = if frame_capture_supported
            && optional_global_enabled(
                behavior.wayland_enable_image_copy_capture,
                "JWM_ENABLE_IMAGE_COPY_CAPTURE",
            ) {
            #[cfg(feature = "backend-wayland-udev")]
            crate::backend::wayland_udev::remote_desktop::init(dh);
            // ext-image-copy-capture-v1 – modern screen capture (replaces wlr-screencopy).
            Some(crate::backend::wayland_udev::image_copy_capture::init_image_copy_capture(dh))
        } else {
            None
        };

        let gamma_owners = if optional_global_enabled(
            behavior.wayland_enable_gamma_control,
            "JWM_ENABLE_GAMMA_CONTROL",
        ) {
            // wlr-gamma-control-unstable-v1 – night light (gammastep/wlsunset).
            Some(crate::backend::wayland_udev::gamma_control::init_gamma_control(dh))
        } else {
            None
        };

        let foreign_toplevel_mgmt = if optional_global_enabled(
            behavior.wayland_enable_foreign_toplevel_management,
            "JWM_ENABLE_FOREIGN_TOPLEVEL_MANAGEMENT",
        ) {
            // wlr-foreign-toplevel-management-unstable-v1 – taskbar window control.
            Some(crate::backend::wayland_udev::foreign_toplevel_management::init_foreign_toplevel_management(dh))
        } else {
            None
        };

        if optional_global_enabled(
            behavior.wayland_enable_virtual_pointer,
            "JWM_ENABLE_VIRTUAL_POINTER",
        ) {
            // wlr-virtual-pointer-unstable-v1 – remote desktop pointer injection.
            crate::backend::wayland_udev::virtual_pointer::init_virtual_pointer_manager(dh);
        }

        if !env_flag("JWM_OPTIONAL_GLOBALS") {
            info!(
                "[udev/wayland] optional globals are config-gated; set behavior.wayland_enable_* or JWM_OPTIONAL_GLOBALS=1 to enable all"
            );
        }

        // Optional but very useful for toolkit compatibility.
        let output_manager_state = OutputManagerState::new_with_xdg_output::<JwmWaylandState>(dh);

        // IME / text input support – required for Chinese / Japanese / Korean input.
        TextInputManagerState::new::<JwmWaylandState>(dh);
        // Privileged globals (input injection, clipboard monitoring, session
        // lock, minting security contexts) are hidden from sandboxed clients:
        // advertising wp_security_context promises that isolation.
        InputMethodManagerState::new::<JwmWaylandState, _>(dh, client_is_unsandboxed);
        VirtualKeyboardManagerState::new::<JwmWaylandState, _>(dh, client_is_unsandboxed);

        // --- SOTA protocols ---
        let pointer_constraints_state = PointerConstraintsState::new::<JwmWaylandState>(dh);
        let relative_pointer_state = RelativePointerManagerState::new::<JwmWaylandState>(dh);
        let session_lock_state =
            SessionLockManagerState::new::<JwmWaylandState, _>(dh, client_is_unsandboxed);
        let idle_inhibit_state = IdleInhibitManagerState::new::<JwmWaylandState>(dh);
        let idle_notifier_state = IdleNotifierState::<JwmWaylandState>::new(&dh, handle.clone());
        let fractional_scale_state = FractionalScaleManagerState::new::<JwmWaylandState>(dh);
        let cursor_shape_state = CursorShapeManagerState::new::<JwmWaylandState>(dh);
        let presentation_state =
            PresentationState::new::<JwmWaylandState>(dh, libc::CLOCK_MONOTONIC as u32);
        // The same backend capability currently selects the real DRM/KMS
        // frame pipeline. Nested winit/X11 loops neither fulfill capture nor
        // provide submission-bound presentation evidence. Remove the global
        // before dispatch, rather than advertise a protocol that never replies.
        // Owned protocol tests may explicitly register their own implementation.
        if !frame_capture_supported {
            dh.remove_global::<JwmWaylandState>(presentation_state.global());
        }
        let pointer_gestures_state = PointerGesturesState::new::<JwmWaylandState>(dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<JwmWaylandState>(dh);
        let content_type_state = ContentTypeState::new::<JwmWaylandState>(dh);
        let alpha_modifier_state = AlphaModifierState::new::<JwmWaylandState>(dh);
        // Every window's title and app_id, the same stream the
        // wlr-foreign-toplevel filter keeps from sandboxes.
        let foreign_toplevel_list_state =
            ForeignToplevelListState::new_with_filter::<JwmWaylandState>(dh, client_is_unsandboxed);
        let tablet_manager_state = TabletManagerState::new::<JwmWaylandState>(dh);
        // Use unmanaged mode for commit-pacing protocols. Smithay's managed
        // mode installs pre-commit blockers; without deeper transaction
        // scheduling integration those blockers can deadlock Vulkan/wgpu
        // clients that chain wp-fifo and wp-commit-timing commits.
        let fifo_state = FifoManagerState::unmanaged::<JwmWaylandState>(dh);
        let keyboard_shortcuts_inhibit_state =
            KeyboardShortcutsInhibitState::new::<JwmWaylandState>(dh);
        // A sandboxed client must not mint a nested context of its own.
        let security_context_state =
            SecurityContextState::new::<JwmWaylandState, _>(dh, client_is_unsandboxed);
        let commit_timing_state = CommitTimingManagerState::unmanaged::<JwmWaylandState>(dh);
        let xdg_dialog_state = XdgDialogState::new::<JwmWaylandState>(dh);
        let xdg_foreign_state = XdgForeignState::new::<JwmWaylandState>(dh);
        let xdg_system_bell_state = XdgSystemBellState::new::<JwmWaylandState>(dh);
        let pointer_warp_state = PointerWarpManager::new::<JwmWaylandState>(dh);
        let xwayland_keyboard_grab_state = XWaylandKeyboardGrabState::new::<JwmWaylandState>(dh);
        XdgToplevelIconManager::new::<JwmWaylandState>(dh);
        XdgToplevelTagManager::new::<JwmWaylandState>(dh);
        let data_control_state = DataControlState::new::<JwmWaylandState, _>(
            dh,
            Some(&primary_selection_state),
            client_is_unsandboxed,
        );
        let ext_data_control_state = ExtDataControlState::new::<JwmWaylandState, _>(
            dh,
            Some(&primary_selection_state),
            client_is_unsandboxed,
        );
        let kde_decoration_state = KdeDecorationState::new::<JwmWaylandState>(dh, KdeMode::Server);
        // ext-background-effect-v1: advertise the global so clients can request
        // background blur regions. The region is stored per-surface in
        // BackgroundEffectSurfaceCachedState; the GL compositor's frosted-glass
        // system can read it during rendering. GlobalId may be dropped — the
        // global persists in the Display.
        BackgroundEffectState::new::<JwmWaylandState>(dh);

        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(dh, seat_name);
        seat.add_pointer();
        seat.add_keyboard(XkbConfig::default(), 200, 25)?;
        seat.add_touch();

        Ok((
            Self {
                display_handle: dh.clone(),
                clipboard_captured: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                clipboard_capture_generation: 0,
                clipboard_delivered_generation: 0,
                clipboard_offered: None,
                clipboard_pending: None,
                clipboard_notifier: None,
                loop_handle: handle.clone(),
                pending_events,
                compositor_dead_windows: Vec::new(),

                pointer_location: (0.0, 0.0).into(),
                pointer_image: smithay::input::pointer::CursorImageStatus::default_named(),
                pending_pointer_warp: None,
                needs_redraw: true,
                idle_frame_callbacks: IdleFrameCallbacks::default(),
                scanout_hint: None,
                scanout_repaint: None,
                dnd_icon: None,

                output_manager_state,
                compositor_state,
                shm_state,
                data_device_state,
                primary_selection_state,
                seat_state,
                seat,
                xdg_shell_state,
                xdg_decoration_state,
                viewporter_state,

                dmabuf_state,
                dmabuf_global: None,
                #[cfg(test)]
                reject_test_dmabuf_import: false,
                dmabuf_main_device: None,
                dmabuf_render_formats: Vec::new(),

                layer_shell_state,
                xdg_activation_state,

                pointer_constraints_state,
                relative_pointer_state,
                session_lock_state,
                idle_inhibit_state,
                idle_notifier_state,
                fractional_scale_state,
                cursor_shape_state,
                presentation_state,
                presentation_generation: Some(1),
                pointer_gestures_state,
                single_pixel_buffer_state,
                content_type_state,
                alpha_modifier_state,
                foreign_toplevel_list_state,
                tablet_manager_state,
                fifo_state,
                keyboard_shortcuts_inhibit_state,
                security_context_state,
                commit_timing_state,
                xdg_dialog_state,
                xdg_foreign_state,
                xdg_system_bell_state,
                pointer_warp_state,
                xwayland_keyboard_grab_state,
                drm_syncobj_state: None,
                data_control_state,
                ext_data_control_state,
                kde_decoration_state,

                idle_inhibiting_surfaces: HashMap::new(),
                last_input: std::time::Instant::now(),
                #[cfg(feature = "backend-wayland-udev")]
                pending_pointer_dispatch: None,
                session_lock_supported: true,
                session_locked: false,
                session_lock_epoch: 0,
                virtual_input_blocked: false,
                monitor_shades: Vec::new(),
                lock_surfaces: HashMap::new(),
                pending_session_lock: None,
                active_session_lock: None,
                foreign_toplevel_handles: HashMap::new(),
                scroll_routes: crate::backend::scroll::ScrollRoutes::default(),
                gesture_swipe: GestureSwipeTracker::default(),
                gesture_swipe_device: None,
                gesture_swipe_id: 0,
                gesture_pinch_device: None,
                gesture_pinch_scale: 1.0,
                gesture_hold_device: None,

                xwayland_shell_state,
                x11_wm: None,
                x11_environment: None,
                #[cfg(feature = "backend-wayland-udev")]
                x11_feedback: None,
                xwm_desktop: Default::default(),
                x11_surface_to_window: HashMap::new(),
                x11_surfaces: HashMap::new(),
                x11_shapes: HashMap::new(),
                pending_x11_wl_surfaces: HashMap::new(),
                x11_wl_surfaces: HashMap::new(),
                active_toplevel: None,
                x11_keyboard_focus: None,
                pending_x11_keyboard_focus: None,
                layer_keyboard_restore: HashMap::new(),

                outputs: Vec::new(),
                #[cfg(any(feature = "backend-wayland-udev", test))]
                output_power: Default::default(),
                protocol_bind_counts: HashMap::new(),
                pending_output_acks: std::collections::VecDeque::new(),
                soft_disabled_outputs: HashSet::new(),
                last_output_management_rejection: None,
                gamma_sizes: HashMap::new(),
                next_window_raw: 1,
                toplevels: HashMap::new(),
                layer_surfaces: HashMap::new(),
                surface_to_window: HashMap::new(),
                surface_commit_epochs: HashMap::new(),

                pending_initial_configure: HashSet::new(),
                pending_xdg_pings: HashSet::new(),
                xdg_size_hints: HashMap::new(),
                initial_dialog_buffer_reported: HashSet::new(),
                pending_size_reconfigure: HashMap::new(),

                popups: HashMap::new(),
                popup_order: Vec::new(),
                popup_manager: PopupManager::default(),
                active_popup_grab: None,
                recent_popup_keys: RecentPopupKeys::default(),
                popup_click: None,

                im_popups: Vec::new(),
                ime_pointer_regions: Mutex::new(Vec::new()),
                ime_pressed_buttons: HashSet::new(),
                virtual_keyboards: HashMap::new(),
                ime_keys: HashMap::new(),
                im_client_id: None,
                #[cfg(feature = "backend-wayland-udev")]
                im_popup_class: String::new(),
                im_popup_warned: Mutex::new(HashSet::new()),

                popup_grab_toplevel: None,
                popup_grab_prev_kbd_focus: None,

                output_rects: Vec::new(),

                window_geometry: HashMap::new(),
                terminal_exit_visual: None,
                window_stack: Vec::new(),

                mapped_windows: HashSet::new(),
                manager_unmapped_windows: HashSet::new(),
                withdrawn_native_windows: HashMap::new(),
                window_title: HashMap::new(),
                window_app_id: HashMap::new(),
                window_activation_app_id: HashMap::new(),
                window_is_fullscreen: HashMap::new(),
                window_maximized: HashMap::new(),
                xdg_minimized: HashSet::new(),
                xdg_state_reply_owed: HashSet::new(),
                window_type_overrides: HashMap::new(),

                window_layer_info: HashMap::new(),

                native_colors: Default::default(),
                window_border_color: HashMap::new(),

                screencopy_pending,
                tearing_hints,

                workspace_state,

                image_capture_pending,
                toplevel_capture_sessions: HashMap::new(),
                toplevel_capture_authorities: Default::default(),
                #[cfg(feature = "backend-wayland-udev")]
                remote_desktop: Default::default(),
                remote_control: Default::default(),
                viewer_handoff: Default::default(),
                #[cfg(feature = "backend-wayland-udev")]
                owner_location: Default::default(),
                remote_popup: Default::default(),
                remote_text: Default::default(),
                remote_keyboard: Default::default(),
                remote_pointer: Default::default(),

                capture_counters: Arc::new(Mutex::new(CaptureCounters::default())),

                foreign_toplevel_mgmt,

                color_manager,

                output_management,

                gamma_owners,

                client_flush_tx: flush_tx,
                client_flush_pending: flush_pending,
            },
            socket_name,
        ))
    }
    fn ensure_initial_configure_fallback(&mut self, win: WindowId) {
        // The ordinary WindowOps::configure path removes this token. A
        // one-shot fallback that fires afterwards is therefore a constant-time
        // no-op instead of a perpetual scan over every surface.
        if !claim_initial_configure_fallback(&mut self.pending_initial_configure, win) {
            return;
        }

        let Some(toplevel) = self.toplevels.get(&win).cloned() else {
            return;
        };
        if !toplevel.is_initial_configure_sent() {
            self.send_initial_toplevel_size(win, &toplevel);
        }
    }

    fn send_initial_toplevel_size(&mut self, win: WindowId, toplevel: &ToplevelSurface) {
        self.xdg_state_reply_owed.remove(&win);
        let (w, h) = self
            .window_geometry
            .get(&win)
            .map(|g| (g.w, g.h))
            .unwrap_or((800, 600));
        // Decide before `with_pending_state`: it holds this surface's state
        // mutex for the closure, and `is_dialog_like_toplevel` reads the
        // parent through the same non-reentrant mutex. WindowOps::configure
        // hoists the same check for the same reason.
        let choose_natural_size = self.is_dialog_like_toplevel(win) && w == 800 && h == 600;
        let tiled = self.should_advertise_tiled(win);
        toplevel.with_pending_state(|s| {
            if choose_natural_size {
                s.size = None;
                Self::set_toplevel_tiled_state(s, false);
            } else {
                s.size = Some((w as i32, h as i32).into());
                Self::set_toplevel_tiled_state(s, tiled);
            }
        });
        let _ = toplevel.send_configure();
        self.needs_redraw = true;
    }

    pub(crate) fn enforce_toplevel_configure_size(&mut self, win: WindowId, surface: &WlSurface) {
        if self.is_dialog_like_toplevel(win) {
            self.pending_size_reconfigure.remove(&win);
            return;
        }

        let Some(expected) = self.window_geometry.get(&win).copied() else {
            self.pending_size_reconfigure.remove(&win);
            return;
        };
        let Some(committed) = self.surface_window_geometry_rect(surface) else {
            return;
        };

        let expected_size = (expected.w.max(1), expected.h.max(1));
        let committed_size = (
            committed.size.w.max(1) as u32,
            committed.size.h.max(1) as u32,
        );

        let close_enough = committed_size.0.abs_diff(expected_size.0) <= 4
            && committed_size.1.abs_diff(expected_size.1) <= 4;
        if committed_size == expected_size || close_enough {
            self.pending_size_reconfigure.remove(&win);
            return;
        }

        if let Some((pending_size, last_sent)) = self.pending_size_reconfigure.get(&win).copied() {
            if pending_size == expected_size && last_sent.elapsed() < Duration::from_millis(100) {
                return;
            }
        }

        let Some(toplevel) = self.toplevels.get(&win).cloned() else {
            return;
        };

        let tiled = self.should_advertise_tiled(win);
        toplevel.with_pending_state(|state| {
            state.size = Some((expected_size.0 as i32, expected_size.1 as i32).into());
            Self::set_toplevel_tiled_state(state, tiled);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        } else {
            toplevel.send_configure();
        }
        self.pending_size_reconfigure
            .insert(win, (expected_size, Instant::now()));
        self.send_surface_frame_callbacks_now(surface);
        self.needs_redraw = true;
        debug!(
            "[udev/wayland] reconfigure size mismatch win={win:?} committed={}x{} expected={}x{}",
            committed_size.0, committed_size.1, expected_size.0, expected_size.1
        );
    }

    fn send_surface_frame_callbacks_now(&mut self, surface: &WlSurface) {
        let now = frame_callback_timestamp(frame_callback_time());

        with_surface_tree_downward(
            surface,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |surface, states, _| {
                self.idle_frame_callbacks.pending.remove(&surface.id());
                let mut cached = states.cached_state.get::<SurfaceAttributes>();
                for callback in cached.current().frame_callbacks.drain(..) {
                    callback.done(now);
                }
            },
            |_, _, _| true,
        );
    }

    /// Policy places windows in unscaled mode coordinates. Use the live
    /// output's own location and mode, even when the enabled rectangle list
    /// omits a disabled head or has not yet been republished after hotplug.
    fn preferred_scale_for_window(&self, win: Option<WindowId>) -> f64 {
        let center = win.and_then(|win| self.window_geometry.get(&win)).map(|g| {
            Point::<i32, Logical>::from((
                g.x.saturating_add_unsigned(g.w / 2),
                g.y.saturating_add_unsigned(g.h / 2),
            ))
        });
        let mut first = None;
        for output in self.outputs.iter().filter(|out| self.output_enabled(out)) {
            let Some(mode) = output.current_mode() else {
                continue;
            };
            first.get_or_insert(output);
            let size = output.current_transform().transform_size(mode.size);
            let rect = Rectangle::new(output.current_location(), (size.w, size.h).into());
            if center.is_some_and(|point| rect.contains(point)) {
                return output.current_scale().fractional_scale();
            }
        }
        first.map_or(1.0, |output| output.current_scale().fractional_scale())
    }

    fn refresh_window_scale(&self, win: WindowId) {
        if !self.toplevels.contains_key(&win) && !self.layer_surfaces.contains_key(&win) {
            return;
        }
        let Some(root) = self.surface_for_window(win) else {
            return;
        };
        let scale = self.preferred_scale_for_window(Some(win));
        let update = |surface: &WlSurface| {
            with_surface_tree_downward(
                surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |_, states, _| with_fractional_scale(states, |fs| fs.set_preferred_scale(scale)),
                |_, _, _| true,
            );
        };
        update(&root);
        for popup in self.popups.values() {
            if self.popup_root_toplevel(popup, 0) == Some(win) {
                update(popup.wl_surface());
            }
        }
    }

    /// Replace the monitor-lock shades that input routing honours.
    ///
    /// Called with the same list the compositor draws. A client that held
    /// hover focus when its output was shaded would otherwise keep it until
    /// the pointer next moves, and scrolling does not move the pointer, so
    /// that focus is dropped at once.
    // Only the DRM/KMS backend pushes monitor-lock shades; the nested build
    // compiles this module through `backend::wayland::state` without a caller.
    #[allow(dead_code)]
    pub(crate) fn set_monitor_shades(&mut self, shades: &[crate::backend::api::MonitorShade]) {
        crate::backend::wayland_udev::image_copy_capture::set_toplevel_capture_block(
            self,
            crate::backend::wayland_udev::image_copy_capture::CAPTURE_BLOCK_MONITOR_LOCK,
            !shades.is_empty(),
        );
        let next: Vec<_> = shades
            .iter()
            .filter(|shade| shade.width > 0 && shade.height > 0)
            .map(|shade| {
                Rectangle::new(
                    (shade.x, shade.y).into(),
                    (shade.width, shade.height).into(),
                )
            })
            .collect();
        if next != self.monitor_shades {
            self.cancel_popup_click();
            self.monitor_shades = next;
            self.invalidate_presentation_generation();
        }
        if self.session_locked || !self.point_in_monitor_shade(self.pointer_location) {
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            let location = self.pointer_location;
            crate::backend::wayland_scroll::motion(
                &pointer,
                self,
                None,
                &smithay::input::pointer::MotionEvent {
                    location,
                    serial: SCOUNTER.next_serial(),
                    time: smithay::backend::input::InputTime::from_millis(0),
                },
            );
            pointer.frame(self);
        }
    }

    /// Whether `location` lies on an output hidden by a monitor-lock shade.
    /// Whether `surface` belongs to a window shown only behind monitor-lock
    /// shades. The window manager keeps keyboard focus off locked monitors;
    /// this is the input side's own check for anything typed at one anyway.
    pub(crate) fn surface_is_behind_monitor_shade(&self, surface: &WlSurface) -> bool {
        if self.monitor_shades.is_empty() {
            return false;
        }
        let Some(geometry) = self
            .committed_surface_window(surface)
            .and_then(|win| self.window_geometry.get(&win))
        else {
            return false;
        };
        let window = Rectangle::new(
            (geometry.x, geometry.y).into(),
            (geometry.w as i32, geometry.h as i32).into(),
        );
        let mut shown = self
            .output_rects
            .iter()
            .filter_map(|output| output.intersection(window))
            .peekable();
        shown.peek().is_some()
            && shown.all(|part| {
                self.monitor_shades
                    .iter()
                    .any(|shade| shade.contains_rect(part))
            })
    }

    /// Output membership includes clients behind opaque shields. Park their
    /// idle timers without consuming callbacks. Unlock forces a fresh frame.
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) fn idle_callback_allowed(
        &self,
        surface: &Weak<WlSurface>,
        output_name: &str,
        output: Rectangle<i32, Logical>,
    ) -> bool {
        if self.session_locked {
            // The external locker is above the shield and may animate.
            let Some(lock) = self.lock_surfaces.get(output_name).filter(|l| l.alive()) else {
                return false;
            };
            let Ok(mut root) = surface.upgrade() else {
                return false;
            };
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            return lock.wl_surface() == &root;
        }
        !self.idle_frame_callbacks.builtin_locked
            && !self
                .monitor_shades
                .iter()
                .any(|shade| shade.contains_rect(output))
    }

    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) fn output_has_monitor_shade(&self, output: Rectangle<i32, Logical>) -> bool {
        self.monitor_shades
            .iter()
            .any(|shade| shade.overlaps(output))
    }

    #[cfg(any(feature = "backend-wayland-udev", feature = "backend-wayland-nested"))]
    pub(crate) fn any_output_locked(&self) -> bool {
        self.session_locked || !self.monitor_shades.is_empty()
    }

    pub(crate) fn point_in_monitor_shade(&self, location: Point<f64, Logical>) -> bool {
        self.monitor_shades
            .iter()
            .any(|shade| shade.to_f64().contains(location))
    }

    pub fn surface_under(
        &self,
        location: Point<f64, Logical>,
    ) -> Option<(Option<WindowId>, WlSurface, Point<f64, Logical>)> {
        let hit = self.seat_hit(location);
        let (surface, origin) = hit.focus?;
        Some((hit.window.or(hit.popup_parent), surface, origin))
    }

    pub(crate) fn seat_hit(&self, location: Point<f64, Logical>) -> SeatHit {
        if self.session_locked {
            for output in self.outputs.iter().filter(|out| self.output_enabled(out)) {
                let Some(mode) = output.current_mode() else {
                    continue;
                };
                let logical_size = output_logical_size(
                    mode.size,
                    output.current_scale().fractional_scale(),
                    output.current_transform(),
                );
                let rect = Rectangle::<i32, Logical>::new(output.current_location(), logical_size);
                if rect.to_f64().contains(location) {
                    if let Some(lock_surface) = self.lock_surfaces.get(&output.name()) {
                        // Crashed locker: surface may still be keyed but dead.
                        // Keep the session locked (no passthrough to apps) and
                        // wait for a replacement locker / PAM UI.
                        if !lock_surface.alive() {
                            return SeatHit::default();
                        }
                        let origin: Point<f64, Logical> =
                            (rect.loc.x as f64, rect.loc.y as f64).into();
                        if let Some((surface, surf_loc)) = under_from_surface_tree(
                            lock_surface.wl_surface(),
                            location,
                            rect.loc,
                            WindowSurfaceType::ALL,
                        ) {
                            return SeatHit::surface(None, surface, surf_loc.to_f64());
                        }
                        return SeatHit::surface(None, lock_surface.wl_surface().clone(), origin);
                    }
                    return SeatHit::default();
                }
            }

            return SeatHit::default();
        }

        // Nothing under a monitor-lock shade may receive input; see
        // `monitor_shades`.
        if self.point_in_monitor_shade(location) {
            return SeatHit::default();
        }

        // Test interactivity in paint order. Desktop widgets live on the
        // bottom layer, below ordinary clients but above the wallpaper.
        let layer_hit = |layers: &[Layer]| {
            for output in &self.outputs {
                if !self.soft_disabled_outputs.is_empty()
                    && self.soft_disabled_outputs.contains(&output.name())
                {
                    continue;
                }
                let Some(rect) = super::layer::seat_bounds(output) else {
                    continue;
                };
                let scale = output.current_scale().fractional_scale();
                if !rect.to_f64().contains(location) {
                    continue;
                }

                let map = layer_map_for_output(output);
                // LayerMap geometry is output-local; pointer events and the
                // returned surface origin are desktop-global.
                let output_origin = output.current_location().to_f64();
                let local_location = location - output_origin;

                // A painter's bounding box is not the client's input region.
                // A transparent or deliberately input-empty surface must not
                // block the next layer or the managed windows underneath it.
                for &layer in layers {
                    for ls in map.layers_on(layer).rev() {
                        let Some(placement) = super::layer::placement(&map, ls, scale) else {
                            continue;
                        };
                        let local = placement.local(local_location, scale);
                        if let Some((surface, child_offset)) =
                            ls.surface_under(local, WindowSurfaceType::ALL)
                        {
                            // Smithay subtracts the focus origin from the seat
                            // position, including during an implicit click grab.
                            let child = local - child_offset.to_f64();
                            return Some(SeatHit::surface(None, surface, location - child));
                        }
                    }
                }
            }

            None
        };
        if let Some(hit) = layer_hit(&[Layer::Overlay, Layer::Top]) {
            return hit;
        }
        for win in self.window_stack.iter().rev() {
            if self.layer_surfaces.contains_key(win)
                || !self.mapped_windows.contains(win)
                || self.terminal_exit_visual.is_some_and(|(id, _)| id == *win)
            {
                continue;
            }
            // Match the scene: a menu can extend past its parent but stays
            // below any higher application. Its input holes reveal the next
            // menu or surface in the same top-to-bottom walk.
            for (popup, rect) in self.front_popups_for_toplevel(*win) {
                if !rect.to_f64().contains(location) {
                    continue;
                }
                let origin = self.popup_buffer_origin(popup, rect);
                if let Some((surface, offset)) =
                    under_from_surface_tree(popup, location, origin, WindowSurfaceType::ALL)
                {
                    return SeatHit {
                        window: None,
                        popup_parent: Some(*win),
                        focus: Some((surface, offset.to_f64())),
                    };
                }
            }
            let Some(geo) = self.window_geometry.get(win) else {
                continue;
            };
            // Hit test includes border area so clicks on the border count as
            // clicking the window. `geo` stores the content-area origin
            // (x = original_x + bw), so expand outward by `border`.
            let bw = geo.border as f64;
            let x0 = geo.x as f64 - bw;
            let y0 = geo.y as f64 - bw;
            let x1 = geo.x as f64 + geo.w as f64 + bw;
            let y1 = geo.y as f64 + geo.h as f64 + bw;
            if location.x >= x0 && location.y >= y0 && location.x < x1 && location.y < y1 {
                let origin = self
                    .toplevel_buffer_origin(*win)
                    .unwrap_or((geo.x, geo.y).into());
                // For X11 windows, descend into subsurfaces so DnD enter/motion/drop
                // target the correct child surface (xdnd drop targeting).
                if let Some(x11) = self.x11_surfaces.get(win) {
                    if !self.shape_accepts_input(*win, location - origin.to_f64()) {
                        continue;
                    }
                    if let Some((surface, surf_loc)) =
                        x11.surface_under(location, origin, WindowSurfaceType::ALL)
                    {
                        return SeatHit::surface(Some(*win), surface, surf_loc.to_f64());
                    }
                }
                if let Some(surface) = self.surface_for_window(*win) {
                    if let Some((under_surface, surf_loc)) =
                        under_from_surface_tree(&surface, location, origin, WindowSurfaceType::ALL)
                    {
                        return SeatHit::surface(Some(*win), under_surface, surf_loc.to_f64());
                    }
                    // For native content a miss includes explicit input holes, empty
                    // regions and missing buffers. Only the server-side border
                    // belongs to JWM. XWayland already checked its X11 SHAPE
                    // masks above, including legacy WL_SURFACE_ID associations.
                    let on_border = location.x < x0 + bw
                        || location.x >= x1 - bw
                        || location.y < y0 + bw
                        || location.y >= y1 - bw;
                    if on_border || self.x11_surfaces.contains_key(win) {
                        return SeatHit::surface(Some(*win), surface, origin.to_f64());
                    }
                }
            }
        }

        layer_hit(&[Layer::Bottom]).unwrap_or_default()
    }

    pub fn popup_surface_under(
        &self,
        location: Point<f64, Logical>,
    ) -> Option<(WindowId, WlSurface, Point<f64, Logical>)> {
        let hit = self.seat_hit(location);
        let parent = hit.popup_parent?;
        let (surface, origin) = hit.focus?;
        Some((parent, surface, origin))
    }

    fn constraint_owner_active(&self, surface: &WlSurface) -> bool {
        !self.session_locked
            && self
                .surface_to_window
                .get(&surface.id())
                .is_some_and(|&win| self.active_toplevel == Some(win))
    }

    fn sync_stationary_constraint(&self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        let eligible = self.constraint_owner_active(surface);
        let needs_enter = with_pointer_constraint(surface, pointer, |constraint| {
            let Some(constraint) = constraint else {
                return false;
            };
            if !eligible {
                constraint.deactivate();
                return false;
            }
            !constraint.is_active()
        });
        // As for confinement below, hit-test only after dropping the lock.
        if needs_enter
            && let Some((_, hit, origin)) = self.surface_under(self.pointer_location)
            && hit == *surface
        {
            self.activate_focused_constraint(surface, pointer, self.pointer_location - origin);
        }
    }

    /// Smithay deactivates constraints on leave. A persistent constraint
    /// becomes eligible again when the pointer returns to the active client,
    /// including a stationary return after a WM grab. One-shot constraints
    /// have already been removed by Smithay at this point.
    pub(crate) fn activate_focused_constraint(
        &self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        local: Point<f64, Logical>,
    ) {
        if !self.constraint_owner_active(surface) {
            return;
        }
        with_pointer_constraint(surface, pointer, |constraint| {
            if let Some(constraint) = constraint
                && !constraint.is_active()
                && constraint
                    .region()
                    .is_none_or(|r| r.contains(local.to_i32_floor()))
            {
                constraint.activate();
            }
        });
    }

    pub fn constrain_pointer_location(
        &self,
        current: Point<f64, Logical>,
        proposed: Point<f64, Logical>,
        pointer: &PointerHandle<Self>,
    ) -> Point<f64, Logical> {
        let Some(surface) = pointer.current_focus() else {
            return proposed;
        };
        // Smithay holds the surface state lock in with_pointer_constraint.
        // Hit-testing the same tree there would acquire that lock again.
        let locked = with_pointer_constraint(&surface, pointer, |constraint| {
            constraint
                .filter(|c| c.is_active())
                .map(|c| matches!(&*c, PointerConstraint::Locked(_)))
        });
        match locked {
            None => return proposed,
            Some(true) => return current,
            Some(false) => {}
        }
        // Confinement is the intersection of the requested region and
        // the actual input region, including holes and subsurfaces.
        let Some((_, hit, origin)) = self.surface_under(proposed) else {
            return current;
        };
        if hit != surface {
            return current;
        }
        with_pointer_constraint(&surface, pointer, |constraint| {
            if let Some(c) = constraint
                && let Some(region) = c.region()
                && !region.contains((proposed - origin).to_i32_floor())
            {
                current
            } else {
                proposed
            }
        })
    }

    fn popup_committed_geometry(popup: &PopupSurface) -> Option<Rectangle<i32, Logical>> {
        popup.with_committed_state(|s| s.map(|st| st.geometry))
    }

    fn popup_root_toplevel(&self, popup: &PopupSurface, depth: u8) -> Option<WindowId> {
        if depth > 16 {
            return None;
        }
        let parent = popup.get_parent_surface()?;
        let parent_id = parent.id();

        if let Some(win) = self.surface_to_window.get(&parent_id).copied() {
            return Some(win);
        }

        let parent_popup = self.popups.get(&parent_id)?;
        self.popup_root_toplevel(parent_popup, depth.saturating_add(1))
    }

    fn popup_global_origin(&self, popup: &PopupSurface, depth: u8) -> Option<Point<i32, Logical>> {
        if depth > 16 {
            return None;
        }
        let geo = Self::popup_committed_geometry(popup)?;

        let parent = popup.get_parent_surface()?;
        let parent_id = parent.id();

        if let Some(win) = self.surface_to_window.get(&parent_id).copied() {
            let parent_geo = self.window_geometry.get(&win)?;
            return Some(Point::from((parent_geo.x, parent_geo.y)) + geo.loc);
        }

        let parent_popup = self.popups.get(&parent_id)?;
        let parent_origin = self.popup_global_origin(parent_popup, depth.saturating_add(1))?;
        Some(parent_origin + geo.loc)
    }

    pub fn dismiss_popups_for_toplevel(&mut self, win: WindowId) {
        if self.popup_grab_toplevel == Some(win)
            && let Some(grab) = self.active_popup_grab.as_mut()
        {
            // PopupManager dismisses the tree in reverse nesting order.
            grab.ungrab(PopupUngrabStrategy::All);
            return;
        }
        // Send popup_done for all popups that belong to this toplevel grab.
        // Clients will unmap/destroy them asynchronously.
        let ids: Vec<ObjectId> = self
            .popup_order
            .iter()
            .filter(|id| {
                self.popups
                    .get(*id)
                    .is_some_and(|p| self.popup_root_toplevel(p, 0) == Some(win))
            })
            .cloned()
            .collect();

        for id in ids.into_iter().rev() {
            if let Some(popup) = self.popups.get(&id) {
                popup.send_popup_done();
            }
        }
    }

    fn unconstrain_popup(&mut self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        let Some(win) = self.surface_to_window.get(&root.id()).copied() else {
            return;
        };

        let Some(window_geo) = self.window_geometry.get(&win).copied() else {
            return;
        };
        let window_rect: Rectangle<i32, Logical> = Rectangle::new(
            (window_geo.x, window_geo.y).into(),
            (window_geo.w as i32, window_geo.h as i32).into(),
        );

        let Some(mut outputs_geo) = self.output_rects.first().copied() else {
            return;
        };

        // Prefer constraining to the output that contains the parent toplevel (or pointer).
        // Falling back to the union of all outputs keeps behavior reasonable even if we can't
        // determine a best output.
        let best_output = {
            let window_center: Point<i32, Logical> = (
                window_geo.x + (window_geo.w as i32 / 2),
                window_geo.y + (window_geo.h as i32 / 2),
            )
                .into();

            let pointer: Point<i32, Logical> = (
                self.pointer_location.x.round() as i32,
                self.pointer_location.y.round() as i32,
            )
                .into();

            fn contains(rect: &Rectangle<i32, Logical>, p: Point<i32, Logical>) -> bool {
                p.x >= rect.loc.x
                    && p.y >= rect.loc.y
                    && p.x < rect.loc.x + rect.size.w
                    && p.y < rect.loc.y + rect.size.h
            }

            fn overlap_area(a: Rectangle<i32, Logical>, b: Rectangle<i32, Logical>) -> i64 {
                let x0 = a.loc.x.max(b.loc.x);
                let y0 = a.loc.y.max(b.loc.y);
                let x1 = (a.loc.x + a.size.w).min(b.loc.x + b.size.w);
                let y1 = (a.loc.y + a.size.h).min(b.loc.y + b.size.h);
                let w = (x1 - x0).max(0) as i64;
                let h = (y1 - y0).max(0) as i64;
                w * h
            }

            // 1) contains window center
            self.output_rects
                .iter()
                .find(|r| contains(r, window_center))
                .copied()
                // 2) contains pointer
                .or_else(|| {
                    self.output_rects
                        .iter()
                        .find(|r| contains(r, pointer))
                        .copied()
                })
                // 3) max overlap with parent window rect
                .or_else(|| {
                    self.output_rects
                        .iter()
                        .copied()
                        .max_by_key(|r| overlap_area(*r, window_rect))
                })
        };

        if let Some(rect) = best_output {
            outputs_geo = rect;
        } else {
            for rect in self.output_rects.iter().skip(1) {
                outputs_geo = outputs_geo.merge(*rect);
            }
        }

        // Target geometry for positioner is relative to the parent's window geometry.
        let mut target = outputs_geo;
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= window_rect.loc;

        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    pub fn reconstrain_popups_for_toplevel(&mut self, win: WindowId) {
        if self.popups.is_empty() {
            return;
        }

        let popups: Vec<PopupSurface> = self
            .popup_order
            .iter()
            .filter_map(|id| {
                let popup = self.popups.get(id)?.clone();
                (self.popup_root_toplevel(&popup, 0) == Some(win)).then_some(popup)
            })
            .collect();

        for popup in popups {
            self.unconstrain_popup(&popup);
            let _ = popup.send_pending_configure();
        }

        self.needs_redraw = true;
    }

    fn popup_placement(&self, popup: &PopupSurface) -> Option<Rectangle<i32, Logical>> {
        let size = Self::popup_committed_geometry(popup)?.size;
        if size.is_empty() {
            return None;
        }
        Some(Rectangle::new(self.popup_global_origin(popup, 0)?, size))
    }

    /// Front to back without allocating a temporary list for every pointer event.
    fn front_popups_for_toplevel(
        &self,
        win: WindowId,
    ) -> impl Iterator<Item = (&WlSurface, Rectangle<i32, Logical>)> {
        self.popup_order.iter().rev().filter_map(move |id| {
            let popup = self.popups.get(id)?;
            if self.popup_root_toplevel(popup, 0) != Some(win) {
                return None;
            }
            Some((popup.wl_surface(), self.popup_placement(popup)?))
        })
    }

    pub fn popup_rects_for_toplevel(
        &self,
        win: WindowId,
    ) -> Vec<(WlSurface, Rectangle<i32, Logical>)> {
        self.front_popups_for_toplevel(win)
            .map(|(surface, rect)| (surface.clone(), rect))
            .collect()
    }

    /// Permit motion between the parent and its menus. A press must land on
    /// an actual input surface in the grabbed chain, including subsurfaces.
    pub(crate) fn update_popup_grab_for_pointer(
        &mut self,
        location: Point<f64, Logical>,
        button: Option<smithay::backend::input::ButtonState>,
    ) {
        use smithay::backend::input::ButtonState;
        let Some(win) = self.popup_grab_toplevel else {
            return;
        };
        if self.session_locked || self.point_in_monitor_shade(location) {
            return;
        }
        let outside = match button {
            None => self
                .popup_grab_area(win)
                .is_some_and(|area| !area.to_f64().contains(location)),
            Some(ButtonState::Pressed) => self.seat_hit(location).popup_parent != Some(win),
            Some(ButtonState::Released) => false,
        };
        if outside {
            self.dismiss_popups_for_toplevel(win);
            self.needs_redraw = true;
        }
    }

    fn popup_grab_area(&self, win: WindowId) -> Option<Rectangle<i32, Logical>> {
        // Define a conservative grab area: union of parent toplevel and all its popups.
        // This approximates the "popup grab" region well enough for toolkits.
        let parent_geo = self.window_geometry.get(&win).copied()?;
        let mut area: Rectangle<i32, Logical> = Rectangle::new(
            (parent_geo.x, parent_geo.y).into(),
            (parent_geo.w as i32, parent_geo.h as i32).into(),
        );

        for (_surf, rect) in self.popup_rects_for_toplevel(win) {
            area = area.merge(rect);
        }

        Some(area)
    }

    fn alloc_window_id(&mut self) -> WindowId {
        let id = WindowId::from_raw(self.next_window_raw);
        self.next_window_raw = self.next_window_raw.wrapping_add(1);
        id
    }

    /// Stable `ext-foreign-toplevel-list` identifier for `win`.
    ///
    /// Protocol limit: non-empty, ≤32 printable ASCII. `jwm-` + 16 hex digits
    /// of the `WindowId` raw value fits (20 chars) and stays unique per window.
    pub(crate) fn foreign_toplevel_identifier(win: WindowId) -> String {
        format!("jwm-{:016x}", win.raw())
    }

    /// Convert smithay's parsed Motif hints into JWM's wire-compatible struct
    /// so `MotifWmHints::decorations_none` keeps matching the X11 backends.
    pub(crate) fn motif_wm_hints_from_smithay(
        hints: &smithay::xwayland::xwm::MwmHints,
    ) -> crate::backend::api::MotifWmHints {
        let mut flags = 0u32;
        let mut functions = 0u32;
        let mut decorations = 0u32;
        let mut input_mode = 0i32;
        let mut status = 0u32;
        if let Some(f) = hints.functions {
            flags |= 1 << 0;
            functions = f.bits();
        }
        if let Some(d) = hints.decorations {
            flags |= 1 << 1;
            decorations = d.bits();
        }
        if let Some(mode) = hints.input_mode {
            flags |= 1 << 2;
            input_mode = mode as u32 as i32;
        }
        if let Some(s) = hints.status {
            flags |= 1 << 3;
            status = s.bits();
        }
        crate::backend::api::MotifWmHints {
            flags,
            functions,
            decorations,
            input_mode,
            status,
        }
    }

    pub(crate) fn push_event(&mut self, ev: BackendEvent) {
        self.pending_events.lock_safe().push_back(ev);
        self.discard_locked_wm_input();
    }

    pub fn try_lookup_toplevel(&mut self, win: WindowId) -> Option<&mut ToplevelSurface> {
        self.toplevels.get_mut(&win)
    }

    pub fn surface_for_window(&self, win: WindowId) -> Option<WlSurface> {
        // Try Wayland toplevel first.
        if let Some(t) = self.toplevels.get(&win) {
            return Some(t.wl_surface().clone());
        }
        if let Some((surface, _)) = self.layer_surfaces.get(&win) {
            return Some(surface.clone());
        }
        // Fall back to X11 surface. Prefer the manually-resolved legacy association
        // (XWayland < 23.1, WL_SURFACE_ID path) before smithay's own accessor, which is
        // only populated for the modern xwayland_shell protocol.
        self.x11_wl_surfaces
            .get(&win)
            .cloned()
            .or_else(|| self.x11_surfaces.get(&win)?.wl_surface())
            .filter(Resource::is_alive)
    }

    #[cfg(feature = "backend-wayland-udev")]
    fn input_method_class(&self, surface: &WlSurface) -> Option<String> {
        let pid = surface
            .client()?
            .get_credentials(&self.display_handle)
            .ok()?
            .pid;
        if pid <= 0 {
            return None;
        }
        let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        Some(executable.file_name()?.to_str()?.to_owned())
    }

    /// Process that owns `win`, for closed-placement ancestry and swallowing.
    ///
    /// XWayland windows use `_NET_WM_PID` via [`X11Surface::pid`] — the
    /// socket credentials of the `wl_surface` would only name the Xwayland
    /// server. Native xdg/layer surfaces take the Wayland client's
    /// `SO_PEERCRED` pid; zero is treated as unknown.
    pub fn get_window_pid(&self, win: WindowId) -> Option<u32> {
        if let Some(x11) = self.x11_surfaces.get(&win) {
            return x11.pid().filter(|&pid| pid != 0);
        }
        let surface = self.surface_for_window(win)?;
        let client = surface.client()?;
        let pid = client.get_credentials(&self.display_handle).ok()?.pid;
        u32::try_from(pid).ok().filter(|&pid| pid != 0)
    }

    pub fn hit_test(
        &self,
        location: Point<f64, Logical>,
    ) -> Option<(WindowId, WlSurface, Point<f64, Logical>)> {
        self.surface_under(location)
            .and_then(|(win, surface, origin)| win.map(|w| (w, surface, origin)))
    }

    /// Parents determine stacking between applications, creation order
    /// determines stacking within a single popup tree.
    pub(crate) fn mapped_popups(
        &self,
    ) -> impl DoubleEndedIterator<Item = (WindowId, &WlSurface, Rectangle<i32, Logical>)> {
        self.popup_order.iter().filter_map(|id| {
            let popup = self.popups.get(id)?;
            let win = self.popup_root_toplevel(popup, 0)?;
            if !self.mapped_windows.contains(&win)
                || self
                    .terminal_exit_visual
                    .is_some_and(|(exiting, _)| exiting == win)
            {
                return None;
            }
            Some((win, popup.wl_surface(), self.popup_placement(popup)?))
        })
    }

    /// Mapped xdg popups in creation order, in desktop coordinates.
    pub fn xdg_popup_positions(&self) -> Vec<(WlSurface, i32, i32, u32, u32)> {
        self.mapped_popups()
            .map(|(_, surface, rect)| {
                (
                    surface.clone(),
                    rect.loc.x,
                    rect.loc.y,
                    rect.size.w as u32,
                    rect.size.h as u32,
                )
            })
            .collect()
    }

    pub fn im_popup_positions(&self) -> Vec<ImPopupAnchor> {
        let mut result = Vec::new();
        // The render paths call this once per frame, so a persistently broken
        // popup must not warn per frame: each (popup surface, failure kind)
        // pair warns the first time it fails and is then held in
        // `im_popup_warned`, which this call's failures replace at the end —
        // a popup that goes away or whose condition clears may warn again on
        // its next failure.
        let mut warned = self.im_popup_warned.lock_safe();
        #[allow(
            clippy::mutable_key_type,
            reason = "ObjectId hashes by stable protocol-object identity; its internal liveness flag is not part of Hash or Eq"
        )]
        let mut failing = HashSet::new();
        for popup in &self.im_popups {
            // Dead popups are pruned in `new_popup`/`dismiss_popup`; skip silently here.
            if !popup.alive() {
                continue;
            }
            let loc = popup.location();
            let cursor_rect = popup.text_input_rectangle();
            let parent = match popup.get_parent() {
                Some(p) => p,
                None => {
                    let key = (popup.wl_surface().id(), ImPopupWarn::NoParent);
                    if ime_popup_warn_due(&warned, &mut failing, key) {
                        log::warn!(
                            "[ime-pos] popup {:?} has no parent",
                            popup.wl_surface().id()
                        );
                    }
                    continue;
                }
            };
            let parent_win = match self.surface_to_window.get(&parent.surface.id()) {
                Some(&w) => w,
                None => {
                    let key = (popup.wl_surface().id(), ImPopupWarn::ParentUnmapped);
                    if ime_popup_warn_due(&warned, &mut failing, key) {
                        log::warn!(
                            "[ime-pos] parent surface {:?} not mapped to a window",
                            parent.surface.id()
                        );
                    }
                    continue;
                }
            };
            let geo = match self.window_geometry.get(&parent_win) {
                Some(g) => g,
                None => {
                    let key = (popup.wl_surface().id(), ImPopupWarn::NoGeometry);
                    if ime_popup_warn_due(&warned, &mut failing, key) {
                        log::warn!("[ime-pos] window {parent_win:?} has no geometry");
                    }
                    continue;
                }
            };
            if !self.mapped_windows.contains(&parent_win)
                || self
                    .terminal_exit_visual
                    .is_some_and(|(win, _)| win == parent_win)
            {
                continue;
            }
            let area = Rectangle::new((geo.x, geo.y).into(), (geo.w as i32, geo.h as i32).into());
            // text-input-v3 cursor coordinates are local to wl_surface, which
            // can include client-side shadows outside the window geometry.
            let origin = self.toplevel_buffer_origin(parent_win).unwrap_or(area.loc);
            let cursor = (
                origin.x.saturating_add(loc.x),
                origin.y.saturating_add(loc.y),
            )
                .into();
            if let Some(anchor) = ImPopupAnchor::new(
                popup.wl_surface(),
                parent_win,
                area,
                cursor,
                cursor_rect.size.h,
            ) {
                result.push(anchor);
            }
        }
        // Retire every warned pair this call did not fail again: gone popups
        // and cleared conditions leave the set, so their next failure warns.
        *warned = failing;
        result
    }
}

impl OutputHandler for JwmWaylandState {
    /// A workspace group can only enter the wl_outputs its client had bound
    /// when it was sent. A taskbar that binds one later (the new global of a
    /// rebuilt output, or its outputs after its workspace manager) is sent
    /// the missing `output_enter` now, once policy has published monitors.
    fn output_bound(&mut self, _output: Output, _wl_output: WlOutput) {
        self.publish_workspace_monitors();
    }
}

impl CompositorHandler for JwmWaylandState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        // Regular Wayland clients are inserted with `JwmClientState`.
        if let Some(data) = client.get_data::<JwmClientState>() {
            return &data.compositor_state;
        }

        // XWayland is itself a Wayland client with `XWaylandClientData`.
        // Without this branch we would panic as soon as XWayland commits a surface.
        if let Some(data) = client.get_data::<XWaylandClientData>() {
            return &data.compositor_state;
        }

        panic!("Missing compositor client state (neither JwmClientState nor XWaylandClientData)")
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        // Only this transaction waits for its producer. A materialized
        // sync_file can also travel to KMS with this exact attachment.
        smithay::wayland::compositor::add_pre_commit_hook::<JwmWaylandState, _>(
            surface,
            |state, _dh, surface| {
                if state.drm_syncobj_state.is_none() {
                    return;
                }
                let pending = with_states(surface, |states| {
                    use smithay::backend::renderer::sync::Fence;
                    let mut cached = states
                        .cached_state
                        .get::<smithay::wayland::drm_syncobj::DrmSyncobjCachedState>();
                    let point = cached.pending().acquire_point.as_mut()?;
                    // Completed points need no eventfd or extra dispatch.
                    // Other blockers still order this surface's transactions.
                    if point.is_signaled() {
                        return None;
                    }
                    let source = point.generate_acquire_blocker();
                    Some((point.clone(), source))
                });
                let Some((acquire, source)) = pending else {
                    return;
                };
                // An explicit producer need not install an implicit fence.
                // Keep its transaction ordered even if the eventfd cannot
                // be registered. Removing the transaction could let a later
                // commit apply the still-cached attachment.
                let poll_acquire = || {
                    use smithay::backend::renderer::sync::Fence;
                    use smithay::wayland::compositor::{Blocker, BlockerState, add_blocker};
                    use smithay::wayland::drm_syncobj::DrmSyncPoint;
                    struct PollAcquire(DrmSyncPoint);
                    impl Blocker for PollAcquire {
                        fn state(&self) -> BlockerState {
                            if self.0.is_signaled() {
                                BlockerState::Released
                            } else {
                                BlockerState::Pending
                            }
                        }
                    }
                    if acquire.is_signaled() {
                        return;
                    }
                    add_blocker(surface, PollAcquire(acquire.clone()));
                    let weak = surface.downgrade();
                    let point = acquire.clone();
                    let mut delay = Duration::from_millis(4);
                    let timer = Timer::from_duration(delay);
                    let result = state.loop_handle.insert_source(timer, move |_, _, data| {
                        let Some(client) = weak.upgrade().ok().and_then(|s| s.client()) else {
                            return TimeoutAction::Drop;
                        };
                        if !point.is_signaled() {
                            delay = (delay * 2).min(Duration::from_millis(100));
                            return TimeoutAction::ToDuration(delay);
                        }
                        let dh = data.display_handle.clone();
                        data.client_compositor_state(&client)
                            .blocker_cleared(data, &dh);
                        TimeoutAction::Drop
                    });
                    if result.is_err() {
                        log::warn!("[drm_syncobj] no timer, keeping the acquire blocker");
                    }
                };
                let (blocker, source) = match source {
                    Ok(pair) => pair,
                    Err(err) => {
                        log::warn!("[drm_syncobj] polling after generate_blocker failed: {err}");
                        poll_acquire();
                        return;
                    }
                };
                let Some(client) = surface.client() else {
                    poll_acquire();
                    return;
                };
                let registered = state.loop_handle.insert_source(source, move |_, _, data| {
                    let dh = data.display_handle.clone();
                    data.client_compositor_state(&client)
                        .blocker_cleared(data, &dh);
                    Ok(())
                });
                if registered.is_err() {
                    log::warn!("[drm_syncobj] polling after sync-point registration failed");
                    poll_acquire();
                    return;
                }
                smithay::wayland::compositor::add_blocker(surface, blocker);
            },
        );

        // wp-commit-timing is advertised in unmanaged mode so clients can use
        // the protocol without Smithay installing commit blockers. We still
        // must consume one pending timestamp per commit; otherwise a client
        // that updates the target timestamp again trips TimestampExists.
        // Unmanaged mode creates no CommitTimerBarrierState, so there is also
        // deliberately no periodic surface-tree barrier scan to perform.
        smithay::wayland::compositor::add_pre_commit_hook::<JwmWaylandState, _>(
            surface,
            |_state, _dh, surface| {
                with_states(surface, |states| {
                    if let Some(timer_state) = states.data_map.get::<CommitTimerStateUserData>() {
                        timer_state.borrow_mut().timestamp.take();
                    }
                });
            },
        );
    }

    fn new_subsurface(&mut self, _surface: &WlSurface, parent: &WlSurface) {
        crate::backend::wayland_udev::remote_pointer::new_subsurface(self, parent);
        crate::backend::wayland_udev::remote_popup::new_subsurface(self, parent);
        crate::backend::wayland_udev::image_copy_capture::readonly_resize_new_subsurface(
            self, parent,
        );
    }
    fn subsurface_removed(&mut self, surface: &WlSurface) {
        // Releasing just the role immediately unmaps a child. Neither the
        // wl_surface nor the parent needs to send any further requests.
        if smithay::backend::renderer::utils::with_renderer_surface_state(surface, |s| {
            s.view().is_some()
        })
        .unwrap_or(false)
        {
            self.needs_redraw = true;
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        crate::backend::wayland_udev::remote_pointer::surface_committed(self, surface);
        crate::backend::wayland_udev::remote_popup::surface_committed(self, surface);
        crate::backend::wayland_udev::image_copy_capture::toplevel_capture_surface_committed(
            self, surface,
        );
        self.popup_manager.commit(surface);
        self.popup_manager.cleanup();
        // wp-color-management double-buffer latch: move the image description
        // staged by set/unset_image_description into the committed snapshot the
        // render path reads. Smithay invokes this hook when the surface's
        // transaction applies — immediately for plain surfaces and
        // desynchronized subsurfaces, and at the parent commit for
        // synchronized subsurfaces — which is exactly the protocol's commit
        // point for the whole surface tree.
        if let Some(cm) = self.color_manager.as_ref() {
            if cm.commit_surface_description(&surface.id()) {
                self.needs_redraw = true;
            }
        }

        // wp-tearing-control double-buffer latch, at the same commit point
        // and for the same reason: a presentation hint describes the buffer
        // committed with it, not the one already on screen.
        if let Some(hints) = self.tearing_hints.as_ref()
            && crate::backend::wayland_udev::tearing_control::commit_surface_hint(
                hints,
                &surface.id(),
            )
        {
            self.needs_redraw = true;
        }

        // Snapshot the buffer assignment kind BEFORE on_commit_buffer_handler consumes it.
        // on_commit_buffer_handler calls RendererSurfaceState::update_buffer which takes
        // the buffer out of SurfaceAttributes::current().buffer via .take(). If we read
        // the buffer afterwards it will always be None and windows will never be mapped.
        #[derive(Debug, Clone, Copy)]
        enum BufferState {
            NewBuffer,
            Removed,
            None,
        }

        let (buf_state, has_damage, geometry_changed, idle_callback) =
            with_states(surface, |states| {
                let mut cached = states.cached_state.get::<SurfaceAttributes>();
                let current = cached.current();
                let has_damage = !current.damage.is_empty();
                // Positions and stacking latch with the parent even when
                // children commit their own buffers independently.
                let geometry_changed =
                    current.buffer_delta.is_some() || states.subsurface_layout_changed;
                if let Some(delta) = current.buffer_delta
                    && let Some(data) = states
                        .data_map
                        .get::<smithay::input::pointer::CursorImageSurfaceData>()
                {
                    crate::backend::wayland::cursor::offset_hotspot(data, delta);
                }
                let buf_state = match &current.buffer {
                    Some(BufferAssignment::NewBuffer(_)) => BufferState::NewBuffer,
                    Some(BufferAssignment::Removed) => BufferState::Removed,
                    None => BufferState::None,
                };
                (
                    buf_state,
                    has_damage,
                    geometry_changed,
                    if self.idle_frame_callbacks.enabled
                        && matches!(buf_state, BufferState::None)
                        && !has_damage
                        && !geometry_changed
                    {
                        current.frame_callbacks.last().map(Resource::downgrade)
                    } else {
                        None
                    },
                )
            });

        // Keep renderer surface state in sync with wl_surface buffer commits.
        // Without this, WaylandSurfaceRenderElement will often have no view/texture and nothing
        // will be drawn even though windows are managed and receive input.
        on_commit_buffer_handler::<JwmWaylandState>(surface);
        crate::backend::wayland_udev::image_copy_capture::toplevel_capture_surface_committed(
            self, surface,
        );
        crate::backend::wayland_udev::remote_pointer::surface_committed(self, surface);
        crate::backend::wayland_udev::remote_popup::surface_committed(self, surface);

        // Legacy XWayland (< 23.1) associates content via the WL_SURFACE_ID atom. smithay records
        // it as `wl_surface_id` but, unlike the modern xwayland_shell path, never calls
        // `set_wl_surface`/`surface_associated`, so `X11Surface::wl_surface()` stays `None` and the
        // window renders fully transparent. Do the matching ourselves: when an unassociated
        // XWayland-client surface commits, link it to the X11 window whose recorded id matches.
        if !self.surface_to_window.contains_key(&surface.id())
            && surface
                .client()
                .map(|c| c.get_data::<XWaylandClientData>().is_some())
                .unwrap_or(false)
        {
            let pid = surface.id().protocol_id();
            #[allow(deprecated)] // wl_surface_id is the only association path for XWayland < 23.1
            let matched = match_x11_window_by_surface_id(
                self.x11_surfaces
                    .iter()
                    .map(|(win_id, x11)| (*win_id, x11.wl_surface_id())),
                pid,
            );
            if let Some(win_id) = matched {
                info!(
                    "[xwayland] legacy WL_SURFACE_ID association: win={win_id:?} wl_surface={pid}"
                );
                self.surface_to_window.insert(surface.id(), win_id);
                self.x11_wl_surfaces.insert(win_id, surface.clone());
                self.finish_x11_keyboard_association(win_id, surface);
                self.needs_redraw = true;
            }
        }

        // Count commits after legacy XWayland association has had a chance to
        // establish the root mapping. Descendant commits are attributed to
        // the same WindowId by walking the subsurface parent chain.
        self.note_surface_tree_commit(surface);

        let win = self.surface_to_window.get(&surface.id()).copied();

        // Just the buffer of an already mapped native root changed. The
        // backend rechecks the live output, plane, policy and buffer before
        // deciding whether this can skip a desktop redraw. A second root,
        // a child, an offset, or any other damage forces the normal path.
        let scanout_repaint = matches!(buf_state, BufferState::NewBuffer)
            && !geometry_changed
            && win.is_some_and(|window| {
                self.scanout_hint == Some(window.raw())
                    && self.scanout_repaint.is_none_or(|pending| pending == window)
                    && self.mapped_windows.contains(&window)
                    && self.toplevels.contains_key(&window)
            });

        // Root-surface mapping/unmapping -> translate into JWM window events.
        if let Some(win) = win {
            self.commit_size_hints(win, surface);
            match buf_state {
                BufferState::NewBuffer => {
                    if !self.mapped_windows.contains(&win)
                        && self.manager_allows_surface_map(win)
                        && !self.layer_on_disabled_output(win)
                    {
                        self.map_native_buffer(win);
                        info!("[udev/wayland] window mapped win={win:?}");

                        let offset = self.surface_window_geometry_loc(surface);
                        if offset.x != 0 || offset.y != 0 {
                            let geo = self.window_geometry.get(&win).copied();
                            debug!(
                                "[udev/wayland] mapped window-geometry offset win={win:?} surface_id={:?} window_geo={geo:?} xdg_loc=({}, {})",
                                surface.id(),
                                offset.x,
                                offset.y
                            );
                        }

                        // Refine the fractional scale now that the window has a
                        // geometry and we know which output it lands on.
                        self.refresh_window_scale(win);
                    }

                    if self.is_dialog_like_toplevel(win) {
                        if let Some(rect) = self.surface_window_geometry_rect(surface) {
                            let new_w = rect.size.w.max(1) as u32;
                            let new_h = rect.size.h.max(1) as u32;
                            let should_update = self
                                .window_geometry
                                .get(&win)
                                .map(|geo| geo.w != new_w || geo.h != new_h)
                                .unwrap_or(false);
                            let first_native_child_buffer = self
                                .toplevels
                                .get(&win)
                                .and_then(|toplevel| toplevel.parent())
                                .is_some()
                                && self.initial_dialog_buffer_reported.insert(win);
                            if should_update {
                                crate::backend::wayland_udev::image_copy_capture::toplevel_capture_geometry_changing(
                                    self, win, new_w, new_h,
                                );
                            }
                            if should_update || first_native_child_buffer {
                                if let Some(geo) = self.window_geometry.get_mut(&win) {
                                    geo.w = new_w;
                                    geo.h = new_h;
                                    self.pending_events.lock().unwrap().push_back(
                                        BackendEvent::WindowConfigured {
                                            window: win,
                                            x: geo.x,
                                            y: geo.y,
                                            width: new_w,
                                            height: new_h,
                                            border_width: 0,
                                        },
                                    );
                                }
                            }
                        }
                    } else {
                        self.enforce_toplevel_configure_size(win, surface);
                    }
                }
                // XWayland can drop its buffer and recreate the backing
                // wl_surface during iconification. Only the XWM knows when
                // the managed child itself withdraws.
                BufferState::Removed if self.x11_surfaces.contains_key(&win) => {
                    self.invalidate_presentation_generation();
                    self.forget_surface_commit_epoch(win);
                }
                BufferState::Removed => {
                    if self.mapped_windows.contains(&win)
                        || self.manager_unmapped_windows.contains(&win)
                    {
                        self.withdraw_native_window(win);
                    }
                }
                BufferState::None
                    if self
                        .withdrawn_native_windows
                        .get_mut(&win)
                        .is_some_and(|remap| std::mem::take(&mut remap.await_initial_commit)) =>
                {
                    // Only the client's new bufferless commit starts the
                    // handshake. Ignore any configure still in flight from
                    // the previous lifetime and send one fresh initial size.
                    if let Some(toplevel) = self.toplevels.get(&win).cloned() {
                        self.send_initial_toplevel_size(win, &toplevel);
                    }
                }
                BufferState::None => {}
            }
        }

        // Rendering changes without a buffer attach (damage, buffer offset, etc).
        if scanout_repaint {
            self.scanout_repaint = win;
        } else if !matches!(buf_state, BufferState::None) || has_damage || geometry_changed {
            self.needs_redraw = true;
        }
        if let Some(last) = idle_callback
            && smithay::backend::renderer::utils::with_renderer_surface_state(surface, |s| {
                s.view().is_some()
            })
            .unwrap_or(false)
        {
            self.idle_frame_callbacks.arm(surface, last);
        } else if !self.idle_frame_callbacks.pending.is_empty() {
            // A buffer or damage commit has its own submission path.
            self.idle_frame_callbacks.pending.remove(&surface.id());
        }

        if win.is_some_and(|window| self.layer_surfaces.contains_key(&window)) {
            self.arrange_committed_layer(surface);
        }
        let inactive_layer = self
            .layer_shell_state
            .layer_surfaces()
            .find(|layer| layer.wl_surface() == surface)
            .is_some_and(|layer| {
                layer.with_cached_state(|data| {
                    data.keyboard_interactivity
                        == smithay::wayland::shell::wlr_layer::KeyboardInteractivity::None
                })
            });
        if inactive_layer || matches!(buf_state, BufferState::Removed) {
            self.release_layer_keyboard_focus(surface);
        }
        crate::backend::wayland_udev::image_copy_capture::readonly_resize_surface_committed(
            self, surface,
        );
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        // A scene snapshot can keep a dead WlSurface alive long after the
        // client has switched roles. Discard unclaimed feedback now, including
        // pending requests and commits queued behind a synchronized parent.
        // Page-flip tracking owns callbacks it has already taken.
        let feedback = with_states(surface, |states| {
            let cache = &states.cached_state;
            cache
                .has::<PresentationFeedbackCachedState>()
                .then(|| std::mem::take(&mut *cache.get::<PresentationFeedbackCachedState>()))
        });
        drop(feedback);
        self.idle_frame_callbacks.pending.remove(&surface.id());
        self.forget_idle_inhibiting_surface(&surface.id());
        use smithay::input::pointer::CursorImageStatus;
        if matches!(&self.pointer_image, CursorImageStatus::Surface(cursor) if cursor == surface) {
            self.set_pointer_image(CursorImageStatus::default_named());
        }

        // The wl_surface is gone: no future commit can latch a staged image
        // description. Drop both latch halves and the feedback bookkeeping so
        // the ObjectId cannot linger past the surface's lifetime.
        if let Some(cm) = self.color_manager.as_ref() {
            if cm.destroy_surface_description(&surface.id()) {
                self.needs_redraw = true;
            }
            cm.forget_surface(&surface.id());
        }

        // Same reasoning for the tearing hint: the protocol only *asks* a
        // client to destroy its wp_tearing_control_v1 when the surface goes,
        // so without this the entry outlives the surface under an ObjectId
        // the server may later hand to something unrelated.
        if let Some(hints) = self.tearing_hints.as_ref()
            && crate::backend::wayland_udev::tearing_control::forget_surface(hints, &surface.id())
        {
            self.needs_redraw = true;
        }

        // Cleanup any tracked popups as well.
        if self.popups.remove(&surface.id()).is_some() {
            self.popup_order.retain(|id| *id != surface.id());
            self.needs_redraw = true;
        }

        if let Some(win) = self.surface_to_window.remove(&surface.id()) {
            if let Some(x11) = self.x11_surfaces.get(&win) {
                x11.forget_destroyed_surface(surface);
                if self.x11_wl_surfaces.get(&win) == Some(surface) {
                    self.x11_wl_surfaces.remove(&win);
                }
                if self.surface_for_window(win).is_none() {
                    self.invalidate_presentation_generation();
                    self.forget_surface_commit_epoch(win);
                    if self.x11_keyboard_focus == Some(win) {
                        self.forget_x11_focus(win);
                        if self.active_toplevel == Some(win) && self.x11_can_receive_focus(win) {
                            self.pending_x11_keyboard_focus = Some(win);
                        }
                    }
                }
                self.needs_redraw = true;
                return;
            }
            log::info!(
                "[udev/wayland] surface_destroyed win={win:?} (client disconnected abruptly)"
            );
            if self.layer_surfaces.contains_key(&win) {
                self.detach_layer(surface);
            }

            self.remove_wayland_window(win);
        }
    }
}

impl ShmHandler for JwmWaylandState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl BufferHandler for JwmWaylandState {
    fn buffer_destroyed(
        &mut self,
        _buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    ) {
    }
}

impl DmabufHandler for JwmWaylandState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        _dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        #[cfg(test)]
        if self.reject_test_dmabuf_import {
            notifier.failed();
            return;
        }
        // Create the wl_buffer resource for the client. The actual renderer import happens
        // later when rendering the surface (via RendererSurfaceState).
        let _ = notifier.successful::<JwmWaylandState>();
        self.needs_redraw = true;
    }
}

impl SeatHandler for JwmWaylandState {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        self.set_pointer_image(image);
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&Self::KeyboardFocus>) {
        self.ime_keys.clear();
        self.recent_popup_keys.focus_changed();
        self.cancel_popup_click();
        self.pending_x11_keyboard_focus = None;
        let owner = focused.and_then(|surface| self.surface_to_window.get(&surface.id()).copied());
        self.sync_x11_keyboard_focus(owner);
        crate::backend::wayland_udev::viewer_handoff::focus_changed(self, focused);
        crate::backend::wayland_udev::remote_keyboard::focus_changed(self);
        for delivery in self.virtual_keyboards.values_mut() {
            delivery.clear_held();
        }
        let client = focused.and_then(|surface| surface.client());
        set_data_device_focus(&self.display_handle, seat, client.clone());
        set_primary_focus(&self.display_handle, seat, client);
    }
}

impl InputMethodHandler for JwmWaylandState {
    fn new_popup(&mut self, surface: ImPopupSurface) {
        crate::backend::wayland_udev::remote_keyboard::revoke(
            self,
            crate::backend::wayland_udev::remote_keyboard::SEAT,
        );
        // Drop any popups whose role/surface fcitx5 already destroyed: smithay's
        // ZwpInputPopupSurfaceV2 destructor only flips the alive tracker, it never
        // calls `dismiss_popup`, so stale dead entries would otherwise pile up here.
        self.im_popups.retain(|p| p.alive());
        let id = surface.wl_surface().id();
        #[cfg(feature = "backend-wayland-udev")]
        if self
            .im_client_id
            .as_ref()
            .is_none_or(|previous| !previous.same_client_as(&id))
        {
            self.im_popup_class = self
                .input_method_class(surface.wl_surface())
                .unwrap_or_default();
        }
        self.im_client_id = Some(id);
        log::info!(
            "[ime] new_popup surface={:?} has_parent={} alive={} surface_alive={} total={}",
            surface.wl_surface().id(),
            surface.get_parent().is_some(),
            surface.alive(),
            surface.wl_surface().is_alive(),
            self.im_popups.len() + 1,
        );
        self.im_popups.push(surface);
        self.needs_redraw = true;
    }

    fn dismiss_popup(&mut self, surface: ImPopupSurface) {
        log::info!(
            "[ime] dismiss_popup surface={:?}",
            surface.wl_surface().id()
        );
        self.im_popups.retain(|p| p != &surface && p.alive());
        self.needs_redraw = true;
    }

    fn popup_repositioned(&mut self, _surface: ImPopupSurface) {
        self.needs_redraw = true;
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        // Return the geometry of the toplevel that owns this surface so the IME
        // popup can position itself correctly.
        if let Some(win) = self.surface_to_window.get(&parent.id()).copied() {
            if let Some(geo) = self.window_geometry.get(&win) {
                return Rectangle::new((geo.x, geo.y).into(), (geo.w as i32, geo.h as i32).into());
            }
        }
        Rectangle::default()
    }
}

impl SelectionHandler for JwmWaylandState {
    type SelectionUserData = ();

    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        if ty == SelectionTarget::Clipboard {
            // A client owns the clipboard now, so whatever JWM was offering
            // is no longer current.
            self.begin_clipboard_selection();
            self.clipboard_offered = None;
            if let Some(source) = source.as_ref() {
                self.clipboard_pending = Some(source.mime_types());
            }
        }
        if let Some(xwm) = self.x11_wm.as_mut() {
            if let Err(err) = xwm.new_selection(ty, source.map(|s| s.mime_types())) {
                warn!("Failed to set Xwayland selection {ty:?}: {err:?}");
            }
        }
    }

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
        _seat: Seat<Self>,
        _user_data: &(),
    ) {
        // A history entry JWM is offering is served here; anything else is
        // XWayland's selection and stays its business.
        if ty == SelectionTarget::Clipboard
            && let Some(offer) = self.clipboard_offered.as_ref()
        {
            if let Some(payload) = selection_payload_for_mime(offer, &mime_type) {
                write_selection_async(payload.to_vec(), fd);
            }
            // Mismatched MIME: close without data. Do not hand JWM's offer to
            // Xwayland — we own the clipboard selection.
            return;
        }
        if let Some(xwm) = self.x11_wm.as_mut() {
            if let Err(err) = xwm.send_selection(ty, mime_type, fd) {
                warn!("Failed to send selection (X11 -> Wayland): {err:?}");
            }
        }
    }
}

/// MIME types JWM advertises when it offers a text history entry.
pub(crate) const CLIPBOARD_OFFER_MIMES: [&str; 4] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
];

/// MIME type JWM advertises when it offers a PNG history entry.
pub(crate) const CLIPBOARD_PNG_OFFER_MIMES: [&str; 1] = ["image/png"];

/// Whether `mime` is a text type we are willing to serve for a text offer.
fn is_text_clipboard_mime(mime: &str) -> bool {
    CLIPBOARD_OFFER_MIMES
        .iter()
        .any(|offered| mime.eq_ignore_ascii_case(offered))
        || mime.to_ascii_lowercase().starts_with("text/")
}

/// Whether `mime` is an `image/png` request (including case variants).
fn is_png_clipboard_mime(mime: &str) -> bool {
    mime.eq_ignore_ascii_case("image/png")
}

/// Bytes to write for a client MIME request against the current offer, if any.
fn selection_payload_for_mime<'a>(
    offer: &'a crate::backend::clipboard_offer::ClipboardOffer,
    mime_type: &str,
) -> Option<&'a [u8]> {
    use crate::backend::clipboard_offer::ClipboardOffer;
    match offer {
        ClipboardOffer::Text(text) if is_text_clipboard_mime(mime_type) => Some(text.as_bytes()),
        ClipboardOffer::Png(png) if is_png_clipboard_mime(mime_type) => Some(png.as_slice()),
        ClipboardOffer::Text(_) | ClipboardOffer::Png(_) => None,
        ClipboardOffer::Tracked(offer, _) => selection_payload_for_mime(offer, mime_type),
    }
}

/// A clipboard peer is another Wayland client and is not trusted to consume
/// or produce its pipe promptly. Keep both the lifetime and the number of the
/// detached I/O workers bounded so stalled peers cannot exhaust compositor
/// threads.
const CLIPBOARD_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CLIPBOARD_IO_WORKERS: usize = 8;
const MAX_QUEUED_COPIES: usize = 8;

/// A VT switch can pause delivery while XWayland still produces copies.
/// Keep the newest generations even if the workers finish out of order.
fn enqueue_clipboard_copy<T>(queue: &mut Vec<(u64, T)>, generation: u64, payload: T) {
    queue.push((generation, payload));
    if queue.len() > MAX_QUEUED_COPIES {
        queue.sort_unstable_by_key(|(generation, _)| *generation);
        queue.remove(0);
    }
}

static ACTIVE_CLIPBOARD_IO_WORKERS: AtomicUsize = AtomicUsize::new(0);

struct ClipboardIoPermit<'a>(&'a AtomicUsize);

impl Drop for ClipboardIoPermit<'_> {
    fn drop(&mut self) {
        let previous = self.0.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(previous > 0, "clipboard I/O permit count underflowed");
    }
}

fn try_acquire_clipboard_io_permit(
    active: &AtomicUsize,
    limit: usize,
) -> Option<ClipboardIoPermit<'_>> {
    // Keep the declared MSRV: try_update replaces deprecated fetch_update
    // on newer Rust, but compare_exchange_weak works on every supported one.
    let mut count = active.load(Ordering::Relaxed);
    while count < limit {
        match active.compare_exchange_weak(count, count + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(ClipboardIoPermit(active)),
            Err(observed) => count = observed,
        }
    }
    None
}

fn acquire_clipboard_io_permit() -> Option<ClipboardIoPermit<'static>> {
    try_acquire_clipboard_io_permit(&ACTIVE_CLIPBOARD_IO_WORKERS, MAX_CLIPBOARD_IO_WORKERS)
}

fn set_clipboard_fd_nonblocking(fd: std::os::fd::RawFd, nonblocking: bool) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let flags = if nonblocking {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn clipboard_io_timeout() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "clipboard transfer deadline expired",
    )
}

fn wait_for_clipboard_fd(
    fd: std::os::fd::RawFd,
    events: libc::c_short,
    deadline: Instant,
) -> std::io::Result<()> {
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(clipboard_io_timeout());
        };
        let timeout_ms = i32::try_from(remaining.as_millis().max(1)).unwrap_or(i32::MAX);
        let mut descriptor = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
        if ready > 0 {
            if descriptor.revents & libc::POLLNVAL != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "clipboard transfer fd became invalid",
                ));
            }
            // POLLERR/POLLHUP are deliberately handed back to read/write so
            // the ordinary EOF/BrokenPipe result remains authoritative.
            return Ok(());
        }
        if ready == 0 {
            return Err(clipboard_io_timeout());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn write_clipboard_payload(
    mut file: std::fs::File,
    mut payload: &[u8],
    timeout: Duration,
) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;

    set_clipboard_fd_nonblocking(file.as_raw_fd(), true)?;
    let deadline = Instant::now() + timeout;
    while !payload.is_empty() {
        if Instant::now() >= deadline {
            return Err(clipboard_io_timeout());
        }
        match file.write(payload) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "clipboard client accepted zero bytes",
                ));
            }
            Ok(written) => payload = &payload[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_for_clipboard_fd(file.as_raw_fd(), libc::POLLOUT, deadline)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_clipboard_payload(
    mut file: std::fs::File,
    limit: usize,
    timeout: Duration,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    set_clipboard_fd_nonblocking(file.as_raw_fd(), true)?;
    let deadline = Instant::now() + timeout;
    let mut buffer = Vec::with_capacity(limit.min(8 * 1024));
    let mut chunk = [0u8; 8 * 1024];
    while buffer.len() < limit {
        if Instant::now() >= deadline {
            return Err(clipboard_io_timeout());
        }
        let remaining = limit - buffer.len();
        let request = remaining.min(chunk.len());
        match file.read(&mut chunk[..request]) {
            Ok(0) => return Ok(buffer),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_for_clipboard_fd(file.as_raw_fd(), libc::POLLIN, deadline)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(buffer)
}

/// Put finished clipboard reads back into selection order.
///
/// Reads run concurrently, so a slow read of an older selection can finish
/// after a newer one. Sorting by generation keeps a batch in copy order, and
/// a read older than one already delivered is dropped: recording it now would
/// put a superseded copy on top of the history.
fn order_clipboard_captures<T>(mut finished: Vec<(u64, T)>, delivered: &mut u64) -> Vec<T> {
    finished.sort_by_key(|(generation, _)| *generation);
    finished
        .into_iter()
        .filter_map(|(generation, payload)| {
            (generation > *delivered).then(|| {
                *delivered = generation;
                payload
            })
        })
        .collect()
}

/// Hand `payload` to a client on `fd` without blocking the compositor.
///
/// The reader is another process and may be slow or may never read at all. A
/// bounded worker keeps that peer off the compositor thread without letting it
/// pin an unbounded detached thread.
fn write_selection_async(payload: Vec<u8>, fd: std::os::fd::OwnedFd) {
    let Some(permit) = acquire_clipboard_io_permit() else {
        debug!("clipboard: rejecting transfer because all I/O workers are occupied");
        return;
    };
    let worker = std::thread::Builder::new()
        .name("jwm-clipboard-write".to_string())
        .spawn(move || {
            let _permit = permit;
            if let Err(error) =
                write_clipboard_payload(std::fs::File::from(fd), &payload, CLIPBOARD_IO_TIMEOUT)
            {
                debug!("clipboard: client did not consume offered selection: {error}");
            }
        });
    if let Err(error) = worker {
        warn!("clipboard: failed to start selection writer: {error}");
    }
}

impl JwmWaylandState {
    /// Assign the native ownership change its generation before deferring its
    /// read. Earlier completed copies still belong in history, oldest first.
    fn begin_clipboard_selection(&mut self) {
        self.clipboard_capture_generation += 1;
        self.clipboard_pending = None;
    }

    /// Explicit JWM offers and Xwayland ownership supersede pending native
    /// reads, which must not later displace the newly published history entry.
    fn retire_clipboard_selection(&mut self) {
        self.clipboard_delivered_generation = self.clipboard_capture_generation;
        self.begin_clipboard_selection();
    }

    // The Wayland seat holds a compositor-owned proxy for an X11 selection.
    // Reading it as a native data source would fail. Keep the same generation,
    // I/O budget and completion path while using the native X11 reader.
    fn capture_xwayland_clipboard(&self, mime_types: &[String]) {
        use crate::backend::clipboard_offer::{is_secret, preferred_history_mime};
        if !crate::config::CONFIG.load().behavior().clipboard_history
            || is_secret(mime_types)
            || preferred_history_mime(mime_types).is_none()
        {
            return;
        }
        let Some(wm) = self.published_xwm() else {
            return;
        };
        let Some(owner) = wm.external_clipboard_owner() else {
            return;
        };
        let Some(display) = self
            .x11_environment
            .as_ref()
            .and_then(|env| env.var("DISPLAY").ok())
        else {
            return;
        };
        let Some(permit) = acquire_clipboard_io_permit() else {
            return;
        };
        let authority = wm.compositor_selection_authority();
        self.spawn_clipboard_reader(permit, move || {
            crate::backend::clipboard_x11::read_xwayland_copy(
                &display,
                authority,
                owner,
                CLIPBOARD_IO_TIMEOUT,
            )
        });
    }

    fn spawn_clipboard_reader(
        &self,
        permit: ClipboardIoPermit<'static>,
        read: impl FnOnce() -> Option<crate::backend::clipboard_offer::CapturedClipboard>
        + Send
        + 'static,
    ) {
        let generation = self.clipboard_capture_generation;
        let captured = Arc::clone(&self.clipboard_captured);
        let notifier = self.clipboard_notifier.clone();
        let wake = self.client_flush_tx.clone();
        let worker = std::thread::Builder::new()
            .name("jwm-clipboard-read".to_string())
            .spawn(move || {
                let _permit = permit;
                if let Some(payload) = read() {
                    enqueue_clipboard_copy(&mut captured.lock_safe(), generation, payload);
                    // Wake the handler after publication. Nested hosts
                    // and the DRM loop can skip idle maintenance.
                    if !notifier.is_some_and(|notifier| notifier.is_healthy() && notifier.notify())
                    {
                        let _ = wake.send(());
                    }
                }
            });
        if let Err(error) = worker {
            warn!("clipboard: failed to start selection reader: {error}");
        }
    }

    /// Ask the selection owner for its payload and record it in the history.
    ///
    /// Offers marked as secrets never get this far. Text wins when present;
    /// otherwise PNG / JPEG / BMP is read under the image history cap
    /// (JPEG/BMP decode to PNG before recording). The payload is read on a
    /// thread: the owning client writes at its own pace, and a compositor
    /// that waited would stall every other client with it.
    fn capture_clipboard(&mut self, mime_types: &[String]) {
        if !crate::config::CONFIG.load().behavior().clipboard_history {
            return;
        }
        if crate::backend::clipboard_offer::is_secret(mime_types) {
            debug!("clipboard: offer marked secret, not reading it");
            return;
        }
        let (mime, as_png) = if let Some(mime) =
            crate::backend::clipboard_offer::preferred_text_mime(mime_types)
        {
            (mime, false)
        } else if let Some(mime) = crate::backend::clipboard_offer::preferred_image_mime(mime_types)
        {
            (mime, true)
        } else {
            return;
        };
        let Some(permit) = acquire_clipboard_io_permit() else {
            debug!("clipboard: skipping capture because all I/O workers are occupied");
            return;
        };
        let (read, write) = match std::io::pipe() {
            Ok(pair) => pair,
            Err(error) => {
                warn!("clipboard: pipe failed: {error}");
                return;
            }
        };
        let mime_for_decode = mime.clone();
        if let Err(error) = request_data_device_client_selection(&self.seat, mime, write.into()) {
            warn!("clipboard: requesting the selection failed: {error:?}");
            return;
        }

        self.spawn_clipboard_reader(permit, move || {
            use crate::backend::clipboard_offer::{
                CapturedClipboard, MAX_IMAGE_HISTORY_BYTES, MAX_TEXT_BYTES,
                image_offer_to_history_png,
            };
            let limit = if as_png {
                MAX_IMAGE_HISTORY_BYTES
            } else {
                MAX_TEXT_BYTES
            };
            let buffer = read_clipboard_payload(
                std::fs::File::from(std::os::fd::OwnedFd::from(read)),
                limit + 1,
                CLIPBOARD_IO_TIMEOUT,
            )
            .ok()?;
            if buffer.len() > limit {
                return None;
            }
            if as_png {
                image_offer_to_history_png(&buffer, &mime_for_decode).map(CapturedClipboard::Png)
            } else {
                String::from_utf8(buffer).ok().map(CapturedClipboard::Text)
            }
        });
    }

    /// Payloads copied since the last call, oldest first.
    ///
    /// Also starts the read for a selection announced since the last call:
    /// by now smithay has stored it on the seat and it can be asked for.
    pub fn drain_clipboard_captured(
        &mut self,
    ) -> Vec<crate::backend::clipboard_offer::CapturedClipboard> {
        if let Some(mime_types) = self.clipboard_pending.take() {
            self.capture_clipboard(&mime_types);
        }
        let finished = self
            .clipboard_captured
            .lock()
            .map(|mut captured| std::mem::take(&mut *captured))
            .unwrap_or_default();
        order_clipboard_captures(finished, &mut self.clipboard_delivered_generation)
    }

    pub(crate) fn offer_clipboard_with_receipt(
        &mut self,
        offer: crate::backend::clipboard_offer::CapturedClipboard,
    ) -> crate::backend::clipboard_offer::ClipboardReceipt {
        use crate::backend::clipboard_offer::{
            CapturedClipboard, ClipboardReceipt, MAX_IMAGE_HISTORY_BYTES, MAX_TEXT_BYTES,
        };
        let receipt = ClipboardReceipt::pending();
        let owned = match offer {
            CapturedClipboard::Text(text) if text.len() <= MAX_TEXT_BYTES => {
                self.offer_clipboard_text_owned(text)
            }
            CapturedClipboard::Png(png) if png.len() <= MAX_IMAGE_HISTORY_BYTES => {
                self.offer_clipboard_png(png)
            }
            _ => false,
        };
        receipt.complete(owned);
        receipt
    }

    /// Offer `text` to clients as the clipboard selection.
    pub fn offer_clipboard_text(&mut self, text: &str) -> bool {
        self.offer_clipboard_text_owned(text.to_owned())
    }

    fn offer_clipboard_text_owned(&mut self, text: String) -> bool {
        self.clipboard_offered = Some(crate::backend::clipboard_offer::ClipboardOffer::Text(text));
        self.publish_clipboard_offer(&CLIPBOARD_OFFER_MIMES);
        true
    }

    /// Offer PNG bytes to clients as the clipboard selection.
    pub fn offer_clipboard_png(&mut self, png: Vec<u8>) -> bool {
        self.clipboard_offered = Some(crate::backend::clipboard_offer::ClipboardOffer::Png(png));
        self.publish_clipboard_offer(&CLIPBOARD_PNG_OFFER_MIMES);
        true
    }

    /// Make JWM's offer the clipboard for Wayland and X11 clients alike.
    /// Neither Smithay call below runs `SelectionHandler::new_selection`,
    /// so Xwayland is told directly; its requests then reach
    /// `send_selection_to_xwayland`, which serves the offer.
    fn publish_clipboard_offer(&mut self, mime_types: &[&str]) {
        self.retire_clipboard_selection();
        // JWM records this offer synchronously in the policy layer; there is
        // no client reader for its generation to deliver later.
        self.clipboard_delivered_generation = self.clipboard_capture_generation;
        let mime_types: Vec<String> = mime_types.iter().map(|m| (*m).to_string()).collect();
        set_data_device_selection(&self.display_handle, &self.seat, mime_types.clone(), ());
        if let Some(xwm) = self.x11_wm.as_mut()
            && let Err(err) = xwm.new_selection(SelectionTarget::Clipboard, Some(mime_types))
        {
            warn!("Failed to offer JWM clipboard to Xwayland: {err:?}");
        }
    }
}

impl DataDeviceHandler for JwmWaylandState {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

impl WaylandDndGrabHandler for JwmWaylandState {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        if self.session_locked {
            source.cancel();
            return;
        }
        self.dnd_icon = icon.map(|surface| DndIcon {
            surface,
            offset: (0, 0).into(),
        });
        self.needs_redraw = true;
        match type_ {
            GrabType::Pointer => {
                let Some(pointer) = seat.get_pointer() else {
                    source.cancel();
                    return;
                };
                let Some(start_data) = pointer.grab_start_data() else {
                    source.cancel();
                    return;
                };
                #[cfg(feature = "backend-wayland-udev")]
                if let Some(tracked) = crate::backend::wayland_udev::remote_desktop::drag::offered(
                    self,
                    &source,
                    &start_data,
                    serial,
                ) {
                    pointer.set_grab(
                        self,
                        DnDGrab::new_pointer(&self.display_handle, start_data, tracked, seat),
                        serial,
                        Focus::Keep,
                    );
                    return;
                }
                pointer.set_grab(
                    self,
                    DnDGrab::new_pointer(&self.display_handle, start_data, source, seat),
                    serial,
                    Focus::Keep,
                );
            }
            GrabType::Touch => {
                let Some(touch) = seat.get_touch() else {
                    source.cancel();
                    return;
                };
                let Some(start_data) = touch.grab_start_data() else {
                    source.cancel();
                    return;
                };
                touch.set_grab(
                    self,
                    DnDGrab::new_touch(&self.display_handle, start_data, source, seat),
                    serial,
                );
            }
        }
    }
}

impl DndGrabHandler for JwmWaylandState {
    fn cancelled(&mut self, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        self.dnd_icon = None;
        self.needs_redraw = true;
    }

    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        _validated: bool,
        _seat: Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
        self.dnd_icon = None;
        self.needs_redraw = true;
    }
}

impl PrimarySelectionHandler for JwmWaylandState {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection_state
    }
}

impl ExtBackgroundEffectHandler for JwmWaylandState {
    fn set_blur_region(
        &mut self,
        _wl_surface: WlSurface,
        _region: smithay::wayland::compositor::RegionAttributes,
    ) {
        // Region is stored in the surface's BackgroundEffectSurfaceCachedState by
        // the protocol; just request a redraw so the new effect is picked up.
        self.needs_redraw = true;
    }

    fn unset_blur_region(&mut self, _wl_surface: WlSurface) {
        self.needs_redraw = true;
    }
}

// ---------------------------------------------------------------------------
// XDG Decoration Handler – always prefer server-side decorations so GTK apps
// (terminator, gnome-terminal, …) don't draw a CSD titlebar inside the window.
// ---------------------------------------------------------------------------
impl XdgDecorationHandler for JwmWaylandState {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        // Set ServerSide decoration mode in pending state.  If the WM hasn't
        // sent its initial configure yet, the mode will be included when the
        // WM calls WindowOps::configure (which calls send_pending_configure).
        //
        // If the initial configure was already sent before new_decoration fired
        // (e.g. the client creates the decoration object in a separate commit
        // after the WM already processed WindowCreated), smithay's server_pending
        // is re-initialised from current_server_state() — which carries the last
        // configured size — so send_pending_configure() delivers the correct size
        // together with the ServerSide mode without any size=None problem.
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: Mode) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ServerSide);
        });
        toplevel.send_pending_configure();
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ServerSide);
        });
        toplevel.send_pending_configure();
    }
}

impl XdgShellHandler for JwmWaylandState {
    fn client_pong(&mut self, client: smithay::wayland::shell::xdg::ShellClient) {
        // Smithay has already matched the outstanding serial and permits
        // only one ping in flight per xdg_wm_base.
        let target = self.pending_xdg_pings.iter().copied().find(|win| {
            self.toplevels
                .get(win)
                .is_some_and(|surface| surface.client() == client)
        });
        if let Some(window) = target {
            self.pending_xdg_pings.remove(&window);
            self.push_event(BackendEvent::PingResponse { window });
        }
    }

    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let win = self.alloc_window_id();
        let obj_id = surface.wl_surface().id();

        // Don't let IME client toplevels be managed by the WM — managing them
        // triggers focus changes that kill the input method popup.
        let is_ime_client = self
            .im_client_id
            .as_ref()
            .map_or(false, |im_id| obj_id.same_client_as(im_id));

        info!("[udev/wayland] new_toplevel win={win:?} surface_id={obj_id:?} ime={is_ime_client}");

        self.surface_to_window.insert(obj_id, win);
        self.toplevels.insert(win, surface);

        self.window_geometry.insert(win, INITIAL_TOPLEVEL_GEOMETRY);
        self.window_stack.push(win);

        self.window_title.insert(win, String::new());
        self.window_app_id.insert(win, String::new());
        self.window_is_fullscreen.insert(win, false);

        if is_ime_client {
            self.needs_redraw = true;
            return;
        }

        // Keep the identifier stable for this toplevel's lifetime. Destroying
        // and recreating the role allocates a new WindowId and identifier.
        let handle = self
            .foreign_toplevel_list_state
            .new_toplevel_with_identifier::<JwmWaylandState>(
                "",
                "",
                Self::foreign_toplevel_identifier(win),
            );
        self.foreign_toplevel_handles.insert(win, handle);

        self.announce_native_taskbar_window(win);

        // Track windows that still need their initial configure. Normally the WM triggers this via
        // `WindowOps::configure`, but we keep a timeout-based fallback to avoid clients stalling
        // indefinitely if the WM doesn't configure quickly enough.
        self.pending_initial_configure.insert(win);

        // One timer per new toplevel preserves the 250 ms safety bound without
        // waking the compositor 20 times a second for the rest of the session.
        let timer = Timer::from_duration(INITIAL_CONFIGURE_TIMEOUT);
        if let Err(error) = self.loop_handle.insert_source(timer, move |_, _, state| {
            state.ensure_initial_configure_fallback(win);
            TimeoutAction::Drop
        }) {
            warn!("[udev/wayland] could not arm initial configure fallback for {win:?}: {error}");
            // Losing the timer must not leave the client stalled forever.
            self.ensure_initial_configure_fallback(win);
        }

        self.push_event(BackendEvent::WindowCreated(win));
        self.needs_redraw = true;
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        if crate::backend::wayland_udev::remote_popup::popup_created(self, &surface) {
            crate::backend::wayland_udev::remote_keyboard::revoke_other_inputs_for_authorized_popup(
                self,
            );
        } else {
            crate::backend::wayland_udev::remote_keyboard::revoke(
                self,
                crate::backend::wayland_udev::remote_keyboard::SEAT,
            );
        }
        // Store the initial positioner state and compute a constrained geometry.
        surface.with_pending_state(|state| {
            state.positioner = positioner;
            state.geometry = state.positioner.get_geometry();
        });
        self.unconstrain_popup(&surface);
        let _ = surface.send_configure();

        let id = surface.wl_surface().id();
        self.popup_order.push(id.clone());
        let _ = self
            .popup_manager
            .track_popup(PopupKind::Xdg(surface.clone()));
        self.popups.insert(id, surface);
        self.needs_redraw = true;
    }

    fn grab(
        &mut self,
        surface: PopupSurface,
        seat_resource: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        serial: Serial,
    ) {
        if crate::backend::wayland_udev::remote_popup::popup_grab(
            self,
            &surface,
            &seat_resource,
            serial,
        ) {
            return;
        }
        let popup = PopupKind::Xdg(surface.clone());
        let seat = self.seat.clone();
        let Ok(root) = find_popup_root_surface(&popup) else {
            surface.send_popup_done();
            return;
        };
        let Some(client) = surface.wl_surface().client() else {
            return;
        };
        if self.session_locked
            || Seat::<Self>::from_resource(&seat_resource).as_ref() != Some(&seat)
            || !seat_resource
                .id()
                .same_client_as(&surface.wl_surface().id())
            || !root.id().same_client_as(&surface.wl_surface().id())
        {
            surface.send_popup_done();
            return;
        }
        let parent = surface.get_parent_surface();
        let nested = self.active_popup_grab.as_ref().is_some_and(|grab| {
            !grab.has_ended()
                && grab.current_grab() == parent
                && parent
                    .as_ref()
                    .is_some_and(|p| p.id().same_client_as(&root.id()))
        });
        // A popup without an explicit parent grab cannot start a new chain.
        if parent.as_ref() != Some(&root) && !nested {
            surface.send_popup_done();
            return;
        }
        let continuation = popup_chain_serial_authorized(
            nested,
            self.active_popup_grab
                .as_ref()
                .filter(|grab| !grab.has_ended())
                .map(|grab| grab.serial().into()),
            serial.into(),
        );
        let pointer = seat.get_pointer();
        let touch = seat.get_touch();
        let keyboard = seat.get_keyboard();
        // Consume the local click on a press-time grab too, so a toolkit
        // cannot use the release to start a second popup after dismissing it.
        let click =
            parent.as_ref() == Some(&root) && self.take_popup_click(&root, serial, Instant::now());
        let pointer_input = pointer.as_ref().is_some_and(|pointer| {
            pointer.has_grab(serial)
                && pointer.client_pointers(&client).next().is_some()
                && pointer
                    .grab_start_data()
                    .and_then(|data| data.focus)
                    .is_some_and(|(focus, _)| focus.id().same_client_as(&root.id()))
        });
        let touch_input = touch.as_ref().is_some_and(|touch| {
            touch.has_grab(serial)
                && touch.client_touch(&client).next().is_some()
                && touch
                    .grab_start_data()
                    .and_then(|data| data.focus)
                    .is_some_and(|(focus, _)| focus.id().same_client_as(&root.id()))
        });
        let keyboard_input =
            self.recent_popup_keys
                .consume(serial.into(), &client.id(), Instant::now());
        if !popup_input_authorized(
            continuation,
            pointer_input || click,
            touch_input,
            keyboard_input,
        ) {
            surface.send_popup_done();
            return;
        }
        let previous = self
            .active_popup_grab
            .as_ref()
            .filter(|grab| !grab.has_ended())
            .map(|grab| grab.serial());
        if keyboard.as_ref().is_some_and(|kbd| {
            kbd.is_grabbed()
                && !kbd.has_grab(serial)
                && !previous.is_some_and(|old| kbd.has_grab(old))
        }) {
            surface.send_popup_done();
            return;
        }
        let Ok(grab) = self.popup_manager.grab_popup(root, popup, &seat, serial) else {
            return;
        };
        if self.popup_grab_prev_kbd_focus.is_none() {
            self.popup_grab_prev_kbd_focus = keyboard.as_ref().and_then(|kbd| kbd.current_focus());
        }
        self.popup_grab_toplevel = self.popup_root_toplevel(&surface, 0);
        if let Some(keyboard) = keyboard {
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        // Keep the backend's implicit pointer/touch grabs. They retain the
        // actual down serial and expire on release; replacing them with a
        // long-lived popup pointer grab would make stale serials look current
        // and lose later button serials needed by legitimate child popups.
        self.active_popup_grab = Some(grab);
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        crate::backend::wayland_udev::remote_popup::popup_destroyed(self, surface.wl_surface());
        surface.with_pending_state(|state| {
            state.positioner = positioner;
            state.geometry = state.positioner.get_geometry();
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, output: Option<WlOutput>) {
        let Some(window) = self.xdg_state_request_window(&surface) else {
            return;
        };
        if let Some(remap) = self.withdrawn_native_windows.get_mut(&window) {
            remap.fullscreen = true;
            remap.fullscreen_output = output;
        } else {
            self.request_xdg_fullscreen(window, output);
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.xdg_state_request_window(&surface) {
            if let Some(remap) = self.withdrawn_native_windows.get_mut(&window) {
                remap.fullscreen = false;
                remap.fullscreen_output = None;
            } else {
                self.request_window_state(window, NetWmState::Fullscreen, false);
            }
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.xdg_maximize_request(&surface, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.xdg_maximize_request(&surface, false);
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        {
            if let Some(remap) = self.withdrawn_native_windows.get_mut(&window) {
                remap.minimized = true;
            } else {
                self.request_window_state(window, NetWmState::Hidden, true);
            }
        }
    }

    fn move_request(
        &mut self,
        surface: ToplevelSurface,
        seat: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        serial: Serial,
    ) {
        let Some(seat) = Seat::<Self>::from_resource(&seat) else {
            return;
        };
        let Some(button) = xdg_seat_has_interactive_grab(&seat, serial) else {
            return;
        };
        let Some(window) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        else {
            return;
        };
        // Same shared drag pipeline as XWayland / `_NET_WM_MOVERESIZE`: a
        // maximized window is unmaximized when the pointer drag activates.
        self.push_event(BackendEvent::MoveResizeRequest {
            window,
            direction: 8, // _NET_WM_MOVERESIZE_MOVE
            button,
        });
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let Some(seat) = Seat::<Self>::from_resource(&seat) else {
            return;
        };
        let Some(button) = xdg_seat_has_interactive_grab(&seat, serial) else {
            return;
        };
        let Some(direction) = xdg_resize_edge_direction(edges) else {
            return;
        };
        let Some(window) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        else {
            return;
        };
        self.push_event(BackendEvent::MoveResizeRequest {
            window,
            direction,
            button,
        });
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(win) = self.surface_to_window.remove(&surface.wl_surface().id()) {
            info!("[udev/wayland] toplevel_destroyed win={win:?}");
            self.remove_wayland_window(win);
        }
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        crate::backend::wayland_udev::remote_popup::popup_destroyed(self, surface.wl_surface());
        self.popup_manager.cleanup();
        if let Some(grab) = self.active_popup_grab.clone() {
            if grab.has_ended() {
                self.active_popup_grab = None;
            }
            // The grab accepts this focus: a destroyed child hands back to
            // its still-live parent, and an ended chain hands back to root.
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_focus(self, grab.current_grab(), SCOUNTER.next_serial());
            }
        }
        let id = surface.wl_surface().id();
        self.popups.remove(&id);
        self.popup_order.retain(|x| *x != id);
        self.needs_redraw = true;

        if let Some(grab_win) = self.popup_grab_toplevel {
            let any_left = self
                .popups
                .values()
                .any(|p| self.popup_root_toplevel(p, 0) == Some(grab_win));
            if !any_left {
                self.popup_grab_toplevel = None;

                // Restore keyboard focus to what it was before the popup grab.
                let serial = SCOUNTER.next_serial();
                if let Some(prev) = self.popup_grab_prev_kbd_focus.take() {
                    self.set_keyboard_focus(Some(prev), serial);
                } else if let Some(surface) = self.surface_for_window(grab_win) {
                    self.set_keyboard_focus(Some(surface), serial);
                }
            }
        }
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        let Some(win) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        else {
            return;
        };

        let app_id = with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap()
                .app_id
                .clone()
                .unwrap_or_default()
        });

        info!(
            "[udev/wayland] app_id_changed win={win:?} app_id={}",
            app_id
        );

        self.window_app_id.insert(win, app_id.clone());

        if let Some(handle) = self.foreign_toplevel_handles.get(&win) {
            handle.send_app_id(&app_id);
            handle.send_done();
        }
        if let Some(ref ftm) = self.foreign_toplevel_mgmt {
            ftm.update_app_id(win, &app_id);
        }

        self.push_event(BackendEvent::PropertyChanged {
            window: win,
            kind: PropertyKind::Class,
        });
        if self.is_dialog_like_toplevel(win) {
            self.push_event(BackendEvent::PropertyChanged {
                window: win,
                kind: PropertyKind::WindowType,
            });
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        let Some(win) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        else {
            return;
        };

        let title = with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap()
                .title
                .clone()
                .unwrap_or_default()
        });

        info!("[udev/wayland] title_changed win={win:?} title={}", title);

        self.window_title.insert(win, title.clone());

        if let Some(handle) = self.foreign_toplevel_handles.get(&win) {
            handle.send_title(&title);
            handle.send_done();
        }
        if let Some(ref ftm) = self.foreign_toplevel_mgmt {
            ftm.update_title(win, &title);
        }

        self.push_event(BackendEvent::PropertyChanged {
            window: win,
            kind: PropertyKind::Title,
        });
        if self.is_dialog_like_toplevel(win) {
            self.push_event(BackendEvent::PropertyChanged {
                window: win,
                kind: PropertyKind::WindowType,
            });
        }
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        let Some(win) = self
            .surface_to_window
            .get(&surface.wl_surface().id())
            .copied()
        else {
            return;
        };

        self.push_event(BackendEvent::PropertyChanged {
            window: win,
            kind: PropertyKind::TransientFor,
        });
        self.push_event(BackendEvent::PropertyChanged {
            window: win,
            kind: PropertyKind::WindowType,
        });
    }
}

/// Match the edge used by Smithay’s layer map. A corner needs an explicit
/// edge (layer-shell v5). With three anchors the unpaired edge wins.
fn layer_exclusive_edge(
    anchor: Anchor,
    explicit: Option<Anchor>,
) -> Option<xbar_core::placement::BarEdge> {
    use xbar_core::placement::BarEdge;
    let edges = explicit.unwrap_or(anchor);
    let top = edges.contains(Anchor::TOP);
    let bottom = edges.contains(Anchor::BOTTOM);
    let left = edges.contains(Anchor::LEFT);
    let right = edges.contains(Anchor::RIGHT);
    match (top != bottom, left != right) {
        (true, false) => Some(if top { BarEdge::Top } else { BarEdge::Bottom }),
        (false, true) => Some(if left { BarEdge::Left } else { BarEdge::Right }),
        _ => None,
    }
}

fn layer_policy_info(
    surface: &WlrLayerSurface,
    origin: Point<i32, Logical>,
) -> (Layer, LayerSurfaceInfo) {
    surface.with_cached_state(|data| {
        (
            data.layer,
            LayerSurfaceInfo {
                output_origin: Some((origin.x, origin.y)),
                exclusive_zone: data.exclusive_zone.into(),
                exclusive_edge: layer_exclusive_edge(data.anchor, data.exclusive_edge),
                anchor_top: data.anchor.contains(Anchor::TOP),
                anchor_bottom: data.anchor.contains(Anchor::BOTTOM),
                anchor_left: data.anchor.contains(Anchor::LEFT),
                anchor_right: data.anchor.contains(Anchor::RIGHT),
            },
        )
    })
}

impl JwmWaylandState {
    fn layer_on_disabled_output(&self, win: WindowId) -> bool {
        if self.soft_disabled_outputs.is_empty() {
            return false;
        }
        self.layer_surfaces.get(&win).is_some_and(|(surface, _)| {
            self.outputs.iter().any(|output| {
                self.soft_disabled_outputs.contains(&output.name())
                    && layer_map_for_output(output)
                        .layers()
                        .any(|layer| layer.wl_surface() == surface)
            })
        })
    }

    /// LayerMap belongs to an Output instance. Rebuilding KMS can replace
    /// that instance while keeping the connector and every client alive.
    /// An unplug, in contrast, ends the layer role's visible lifetime.
    #[cfg(any(feature = "backend-wayland-udev", test))]
    pub(crate) fn reconcile_layer_outputs(&mut self, previous: &[Output]) {
        if self.layer_surfaces.is_empty() {
            return;
        }
        for old in previous {
            if self.outputs.contains(old) {
                continue;
            }
            let replacement = self
                .outputs
                .iter()
                .find(|o| o.name() == old.name())
                .cloned();
            let layers = {
                let mut map = layer_map_for_output(old);
                let layers: Vec<_> = map.layers().cloned().collect();
                for layer in layers.iter().rev() {
                    map.unmap_layer(layer);
                }
                layers
            };
            for layer in layers {
                if let Some(output) = &replacement
                    && layer_map_for_output(output).map_layer(&layer).is_ok()
                {
                    continue;
                }
                layer.layer_surface().send_close();
                let surface = layer.wl_surface();
                self.release_layer_keyboard_focus(surface);
                if let Some(win) = self.surface_to_window.remove(&surface.id()) {
                    self.remove_wayland_window(win);
                }
            }
            self.request_client_flush();
            self.needs_redraw = true;
        }
    }

    /// A disabled head still owns its layer roles and their last buffers.
    /// Withdraw the reservations while it is dark. Re-adopt buffered layers
    /// *after* policy has learned which monitor owns the enabled output.
    #[cfg(any(feature = "backend-wayland-udev", test))]
    pub(crate) fn sync_layer_visibility(&mut self) {
        if self.layer_surfaces.is_empty()
            || (self.soft_disabled_outputs.is_empty() && self.withdrawn_native_windows.is_empty())
        {
            return;
        }
        for output in self.outputs.clone() {
            let disabled = self.soft_disabled_outputs.contains(&output.name());
            // Restoring keyboard focus may call back into seat policy.
            // Release the non-reentrant layer-map guard before doing so.
            let layers: Vec<_> = layer_map_for_output(&output).layers().cloned().collect();
            for layer in layers {
                let surface = layer.wl_surface();
                let Some(&win) = self.surface_to_window.get(&surface.id()) else {
                    continue;
                };
                if disabled {
                    self.release_layer_keyboard_focus(surface);
                    self.withdraw_native_window(win);
                } else if self.withdrawn_native_windows.contains_key(&win)
                    && !layer.geometry().size.is_empty()
                    && self.manager_allows_surface_map(win)
                {
                    self.map_native_buffer(win);
                }
            }
        }
    }

    fn detach_layer(&mut self, surface: &WlSurface) {
        self.release_layer_keyboard_focus(surface);
        for output in self.outputs.clone() {
            let mut map = layer_map_for_output(&output);
            let layer = map
                .layers()
                .find(|layer| layer.wl_surface() == surface)
                .cloned();
            if let Some(layer) = layer {
                map.unmap_layer(&layer);
                self.sync_arranged_layers(&output, &map, None);
                self.needs_redraw = true;
                break;
            }
        }
    }

    fn arrange_committed_layer(&mut self, surface: &WlSurface) {
        for index in 0..self.outputs.len() {
            let output = self.outputs[index].clone();
            let mut map = layer_map_for_output(&output);
            if map
                .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                .is_none()
            {
                continue;
            }
            let initial_configure_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<LayerSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .initial_configure_sent
            });
            // The initial configure follows the first state commit. No buffer
            // may be attached until the client has acknowledged this size.
            if map.arrange() {
                self.needs_redraw = true;
            }
            if !initial_configure_sent
                && let Some(layer) = map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
            {
                layer.layer_surface().send_configure();
                self.needs_redraw = true;
            }
            self.sync_arranged_layers(&output, &map, Some(surface));
            break;
        }
    }

    /// An exclusive panel can move other layers without those clients
    /// committing again. Publish all affected rectangles after each arrange.
    fn sync_arranged_layers(
        &mut self,
        output: &Output,
        map: &smithay::desktop::LayerMap,
        committed: Option<&WlSurface>,
    ) {
        let origin = output.current_location();
        for layer in map.layers() {
            let Some(&win) = self.surface_to_window.get(&layer.wl_surface().id()) else {
                continue;
            };
            if committed == Some(layer.wl_surface()) {
                let (level, info) = layer_policy_info(layer.layer_surface(), origin);
                let old = self.window_layer_info.insert(win, info);
                let level_changed = self
                    .layer_surfaces
                    .get_mut(&win)
                    .is_some_and(|(_, current)| std::mem::replace(current, level) != level);
                if level_changed || old != Some(info) {
                    self.needs_redraw = true;
                    self.push_event(BackendEvent::PropertyChanged {
                        window: win,
                        kind: PropertyKind::WindowType,
                    });
                }
            } else if let Some(info) = self.window_layer_info.get_mut(&win) {
                // Don't read uncommitted anchors or replace the initial layer
                // declared by get_layer_surface with cached defaults.
                info.output_origin = Some((origin.x, origin.y));
            }

            let Some(geo) = map.layer_geometry(layer) else {
                continue;
            };
            let x = origin.x.saturating_add(geo.loc.x);
            let y = origin.y.saturating_add(geo.loc.y);
            let w = geo.size.w.max(0) as u32;
            let h = geo.size.h.max(0) as u32;
            if self
                .window_geometry
                .get(&win)
                .is_some_and(|old| (old.x, old.y, old.w, old.h) == (x, y, w, h))
            {
                continue;
            }
            self.window_geometry.insert(
                win,
                Geometry {
                    x,
                    y,
                    w,
                    h,
                    border: 0,
                },
            );
            self.push_event(BackendEvent::WindowConfigured {
                window: win,
                x,
                y,
                width: w,
                height: h,
                border_width: 0,
            });
        }
    }
}

impl WlrLayerShellHandler for JwmWaylandState {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        output: Option<WlOutput>,
        layer: Layer,
        namespace: String,
    ) {
        let output = if let Some(resource) = output {
            Output::from_resource(&resource).filter(|output| self.outputs.contains(output))
        } else {
            // If the client didn't pick an output, prefer the one under the pointer.
            let location = self.pointer_location;
            let mut active = self
                .outputs
                .iter()
                .filter(|o| !self.soft_disabled_outputs.contains(&o.name()));
            active
                .clone()
                .find_map(|o| {
                    let rect = super::layer::seat_bounds(o)?;
                    if rect.to_f64().contains(location) {
                        Some(o.clone())
                    } else {
                        None
                    }
                })
                .or_else(|| active.next().cloned())
        };
        let Some(output) = output else {
            surface.send_close();
            self.request_client_flush();
            return;
        };

        // Only the role and output have been negotiated. Anchors, size and
        // margins become reliable at the first commit.
        log::debug!(
            "[layer-shell] new_surface ns='{namespace}' layer={layer:?} output={}",
            output.name()
        );

        let win = self.alloc_window_id();
        let obj_id = surface.wl_surface().id();

        let origin = output.current_location();
        let (_, layer_info) = layer_policy_info(&surface, origin);

        // Track as a JWM window so status bars (and other docks) can be detected via title/app_id.
        self.surface_to_window.insert(obj_id, win);
        self.layer_surfaces
            .insert(win, (surface.wl_surface().clone(), layer));
        self.window_layer_info.insert(win, layer_info);

        // The first arrange may replace this placeholder with a zero-sized
        // rectangle. Output ownership stays in the layer metadata.
        self.window_geometry.insert(
            win,
            Geometry {
                x: origin.x,
                y: origin.y,
                w: 1,
                h: 1,
                border: 0,
            },
        );
        self.window_title.insert(win, namespace.clone());
        self.window_app_id.insert(win, namespace.clone());
        self.window_is_fullscreen.insert(win, false);

        if self.soft_disabled_outputs.contains(&output.name()) {
            self.withdrawn_native_windows
                .insert(win, NativeRemap::default());
        } else {
            self.push_event(BackendEvent::WindowCreated(win));
        }
        let mut map = layer_map_for_output(&output);
        let _ = map.map_layer(&DesktopLayerSurface::new(surface, namespace));
        self.needs_redraw = true;
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        self.detach_layer(surface.wl_surface());

        // The wl_surface may outlive its layer role and even take a new one,
        // which allocates a fresh WindowId. Retire this role's window now, as
        // `toplevel_destroyed` does, so policy drops its strut and entry.
        if let Some(win) = self.surface_to_window.remove(&surface.wl_surface().id()) {
            info!("[udev/wayland] layer_destroyed win={win:?}");
            self.remove_wayland_window(win);
        }
    }
}

/// Find the X11 window whose recorded `WL_SURFACE_ID` matches a committed surface's protocol id.
///
/// XWayland < 23.1 associates content via the legacy `WL_SURFACE_ID` atom, which smithay records
/// as `X11Surface::wl_surface_id()` but never auto-associates (only the modern xwayland_shell path
/// does). We resolve the link ourselves in the commit handler; this is the pure matching core,
/// kept separate so it can be unit-tested without a live Wayland server.
fn match_x11_window_by_surface_id(
    candidates: impl IntoIterator<Item = (WindowId, Option<u32>)>,
    protocol_id: u32,
) -> Option<WindowId> {
    candidates
        .into_iter()
        .find(|(_, id)| *id == Some(protocol_id))
        .map(|(win, _)| win)
}

/// The logical size an output covers: its mode scaled down by the output
/// scale, then rotated by its transform. Session-lock surfaces are
/// configured with it and hit-tested against it.
pub(crate) fn output_logical_size(
    mode_size: smithay::utils::Size<i32, smithay::utils::Physical>,
    scale: f64,
    transform: smithay::utils::Transform,
) -> smithay::utils::Size<i32, Logical> {
    transform.transform_size(mode_size.to_f64().to_logical(scale).to_i32_round())
}

/// What JWM knows about the managed window an XWayland ConfigureRequest
/// names.
#[derive(Debug, Clone, Copy)]
struct ManagedXwaylandWindow {
    window: WindowId,
    /// A partial maximize still leaves a free axis for ConfigureRequest.
    maximized: MaximizeAxes,
    /// The geometry JWM last configured the window with, if any.
    configured: Option<Geometry>,
}

/// What an XWayland ConfigureRequest turns into.
#[derive(Debug)]
enum XwaylandConfigureRoute {
    /// A mapped window with a WindowId: shared policy decides, exactly as for
    /// an X11 ConfigureRequest. The mask names only the fields the client
    /// asked for.
    Policy {
        window: WindowId,
        mask_bits: u16,
        changes: crate::backend::api::WindowChanges,
    },
    /// A window policy has not seen yet (before its map request): nothing
    /// owns its geometry, so the request is granted over the current one.
    Grant(Rectangle<i32, Logical>),
    /// A maximized window asked to move or resize: the geometry JWM last
    /// configured is repeated without reaching policy.
    Reply(Rectangle<i32, Logical>),
}

fn route_xwayland_configure_request(
    managed: Option<ManagedXwaylandWindow>,
    current: Rectangle<i32, Logical>,
    x: Option<i32>,
    y: Option<i32>,
    w: Option<u32>,
    h: Option<u32>,
) -> XwaylandConfigureRoute {
    use crate::backend::common_define::ConfigWindowBits;

    let Some(managed) = managed else {
        return XwaylandConfigureRoute::Grant(Rectangle::new(
            (x.unwrap_or(current.loc.x), y.unwrap_or(current.loc.y)).into(),
            (
                w.map_or(current.size.w.max(1), |w| w as i32),
                h.map_or(current.size.h.max(1), |h| h as i32),
            )
                .into(),
        ));
    };
    // Only a full maximize owns the whole rectangle. Shared policy strips
    // just the locked axes on a partial maximize, and updates the restore
    // rectangle for any accepted movement on a free axis.
    if managed.maximized.both()
        && (x.is_some() || y.is_some() || w.is_some() || h.is_some())
        && let Some(g) = managed.configured
    {
        return XwaylandConfigureRoute::Reply(Rectangle::new(
            (g.x, g.y).into(),
            (g.w as i32, g.h as i32).into(),
        ));
    }
    let window = managed.window;
    let mut mask = ConfigWindowBits::empty();
    for (named, bit) in [
        (x.is_some(), ConfigWindowBits::X),
        (y.is_some(), ConfigWindowBits::Y),
        (w.is_some(), ConfigWindowBits::WIDTH),
        (h.is_some(), ConfigWindowBits::HEIGHT),
    ] {
        mask.set(bit, named);
    }
    XwaylandConfigureRoute::Policy {
        window,
        mask_bits: mask.bits(),
        changes: crate::backend::api::WindowChanges {
            x,
            y,
            width: w,
            height: h,
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod xwayland_moveresize_tests {
    use super::{xdg_resize_edge_direction, xwm_resize_edge_direction};
    use smithay::xwayland::xwm::ResizeEdge as XwmResizeEdge;

    #[test]
    fn xwm_resize_edges_match_net_wm_moveresize_codes() {
        assert_eq!(xwm_resize_edge_direction(XwmResizeEdge::TopLeft), 0);
        assert_eq!(xwm_resize_edge_direction(XwmResizeEdge::Top), 1);
        assert_eq!(xwm_resize_edge_direction(XwmResizeEdge::TopRight), 2);
        assert_eq!(xwm_resize_edge_direction(XwmResizeEdge::Right), 3);
        assert_eq!(xwm_resize_edge_direction(XwmResizeEdge::BottomRight), 4);
        assert_eq!(xwm_resize_edge_direction(XwmResizeEdge::Bottom), 5);
        assert_eq!(xwm_resize_edge_direction(XwmResizeEdge::BottomLeft), 6);
        assert_eq!(xwm_resize_edge_direction(XwmResizeEdge::Left), 7);
    }

    #[test]
    fn xwayland_moveresize_stubs_feed_the_shared_drag_pipeline() {
        let production = super::production_state_source();
        assert!(
            production.contains("fn xwm_resize_edge_direction"),
            "XWayland resize must map edges onto _NET_WM_MOVERESIZE codes"
        );
        assert!(
            production.contains("BackendEvent::MoveResizeRequest")
                && production.contains("direction: 8"),
            "XWayland move/resize stubs must emit MoveResizeRequest into Jwm drag policy"
        );
        assert!(
            !production.contains("Interactive resize not yet supported for X11 windows.")
                && !production.contains("Interactive move not yet supported for X11 windows."),
            "XWayland interactive move/resize stubs must not remain empty"
        );
    }

    #[test]
    fn xdg_moveresize_requests_feed_the_shared_drag_pipeline() {
        let production = super::production_state_source();
        assert!(
            production.contains("fn xdg_resize_edge_direction")
                && production.contains("fn xdg_seat_has_interactive_grab"),
            "xdg move/resize must map edges and require a live seat grab"
        );
        assert!(
            production.contains("fn move_request")
                && production.contains("fn resize_request")
                && production.contains("BackendEvent::MoveResizeRequest"),
            "xdg CSD move/resize must emit MoveResizeRequest so maximize is cleared on drag"
        );
        // Refuse leaving the Smithay defaults that silently ignore the request.
        let xdg_impl = production
            .split("impl XdgShellHandler for JwmWaylandState")
            .nth(1)
            .expect("XdgShellHandler impl");
        assert!(
            xdg_impl.contains("direction: 8") && xdg_impl.contains("xdg_resize_edge_direction"),
            "XdgShellHandler must not keep empty move/resize defaults"
        );
    }

    #[test]
    fn xdg_resize_edges_match_net_wm_moveresize_codes() {
        use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge;
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::TopLeft), Some(0));
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::Top), Some(1));
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::TopRight), Some(2));
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::Right), Some(3));
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::BottomRight), Some(4));
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::Bottom), Some(5));
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::BottomLeft), Some(6));
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::Left), Some(7));
        assert_eq!(xdg_resize_edge_direction(ResizeEdge::None), None);
    }
}

#[cfg(test)]
mod smithay_feature_follow_tests {
    use super::JwmWaylandState;
    use crate::backend::common_define::WindowId;
    use smithay::xwayland::xwm::{MwmDecorationsHint, MwmHints};

    #[test]
    fn foreign_toplevel_identifier_is_stable_ascii_and_protocol_sized() {
        let win = WindowId::from_raw(0xabcdu64);
        let id = JwmWaylandState::foreign_toplevel_identifier(win);
        assert_eq!(id, "jwm-000000000000abcd");
        assert!(!id.is_empty() && id.len() <= 32 && id.is_ascii());
        assert_eq!(
            JwmWaylandState::foreign_toplevel_identifier(win),
            id,
            "identifier must be stable for the same WindowId"
        );
    }

    #[test]
    fn motif_conversion_marks_empty_decorations_as_borderless() {
        let hints = MwmHints {
            decorations: Some(MwmDecorationsHint::empty()),
            ..MwmHints::default()
        };
        let motif = JwmWaylandState::motif_wm_hints_from_smithay(&hints);
        assert!(motif.decorations_none());
        assert_eq!(motif.flags, 1 << 1);
        assert_eq!(motif.decorations, 0);
    }

    #[test]
    fn motif_conversion_without_decorations_flag_is_not_borderless() {
        let motif = JwmWaylandState::motif_wm_hints_from_smithay(&MwmHints::default());
        assert!(!motif.decorations_none());
        assert_eq!(motif.flags, 0);
    }

    #[test]
    fn property_notify_forwards_motif_hints() {
        let production = super::production_state_source();
        assert!(
            production.contains("WmWindowProperty::MotifHints")
                && production.contains("PropertyKind::MotifHints"),
            "XWayland Motif property changes must reach JWM decoration reconcile"
        );
        assert!(
            production.contains("new_toplevel_with_identifier")
                && production.contains("foreign_toplevel_identifier"),
            "ext-foreign-toplevel-list must use a stable WindowId-backed identifier"
        );
        assert!(
            production.contains("let iconic = window.is_hidden()")
                && production.contains("set_hidden(true)"),
            "Iconic MapRequest must re-assert Hidden and skip compositor draw set"
        );
        assert!(
            production.contains("lock_surfaces.clear()")
                && production.contains("session lock requested"),
            "session lock must clear stale surfaces so a Defunct locker can be replaced"
        );
    }
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
mod xwayland_legacy_assoc_tests {
    use super::{
        JwmWaylandState, apply_manager_mapping_state, claim_initial_configure_fallback,
        manager_allows_surface_map, match_x11_window_by_surface_id, take_window_mapping_state,
    };
    use crate::backend::common_define::WindowId;
    use std::collections::HashSet;

    #[test]
    fn matches_window_with_equal_surface_id() {
        let a = WindowId::from_raw(1);
        let b = WindowId::from_raw(2);
        let candidates = vec![(a, Some(10u32)), (b, Some(20u32))];
        assert_eq!(match_x11_window_by_surface_id(candidates, 20), Some(b));
    }

    #[test]
    fn no_match_returns_none() {
        let candidates = vec![(WindowId::from_raw(1), Some(10u32))];
        assert_eq!(match_x11_window_by_surface_id(candidates, 99), None);
    }

    #[test]
    fn windows_without_recorded_id_are_ignored() {
        // A protocol id of 0 must not match a window that has no recorded WL_SURFACE_ID (None).
        let a = WindowId::from_raw(1);
        let b = WindowId::from_raw(2);
        let candidates = vec![(a, None), (b, Some(0u32))];
        assert_eq!(
            match_x11_window_by_surface_id(candidates.clone(), 0),
            Some(b)
        );
        // And a None candidate alone never matches.
        assert_eq!(match_x11_window_by_surface_id(vec![(a, None)], 0), None);
    }

    #[test]
    fn empty_candidates_returns_none() {
        let empty: Vec<(WindowId, Option<u32>)> = Vec::new();
        assert_eq!(match_x11_window_by_surface_id(empty, 5), None);
    }

    #[test]
    fn manager_unmap_survives_client_commits_until_explicit_remap() {
        let win = WindowId::from_raw(7);
        let mut mapped = HashSet::from([win]);
        let mut manager_unmapped = HashSet::new();

        apply_manager_mapping_state(&mut mapped, &mut manager_unmapped, win, false);
        assert!(!mapped.contains(&win));
        assert!(!manager_allows_surface_map(&manager_unmapped, win));

        // A later buffer commit must not resurrect a swallowed parent.
        if manager_allows_surface_map(&manager_unmapped, win) {
            mapped.insert(win);
        }
        assert!(!mapped.contains(&win));

        apply_manager_mapping_state(&mut mapped, &mut manager_unmapped, win, true);
        assert!(mapped.contains(&win));
        assert!(manager_allows_surface_map(&manager_unmapped, win));
    }

    #[test]
    fn real_client_unmap_after_manager_hide_is_observable_once() {
        let hidden = WindowId::from_raw(7);
        let visible = WindowId::from_raw(8);
        let mut mapped = HashSet::from([hidden, visible]);
        let mut manager_unmapped = HashSet::new();

        apply_manager_mapping_state(&mut mapped, &mut manager_unmapped, hidden, false);
        assert!(take_window_mapping_state(
            &mut mapped,
            &mut manager_unmapped,
            hidden
        ));
        assert!(manager_unmapped.is_empty());
        assert!(
            !take_window_mapping_state(&mut mapped, &mut manager_unmapped, hidden),
            "duplicate surface-unmap delivery must be suppressed"
        );

        assert!(take_window_mapping_state(
            &mut mapped,
            &mut manager_unmapped,
            visible
        ));
        assert!(!mapped.contains(&visible));
    }

    /// The source text of one item: from `needle` through the closing brace
    /// that matches its first opening brace.
    fn braced_item_after<'a>(source: &'a str, needle: &str) -> &'a str {
        let start = source.find(needle).expect("source item missing");
        let open = start
            + source[start..]
                .find('{')
                .expect("source item has no opening brace");
        let mut depth = 0usize;
        for (offset, byte) in source[open..].bytes().enumerate() {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &source[start..open + offset + 1];
                    }
                }
                _ => {}
            }
        }
        panic!("source item has no closing brace");
    }

    #[test]
    fn udev_window_ops_publish_manager_mapping_to_shared_state() {
        let backend = include_str!("backend.rs");
        // Each verdict is pinned inside its own method body: the flush the
        // message names is the one that follows that method's mapping write,
        // not any of the two dozen other `request_flush` calls in the file.
        for (method, mapped) in [("map_window", "true"), ("unmap_window", "false")] {
            let body = braced_item_after(backend, &format!("fn {method}(&self, win: WindowId)"));
            let publish = format!("state.set_manager_window_mapped(win, {mapped})");
            let publish_at = body
                .find(&publish)
                .unwrap_or_else(|| panic!("{method} must publish the manager mapping"));
            let flush = format!("self.{}();", "request_flush");
            let flush_at = body
                .find(&flush)
                .unwrap_or_else(|| panic!("{method} must wake the native render loop"));
            assert!(
                publish_at < flush_at,
                "{method}: the wake must follow the mapping write so the loop sees it"
            );
        }
    }

    #[test]
    fn unmanaged_pacing_has_no_periodic_barrier_tree_scan() {
        let production = super::production_state_source();
        assert!(production.contains("CommitTimingManagerState::unmanaged"));
        assert!(production.contains("FifoManagerState::unmanaged"));
        assert!(!production.contains("pub fn signal_due_commit_timing_barriers"));
        assert!(!production.contains("pub fn signal_surface_pacing_barriers"));
        assert!(
            !production.contains("get::<CommitTimerBarrierStateUserData>()"),
            "unmanaged mode must not pretend Smithay created managed barriers"
        );
    }

    #[test]
    fn initial_configure_fallback_is_per_toplevel_and_one_shot() {
        let production = super::production_state_source();
        let arm = format!("Timer::from_duration({})", "INITIAL_CONFIGURE_TIMEOUT");
        assert_eq!(
            production.matches(&arm).count(),
            1,
            "exactly one arming site: the toplevel constructor"
        );
        assert!(production.contains("state.ensure_initial_configure_fallback(win)"));
        assert!(production.contains("TimeoutAction::Drop"));

        // The backends neither arm the timer nor claim the fallback
        // themselves; a second, per-backend timer firing for every toplevel
        // is the duplicate this test exists to keep out.
        for backend in [
            include_str!("backend.rs"),
            include_str!("../wayland_nested/window.rs"),
            include_str!("../wayland_x11/backend.rs"),
            include_str!("../wayland_winit/backend.rs"),
        ] {
            for needle in [
                "ensure_initial_configure_timeout".to_string(),
                "INITIAL_CONFIGURE_TIMEOUT".to_string(),
                format!("ensure_initial_configure_{}(", "fallback"),
            ] {
                assert!(
                    !backend.contains(&needle),
                    "backends must not arm or claim the initial configure fallback: `{needle}`"
                );
            }
        }
    }

    #[test]
    fn initial_configure_claims_are_independent_and_consumed_once() {
        let a = WindowId::from_raw(41);
        let b = WindowId::from_raw(42);
        let mut pending = HashSet::from([a, b]);

        assert!(claim_initial_configure_fallback(&mut pending, a));
        assert!(!claim_initial_configure_fallback(&mut pending, a));
        assert!(pending.contains(&b), "one timer consumed another window");

        // Normal configure/destroy paths use the same removal. Their later
        // timer callback must therefore be a no-op.
        pending.remove(&b);
        assert!(!claim_initial_configure_fallback(&mut pending, b));
    }

    #[test]
    fn independent_first_window_dialog_hint_is_not_popup_like() {
        assert!(!JwmWaylandState::should_honor_dialog_hint(false));
    }

    #[test]
    fn dialog_hint_is_honored_for_parent() {
        assert!(JwmWaylandState::should_honor_dialog_hint(true));
    }

    #[test]
    fn unparented_dialog_hint_is_not_popup_like() {
        assert!(!JwmWaylandState::should_honor_dialog_hint(false));
    }
}

#[cfg(test)]
mod ime_popup_warn_tests {
    use super::ime_popup_warn_due;
    use std::collections::HashSet;

    // `im_popup_positions` swaps its warned set for the failures of the
    // current call at the end of the pass; these tests model that swap
    // directly with plain integer keys (a real key is a popup's `ObjectId`
    // plus the failure kind, and `ObjectId` has no test constructor).

    #[test]
    fn a_persistent_failure_warns_once_not_once_per_frame() {
        let mut warned = HashSet::new();
        // First frame the failure occurs: the warn is due.
        let mut failing = HashSet::new();
        assert!(ime_popup_warn_due(&warned, &mut failing, 7u32));
        warned = failing;
        // Every later frame while it persists: silent, and the key stays.
        for _ in 0..3 {
            let mut failing = HashSet::new();
            assert!(!ime_popup_warn_due(&warned, &mut failing, 7u32));
            warned = failing;
        }
        assert!(warned.contains(&7u32));
    }

    #[test]
    fn a_cleared_failure_may_warn_again() {
        let mut warned = HashSet::new();
        let mut failing = HashSet::new();
        assert!(ime_popup_warn_due(&warned, &mut failing, 7u32));
        warned = failing;
        assert!(warned.contains(&7u32));
        // A call on which the popup no longer fails — or is gone — records
        // nothing, so the swap drops the key...
        warned = HashSet::new();
        assert!(warned.is_empty());
        // ...and the failure's next occurrence warns again.
        let mut failing = HashSet::new();
        assert!(ime_popup_warn_due(&warned, &mut failing, 7u32));
        warned = failing;
        assert!(warned.contains(&7u32));
    }

    #[test]
    fn distinct_failures_of_one_popup_warn_independently() {
        let mut warned = HashSet::new();
        let mut failing = HashSet::new();
        assert!(ime_popup_warn_due(&warned, &mut failing, (7u32, 0u8)));
        assert!(ime_popup_warn_due(&warned, &mut failing, (7u32, 1u8)));
        warned = failing;
        let mut failing = HashSet::new();
        assert!(!ime_popup_warn_due(&warned, &mut failing, (7u32, 0u8)));
        assert!(!ime_popup_warn_due(&warned, &mut failing, (7u32, 1u8)));
        warned = failing;
        assert_eq!(warned.len(), 2);
    }
}

#[cfg(test)]
mod clipboard_io_tests {
    use super::{
        is_png_clipboard_mime, is_text_clipboard_mime, read_clipboard_payload,
        selection_payload_for_mime, set_clipboard_fd_nonblocking, try_acquire_clipboard_io_permit,
        write_clipboard_payload,
    };
    use crate::backend::clipboard_offer::ClipboardOffer;
    use nix::unistd::pipe;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn fill_pipe(writer: &mut File) {
        set_clipboard_fd_nonblocking(writer.as_raw_fd(), true).unwrap();
        let chunk = [0u8; 4096];
        loop {
            match writer.write(&chunk) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill test pipe: {error}"),
            }
        }
        // Model the old implementation precisely: its write_all operated on a
        // blocking client fd and would park here forever.
        set_clipboard_fd_nonblocking(writer.as_raw_fd(), false).unwrap();
    }

    #[test]
    fn clipboard_write_deadline_retires_a_client_that_never_reads() {
        let (read_end, write_end) = pipe().unwrap();
        let mut reader = File::from(read_end);
        let mut writer = File::from(write_end);
        fill_pipe(&mut writer);
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || {
            let result = write_clipboard_payload(writer, b"x", Duration::from_millis(40));
            let _ = sender.send(result);
        });

        let result = match receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(result) => result,
            Err(error) => {
                // Free one pipe slot before failing so a regressed blocking
                // write cannot leave the test worker behind.
                let mut slot = [0u8; 4096];
                reader.read_exact(&mut slot).unwrap();
                worker.join().unwrap();
                panic!("clipboard writer did not honor its deadline: {error}");
            }
        };
        worker.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn clipboard_read_deadline_retires_an_owner_that_never_writes() {
        let (read_end, write_end) = pipe().unwrap();
        let reader = File::from(read_end);
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || {
            let result = read_clipboard_payload(reader, 16, Duration::from_millis(40));
            let _ = sender.send(result);
        });

        let result = match receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(result) => result,
            Err(error) => {
                // Closing the held-open write end releases a regressed
                // read_to_end before the test reports the failure.
                drop(write_end);
                worker.join().unwrap();
                panic!("clipboard reader did not honor its deadline: {error}");
            }
        };
        drop(write_end);
        worker.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn undrained_clipboard_backlog_keeps_only_the_newest_generations() {
        let mut queue = Vec::new();
        let limit = super::MAX_QUEUED_COPIES as u64;
        for generation in (1..=2 * limit).rev() {
            super::enqueue_clipboard_copy(&mut queue, generation, generation);
            assert!(queue.len() <= super::MAX_QUEUED_COPIES);
        }
        let mut delivered = 0;
        assert_eq!(
            super::order_clipboard_captures(queue, &mut delivered),
            (limit + 1..=2 * limit).collect::<Vec<_>>()
        );
    }

    #[test]
    fn clipboard_permits_reject_zero_and_saturated_limits() {
        let empty = AtomicUsize::new(0);
        assert!(try_acquire_clipboard_io_permit(&empty, 0).is_none());
        let full = AtomicUsize::new(usize::MAX);
        assert!(try_acquire_clipboard_io_permit(&full, usize::MAX).is_none());
        assert_eq!(full.load(std::sync::atomic::Ordering::Relaxed), usize::MAX);
    }

    #[test]
    fn clipboard_worker_permits_bound_concurrency_and_are_reusable() {
        let active = AtomicUsize::new(0);
        let first = try_acquire_clipboard_io_permit(&active, 2).unwrap();
        let second = try_acquire_clipboard_io_permit(&active, 2).unwrap();
        assert!(try_acquire_clipboard_io_permit(&active, 2).is_none());

        drop(first);
        let replacement = try_acquire_clipboard_io_permit(&active, 2).unwrap();
        drop((second, replacement));
        assert_eq!(active.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn text_offers_only_serve_text_mimes() {
        let offer = ClipboardOffer::Text("hello".into());
        assert_eq!(
            selection_payload_for_mime(&offer, "text/plain;charset=utf-8"),
            Some(b"hello".as_slice())
        );
        assert_eq!(
            selection_payload_for_mime(&offer, "UTF8_STRING"),
            Some(b"hello".as_slice())
        );
        assert_eq!(
            selection_payload_for_mime(&offer, "text/html"),
            Some(b"hello".as_slice())
        );
        assert_eq!(selection_payload_for_mime(&offer, "image/png"), None);
        assert!(is_text_clipboard_mime("STRING"));
        assert!(!is_text_clipboard_mime("image/png"));
    }

    #[test]
    fn png_offers_only_serve_image_png() {
        let offer = ClipboardOffer::Png(vec![0x89, 0x50, 0x4e, 0x47]);
        assert_eq!(
            selection_payload_for_mime(&offer, "image/png"),
            Some(&[0x89, 0x50, 0x4e, 0x47][..])
        );
        assert_eq!(
            selection_payload_for_mime(&offer, "IMAGE/PNG"),
            Some(&[0x89, 0x50, 0x4e, 0x47][..])
        );
        assert_eq!(
            selection_payload_for_mime(&offer, "text/plain;charset=utf-8"),
            None
        );
        assert_eq!(selection_payload_for_mime(&offer, "image/jpeg"), None);
        assert!(is_png_clipboard_mime("image/png"));
        assert!(!is_png_clipboard_mime("text/plain"));
    }

    #[test]
    fn send_selection_mime_branching_is_pinned_in_source() {
        let production = super::production_state_source();
        let handler = production
            .split("impl SelectionHandler for JwmWaylandState")
            .nth(1)
            .expect("SelectionHandler impl");
        assert!(
            handler.contains("selection_payload_for_mime(offer, &mime_type)"),
            "SelectionHandler::send_selection must mime-match before writing"
        );
        assert!(
            production.contains("fn is_text_clipboard_mime")
                && production.contains("fn is_png_clipboard_mime"),
            "text and PNG MIME matchers must exist"
        );
        assert!(
            !handler.contains("clipboard_offered.as_deref()"),
            "send_selection must not treat every offer as bare text"
        );
    }
}

#[cfg(test)]
#[path = "subsurface_tests.rs"]
mod subsurface_tests;

#[cfg(test)]
mod protocol_hardening_tests {
    use super::{
        JwmClientState, JwmWaylandState, ManagedXwaylandWindow, XDG_ACTIVATION_TOKEN_LIFETIME,
        XwaylandConfigureRoute, frame_callback_timestamp, order_clipboard_captures,
        output_logical_size, route_xwayland_configure_request,
    };
    use crate::backend::api::{
        BackendEvent, Geometry, MaximizeAxes, NetWmAction, NetWmState, WindowType,
    };
    use crate::backend::clipboard_offer::CapturedClipboard;
    use crate::backend::common_define::{ConfigWindowBits, WindowId};
    use crate::backend::wayland_udev::image_copy_capture::wire_test_client::{Server, test_output};
    use smithay::reexports::wayland_server::Resource;
    use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
    use smithay::utils::{Rectangle, Serial, Transform};
    use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat;
    use smithay::wayland::security_context::SecurityContext;
    use smithay::wayland::selection::SelectionTarget;
    use smithay::wayland::selection::data_device::current_data_device_selection_userdata;
    use smithay::wayland::session_lock::SessionLockHandler;
    use smithay::wayland::xdg_activation::{
        XdgActivationHandler, XdgActivationToken, XdgActivationTokenData,
    };
    use smithay::wayland::xwayland_keyboard_grab::XWaylandKeyboardGrabHandler;
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A raw client whose client data the test chooses (the shared wire
    /// client always connects as an ordinary client) and whose server-side
    /// handle can look up the objects it created.
    struct RawClient {
        peer: UnixStream,
        handle: smithay::reexports::wayland_server::Client,
        globals: Vec<(u32, String, u32)>,
        next_id: u32,
    }

    impl RawClient {
        fn connect(server: &mut Server, data: JwmClientState) -> Self {
            let (server_end, peer) = UnixStream::pair().expect("create Wayland socket pair");
            let handle = server
                .display
                .handle()
                .insert_client(server_end, Arc::new(data))
                .expect("insert raw Wayland client");
            peer.set_nonblocking(true)
                .expect("make the test peer non-blocking");
            let mut client = Self {
                peer,
                handle,
                globals: Vec::new(),
                next_id: 2,
            };
            // wl_display.get_registry(new_id=2).
            client.request(1, 1, &[2]);
            server.roundtrip();
            client.globals = client
                .events()
                .into_iter()
                .filter(|(sender, opcode, _)| *sender == 2 && *opcode == 0)
                .map(|(_, _, args)| {
                    let len = args[1] as usize;
                    let bytes: Vec<u8> = args[2..].iter().flat_map(|w| w.to_ne_bytes()).collect();
                    let interface = std::str::from_utf8(&bytes[..len - 1])
                        .expect("registry interface is UTF-8")
                        .to_owned();
                    (args[0], interface, args[2 + len.div_ceil(4)])
                })
                .collect();
            client
        }

        fn advertises(&self, interface: &str) -> bool {
            self.globals.iter().any(|(_, name, _)| name == interface)
        }

        fn new_id(&mut self) -> u32 {
            self.next_id += 1;
            self.next_id
        }

        fn bind(&mut self, interface: &str, version: u32) -> u32 {
            let name = self
                .globals
                .iter()
                .find(|(_, advertised, _)| advertised == interface)
                .map(|(name, _, _)| *name)
                .unwrap_or_else(|| panic!("{interface} is not advertised"));
            self.bind_global(name, version)
        }

        /// Bind the global registered as `name`, for interfaces advertised
        /// more than once (one wl_output per output).
        fn bind_global(&mut self, name: u32, version: u32) -> u32 {
            let (interface, advertised) = self
                .globals
                .iter()
                .find(|(advertised, _, _)| *advertised == name)
                .map(|(_, interface, version)| (interface.clone(), *version))
                .unwrap_or_else(|| panic!("global {name} is not advertised"));
            let id = self.new_id();
            let mut args = vec![name];
            args.extend(string_words(&interface));
            args.extend([version.min(advertised), id]);
            self.request(2, 0, &args);
            id
        }

        /// Registry names of every advertised `interface` global, in
        /// creation order.
        fn global_names(&self, interface: &str) -> Vec<u32> {
            self.globals
                .iter()
                .filter(|(_, advertised, _)| advertised == interface)
                .map(|(name, _, _)| *name)
                .collect()
        }

        fn request(&mut self, object: u32, opcode: u16, args: &[u32]) {
            let size = 8 + 4 * args.len() as u32;
            let mut message = Vec::with_capacity(size as usize);
            message.extend_from_slice(&object.to_ne_bytes());
            message.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
            for arg in args {
                message.extend_from_slice(&arg.to_ne_bytes());
            }
            self.peer.write_all(&message).expect("send Wayland request");
        }

        /// Every flushed event as (sender, opcode, 32-bit words).
        fn events(&mut self) -> Vec<(u32, u16, Vec<u32>)> {
            let mut bytes = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match self.peer.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => bytes.extend_from_slice(&chunk[..read]),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => panic!("read Wayland events: {error}"),
                }
            }
            let word = |at: usize| {
                u32::from_ne_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
            };
            let mut events = Vec::new();
            let mut offset = 0;
            while offset + 8 <= bytes.len() {
                let header = word(offset + 4);
                let size = (header >> 16) as usize;
                assert!(size >= 8 && offset + size <= bytes.len(), "truncated event");
                let args = (offset + 8..offset + size).step_by(4).map(word).collect();
                events.push((word(offset), header as u16, args));
                offset += size;
            }
            events
        }

        fn surface(&self, server: &Server, id: u32) -> WlSurface {
            self.handle
                .object_from_protocol_id(&server.display.handle(), id)
                .expect("the client created this wl_surface")
        }
    }

    /// A Wayland string argument as 32-bit words: length with the NUL, then
    /// the padded bytes.
    fn string_words(value: &str) -> Vec<u32> {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        let len = bytes.len() as u32;
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        std::iter::once(len)
            .chain(
                bytes
                    .chunks_exact(4)
                    .map(|w| u32::from_ne_bytes([w[0], w[1], w[2], w[3]])),
            )
            .collect()
    }

    /// Client data of a Flatpak app that `creator` connected through a
    /// security-context listener.
    fn sandboxed_client_data(creator: &RawClient) -> JwmClientState {
        JwmClientState {
            security_context: Some(SecurityContext {
                sandbox_engine: Some("org.flatpak".to_owned()),
                app_id: Some("org.example.App".to_owned()),
                instance_id: None,
                creator_client_id: creator.handle.id(),
            }),
            ..JwmClientState::default()
        }
    }

    #[test]
    fn compensating_frame_timestamps_wrap_in_the_normal_frame_time_domain() {
        for (millis, expected) in [
            (0, 0),
            (u64::from(u32::MAX), u32::MAX),
            (u64::from(u32::MAX) + 1, 0),
            (u64::from(u32::MAX) + 18, 17),
            (1_792_195_200_123, 1_792_195_200_123_u64 as u32),
        ] {
            assert_eq!(
                frame_callback_timestamp(Duration::from_millis(millis)),
                expected
            );
        }
        assert_eq!(frame_callback_timestamp(Duration::from_nanos(1_999_999)), 1);
    }

    #[test]
    fn compensating_frame_callbacks_deliver_the_current_wrapping_time_once() {
        let mut server = Server::new();
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let surface_id = client.new_id();
        client.request(compositor, 0, &[surface_id]);
        let callback_id = client.new_id();
        client.request(surface_id, 3, &[callback_id]); // wl_surface.frame
        client.request(surface_id, 6, &[]); // wl_surface.commit
        server.roundtrip();
        client.events();
        let surface = client.surface(&server, surface_id);
        let current_time = || {
            use smithay::utils::{Clock, Monotonic};
            frame_callback_timestamp(Clock::<Monotonic>::new().now().into())
        };
        let before = current_time();
        server.state.send_surface_frame_callbacks_now(&surface);
        let after = current_time();
        // A second flush must not replay the already-drained callbacks.
        server.state.send_surface_frame_callbacks_now(&surface);
        server.roundtrip();
        let timestamps: Vec<_> = client
            .events()
            .into_iter()
            .filter(|(sender, opcode, _)| *sender == callback_id && *opcode == 0)
            .map(|(_, _, args)| args[0])
            .collect();
        assert_eq!(timestamps.len(), 1);
        assert!(timestamps[0].wrapping_sub(before) <= after.wrapping_sub(before));
    }

    fn drain_events(server: &Server) -> Vec<BackendEvent> {
        server
            .backend_events
            .lock()
            .expect("backend event lock")
            .drain(..)
            .collect()
    }

    fn created_window(server: &Server) -> WindowId {
        drain_events(server)
            .into_iter()
            .find_map(|event| match event {
                BackendEvent::WindowCreated(window) => Some(window),
                _ => None,
            })
            .expect("the role reaches the backend as a window")
    }

    /// Returns the wl_surface id, the xdg_toplevel id and its window.
    fn create_toplevel(server: &mut Server, client: &mut RawClient) -> (u32, u32, WindowId) {
        let compositor = client.bind("wl_compositor", 6);
        let wm_base = client.bind("xdg_wm_base", 6);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let xdg_surface = client.new_id();
        client.request(wm_base, 2, &[xdg_surface, surface]);
        let toplevel = client.new_id();
        client.request(xdg_surface, 1, &[toplevel]);
        server.roundtrip();
        (surface, toplevel, created_window(server))
    }

    #[test]
    fn wire_fullscreen_uses_only_live_outputs_and_replies_after_policy() {
        let mut server = Server::new();
        let head = test_output("DP-3");
        head.create_global::<JwmWaylandState>(&server.display.handle());
        server.state.outputs.push(head);
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let output = client.bind("wl_output", 4);
        let (_, role, win) = create_toplevel(&mut server, &mut client);
        let manager = client.bind("zwlr_foreign_toplevel_manager_v1", 3);
        server.state.ensure_initial_configure_fallback(win);
        server.roundtrip();
        let handle = client
            .events()
            .into_iter()
            .find(|(sender, opcode, _)| *sender == manager && *opcode == 0)
            .expect("taskbar toplevel handle")
            .2[0];

        // Both xdg_toplevel and the taskbar may name the destination.
        for (sender, opcode) in [(handle, 8), (role, 11)] {
            client.request(sender, opcode, &[output]);
            server.roundtrip();
            assert!(matches!(
                drain_events(&server).as_slice(),
                [BackendEvent::FullscreenOnOutput { window, output_name }]
                    if *window == win && output_name == "DP-3"
            ));
            assert!(
                !client
                    .events()
                    .iter()
                    .any(|(id, op, _)| *id == role && *op == 0)
            );
        }
        server.state.set_window_fullscreen(win, true);
        server.state.configure_policy_window(
            win,
            Geometry {
                x: 0,
                y: 0,
                w: 64,
                h: 48,
                border: 0,
            },
            false,
        );
        assert!(!server.state.flush_owed_xdg_state_replies());
        server.roundtrip();
        let configures = |client: &mut RawClient| {
            client
                .events()
                .into_iter()
                .filter_map(|(sender, opcode, args)| {
                    (sender == role && opcode == 0).then_some(args)
                })
                .collect::<Vec<_>>()
        };
        let replies = configures(&mut client);
        assert_eq!(replies.len(), 1);
        assert_eq!(&replies[0][..2], [64, 48]);
        assert!(replies[0][3..].contains(&2)); // xdg_toplevel.state.fullscreen

        // A soft-disabled head and the old object of a replugged head
        // are both just an ordinary fullscreen request on the current head.
        server.state.soft_disabled_outputs.insert("DP-3".to_owned());
        for _ in 0..2 {
            client.request(role, 11, &[output]);
            server.roundtrip();
            assert!(matches!(
                drain_events(&server).as_slice(),
                [BackendEvent::WindowStateRequest {
                    window, state: NetWmState::Fullscreen, action: NetWmAction::Add,
                }] if *window == win
            ));
            assert!(server.state.flush_owed_xdg_state_replies());
            server.roundtrip();
            assert_eq!(configures(&mut client), replies);
            server.state.soft_disabled_outputs.clear();
            server.state.outputs = vec![test_output("DP-3")];
        }

        // A declined unset must still repeat the current state.
        client.request(role, 12, &[]);
        server.roundtrip();
        assert!(server.state.flush_owed_xdg_state_replies());
        assert!(!server.state.flush_owed_xdg_state_replies());
        server.roundtrip();
        assert_eq!(configures(&mut client), replies);
    }

    #[test]
    fn initial_configure_fallback_configures_without_relocking_the_surface() {
        // The old fallback re-entered the surface state mutex and hung the
        // compositor thread; the channel turns that hang into a failure.
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut server = Server::new();
            let mut client = RawClient::connect(&mut server, JwmClientState::default());
            let (_, toplevel, window) = create_toplevel(&mut server, &mut client);
            server.state.ensure_initial_configure_fallback(window);
            server.roundtrip();
            let configures: Vec<(u32, u32)> = client
                .events()
                .into_iter()
                .filter(|(sender, opcode, _)| *sender == toplevel && *opcode == 0)
                .map(|(_, _, args)| (args[0], args[1]))
                .collect();
            let _ = done.send(configures);
        });
        let configures = outcome
            .recv_timeout(Duration::from_secs(30))
            .expect("the initial configure fallback deadlocked on the surface state mutex");
        assert_eq!(configures, vec![(800, 600)]);
    }

    #[test]
    fn idle_inhibitors_are_counted_and_die_with_their_surface() {
        let mut server = Server::new();
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let manager = client.bind("zwp_idle_inhibit_manager_v1", 1);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let first = client.new_id();
        client.request(manager, 1, &[first, surface]);
        let second = client.new_id();
        client.request(manager, 1, &[second, surface]);
        server.roundtrip();
        assert!(server.state.idle_notifier_state.is_inhibited());

        client.request(first, 0, &[]);
        server.roundtrip();
        assert!(
            server.state.idle_notifier_state.is_inhibited(),
            "one inhibitor's destroy must not clear another on the same surface"
        );

        // A player closing its window without destroying its inhibitor:
        // Smithay never calls `uninhibit` for `second`.
        client.request(surface, 0, &[]);
        server.roundtrip();
        assert!(server.state.idle_inhibiting_surfaces.is_empty());
        assert!(!server.state.idle_notifier_state.is_inhibited());

        client.request(second, 0, &[]);
        server.roundtrip();
        assert!(!server.state.idle_notifier_state.is_inhibited());
    }

    #[test]
    fn a_crashed_client_stops_inhibiting_idle() {
        let mut server = Server::new();
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let manager = client.bind("zwp_idle_inhibit_manager_v1", 1);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let inhibitor = client.new_id();
        client.request(manager, 1, &[inhibitor, surface]);
        server.roundtrip();
        assert!(server.state.idle_notifier_state.is_inhibited());

        drop(client);
        server.roundtrip();
        assert!(server.state.idle_inhibiting_surfaces.is_empty());
        assert!(!server.state.idle_notifier_state.is_inhibited());
    }

    #[test]
    fn an_x11_copy_retires_the_offered_history_entry() {
        let mut server = Server::new();
        let state = &mut server.state;
        assert!(state.offer_clipboard_text("from history"));
        state.adopt_xwayland_selection(
            SelectionTarget::Clipboard,
            vec!["text/plain;charset=utf-8".to_owned()],
        );
        assert!(
            state.clipboard_offered.is_none(),
            "Wayland pastes would still be served the stale history entry"
        );
        assert!(current_data_device_selection_userdata(&state.seat).is_some());
    }

    #[test]
    fn a_departed_x11_owner_only_clears_its_own_selection() {
        let mut server = Server::new();
        let state = &mut server.state;
        let x11_mimes = || vec!["UTF8_STRING".to_owned()];

        // X11 copy, then a JWM history offer, then the X11 owner exits: the
        // offer is the live selection and must survive.
        state.adopt_xwayland_selection(SelectionTarget::Clipboard, x11_mimes());
        assert!(state.offer_clipboard_text("from history"));
        state.xwayland_selection_cleared(SelectionTarget::Clipboard);
        assert!(state.clipboard_offered.is_some());
        assert!(current_data_device_selection_userdata(&state.seat).is_some());

        // A later X11 copy whose owner exits leaves nothing behind.
        state.adopt_xwayland_selection(SelectionTarget::Clipboard, x11_mimes());
        state.xwayland_selection_cleared(SelectionTarget::Clipboard);
        assert!(current_data_device_selection_userdata(&state.seat).is_none());
    }

    #[test]
    fn x11_pastes_are_served_the_jwm_offer() {
        let mut server = Server::new();
        assert!(server.state.offer_clipboard_text("from history"));
        let (mut read, write) = std::io::pipe().expect("create selection pipe");
        server.state.send_selection_to_xwayland(
            SelectionTarget::Clipboard,
            "text/plain;charset=utf-8".to_owned(),
            write.into(),
        );
        let mut pasted = String::new();
        read.read_to_string(&mut pasted)
            .expect("read the served selection");
        assert_eq!(pasted, "from history");
    }

    /// A managed XWayland window that is not maximized and that JWM never
    /// configured.
    fn ordinary(window: WindowId) -> Option<ManagedXwaylandWindow> {
        Some(ManagedXwaylandWindow {
            window,
            maximized: MaximizeAxes::NONE,
            configured: None,
        })
    }

    #[test]
    fn managed_xwayland_configure_requests_go_to_policy() {
        let window = WindowId::from_raw(0x71);
        let current = Rectangle::new((10, 20).into(), (300, 200).into());
        match route_xwayland_configure_request(
            ordinary(window),
            current,
            None,
            None,
            Some(400),
            None,
        ) {
            XwaylandConfigureRoute::Policy {
                window: routed,
                mask_bits,
                changes,
            } => {
                assert_eq!(routed, window);
                assert_eq!(mask_bits, ConfigWindowBits::WIDTH.bits());
                assert_eq!(
                    (changes.x, changes.y, changes.width, changes.height),
                    (None, None, Some(400), None)
                );
            }
            other => panic!("a managed window granted its own geometry: {other:?}"),
        }
        match route_xwayland_configure_request(
            ordinary(window),
            current,
            Some(-5),
            Some(7),
            Some(640),
            Some(480),
        ) {
            XwaylandConfigureRoute::Policy { mask_bits, .. } => assert_eq!(
                mask_bits,
                (ConfigWindowBits::X
                    | ConfigWindowBits::Y
                    | ConfigWindowBits::WIDTH
                    | ConfigWindowBits::HEIGHT)
                    .bits()
            ),
            other => panic!("a managed window granted its own geometry: {other:?}"),
        }
    }

    #[test]
    fn unmanaged_xwayland_configure_requests_are_granted_over_the_current_geometry() {
        let current = Rectangle::new((10, 20).into(), (300, 200).into());
        match route_xwayland_configure_request(None, current, Some(50), None, None, Some(90)) {
            XwaylandConfigureRoute::Grant(rect) => {
                assert_eq!(rect, Rectangle::new((50, 20).into(), (300, 90).into()));
            }
            other => panic!("an unmapped window has no policy owner: {other:?}"),
        }
    }

    #[test]
    fn maximized_xwayland_windows_are_answered_with_jwm_geometry() {
        let window = WindowId::from_raw(0x72);
        let current = Rectangle::new((10, 20).into(), (300, 200).into());
        let work_area = Geometry {
            x: 0,
            y: 30,
            w: 1920,
            h: 1050,
            border: 0,
        };
        let maximized = |configured| {
            Some(ManagedXwaylandWindow {
                window,
                maximized: MaximizeAxes::BOTH,
                configured,
            })
        };
        let jwm_rect = Rectangle::new((0, 30).into(), (1920, 1050).into());

        // A self-resize or self-move gets JWM's rectangle back: neither the
        // client's size nor its stale current geometry.
        for (x, y, w, h) in [
            (None, None, Some(400), None),
            (Some(5), Some(5), None, None),
        ] {
            match route_xwayland_configure_request(maximized(Some(work_area)), current, x, y, w, h)
            {
                XwaylandConfigureRoute::Reply(rect) => assert_eq!(rect, jwm_rect),
                other => panic!("a maximized window left the work area: {other:?}"),
            }
        }

        for axes in [MaximizeAxes::VERT, MaximizeAxes::HORZ] {
            let managed = ManagedXwaylandWindow {
                window,
                maximized: axes,
                configured: Some(work_area),
            };
            let XwaylandConfigureRoute::Policy {
                mask_bits, changes, ..
            } = route_xwayland_configure_request(
                Some(managed),
                current,
                Some(41),
                Some(53),
                Some(540),
                Some(310),
            )
            else {
                panic!("a single-axis maximize must leave the free axis to policy")
            };
            assert_eq!(
                mask_bits,
                (ConfigWindowBits::X
                    | ConfigWindowBits::Y
                    | ConfigWindowBits::WIDTH
                    | ConfigWindowBits::HEIGHT)
                    .bits()
            );
            assert_eq!(
                (changes.x, changes.y, changes.width, changes.height),
                (Some(41), Some(53), Some(540), Some(310))
            );
        }

        // A restack-only request names no geometry: policy handles it.
        match route_xwayland_configure_request(
            maximized(Some(work_area)),
            current,
            None,
            None,
            None,
            None,
        ) {
            XwaylandConfigureRoute::Policy { mask_bits, .. } => assert_eq!(mask_bits, 0),
            other => panic!("a restack must reach policy: {other:?}"),
        }

        // Without a geometry of JWM's to repeat, policy decides.
        match route_xwayland_configure_request(
            maximized(None),
            current,
            None,
            None,
            Some(400),
            None,
        ) {
            XwaylandConfigureRoute::Policy { mask_bits, .. } => {
                assert_eq!(mask_bits, ConfigWindowBits::WIDTH.bits());
            }
            other => panic!("nothing to answer with: {other:?}"),
        }

        // The gate never catches an ordinary window JWM configured.
        let configured = Some(ManagedXwaylandWindow {
            window,
            maximized: MaximizeAxes::NONE,
            configured: Some(work_area),
        });
        match route_xwayland_configure_request(configured, current, None, None, Some(400), None) {
            XwaylandConfigureRoute::Policy {
                window: routed,
                mask_bits,
                ..
            } => {
                assert_eq!(routed, window);
                assert_eq!(mask_bits, ConfigWindowBits::WIDTH.bits());
            }
            other => panic!("an ordinary window must reach policy: {other:?}"),
        }
    }

    #[test]
    fn xwayland_configure_request_no_longer_self_publishes_geometry() {
        let production = super::production_state_source();
        let body = production
            .split_once("    fn configure_request(\n")
            .expect("XwmHandler::configure_request")
            .1
            .split_once("\n    fn configure_notify(")
            .expect("configure_notify follows configure_request")
            .0;
        let (before_route, routed) = body
            .split_once("route_xwayland_configure_request(")
            .expect("configure_request routes through the pure router");
        assert!(
            !before_route.contains("window.configure(") && routed.contains("window.configure("),
            "every reply, the maximized one included, must come from the route"
        );
        assert_eq!(body.matches("window.configure(").count(), 1);
        assert!(
            !body.contains("BackendEvent::WindowConfigured"),
            "a client-chosen geometry must not be adopted into the client model"
        );
    }

    #[test]
    fn ending_layer_keyboard_mode_restores_application_focus() {
        let mut server = Server::new();
        server.state.outputs.push(test_output("KEYBOARD-LAYER"));
        let mut app = RawClient::connect(&mut server, JwmClientState::default());
        let (app_id, _, app_window) = create_toplevel(&mut server, &mut app);
        let app_surface = app.surface(&server, app_id);
        server.state.active_toplevel = Some(app_window);
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let shell = client.bind("zwlr_layer_shell_v1", 4);
        let surface_id = client.new_id();
        client.request(compositor, 0, &[surface_id]);
        let layer = client.new_id();
        let mut args = vec![layer, surface_id, 0, 2];
        args.extend(string_words("explicit-keyboard-panel"));
        client.request(shell, 0, &args);
        server.roundtrip();
        let layer_surface = client.surface(&server, surface_id);
        let keyboard = server.state.seat.get_keyboard().unwrap();
        server.state.set_keyboard_focus(
            Some(app_surface.clone()),
            smithay::utils::SERIAL_COUNTER.next_serial(),
        );
        server.state.focus_keyboard_layer(
            layer_surface.clone(),
            smithay::utils::SERIAL_COUNTER.next_serial(),
        );
        server.state.active_toplevel = None; // seat owner survives a lagging WM projection
        assert_eq!(keyboard.current_focus(), Some(layer_surface.clone()));
        // Layer-shell set_keyboard_interactivity(None), then wl_surface.commit.
        client.request(layer, 0, &[64, 400]);
        client.request(layer, 4, &[0]);
        client.request(surface_id, 6, &[]);
        server.roundtrip();
        assert_eq!(keyboard.current_focus(), Some(app_surface.clone()));
        // A later unfocused layer update cannot steal focus from its new owner.
        client.request(surface_id, 6, &[]);
        server.roundtrip();
        assert_eq!(keyboard.current_focus(), Some(app_surface));
    }

    #[test]
    fn layer_exclusive_edge_respects_explicit_corners_and_unpaired_anchors() {
        use super::{Anchor, layer_exclusive_edge};
        use xbar_core::placement::BarEdge;
        for (anchor, edge) in [
            (Anchor::TOP, BarEdge::Top),
            (Anchor::BOTTOM, BarEdge::Bottom),
            (Anchor::LEFT, BarEdge::Left),
            (Anchor::RIGHT, BarEdge::Right),
        ] {
            assert_eq!(layer_exclusive_edge(anchor, None), Some(edge));
            assert_eq!(
                layer_exclusive_edge(Anchor::all(), Some(anchor)),
                Some(edge)
            );
            let span = if edge.is_vertical() {
                Anchor::TOP | Anchor::BOTTOM
            } else {
                Anchor::LEFT | Anchor::RIGHT
            };
            assert_eq!(layer_exclusive_edge(span | anchor, None), Some(edge));
            assert_eq!(layer_exclusive_edge(span, None), None);
        }
        let corner = Anchor::TOP | Anchor::RIGHT;
        assert_eq!(
            layer_exclusive_edge(corner, Some(Anchor::RIGHT)),
            Some(BarEdge::Right)
        );
        for ambiguous in [Anchor::empty(), corner, Anchor::all()] {
            assert_eq!(layer_exclusive_edge(ambiguous, None), None);
        }
    }

    #[test]
    fn native_input_regions_route_hits_to_siblings_and_subsurfaces() {
        use crate::backend::wayland_udev::image_copy_capture::authority_tests::{
            App, sized_shm_buffer_file,
        };

        let mut server = Server::new();
        let lower = App::with_size_color(&mut server, [0xff; 4], 40, 30);
        let mut upper = App::with_size_color(&mut server, [0xff; 4], 40, 30);
        let pick = |server: &Server, x, y| {
            server
                .state
                .surface_under((x, y).into())
                .map(|(win, s, origin)| (win.unwrap(), s.id().protocol_id(), (origin.x, origin.y)))
        };
        let top = Some((upper.window, upper.surface, (0., 0.)));
        let bottom = Some((lower.window, lower.surface, (0., 0.)));
        assert_eq!(pick(&server, 10., 8.), top);
        let c = &mut upper.client;
        let compositor = c.bind("wl_compositor", 6);
        let region = c.new_id();
        c.request(compositor, 1, &[region]);
        c.request(region, 1, &[0, 0, 3, 4]);
        c.request(upper.surface, 5, &[region]);
        // The set_input_region request copies the region and takes effect on commit.
        c.request(region, 2, &[0, 0, 3, 4]);
        server.roundtrip();
        assert_eq!(pick(&server, 10., 8.), top);
        c.request(upper.surface, 6, &[]);
        server.roundtrip();
        assert_eq!(pick(&server, 2.99, 3.5), top);
        assert_eq!(pick(&server, 3., 2.), bottom);
        assert_eq!(pick(&server, 2., 4.), bottom);

        let subcompositor = c.bind("wl_subcompositor", 1);
        let child = c.new_id();
        c.request(compositor, 0, &[child]);
        let sub = c.new_id();
        c.request(subcompositor, 1, &[sub, child, upper.surface]);
        c.request(sub, 1, &[9, 7]);
        let (buf, _backing) = sized_shm_buffer_file(&mut server, c, [0xff; 4], 5, 4);
        c.request(child, 1, &[buf, 0, 0]);
        c.request(child, 6, &[]);
        c.request(upper.surface, 5, &[region]); // empty
        c.request(region, 0, &[]);
        c.request(upper.surface, 6, &[]);
        server.roundtrip();
        assert_eq!(pick(&server, 2., 2.), bottom);
        assert_eq!(
            pick(&server, 10., 8.),
            Some((upper.window, child, (9., 7.)))
        );
        assert_eq!(pick(&server, 14., 8.), bottom);
        server.state.focus_pointer_target(
            (10., 8.).into(),
            smithay::utils::SERIAL_COUNTER.next_serial(),
            true,
        );
        assert_eq!(
            server.state.seat.get_keyboard().unwrap().current_focus(),
            server.state.surface_for_window(upper.window)
        );
        server
            .state
            .window_geometry
            .get_mut(&upper.window)
            .unwrap()
            .border = 2;
        assert_eq!(pick(&server, -1., 2.), top, "the WM owns the border");
        c.request(upper.surface, 5, &[0]); // infinite
        c.request(upper.surface, 6, &[]);
        server.roundtrip();
        assert_eq!(pick(&server, 14., 8.), top);
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn popup_hit_follows_the_stack_of_its_parent() {
        use crate::backend::wayland_udev::image_copy_capture::{
            authority_tests::App, popup_tests::Popup,
        };
        let mut server = Server::new();
        let mut app = App::with_size_color(&mut server, [0xff; 4], 40, 30);
        let popup = Popup::new(
            &mut server,
            &mut app.client,
            app.xdg,
            (4, 5, 10, 10),
            [0xff; 4],
        );
        let top = App::with_size_color(&mut server, [0xff; 4], 40, 30);
        let point = (6., 8.).into();
        let hit = server.state.seat_hit(point);
        assert_eq!(hit.window, Some(top.window));
        assert_eq!(hit.popup_parent, None);
        assert!(server.state.popup_surface_under(point).is_none());

        server.state.window_stack = vec![top.window, app.window];
        let hit = server.state.seat_hit(point);
        assert_eq!(hit.popup_parent, Some(app.window));
        assert_eq!(hit.focus.unwrap().0.id().protocol_id(), popup.surface);
        server.state.mapped_windows.remove(&app.window);
        assert_eq!(server.state.seat_hit(point).window, Some(top.window));
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn popup_empty_input_region_reveals_its_parent() {
        use crate::backend::wayland_udev::image_copy_capture::{
            authority_tests::App, popup_tests::Popup,
        };
        let mut server = Server::new();
        let mut app = App::with_size_color(&mut server, [0xff; 4], 40, 30);
        let popup = Popup::new(
            &mut server,
            &mut app.client,
            app.xdg,
            (4, 5, 10, 10),
            [0xff; 4],
        );
        let point = (6., 8.).into();
        let pick = |s: &Server| {
            s.state
                .surface_under(point)
                .map(|(_, s, _)| s.id().protocol_id())
        };
        assert_eq!(pick(&server), Some(popup.surface));
        let hit = server.state.seat_hit(point);
        assert_eq!(hit.popup_parent, Some(app.window));
        assert_eq!(hit.window, None);
        let compositor = app.client.bind("wl_compositor", 6);
        let region = app.client.new_id();
        app.client.request(compositor, 1, &[region]);
        app.client.request(popup.surface, 5, &[region]);
        app.client.request(region, 0, &[]);
        app.client.request(popup.surface, 6, &[]);
        server.roundtrip();
        assert!(server.state.popup_surface_under(point).is_none());
        assert_eq!(pick(&server), Some(app.surface));
        let hit = server.state.seat_hit(point);
        assert_eq!(hit.window, Some(app.window));
        assert_eq!(hit.popup_parent, None);
    }

    #[test]
    fn layer_pointer_hit_respects_regions_and_subsurface_origin() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Client;
        use std::os::fd::AsRawFd;

        let mut server = Server::new();
        let output = test_output("LAYER-OFFSET");
        output.change_current_state(None, None, None, Some((105, 13).into()));
        output.create_global::<JwmWaylandState>(&server.display.handle());
        server.state.outputs.push(output);
        let mut client = server.connect();
        let compositor = client.bind("wl_compositor", 6);
        let subcompositor = client.bind("wl_subcompositor", 1);
        let shell = client.bind("zwlr_layer_shell_v1", 4);
        let shm = client.bind("wl_shm", 1);
        let wl_output = client.bind("wl_output", 3);
        server.roundtrip();
        let bound = client.events();
        assert!(
            !bound.iter().any(|e| e.sender == 1 && e.opcode == 0),
            "global binding failed"
        );

        let backing = tempfile::tempfile().expect("make test buffer backing");
        backing.set_len(40 * 30 * 4).expect("size test backing");
        let pool = client.new_id();
        client.request_with_fd_args(shm, 0, &[pool, 40 * 30 * 4], backing.as_raw_fd());
        server.roundtrip();
        let pool_events = client.events();
        assert!(
            !pool_events.iter().any(|e| e.sender == 1 && e.opcode == 0),
            "SHM pool creation failed"
        );

        let make_layer = |client: &mut Client, server: &mut Server, level, label| {
            let surface = client.new_id();
            client.request(compositor, 0, &[surface]);
            let role = client.new_id();
            let mut args = vec![role, surface, wl_output, level];
            args.extend(string_words(label));
            client.request(shell, 0, &args);
            if level == 1 {
                // The toolkit has not committed anchors or an exclusive
                // zone, but the window already belongs below applications.
                server.roundtrip();
                let (&win, _) = server.state.layer_surfaces.iter().next().unwrap();
                assert_eq!(
                    server.state.window_layer_info[&win].output_origin,
                    Some((105, 13))
                );
                assert_eq!(server.state.policy_window_types(win), [WindowType::Desktop]);
                assert!(server.state.has_window_net_state(win, NetWmState::Below));
            }
            client.request(role, 0, &[40, 30]); // set_size
            client.request(role, 1, &[1 | 4]); // top | left
            client.request(role, 3, &[5, 0, 0, 6]); // local offset (6, 5)
            client.request(role, 2, &[u32::MAX]); // use full output, never reserve it
            server.roundtrip();
            client.request(surface, 6, &[]);
            server.roundtrip();
            let events = client.events();
            let trace: Vec<_> = events
                .iter()
                .map(|e| (e.sender, e.opcode, &e.args))
                .collect();
            eprintln!("fixture layer {label} role {role}: {trace:?}");
            assert!(
                !events.iter().any(|e| e.sender == 1 && e.opcode == 0),
                "layer protocol error for {label}: {trace:?}"
            );
            let configure = events
                .iter()
                .find(|event| event.sender == role && event.opcode == 0)
                .expect("configured layer must emit the initial event");
            client.request(role, 6, &[configure.args[0]]);
            let buffer = client.new_id();
            client.request(pool, 0, &[buffer, 0, 40, 30, 160, 1]); // XRGB8888
            client.request(surface, 1, &[buffer, 0, 0]);
            (surface, role)
        };
        let pick = |server: &Server, x, y| {
            server
                .state
                .surface_under((x, y).into())
                .map(|(win, s, p)| {
                    assert!(win.is_none());
                    (s.id().protocol_id(), (p.x, p.y))
                })
        };
        // A non-exclusive desktop widget can be dragged before any upper
        // layer maps; the same point must prefer the upper layers later.
        let (widget, _) = make_layer(&mut client, &mut server, 1, "fixture-desktop-clock");
        client.request(widget, 6, &[]);
        server.roundtrip();
        let (&win, _) = server.state.layer_surfaces.iter().next().unwrap();
        assert_eq!(
            server.state.window_layer_info[&win].output_origin,
            Some((105, 13))
        );
        assert_eq!(server.state.policy_window_types(win), [WindowType::Desktop]);
        assert!(server.state.has_window_net_state(win, NetWmState::Below));
        assert_eq!(pick(&server, 117.0, 24.0), Some((widget, (111.0, 18.0))));
        assert_eq!(pick(&server, 109.0, 20.0), None);
        let (top, top_role) = make_layer(&mut client, &mut server, 2, "fixture-top");
        client.request(top, 6, &[]);
        server.roundtrip();
        let (overlay, overlay_role) = make_layer(&mut client, &mut server, 3, "fixture-overlay");
        let region = client.new_id();
        client.request(compositor, 1, &[region]);
        client.request(region, 1, &[0, 0, 3, 3]);
        client.request(overlay, 5, &[region]);
        client.request(region, 0, &[]);
        client.request(overlay, 6, &[]);
        server.roundtrip();

        assert_eq!(pick(&server, 112.0, 19.0), Some((overlay, (111.0, 18.0))));
        assert_eq!(
            pick(&server, 117.0, 24.0),
            Some((top, (111.0, 18.0))),
            "point excluded by overlay must reach top layer"
        );
        assert_eq!(pick(&server, 109.0, 20.0), None);

        let child = client.new_id();
        client.request(compositor, 0, &[child]);
        let sub = client.new_id();
        client.request(subcompositor, 1, &[sub, child, overlay]);
        client.request(sub, 1, &[9, 7]);
        let child_buffer = client.new_id();
        client.request(pool, 0, &[child_buffer, 0, 5, 4, 20, 1]);
        client.request(child, 1, &[child_buffer, 0, 0]);
        client.request(child, 6, &[]);
        client.request(overlay, 6, &[]);
        server.roundtrip();

        assert_eq!(pick(&server, 121.0, 26.0), Some((child, (120.0, 25.0))));
        assert_eq!(pick(&server, 117.0, 24.0), Some((top, (111.0, 18.0))));
        // Clicking a child cannot circumvent the layer's keyboard policy.
        let keyboard = server.state.seat.get_keyboard().unwrap();
        let key_target = || keyboard.current_focus().map(|s| s.id().protocol_id());
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        server
            .state
            .focus_pointer_target((121., 26.).into(), serial, true);
        assert_eq!(key_target(), None);
        client.request(overlay_role, 4, &[2]); // on demand
        client.request(overlay, 6, &[]);
        server.roundtrip();
        server
            .state
            .focus_pointer_target((121., 26.).into(), serial, false);
        assert_eq!(key_target(), None);
        server
            .state
            .focus_pointer_target((121., 26.).into(), serial, true);
        assert_eq!(key_target(), Some(overlay));
        assert!(server.state.active_toplevel.is_none());

        let exclusive = |server: &Server| {
            server
                .state
                .exclusive_keyboard_layer()
                .map(|s| s.id().protocol_id())
        };
        assert_eq!(exclusive(&server), None);
        client.request(top_role, 4, &[1]); // exclusive, neutral zone
        client.request(top_role, 2, &[0]);
        client.request(top, 6, &[]);
        server.roundtrip();
        assert_eq!(exclusive(&server), Some(top));
        client.request(overlay_role, 4, &[1]); // overlay with zone -1 wins
        client.request(overlay, 6, &[]);
        server.roundtrip();
        assert_eq!(exclusive(&server), Some(overlay));
        server.state.session_locked = true;
        assert_eq!(exclusive(&server), None);
        assert_eq!(pick(&server, 121.0, 26.0), None);
    }

    #[test]
    fn layer_reservation_reflows_other_panels_without_another_client_commit() {
        let mut server = Server::new();
        let output = test_output("LAYER-STACK");
        server.state.outputs.push(output.clone());
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let shell = client.bind("zwlr_layer_shell_v1", 4);
        let create_panel = |client: &mut RawClient, server: &mut Server, zone| {
            let surface = client.new_id();
            client.request(compositor, 0, &[surface]);
            let role = client.new_id();
            let mut args = vec![role, surface, 0, 2];
            args.extend(string_words("fixture-panel"));
            client.request(shell, 0, &args);
            client.request(role, 0, &[0, 6]);
            client.request(role, 1, &[1 | 4 | 8]); // top, left, right
            client.request(role, 2, &[zone]);
            client.request(surface, 6, &[]);
            server.roundtrip();
            (surface, role, created_window(server))
        };
        let (surface, role, first) = create_panel(&mut client, &mut server, 8);
        let (_, _, second) = create_panel(&mut client, &mut server, 4);
        assert_eq!(server.state.window_geometry[&second].y, 8);
        client.request(role, 2, &[15]); // same buffer and position
        client.request(surface, 6, &[]);
        server.roundtrip();
        let events = drain_events(&server);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::PropertyChanged {
            window, kind: super::PropertyKind::WindowType
        } if *window == first))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, BackendEvent::WindowConfigured {
            window, y: 15, ..
        } if *window == second))
        );
        output.change_current_state(None, None, None, Some((-100, 32).into()));
        server.state.refresh_output_dependent_state();
        assert_eq!(server.state.window_geometry[&second].y, 47);
        assert_eq!(
            server.state.window_layer_info[&second].output_origin,
            Some((-100, 32))
        );
        client.request(role, 7, &[]); // withdraw the first reservation
        server.roundtrip();
        assert_eq!(server.state.window_geometry[&second].y, 32);
    }

    #[test]
    fn wire_native_remap_retires_old_properties_and_taskbar_controls() {
        use crate::backend::wayland_udev::image_copy_capture::authority_tests::App;
        let mut server = Server::new();
        let mut app = App::new(&mut server);
        let win = app.window;
        let mut bar = RawClient::connect(&mut server, JwmClientState::default());
        let manager = bar.bind("zwlr_foreign_toplevel_manager_v1", 3);
        let handle = |bar: &mut RawClient| {
            bar.events()
                .into_iter()
                .find(|(sender, opcode, _)| *sender == manager && *opcode == 0)
                .expect("taskbar handle")
                .2[0]
        };
        app.client.request(app.toplevel, 2, &string_words("first"));
        app.client
            .request(app.toplevel, 3, &string_words("old.app"));
        app.client.request(app.toplevel, 8, &[300, 200]);
        app.client.request(app.surface, 6, &[]);
        server.roundtrip();
        let old_handle = handle(&mut bar);
        assert_eq!(server.state.client_title(win), "first");
        assert_eq!(server.state.client_normal_hints(win).unwrap().min_w, 300);
        server
            .state
            .set_window_maximized(win, MaximizeAxes::BOTH)
            .unwrap();
        server.state.set_window_fullscreen(win, true);
        server
            .state
            .set_window_net_state(win, NetWmState::Hidden, true)
            .unwrap();
        server.state.set_active_toplevel(Some(win));
        app.unmap(&mut server);
        assert!(
            bar.events()
                .iter()
                .any(|(id, op, _)| *id == old_handle && *op == 6)
        );
        assert_eq!(server.state.active_toplevel, None);
        assert!(!server.state.window_is_fullscreen[&win]);
        assert!(!server.state.window_maximized.contains_key(&win));
        assert!(!server.state.has_window_net_state(win, NetWmState::Hidden));
        assert!(server.state.should_advertise_tiled(win));
        assert_eq!(
            server.state.window_class(win),
            (String::new(), String::new())
        );
        assert_eq!(server.state.foreign_toplevel_handles[&win].title(), "");
        drain_events(&server);

        // Unmanage can still send the old border/geometry handoff.
        server.state.configure_policy_window(
            win,
            Geometry {
                w: 1600,
                h: 900,
                ..Default::default()
            },
            true,
        );
        // The new lifetime's state requests must survive until policy
        // re-adopts this window. Repeated sets and unsets collapse.
        app.client.request(app.toplevel, 2, &string_words("second"));
        app.client.request(app.toplevel, 9, &[]);
        app.client.request(app.toplevel, 10, &[]);
        app.client.request(app.toplevel, 11, &[0]);
        app.client.request(app.toplevel, 11, &[0]);
        server.roundtrip();
        assert!(!server.state.flush_owed_xdg_state_replies());
        assert!(
            !app.client
                .events()
                .iter()
                .any(|e| e.sender == app.toplevel && e.opcode == 0)
        );
        assert!(
            drain_events(&server)
                .iter()
                .all(|e| matches!(e, BackendEvent::PropertyChanged { .. }))
        );
        app.remap(&mut server);
        assert_eq!(server.state.client_title(win), "second");
        assert!(server.state.client_normal_hints(win).is_none());
        let new_handle = handle(&mut bar);
        assert_ne!(old_handle, new_handle);
        assert!(matches!(drain_events(&server).as_slice(), [
            BackendEvent::WindowCreated(w),
            BackendEvent::WindowStateRequest {
                window, state: NetWmState::Fullscreen, action: NetWmAction::Add,
            },
            BackendEvent::WindowMapped(mapped),
        ] if *w == win && *window == win && *mapped == win));
        // An old taskbar cannot close the newly mapped window.
        bar.request(old_handle, 5, &[]);
        bar.request(new_handle, 5, &[]);
        server.roundtrip();
        assert!(matches!(drain_events(&server).as_slice(), [
            BackendEvent::ForeignToplevelClose(window)
        ] if *window == win));
    }

    #[test]
    fn wire_native_withdrawal_releases_only_its_own_keyboard_focus() {
        use crate::backend::wayland_udev::image_copy_capture::authority_tests::App;
        let mut server = Server::new();
        let mut app = App::new(&mut server);
        let other = App::new(&mut server);
        let keyboard = server.state.seat.get_keyboard().unwrap();
        let win = Some(app.window);
        server.state.focus_policy_window(win);
        server.state.set_active_toplevel(win);
        assert_eq!(
            keyboard.current_focus(),
            server.state.surface_for_window(app.window)
        );
        app.unmap(&mut server);
        assert!(keyboard.current_focus().is_none());
        assert!(server.state.active_toplevel.is_none());

        // A delayed focus request for the previous lifetime must not steal
        // focus or start a configure before the empty remap commit.
        let other_surface = server.state.surface_for_window(other.window).unwrap();
        server.state.focus_policy_window(Some(other.window));
        server.state.set_active_toplevel(Some(other.window));
        server.state.focus_policy_window(win);
        server.state.set_active_toplevel(win);
        assert_eq!(keyboard.current_focus(), Some(other_surface.clone()));
        assert_eq!(server.state.active_toplevel, Some(other.window));
        assert!(!server.state.toplevels[&app.window].is_initial_configure_sent());

        app.remap(&mut server);
        server.state.set_active_toplevel(win);
        assert_eq!(server.state.active_toplevel, win);
        app.unmap(&mut server);
        assert_eq!(keyboard.current_focus(), Some(other_surface));
    }

    #[test]
    fn wire_native_remap_recreates_policy_once_per_mapped_lifetime() {
        use crate::backend::wayland_udev::image_copy_capture::authority_tests::App;
        let mut server = Server::new();
        let mut app = App::new(&mut server);
        drain_events(&server);
        for _ in 0..2 {
            server.state.set_active_toplevel(Some(app.window));
            app.unmap(&mut server);
            server.state.set_active_toplevel(None);
            // A late configure from the old lifetime does not answer
            // the new empty commit. Drain it before requesting a remap.
            server.state.toplevels[&app.window].send_configure();
            server.roundtrip();
            app.client.events();
            app.remap(&mut server);
            app.client.request(app.surface, 6, &[]);
            server.roundtrip();
            let lifecycle = drain_events(&server)
                .into_iter()
                .filter_map(|event| match event {
                    BackendEvent::WindowUnmapped { window, .. } if window == app.window => {
                        Some("unmap")
                    }
                    BackendEvent::WindowCreated(w) if w == app.window => Some("adopt"),
                    BackendEvent::WindowMapped(w) if w == app.window => Some("map"),
                    BackendEvent::WindowDestroyed(w) if w == app.window => Some("destroy"),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(lifecycle, ["unmap", "adopt", "map"]);
        }
    }

    #[test]
    fn layer_survives_output_rebuild_and_soft_disable_but_closes_on_unplug() {
        use crate::backend::wayland_udev::image_copy_capture::authority_tests::sized_shm_buffer_file;
        use smithay::desktop::layer_map_for_output;
        let mut server = Server::new();
        let original = test_output("PANEL");
        server.state.outputs.push(original.clone());
        let mut client = server.connect();
        let compositor = client.bind("wl_compositor", 6);
        let shell = client.bind("zwlr_layer_shell_v1", 4);
        let (buffer, _file) = sized_shm_buffer_file(&mut server, &mut client, [255; 4], 40, 30);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let role = client.new_id();
        let mut args = vec![role, surface, 0, 3];
        args.extend(string_words("fixture-overlay"));
        client.request(shell, 0, &args);
        client.request(role, 0, &[40, 30]);
        client.request(role, 4, &[1]); // keyboard exclusive, no anchors
        client.request(surface, 6, &[]);
        server.roundtrip();
        let win = created_window(&server);
        assert_eq!(
            server.state.policy_window_types(win),
            [WindowType::Notification]
        );
        let configure = client
            .events()
            .into_iter()
            .find(|e| e.sender == role && e.opcode == 0)
            .unwrap();
        client.request(role, 6, &[configure.args[0]]);
        client.request(surface, 1, &[buffer, 0, 0]);
        client.request(surface, 6, &[]);
        server.roundtrip();
        assert!(server.state.exclusive_keyboard_layer().is_some());
        let replacement = test_output("PANEL");
        replacement.change_current_state(None, None, None, Some((300, 42).into()));
        let x = server.state.window_geometry[&win].x;
        server.state.outputs = vec![replacement.clone()];
        server
            .state
            .reconcile_layer_outputs(std::slice::from_ref(&original));
        server.state.refresh_output_dependent_state();
        assert_eq!(layer_map_for_output(&original).layers().count(), 0);
        assert_eq!(layer_map_for_output(&replacement).layers().count(), 1);
        assert_eq!(server.state.window_geometry[&win].x, x + 300);
        assert!(server.state.exclusive_keyboard_layer().is_some());
        drain_events(&server);

        server
            .state
            .soft_disabled_outputs
            .insert(replacement.name());
        server.state.sync_layer_visibility();
        client.request(surface, 1, &[buffer, 0, 0]);
        client.request(surface, 6, &[]);
        server.roundtrip();
        assert!(server.state.exclusive_keyboard_layer().is_none());
        assert!(!server.state.mapped_windows.contains(&win));
        assert_eq!(
            drain_events(&server)
                .iter()
                .filter(|e| matches!(e,
            BackendEvent::WindowUnmapped { window, .. } if *window == win))
                .count(),
            1
        );
        server.state.soft_disabled_outputs.clear();
        server.state.sync_layer_visibility();
        assert_eq!(created_window(&server), win);
        assert!(server.state.exclusive_keyboard_layer().is_some());
        assert!(
            !client
                .events()
                .iter()
                .any(|e| e.sender == role && e.opcode == 1)
        );

        server.state.outputs.clear();
        server.state.reconcile_layer_outputs(&[replacement]);
        server.roundtrip();
        assert_eq!(
            client
                .events()
                .iter()
                .filter(|e| e.sender == role && e.opcode == 1)
                .count(),
            1
        );
        assert!(!server.state.layer_surfaces.contains_key(&win));
        client.request(role, 7, &[]);
        server.roundtrip();
        assert_eq!(
            drain_events(&server)
                .iter()
                .filter(|e| matches!(e,
            BackendEvent::WindowDestroyed(w) if *w == win))
                .count(),
            1
        );
    }

    #[test]
    fn destroying_a_layer_role_retires_its_window() {
        let mut server = Server::new();
        server.state.outputs.push(test_output("LAYER-1"));
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let layer_shell = client.bind("zwlr_layer_shell_v1", 4);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let get_layer_surface = |client: &mut RawClient| {
            let layer = client.new_id();
            // get_layer_surface(id, surface, output = null, layer = top, namespace)
            let mut args = vec![layer, surface, 0, 2];
            args.extend(string_words("bar"));
            client.request(layer_shell, 0, &args);
            layer
        };

        let first_layer = get_layer_surface(&mut client);
        server.roundtrip();
        let first = created_window(&server);
        assert!(server.state.window_layer_info.contains_key(&first));

        // zwlr_layer_surface_v1.destroy; the wl_surface lives on.
        client.request(first_layer, 7, &[]);
        server.roundtrip();
        assert!(
            drain_events(&server)
                .iter()
                .any(|event| matches!(event, BackendEvent::WindowDestroyed(w) if *w == first)),
            "policy must drop the bar whose role is gone"
        );
        assert!(!server.state.window_layer_info.contains_key(&first));
        assert!(!server.state.layer_surfaces.contains_key(&first));

        // The same wl_surface takes a new layer role: only the new window
        // remains, and it is retired the same way.
        let second_layer = get_layer_surface(&mut client);
        server.roundtrip();
        let second = created_window(&server);
        assert_ne!(first, second);
        client.request(second_layer, 7, &[]);
        server.roundtrip();
        assert!(
            drain_events(&server)
                .iter()
                .any(|event| matches!(event, BackendEvent::WindowDestroyed(w) if *w == second))
        );
        assert!(server.state.window_layer_info.is_empty());
    }

    #[test]
    fn lock_surfaces_are_sized_in_logical_output_units() {
        assert_eq!(
            output_logical_size((3840, 2160).into(), 2.0, Transform::Normal),
            (1920, 1080).into()
        );
        assert_eq!(
            output_logical_size((1920, 1080).into(), 1.0, Transform::_90),
            (1080, 1920).into()
        );
        assert_eq!(
            output_logical_size((2560, 1440).into(), 1.5, Transform::Normal),
            (1707, 960).into()
        );
    }

    #[test]
    fn sandboxed_clients_are_not_offered_privileged_globals() {
        const PRIVILEGED: [&str; 10] = [
            "wp_security_context_manager_v1",
            "zwlr_data_control_manager_v1",
            "ext_data_control_manager_v1",
            "zwp_input_method_manager_v2",
            "zwp_virtual_keyboard_manager_v1",
            "ext_session_lock_manager_v1",
            "zwlr_gamma_control_manager_v1",
            // Every window's title and app_id.
            "ext_foreign_toplevel_list_v1",
            // Overlay surfaces with exclusive keyboard focus.
            "zwlr_layer_shell_v1",
            // Tag activity per named output, and switching any monitor's tag.
            "ext_workspace_manager_v1",
        ];
        let mut server = Server::new();
        let trusted = RawClient::connect(&mut server, JwmClientState::default());
        let sandboxed = RawClient::connect(&mut server, sandboxed_client_data(&trusted));
        for interface in PRIVILEGED {
            assert!(
                trusted.advertises(interface),
                "{interface} must stay available to ordinary clients"
            );
            assert!(
                !sandboxed.advertises(interface),
                "{interface} was offered to a sandboxed client"
            );
        }
        assert!(sandboxed.advertises("wl_compositor"));
        assert!(sandboxed.advertises("xdg_wm_base"));
    }

    #[test]
    fn sandboxed_surfaces_never_inhibit_compositor_shortcuts() {
        /// Create a focused toplevel with a shortcuts inhibitor; returns its
        /// surface and window.
        fn focused_inhibitor(server: &mut Server, client: &mut RawClient) -> (WlSurface, WindowId) {
            // zwp_keyboard_shortcuts_inhibit_manager_v1.inhibit_shortcuts
            const INHIBIT_SHORTCUTS: u16 = 1;
            let (surface, _, window) = create_toplevel(server, client);
            let seat = client.bind("wl_seat", 5);
            let manager = client.bind("zwp_keyboard_shortcuts_inhibit_manager_v1", 1);
            server.state.active_toplevel = Some(window);
            let inhibitor = client.new_id();
            client.request(manager, INHIBIT_SHORTCUTS, &[inhibitor, surface, seat]);
            server.roundtrip();
            (client.surface(server, surface), window)
        }
        let inhibiting = |server: &Server, surface: &WlSurface| {
            let inhibitor = server
                .state
                .seat
                .keyboard_shortcuts_inhibitor_for_surface(surface)
                .expect("the inhibitor request is accepted");
            inhibitor.is_active()
        };

        let mut server = Server::new();
        let mut trusted = RawClient::connect(&mut server, JwmClientState::default());
        let data = sandboxed_client_data(&trusted);
        let mut sandboxed = RawClient::connect(&mut server, data);

        let (trusted_surface, trusted_window) = focused_inhibitor(&mut server, &mut trusted);
        assert!(
            inhibiting(&server, &trusted_surface),
            "an ordinary client's focused inhibitor takes effect"
        );
        let (sandboxed_surface, sandboxed_window) = focused_inhibitor(&mut server, &mut sandboxed);
        assert!(
            !inhibiting(&server, &sandboxed_surface),
            "a sandbox must not swallow JWM's bindings"
        );

        // Focus returning to the sandboxed window does not activate it
        // either, while the ordinary inhibitor still follows focus.
        server
            .state
            .sync_keyboard_shortcuts_inhibitors(Some(trusted_window), Some(sandboxed_window));
        assert!(!inhibiting(&server, &sandboxed_surface));
        assert!(!inhibiting(&server, &trusted_surface));
        server
            .state
            .sync_keyboard_shortcuts_inhibitors(Some(sandboxed_window), Some(trusted_window));
        assert!(inhibiting(&server, &trusted_surface));
    }

    #[test]
    fn activation_tokens_are_single_use_and_unused_ones_expire() {
        let mut server = Server::new();
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let (surface, _, window) = create_toplevel(&mut server, &mut client);
        let surface = client.surface(&server, surface);

        let (token, data) = {
            let (token, data) = server
                .state
                .xdg_activation_state
                .create_external_token(None);
            (token.clone(), data.clone())
        };
        server
            .state
            .request_activation(token.clone(), data, surface);
        assert!(
            drain_events(&server).iter().any(
                |event| matches!(event, BackendEvent::ActiveWindowMessage { window: w } if *w == window)
            ),
            "a fresh token still activates"
        );
        assert!(
            server
                .state
                .xdg_activation_state
                .data_for_token(&token)
                .is_none(),
            "a used token must not be replayable"
        );

        let stale = XdgActivationTokenData {
            timestamp: Instant::now()
                .checked_sub(XDG_ACTIVATION_TOKEN_LIFETIME + Duration::from_secs(1))
                .expect("the monotonic clock is older than one token lifetime"),
            ..XdgActivationTokenData::default()
        };
        let stale = server
            .state
            .xdg_activation_state
            .create_external_token(stale)
            .0
            .clone();
        let fresh = server
            .state
            .xdg_activation_state
            .create_external_token(None)
            .0
            .clone();
        assert!(server.state.token_created(
            XdgActivationToken::from("client-token".to_owned()),
            XdgActivationTokenData::default(),
        ));
        let state = &server.state.xdg_activation_state;
        assert!(
            state.data_for_token(&stale).is_none(),
            "unused tokens expire"
        );
        assert!(state.data_for_token(&fresh).is_some());
    }

    #[test]
    fn activation_tokens_need_a_recent_input_serial_on_this_seat() {
        use super::activation_token_is_user_initiated as verified;
        let enter = Serial::from(10);
        assert!(
            !verified(None, true, Some(enter)),
            "no serial, no user input"
        );
        assert!(!verified(None, true, None));
        assert!(
            !verified(Some(Serial::from(12)), false, Some(enter)),
            "another seat"
        );
        assert!(
            !verified(Some(Serial::from(9)), true, Some(enter)),
            "older than focus"
        );
        assert!(verified(Some(Serial::from(10)), true, Some(enter)));
        assert!(verified(Some(Serial::from(11)), true, Some(enter)));
        assert!(
            verified(Some(Serial::from(3)), true, None),
            "nothing focused yet"
        );
    }

    #[test]
    fn pointer_warps_need_pointer_focus_the_latest_enter_and_a_point_on_the_window() {
        use super::pointer_warp_permitted as permitted;
        let window = Rectangle::new((100, 100).into(), (800, 600).into());
        let inside = (150.0, 150.0).into();
        let enter = Serial::from(7);
        assert!(permitted(true, Some(enter), enter, inside, window));
        assert!(
            !permitted(false, Some(enter), enter, inside, window),
            "a client the pointer is not over"
        );
        assert!(
            !permitted(true, Some(enter), Serial::from(6), inside, window),
            "a stale enter serial"
        );
        assert!(
            !permitted(true, None, enter, inside, window),
            "the pointer has left"
        );
        assert!(
            !permitted(true, Some(enter), enter, (50.0, 150.0).into(), window),
            "left of the window"
        );
        assert!(
            !permitted(true, Some(enter), enter, (900.0, 150.0).into(), window),
            "past the right edge"
        );
    }

    #[test]
    fn cursor_requests_follow_pointer_focus_and_never_own_lock_or_wm_grabs() {
        use crate::backend::common_define::StdCursorKind;
        use crate::backend::wayland::cursor::FrameCursor;

        let mut server = Server::new();
        let mut app = RawClient::connect(&mut server, JwmClientState::default());
        let (surface_id, _, _) = create_toplevel(&mut server, &mut app);
        let seat = app.bind("wl_seat", 7);
        let handle = app.new_id();
        app.request(seat, 0, &[handle]);
        let manager = app.bind("wp_cursor_shape_manager_v1", 1);
        let device = app.new_id();
        app.request(manager, 1, &[device, handle]);
        let compositor = app.bind("wl_compositor", 6);
        let cursor = app.new_id();
        app.request(compositor, 0, &[cursor]);
        server.roundtrip();

        let surface = app.surface(&server, surface_id);
        let pointer = server.state.seat.get_pointer().unwrap();
        let enter = smithay::utils::SERIAL_COUNTER.next_serial();
        let motion = smithay::input::pointer::MotionEvent {
            location: (12.0, 16.0).into(),
            serial: enter,
            time: smithay::backend::input::InputTime::from_millis(0),
        };
        crate::backend::wayland_scroll::motion(
            &pointer,
            &mut server.state,
            Some((surface, (0.0, 0.0).into())),
            &motion,
        );
        pointer.frame(&mut server.state);
        server.roundtrip();
        let serial = u32::from(enter);

        app.request(handle, 0, &[serial.wrapping_sub(1), 0, 0, 0]);
        server.roundtrip();
        assert_eq!(server.state.frame_cursor(None), FrameCursor::default());
        server.state.needs_redraw = false;
        app.request(handle, 0, &[serial, 0, 0, 0]);
        server.roundtrip();
        assert!(server.state.needs_redraw);
        assert_eq!(server.state.frame_cursor(None), FrameCursor::Hidden);
        assert_eq!(
            server.state.frame_cursor(Some(StdCursorKind::Fleur)),
            FrameCursor::Named(StdCursorKind::Fleur)
        );
        server.state.session_locked = true;
        assert_eq!(server.state.frame_cursor(None), FrameCursor::default());
        server.state.session_locked = false;
        app.request(device, 1, &[serial, 9]); // text
        server.roundtrip();
        assert_eq!(
            server.state.frame_cursor(None),
            FrameCursor::Named(StdCursorKind::XTerm)
        );
        app.request(handle, 0, &[serial, cursor, 3, 5]);
        server.roundtrip();
        let location = |server: &Server| {
            let FrameCursor::Surface(cursor) = server.state.frame_cursor(None) else {
                panic!("expected client cursor");
            };
            cursor.location((12, 16), 1.0.into()).unwrap()
        };
        assert_eq!(location(&server), (9, 11).into());
        app.request(cursor, 10, &[2, 1]); // wl_surface.offset
        server.roundtrip();
        assert_eq!(location(&server), (9, 11).into());
        app.request(cursor, 6, &[]); // commit applies the offset
        server.roundtrip();
        assert_eq!(location(&server), (11, 12).into());
        app.request(handle, 0, &[serial, cursor, 4, 1]);
        server.roundtrip();
        assert_eq!(location(&server), (8, 15).into());
        app.request(cursor, 0, &[]); // destroyed cursor must not linger
        server.roundtrip();
        assert_eq!(server.state.frame_cursor(None), FrameCursor::default());

        app.request(handle, 0, &[serial, 0, 0, 0]);
        server.roundtrip();
        assert_eq!(server.state.frame_cursor(None), FrameCursor::Hidden);
        crate::backend::wayland_scroll::motion(&pointer, &mut server.state, None, &motion);
        pointer.frame(&mut server.state);
        server.roundtrip();
        assert_eq!(server.state.frame_cursor(None), FrameCursor::default());
    }

    #[test]
    fn pointer_warps_move_the_pointer_only_for_the_client_under_it() {
        fn warp(
            client: &mut RawClient,
            server: &mut Server,
            ids: (u32, u32, u32),
            at: (u32, u32),
            serial: u32,
        ) {
            let (manager, surface, pointer) = ids;
            client.request(
                manager,
                1,
                &[surface, pointer, at.0 * 256, at.1 * 256, serial],
            );
            server.roundtrip();
        }
        fn pointer_for(client: &mut RawClient, server: &mut Server) -> (u32, u32) {
            let seat = client.bind("wl_seat", 7);
            let pointer = client.new_id();
            client.request(seat, 0, &[pointer]);
            let manager = client.bind("wp_pointer_warp_v1", 1);
            server.roundtrip();
            (manager, pointer)
        }

        let mut server = Server::new();
        let mut focused = RawClient::connect(&mut server, JwmClientState::default());
        let (surface_id, _, window) = create_toplevel(&mut server, &mut focused);
        let (manager, pointer_id) = pointer_for(&mut focused, &mut server);
        let mut background = RawClient::connect(&mut server, JwmClientState::default());
        let (other_surface, _, other_window) = create_toplevel(&mut server, &mut background);
        let (other_manager, other_pointer) = pointer_for(&mut background, &mut server);
        let geometry = |x| Geometry {
            x,
            y: 0,
            w: 800,
            h: 600,
            border: 0,
        };
        server.state.window_geometry.insert(window, geometry(0));
        server
            .state
            .window_geometry
            .insert(other_window, geometry(1000));

        warp(
            &mut focused,
            &mut server,
            (manager, surface_id, pointer_id),
            (40, 30),
            0,
        );
        assert_eq!(
            server.state.pending_pointer_warp, None,
            "no warp before the pointer ever entered"
        );

        let surface = focused.surface(&server, surface_id);
        let pointer = server.state.seat.get_pointer().expect("seat pointer");
        let enter = smithay::utils::SERIAL_COUNTER.next_serial();
        crate::backend::wayland_scroll::motion(
            &pointer,
            &mut server.state,
            Some((surface, (0.0, 0.0).into())),
            &smithay::input::pointer::MotionEvent {
                location: (5.0, 5.0).into(),
                serial: enter,
                time: smithay::backend::input::InputTime::from_millis(0),
            },
        );
        pointer.frame(&mut server.state);
        server.roundtrip();
        let enter = u32::from(enter);

        warp(
            &mut background,
            &mut server,
            (other_manager, other_surface, other_pointer),
            (40, 30),
            enter,
        );
        assert_eq!(
            server.state.pending_pointer_warp, None,
            "a client the pointer is not over cannot pull it away"
        );
        warp(
            &mut focused,
            &mut server,
            (manager, surface_id, pointer_id),
            (40, 30),
            enter.wrapping_sub(1),
        );
        assert_eq!(server.state.pending_pointer_warp, None, "a stale serial");
        warp(
            &mut focused,
            &mut server,
            (manager, surface_id, pointer_id),
            (900, 30),
            enter,
        );
        assert_eq!(
            server.state.pending_pointer_warp, None,
            "outside the window"
        );

        warp(
            &mut focused,
            &mut server,
            (manager, surface_id, pointer_id),
            (40, 30),
            enter,
        );
        assert_eq!(server.state.pending_pointer_warp, Some((40.0, 30.0).into()));
    }

    #[test]
    fn windows_off_every_output_or_behind_a_shade_are_not_shown() {
        use super::window_shows_on_an_output as shown;
        let left = Rectangle::new((0, 0).into(), (1920, 1080).into());
        let right = Rectangle::new((1920, 0).into(), (1920, 1080).into());
        let outputs = [left, right];
        let window = |x| Rectangle::new((x, 100).into(), (800, 600).into());
        assert!(shown(window(100), &outputs, &[]));
        assert!(
            !shown(window(-3840), &outputs, &[]),
            "parked off-screen for another tag"
        );
        assert!(
            !shown(window(100), &outputs, &[left]),
            "behind the left monitor's shade"
        );
        assert!(
            shown(window(1600), &outputs, &[left]),
            "partly on the unlocked monitor"
        );
        assert!(!shown(window(100), &[], &[]), "no outputs");
    }

    #[test]
    fn idle_inhibitors_count_only_while_their_window_is_shown() {
        use crate::backend::api::MonitorShade;
        let mut server = Server::new();
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let (surface, _, window) = create_toplevel(&mut server, &mut client);
        let manager = client.bind("zwp_idle_inhibit_manager_v1", 1);
        let inhibitor = client.new_id();
        client.request(manager, 1, &[inhibitor, surface]);
        server.roundtrip();

        let state = &mut server.state;
        state.output_rects = vec![Rectangle::new((0, 0).into(), (1920, 1080).into())];
        state.window_geometry.insert(
            window,
            Geometry {
                x: 100,
                y: 100,
                w: 800,
                h: 600,
                border: 0,
            },
        );
        state.set_manager_window_mapped(window, true);
        state.sync_idle_inhibited();
        assert!(state.idle_inhibited_by_visible_surface());
        assert!(state.idle_notifier_state.is_inhibited());

        // Another tag: JWM parks the window off every output.
        state.window_geometry.get_mut(&window).expect("geometry").x = -3840;
        state.sync_idle_inhibited();
        assert!(!state.idle_inhibited_by_visible_surface());
        assert!(!state.idle_notifier_state.is_inhibited());

        state.window_geometry.get_mut(&window).expect("geometry").x = 100;
        state.sync_idle_inhibited();
        assert!(state.idle_notifier_state.is_inhibited());

        let shade = MonitorShade::new(1, 0, 0, 1920, 1080).expect("shade");
        let before = state.presentation_generation;
        state.set_monitor_shades(&[shade]);
        let shaded = state.presentation_generation;
        assert_ne!(before, shaded);
        state.set_monitor_shades(&[shade]);
        assert_eq!(shaded, state.presentation_generation);
        state.sync_idle_inhibited();
        assert!(
            !state.idle_notifier_state.is_inhibited(),
            "behind a locked monitor's shade"
        );
        state.set_monitor_shades(&[]);
        assert_ne!(shaded, state.presentation_generation);

        state.set_manager_window_mapped(window, false);
        state.sync_idle_inhibited();
        assert!(!state.idle_notifier_state.is_inhibited(), "unmapped");
    }

    #[test]
    fn serialless_client_tokens_ask_for_attention_instead_of_focus() {
        let mut server = Server::new();
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let (surface, _, window) = create_toplevel(&mut server, &mut client);
        let surface = client.surface(&server, surface);
        drain_events(&server);

        // What Smithay hands the handler for get_activation_token + commit
        // without set_serial.
        let token = XdgActivationToken::from("client-minted".to_owned());
        let data = XdgActivationTokenData::default();
        assert!(server.state.token_created(token.clone(), data.clone()));
        server.state.request_activation(token, data, surface);
        let events = drain_events(&server);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, BackendEvent::ActiveWindowMessage { .. })),
            "an unverified token must not take focus"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            BackendEvent::WindowStateRequest {
                window: w,
                action: NetWmAction::Add,
                state: NetWmState::DemandsAttention,
            } if *w == window
        )));
    }

    #[test]
    fn xwayland_keyboard_grabs_resolve_x11_surfaces() {
        let mut server = Server::new();
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let x11_surface = client.new_id();
        client.request(compositor, 0, &[x11_surface]);
        let stray_surface = client.new_id();
        client.request(compositor, 0, &[stray_surface]);
        server.roundtrip();
        let x11_surface = client.surface(&server, x11_surface);
        let stray_surface = client.surface(&server, stray_surface);

        // What `surface_associated` records for a mapped X11 window.
        let window = WindowId::from_raw(0x5151);
        server
            .state
            .surface_to_window
            .insert(x11_surface.id(), window);
        server
            .state
            .x11_wl_surfaces
            .insert(window, x11_surface.clone());

        assert_eq!(
            server.state.keyboard_focus_for_xsurface(&x11_surface),
            Some(x11_surface.clone()),
            "Xwayland's grab must be granted for its own window"
        );
        assert_eq!(
            server.state.keyboard_focus_for_xsurface(&stray_surface),
            None
        );
    }

    #[test]
    fn clipboard_reads_are_delivered_in_selection_order() {
        let mut delivered = 0;
        // Copy 1's read is slow and finishes after copy 2's.
        assert_eq!(
            order_clipboard_captures(vec![(2, "second"), (1, "first")], &mut delivered),
            vec!["first", "second"]
        );
        assert_eq!(delivered, 2);
        assert_eq!(
            order_clipboard_captures(vec![(4, "fourth")], &mut delivered),
            vec!["fourth"]
        );
        // Copy 3 finishes after copy 4 was already recorded as the newest.
        assert!(order_clipboard_captures(vec![(3, "third")], &mut delivered).is_empty());
        assert_eq!(delivered, 4);
    }

    #[test]
    fn drained_clipboard_captures_follow_selection_order() {
        let mut server = Server::new();
        server
            .state
            .clipboard_captured
            .lock()
            .expect("capture lock")
            .extend([
                (2, CapturedClipboard::Text("newer".to_owned())),
                (1, CapturedClipboard::Text("older".to_owned())),
            ]);
        assert_eq!(
            server.state.drain_clipboard_captured(),
            vec![
                CapturedClipboard::Text("older".to_owned()),
                CapturedClipboard::Text("newer".to_owned()),
            ]
        );
    }

    #[test]
    fn jwm_clipboard_offers_retire_delayed_reads_and_pending_mimes() {
        for png in [false, true] {
            let mut server = Server::new();
            let state = &mut server.state;
            state.begin_clipboard_selection();
            let old_generation = state.clipboard_capture_generation;
            state.clipboard_pending = Some(vec!["text/plain".to_owned()]);
            if png {
                assert!(state.offer_clipboard_png(vec![1, 2, 3]));
            } else {
                assert!(state.offer_clipboard_text("chosen history entry"));
            }
            assert!(state.clipboard_pending.is_none());
            state.clipboard_captured.lock().unwrap().push((
                old_generation,
                CapturedClipboard::Text("delayed predecessor".to_owned()),
            ));
            assert!(state.drain_clipboard_captured().is_empty());

            // A later real ownership change gets its own deliverable read.
            state.begin_clipboard_selection();
            let new_generation = state.clipboard_capture_generation;
            state.clipboard_captured.lock().unwrap().push((
                new_generation,
                CapturedClipboard::Text("later client copy".to_owned()),
            ));
            assert_eq!(
                state.drain_clipboard_captured(),
                vec![CapturedClipboard::Text("later client copy".to_owned())]
            );
        }
    }

    #[test]
    fn native_selection_changes_preserve_completed_copies_before_drain() {
        for unsupported_successor in [false, true] {
            let mut server = Server::new();
            let state = &mut server.state;
            state.begin_clipboard_selection();
            state.clipboard_captured.lock().unwrap().push((
                state.clipboard_capture_generation,
                CapturedClipboard::Text("first copy".to_owned()),
            ));
            state.begin_clipboard_selection();
            let mut expected = vec![CapturedClipboard::Text("first copy".to_owned())];
            if unsupported_successor {
                // The second owner cannot be captured, but must not erase
                // the first payload already waiting to enter history.
                state.clipboard_pending = Some(vec!["application/octet-stream".to_owned()]);
            } else {
                state.clipboard_captured.lock().unwrap().push((
                    state.clipboard_capture_generation,
                    CapturedClipboard::Text("second copy".to_owned()),
                ));
                expected.push(CapturedClipboard::Text("second copy".to_owned()));
            }
            assert_eq!(state.drain_clipboard_captured(), expected);
        }
    }

    #[test]
    fn consecutive_xwayland_copies_keep_finished_history_before_drain() {
        let mut server = Server::new();
        let state = &mut server.state;
        state.adopt_xwayland_selection(SelectionTarget::Clipboard, vec!["UTF8_STRING".to_owned()]);
        state.clipboard_captured.lock().unwrap().push((
            state.clipboard_capture_generation,
            CapturedClipboard::Text("first X copy".to_owned()),
        ));
        state.adopt_xwayland_selection(
            SelectionTarget::Clipboard,
            vec!["application/octet-stream".to_owned()],
        );
        assert_eq!(
            state.drain_clipboard_captured(),
            vec![CapturedClipboard::Text("first X copy".to_owned())]
        );
    }

    #[test]
    fn xwayland_ownership_change_retires_pending_wayland_capture() {
        let mut server = Server::new();
        let state = &mut server.state;
        state.begin_clipboard_selection();
        let old_generation = state.clipboard_capture_generation;
        state.clipboard_pending = Some(vec!["text/plain".to_owned()]);
        state.adopt_xwayland_selection(SelectionTarget::Clipboard, vec!["UTF8_STRING".to_owned()]);
        assert!(state.clipboard_pending.is_none());
        state.clipboard_captured.lock().unwrap().push((
            old_generation,
            CapturedClipboard::Text("previous Wayland copy".to_owned()),
        ));
        assert!(state.drain_clipboard_captured().is_empty());
    }

    include!("virtual_keyboard_tests.rs");

    // ext_session_lock_manager_v1.lock / ext_session_lock_v1 wire opcodes.
    const LOCK_REQUEST: u16 = 1;
    const LOCK_DESTROY: u16 = 0;
    const GET_LOCK_SURFACE: u16 = 1;
    const UNLOCK_AND_DESTROY: u16 = 2;
    const LOCKED_EVENT: u16 = 0;
    const FINISHED_EVENT: u16 = 1;
    const LOCK_SURFACE_CONFIGURE_EVENT: u16 = 0;

    /// Send ext_session_lock_manager_v1.lock and dispatch it.
    fn request_lock(server: &mut Server, client: &mut RawClient, manager: u32) -> u32 {
        let lock = client.new_id();
        client.request(manager, LOCK_REQUEST, &[lock]);
        server.roundtrip();
        lock
    }

    /// Flush the server and return the opcodes `object` was sent since the
    /// last read.
    fn opcodes_for(server: &mut Server, client: &mut RawClient, object: u32) -> Vec<u16> {
        server.roundtrip();
        client
            .events()
            .into_iter()
            .filter(|(sender, _, _)| *sender == object)
            .map(|(_, opcode, _)| opcode)
            .collect()
    }

    fn locked_server(outputs: &[&str]) -> (Server, RawClient, u32) {
        let mut server = Server::new();
        server.state.outputs = outputs.iter().map(|name| test_output(name)).collect();
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let manager = client.bind("ext_session_lock_manager_v1", 1);
        (server, client, manager)
    }

    #[test]
    fn unsupported_session_locks_finish_and_can_be_retried_without_locking() {
        let (mut server, mut client, manager) = locked_server(&["LOCK-1"]);
        server.state.session_lock_supported = false;
        for _ in 0..3 {
            let lock = request_lock(&mut server, &mut client, manager);
            assert_eq!(
                opcodes_for(&mut server, &mut client, lock),
                [FINISHED_EVENT]
            );
            assert!(!server.state.session_locked);
            assert_eq!(server.state.session_lock_epoch, 0);
            assert!(!server.state.session_lock_confirmation_pending());
            assert!(server.state.active_session_lock.is_none());
            assert!(server.state.lock_surfaces.is_empty());
            server.state.note_locked_frame_presented("LOCK-1", 0);
            assert!(opcodes_for(&mut server, &mut client, lock).is_empty());
            client.request(lock, LOCK_DESTROY, &[]);
            server.roundtrip();
        }
    }

    #[test]
    fn refusing_new_locks_does_not_modify_an_existing_owner() {
        let (mut server, mut client, manager) = locked_server(&["LOCK-1"]);
        let first = request_lock(&mut server, &mut client, manager);
        let epoch = server.state.session_lock_epoch;
        server.state.session_lock_supported = false;
        let second = request_lock(&mut server, &mut client, manager);
        assert_eq!(
            opcodes_for(&mut server, &mut client, second),
            [FINISHED_EVENT]
        );
        assert!(server.state.session_locked);
        assert_eq!(server.state.session_lock_epoch, epoch);
        assert!(server.state.session_lock_confirmation_pending());
        server.state.note_locked_frame_presented("LOCK-1", epoch);
        assert_eq!(opcodes_for(&mut server, &mut client, first), [LOCKED_EVENT]);
        let third = request_lock(&mut server, &mut client, manager);
        assert_eq!(
            opcodes_for(&mut server, &mut client, third),
            [FINISHED_EVENT]
        );
        assert!(server.state.session_locked);
        assert_eq!(server.state.session_lock_epoch, epoch);
        client.request(first, UNLOCK_AND_DESTROY, &[]);
        server.roundtrip();
        assert!(
            !server.state.session_locked,
            "the existing owner can still unlock"
        );
    }

    #[test]
    fn a_refused_locker_cannot_register_a_lock_surface() {
        let mut server = Server::new();
        let output = test_output("LOCK-1");
        output.create_global::<JwmWaylandState>(&server.display.handle());
        server.state.outputs = vec![output];
        server.state.session_lock_supported = false;
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let wl_output = client.bind("wl_output", 4);
        let manager = client.bind("ext_session_lock_manager_v1", 1);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let lock = request_lock(&mut server, &mut client, manager);
        assert_eq!(
            opcodes_for(&mut server, &mut client, lock),
            [FINISHED_EVENT]
        );
        let role = client.new_id();
        client.request(lock, GET_LOCK_SURFACE, &[role, surface, wl_output]);
        server.roundtrip();
        assert!(server.state.lock_surfaces.is_empty());
        assert!(!server.state.session_locked);
        client.request(role, 0, &[]);
        client.request(surface, 0, &[]);
        client.request(lock, LOCK_DESTROY, &[]);
        server.roundtrip();
        assert!(!server.state.session_lock_confirmation_pending());
    }

    /// Make a synthetic client with a wl_surface and wl_keyboard. No real
    /// seat, framebuffer, session lock or desktop is used by these tests.
    fn input_test_client(server: &mut Server) -> (RawClient, WlSurface, u32) {
        let mut client = RawClient::connect(server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let surface_id = client.new_id();
        client.request(compositor, 0, &[surface_id]);
        let seat = client.bind("wl_seat", 7);
        let keyboard_id = client.new_id();
        client.request(seat, 1, &[keyboard_id]);
        server.roundtrip();
        let surface = client.surface(server, surface_id);
        client.events();
        (client, surface, keyboard_id)
    }

    fn locked_test_key(state: &mut JwmWaylandState, pressed: bool) -> bool {
        state.route_locked_keyboard_input(
            smithay::input::keyboard::Keycode::new(38),
            if pressed {
                smithay::backend::input::KeyState::Pressed
            } else {
                smithay::backend::input::KeyState::Released
            },
            smithay::utils::SERIAL_COUNTER.next_serial(),
            smithay::backend::input::InputTime::from_millis(100),
        )
    }

    #[test]
    fn scroll_handoffs_send_axis_stop_and_frame_before_pointer_leave() {
        use crate::backend::scroll::{PointerScroll, ScrollMode};
        use smithay::backend::input::{Axis, AxisSource, InputTime};
        use smithay::input::pointer::{AxisFrame, MotionEvent};
        for handoff in ["focus", "capture", "lock"] {
            let mut server = Server::new();
            let (mut app, surface, _) = input_test_client(&mut server);
            let seat = app.bind("wl_seat", 7);
            let pointer_id = app.new_id();
            app.request(seat, 0, &[pointer_id]);
            server.roundtrip();
            let pointer = server.state.seat.get_pointer().unwrap();
            let motion = MotionEvent {
                location: (8.0, 8.0).into(),
                serial: smithay::utils::SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(1),
            };
            crate::backend::wayland_scroll::motion(
                &pointer,
                &mut server.state,
                Some((surface.clone(), (0.0, 0.0).into())),
                &motion,
            );
            pointer.frame(&mut server.state);
            let mut packet = PointerScroll {
                device: "pad".into(),
                delta: (0.5, 1.25),
                time: 10,
                ..Default::default()
            };
            assert!(
                server
                    .state
                    .scroll_routes
                    .route(&mut packet, Some(surface.clone()), false)
            );
            pointer.axis(
                &mut server.state,
                AxisFrame::new(InputTime::from_millis(10))
                    .source(AxisSource::Finger)
                    .value(Axis::Horizontal, 0.5)
                    .value(Axis::Vertical, 1.25),
            );
            pointer.frame(&mut server.state);
            server.roundtrip();
            app.events();

            match handoff {
                "focus" => crate::backend::wayland_scroll::motion(
                    &pointer,
                    &mut server.state,
                    None,
                    &motion,
                ),
                "capture" => {
                    crate::backend::wayland_scroll::set_mode(&mut server.state, ScrollMode::Capture)
                }
                _ => {
                    server.state.session_locked = true;
                    server.state.session_lock_epoch += 1;
                    server.state.revoke_unlocked_input();
                }
            }
            server.roundtrip();
            let events = app
                .events()
                .into_iter()
                .filter(|e| e.0 == pointer_id)
                .collect::<Vec<_>>();
            let stops = events
                .iter()
                .enumerate()
                .filter(|(_, e)| e.1 == 7)
                .collect::<Vec<_>>();
            assert_eq!(
                stops.len(),
                2,
                "{handoff}: one stop per active axis: {events:?}"
            );
            assert!(
                events.iter().any(|e| e.1 == 5),
                "{handoff}: stops are framed"
            );
            assert!(
                !events.iter().any(|e| e.1 == 4),
                "{handoff}: no fabricated movement"
            );
            if let Some(leave) = events.iter().position(|e| e.1 == 1) {
                assert!(
                    stops.iter().all(|(at, _)| *at < leave),
                    "{handoff}: stop before leave"
                );
            }
            let mut tail = PointerScroll {
                device: "pad".into(),
                delta: (0.0, 4.0),
                time: 20,
                ..Default::default()
            };
            assert!(!server.state.scroll_routes.route(&mut tail, None, false));
        }
    }

    #[test]
    fn locking_revokes_old_focus_before_a_lock_surface_exists() {
        let mut server = Server::new();
        server.state.outputs = vec![test_output("LOCK-INPUT")];
        let (mut app, app_surface, app_keyboard) = input_test_client(&mut server);
        let keyboard = server.state.seat.get_keyboard().unwrap();
        server.state.set_keyboard_focus(
            Some(app_surface.clone()),
            smithay::utils::SERIAL_COUNTER.next_serial(),
        );
        assert_eq!(keyboard.current_focus(), Some(app_surface.clone()));
        let (mut locker, _, _) = input_test_client(&mut server);
        let manager = locker.bind("ext_session_lock_manager_v1", 1);
        request_lock(&mut server, &mut locker, manager);
        assert!(keyboard.current_focus().is_none());
        assert!(server.state.popup_grab_prev_kbd_focus.is_none());
        app.events();

        assert!(locked_test_key(&mut server.state, true));
        assert!(locked_test_key(&mut server.state, false));
        server.roundtrip();
        assert!(
            !app.events()
                .iter()
                .any(|(sender, opcode, _)| { *sender == app_keyboard && *opcode == 3 }),
            "the previously focused app must receive no locked key events"
        );
        server.state.set_keyboard_focus(
            Some(app_surface),
            smithay::utils::SERIAL_COUNTER.next_serial(),
        );
        assert!(
            keyboard.current_focus().is_none(),
            "ordinary focus callbacks cannot enter a locked seat"
        );
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn idle_callbacks_follow_the_lock_tree_and_resume_after_unlock() {
        let mut server = Server::new();
        let output = test_output("LOCK-1");
        output.create_global::<JwmWaylandState>(&server.display.handle());
        server.state.outputs = vec![output];
        let (_app, app, _) = input_test_client(&mut server);
        let (mut locker, root, _) = input_test_client(&mut server);
        let rect = Rectangle::from_size((64, 48).into());
        let allowed = |s: &Server, surface: &WlSurface, name| {
            s.state
                .idle_callback_allowed(&surface.downgrade(), name, rect)
        };
        let manager = locker.bind("ext_session_lock_manager_v1", 1);
        let output = locker.bind("wl_output", 4);
        let lock = request_lock(&mut server, &mut locker, manager);
        assert!(!allowed(&server, &app, "LOCK-1"));
        let role = locker.new_id();
        locker.request(
            lock,
            GET_LOCK_SURFACE,
            &[role, root.id().protocol_id(), output],
        );
        let compositor = locker.bind("wl_compositor", 6);
        let subcompositor = locker.bind("wl_subcompositor", 1);
        let child = locker.new_id();
        let sub = locker.new_id();
        locker.request(compositor, 0, &[child]);
        locker.request(subcompositor, 1, &[sub, child, root.id().protocol_id()]);
        server.roundtrip();
        let child = locker.surface(&server, child);
        assert!(allowed(&server, &root, "LOCK-1"));
        assert!(allowed(&server, &child, "LOCK-1"));
        assert!(!allowed(&server, &child, "LOCK-2"));
        assert!(!allowed(&server, &app, "LOCK-1"));
        let epoch = server.state.session_lock_epoch;
        server.state.note_locked_frame_presented("LOCK-1", epoch);
        locker.request(lock, UNLOCK_AND_DESTROY, &[]);
        server.roundtrip();
        assert!(allowed(&server, &app, "LOCK-1"));

        server.state.idle_frame_callbacks.builtin_locked = true;
        assert!(!allowed(&server, &app, "LOCK-1"));
        server.state.idle_frame_callbacks.builtin_locked = false;
        server.state.monitor_shades = vec![Rectangle::from_size((63, 48).into())];
        assert!(allowed(&server, &app, "LOCK-1"));
        server.state.monitor_shades = vec![rect];
        assert!(!allowed(&server, &app, "LOCK-1"));
        server.state.monitor_shades.clear();
        assert!(allowed(&server, &app, "LOCK-1"));
    }

    #[test]
    fn locked_keys_reach_only_the_locker_and_a_dead_locker_clears_focus() {
        let mut server = Server::new();
        let output = test_output("LOCK-INPUT");
        output.create_global::<JwmWaylandState>(&server.display.handle());
        server.state.outputs = vec![output];
        server.state.pointer_location = (8.0, 8.0).into();
        let (mut app, app_surface, app_keyboard) = input_test_client(&mut server);
        let (mut locker, lock_surface, lock_keyboard) = input_test_client(&mut server);
        let manager = locker.bind("ext_session_lock_manager_v1", 1);
        let output = locker.bind("wl_output", 4);
        let lock = request_lock(&mut server, &mut locker, manager);
        let role = locker.new_id();
        locker.request(
            lock,
            GET_LOCK_SURFACE,
            &[role, lock_surface.id().protocol_id(), output],
        );
        server.roundtrip();
        locker.events();
        app.events();
        assert!(locked_test_key(&mut server.state, true));
        assert!(locked_test_key(&mut server.state, false));
        server.roundtrip();
        assert!(
            locker
                .events()
                .iter()
                .any(|(sender, opcode, _)| { *sender == lock_keyboard && *opcode == 3 }),
            "the locker receives the key"
        );
        assert!(
            !app.events()
                .iter()
                .any(|(sender, opcode, _)| { *sender == app_keyboard && *opcode == 3 })
        );
        let keyboard = server.state.seat.get_keyboard().unwrap();
        assert_eq!(keyboard.current_focus(), Some(lock_surface.clone()));
        server.state.set_keyboard_focus(
            Some(app_surface.clone()),
            smithay::utils::SERIAL_COUNTER.next_serial(),
        );
        assert_eq!(keyboard.current_focus(), Some(lock_surface.clone()));
        assert!(
            server
                .state
                .keyboard_focus_for_xsurface(&app_surface)
                .is_none()
        );

        // A concurrent fork can retain a CLOEXEC socket until its exec. Closing
        // our descriptor alone is not an endpoint-disconnect barrier. Keep a
        // duplicate alive to exercise that case without timing or subprocesses.
        let retained_peer = locker.peer.try_clone().expect("retain the locker endpoint");
        locker
            .peer
            .shutdown(std::net::Shutdown::Both)
            .expect("disconnect the locker endpoint");
        drop(locker);
        server.roundtrip();
        assert!(
            !lock_surface.is_alive(),
            "process disconnect before key delivery"
        );
        drop(retained_peer);
        assert!(server.state.session_locked);
        assert!(locked_test_key(&mut server.state, true));
        assert!(locked_test_key(&mut server.state, false));
        server.roundtrip();
        assert!(keyboard.current_focus().is_none());
        assert!(
            !app.events()
                .iter()
                .any(|(sender, opcode, _)| { *sender == app_keyboard && *opcode == 3 })
        );
    }

    #[test]
    fn locked_input_filter_keeps_structural_events_and_drops_desktop_actions() {
        let mut server = Server::new();
        let win = WindowId::from_raw(0x71);
        server.state.session_locked = true;
        server.state.push_event(BackendEvent::WindowCreated(win));
        server.state.push_event(BackendEvent::KeyPress {
            keycode: 38,
            state: 0,
            time: 1,
            repeat: false,
        });
        server.state.push_event(BackendEvent::KeyRelease {
            keycode: 38,
            state_after: Some(0),
            time: 2,
        });
        server.state.push_event(BackendEvent::WmKeyboardShortcut {
            keysym: 0x61,
            mods: crate::backend::common_define::Mods::empty(),
        });
        server.state.push_event(BackendEvent::GestureSwipeAction {
            fingers: 3,
            direction: "left",
            config_signature: String::new(),
        });
        server.state.push_event(BackendEvent::WorkspaceActivate {
            monitor: None,
            tag_mask: 2,
        });
        let events = server.state.pending_events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(events.front(), Some(BackendEvent::WindowCreated(id)) if *id == win));
    }

    #[test]
    fn lock_request_immediately_revokes_the_previous_application_focus() {
        let (mut server, mut locker, manager) = locked_server(&["LOCK-FOCUS"]);
        let mut app = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = app.bind("wl_compositor", 6);
        let surface_id = app.new_id();
        app.request(compositor, 0, &[surface_id]);
        server.roundtrip();
        let surface = app.surface(&server, surface_id);
        let keyboard = server.state.seat.get_keyboard().unwrap();
        keyboard.set_focus(
            &mut server.state,
            Some(surface),
            smithay::utils::SERIAL_COUNTER.next_serial(),
        );
        assert!(keyboard.current_focus().is_some());
        request_lock(&mut server, &mut locker, manager);
        assert!(
            keyboard.current_focus().is_none(),
            "locked input must not remain focused on an application before the locker has a surface"
        );
    }

    #[test]
    fn session_lock_is_confirmed_once_every_output_presented_a_locked_frame() {
        let (mut server, mut client, manager) = locked_server(&["LOCK-1", "LOCK-2"]);
        let lock = request_lock(&mut server, &mut client, manager);
        assert!(
            server.state.session_locked,
            "locked content is drawn from the request on"
        );
        assert!(
            opcodes_for(&mut server, &mut client, lock).is_empty(),
            "`locked` is owed until no output shows unlocked content"
        );

        let epoch = server.state.session_lock_epoch;
        server.state.note_locked_frame_presented("LOCK-1", epoch);
        // A frame rendered for an earlier lock does not pay this one.
        server
            .state
            .note_locked_frame_presented("LOCK-2", epoch.wrapping_sub(1));
        assert!(opcodes_for(&mut server, &mut client, lock).is_empty());
        assert!(server.state.session_lock_confirmation_pending());

        server.state.note_locked_frame_presented("LOCK-2", epoch);
        assert_eq!(opcodes_for(&mut server, &mut client, lock), [LOCKED_EVENT]);
        assert!(!server.state.session_lock_confirmation_pending());
        server.state.note_locked_frame_presented("LOCK-2", epoch);
        assert!(
            opcodes_for(&mut server, &mut client, lock).is_empty(),
            "a lock is confirmed exactly once"
        );
    }

    #[test]
    fn outputs_that_cannot_present_do_not_hold_a_session_lock_back() {
        // No output: nothing unlocked can be on screen.
        let (mut server, mut client, manager) = locked_server(&[]);
        let lock = request_lock(&mut server, &mut client, manager);
        assert_eq!(opcodes_for(&mut server, &mut client, lock), [LOCKED_EVENT]);

        let (mut server, mut client, manager) = locked_server(&["LIT-1", "GONE-1", "OFF-1"]);
        // Soft-disabled at lock time: it owes nothing.
        server
            .state
            .soft_disabled_outputs
            .insert("OFF-1".to_owned());
        let lock = request_lock(&mut server, &mut client, manager);
        server
            .state
            .outputs
            .retain(|output| output.name() != "GONE-1");
        server.state.refresh_output_dependent_state();
        assert!(
            opcodes_for(&mut server, &mut client, lock).is_empty(),
            "LIT-1 still shows unlocked content"
        );
        // The backend reports LIT-1 powered off (DPMS): it shows nothing.
        server
            .state
            .release_session_lock_outputs(|output_name| output_name != "LIT-1");
        assert_eq!(opcodes_for(&mut server, &mut client, lock), [LOCKED_EVENT]);
    }

    #[test]
    fn the_deadline_never_confirms_an_output_without_a_locked_frame() {
        let (mut server, mut client, manager) = locked_server(&["STUCK-1"]);
        let lock = request_lock(&mut server, &mut client, manager);
        let epoch = server.state.session_lock_epoch;

        // A deadline armed for an earlier request is a no-op.
        server
            .state
            .confirm_session_lock_after_deadline(epoch.wrapping_sub(1));
        assert!(opcodes_for(&mut server, &mut client, lock).is_empty());

        server.state.confirm_session_lock_after_deadline(epoch);
        assert!(opcodes_for(&mut server, &mut client, lock).is_empty());
        assert!(server.state.session_lock_confirmation_pending());
        assert!(server.state.session_locked);
        // Repeated timeouts still cannot substitute for a presented frame.
        server.state.confirm_session_lock_after_deadline(epoch);
        assert!(opcodes_for(&mut server, &mut client, lock).is_empty());
        server.state.note_locked_frame_presented("STUCK-1", epoch);
        assert_eq!(opcodes_for(&mut server, &mut client, lock), [LOCKED_EVENT]);
    }

    #[test]
    fn a_second_lock_request_is_refused_while_the_first_is_pending() {
        let (mut server, mut client, manager) = locked_server(&["LOCK-1"]);
        let first = request_lock(&mut server, &mut client, manager);
        let epoch = server.state.session_lock_epoch;
        let second = request_lock(&mut server, &mut client, manager);
        assert_eq!(
            opcodes_for(&mut server, &mut client, second),
            [FINISHED_EVENT],
            "only one live client locks the session"
        );
        assert!(opcodes_for(&mut server, &mut client, first).is_empty());
        assert_eq!(
            server.state.session_lock_epoch, epoch,
            "a refused request changes nothing"
        );

        // The first request is still the one its locked frame confirms.
        server.state.note_locked_frame_presented("LOCK-1", epoch);
        assert_eq!(opcodes_for(&mut server, &mut client, first), [LOCKED_EVENT]);
    }

    #[test]
    fn unlocking_finishes_a_pending_lock() {
        let (mut server, mut client, manager) = locked_server(&["LOCK-1"]);
        let lock = request_lock(&mut server, &mut client, manager);
        SessionLockHandler::unlock(&mut server.state);
        assert!(!server.state.session_locked);
        assert!(!server.state.session_lock_confirmation_pending());
        assert_eq!(
            opcodes_for(&mut server, &mut client, lock),
            [FINISHED_EVENT],
            "the session it wanted to lock is gone"
        );
    }

    #[test]
    fn a_live_locker_cannot_be_taken_over() {
        let mut server = Server::new();
        let output = test_output("LOCK-1");
        output.create_global::<JwmWaylandState>(&server.display.handle());
        server.state.outputs = vec![output];
        let mut locker = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = locker.bind("wl_compositor", 6);
        let wl_output = locker.bind("wl_output", 4);
        let manager = locker.bind("ext_session_lock_manager_v1", 1);
        let surface = locker.new_id();
        locker.request(compositor, 0, &[surface]);
        let lock = request_lock(&mut server, &mut locker, manager);
        let lock_surface = locker.new_id();
        locker.request(lock, GET_LOCK_SURFACE, &[lock_surface, surface, wl_output]);
        server.roundtrip();
        let epoch = server.state.session_lock_epoch;
        server.state.note_locked_frame_presented("LOCK-1", epoch);
        assert_eq!(opcodes_for(&mut server, &mut locker, lock), [LOCKED_EVENT]);

        // Any other unsandboxed client can bind the manager.
        let mut intruder = RawClient::connect(&mut server, JwmClientState::default());
        let intruder_manager = intruder.bind("ext_session_lock_manager_v1", 1);
        let takeover = request_lock(&mut server, &mut intruder, intruder_manager);
        assert_eq!(
            opcodes_for(&mut server, &mut intruder, takeover),
            [FINISHED_EVENT],
            "a live locker keeps the session"
        );
        assert!(server.state.session_locked);
        assert_eq!(server.state.session_lock_epoch, epoch);
        assert!(!server.state.session_lock_confirmation_pending());
        assert!(
            server.state.lock_surfaces.contains_key("LOCK-1"),
            "the password prompt stays on screen"
        );

        // The refused lock never owned the session: its unlock is a protocol
        // error, not an unlock.
        intruder.request(takeover, UNLOCK_AND_DESTROY, &[]);
        server.roundtrip();
        assert!(server.state.session_locked);

        locker.request(lock, UNLOCK_AND_DESTROY, &[]);
        server.roundtrip();
        assert!(!server.state.session_locked, "the owner still unlocks");
    }

    #[test]
    fn an_abandoned_or_dead_locker_can_be_taken_over() {
        let (mut server, mut first, manager) = locked_server(&["LOCK-1"]);
        // Legal before `locked`: the request is given up, the session stays
        // locked with no live locker.
        let abandoned = request_lock(&mut server, &mut first, manager);
        let abandoned_epoch = server.state.session_lock_epoch;
        first.request(abandoned, LOCK_DESTROY, &[]);
        server.roundtrip();

        let takeover = request_lock(&mut server, &mut first, manager);
        // The abandoned request's frames and deadline pay nothing.
        server
            .state
            .note_locked_frame_presented("LOCK-1", abandoned_epoch);
        server
            .state
            .confirm_session_lock_after_deadline(abandoned_epoch);
        assert!(opcodes_for(&mut server, &mut first, takeover).is_empty());
        let epoch = server.state.session_lock_epoch;
        server.state.note_locked_frame_presented("LOCK-1", epoch);
        assert_eq!(
            opcodes_for(&mut server, &mut first, takeover),
            [LOCKED_EVENT]
        );

        // The owner dies without unlocking (Smithay's `Defunct`): the next
        // locker takes over and can unlock.
        drop(first);
        server.roundtrip();
        assert!(server.state.session_locked);
        let mut next = RawClient::connect(&mut server, JwmClientState::default());
        let next_manager = next.bind("ext_session_lock_manager_v1", 1);
        let next_lock = request_lock(&mut server, &mut next, next_manager);
        let epoch = server.state.session_lock_epoch;
        server.state.note_locked_frame_presented("LOCK-1", epoch);
        assert_eq!(
            opcodes_for(&mut server, &mut next, next_lock),
            [LOCKED_EVENT]
        );
        next.request(next_lock, UNLOCK_AND_DESTROY, &[]);
        server.roundtrip();
        assert!(!server.state.session_locked);
    }

    #[test]
    fn a_lock_abandoned_before_confirmation_keeps_the_session_locked() {
        let (mut server, mut client, manager) = locked_server(&["LOCK-1"]);
        let lock = request_lock(&mut server, &mut client, manager);
        let epoch = server.state.session_lock_epoch;
        // Legal before `locked`: the client gives the request up.
        client.request(lock, LOCK_DESTROY, &[]);
        server.roundtrip();

        server.state.note_locked_frame_presented("LOCK-1", epoch);
        assert!(!server.state.session_lock_confirmation_pending());
        assert!(
            server.state.session_locked,
            "like a locker that dies after `locked`, only a new locker ends it"
        );
        server.state.confirm_session_lock_after_deadline(epoch);
        assert!(opcodes_for(&mut server, &mut client, lock).is_empty());
    }

    #[test]
    fn wire_fractional_scale_tracks_window_moves_and_disabled_heads() {
        use crate::backend::wayland_udev::image_copy_capture::authority_tests::App;
        use smithay::output::Scale::Fractional;

        let mut server = Server::new();
        let left = test_output("SCALE-L");
        let right = test_output("SCALE-R");
        right.change_current_state(None, None, Some(Fractional(1.5)), Some((64, 0).into()));
        server.state.outputs = vec![left, right.clone()];
        let mut app = App::with_size_color(&mut server, [0, 0, 0, 255], 20, 20);
        let window = app.window;
        server.state.position_window(window, 70, 0);
        let manager = app.client.bind("wp_fractional_scale_manager_v1", 1);
        let object = app.client.new_id();
        app.client.request(manager, 1, &[object, app.surface]);
        let mut scales = |server: &mut Server| {
            server.roundtrip();
            app.client
                .events()
                .into_iter()
                .filter(|event| event.sender == object && event.opcode == 0)
                .map(|event| event.args[0])
                .collect::<Vec<_>>()
        };
        // Late binding on the secondary must not deliver a stale 1.0.
        assert_eq!(scales(&mut server), [180]);
        server.state.position_window(window, 72, 0);
        assert!(scales(&mut server).is_empty());
        server.state.position_window(window, 3, 0);
        assert_eq!(scales(&mut server), [120]);
        let mut geometry = server.state.window_geometry[&window];
        geometry.x = 72;
        server
            .state
            .configure_policy_window(window, geometry, false);
        assert_eq!(scales(&mut server), [180]);
        right.change_current_state(None, None, Some(Fractional(1.25)), None);
        server.state.refresh_output_dependent_state();
        assert_eq!(scales(&mut server), [150]);
        server.state.soft_disabled_outputs.insert("SCALE-R".into());
        server.state.refresh_output_dependent_state();
        assert_eq!(scales(&mut server), [120]);
        server.state.soft_disabled_outputs.clear();
        server.state.refresh_output_dependent_state();
        assert_eq!(scales(&mut server), [150]);
        server.state.refresh_output_dependent_state();
        assert!(scales(&mut server).is_empty());
    }

    #[test]
    fn output_and_tag_changes_reach_output_and_workspace_managers() {
        use crate::backend::wayland_udev::output_management::init_output_management;
        use crate::backend::wayland_udev::workspace_protocol::init_workspace_protocol;
        // zwlr_output_manager_v1.head/done, ext_workspace_manager_v1.done.
        const HEAD_EVENT: u16 = 0;
        const HEADS_DONE_EVENT: u16 = 1;
        const WORKSPACES_DONE_EVENT: u16 = 2;

        let mut server = Server::new();
        let display = server.display.handle();
        server.state.output_management = Some(init_output_management(&display));
        server.state.workspace_state = Some(init_workspace_protocol(&display, 9));
        server.state.outputs = vec![test_output("HEAD-1")];
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let heads = client.bind("zwlr_output_manager_v1", 4);
        let workspaces = client.bind("ext_workspace_manager_v1", 1);
        server.roundtrip();
        client.events();

        // A hotplugged monitor: kanshi must hear about the new head.
        server.state.outputs.push(test_output("HEAD-2"));
        server.state.refresh_output_dependent_state();
        let opcodes = opcodes_for(&mut server, &mut client, heads);
        assert!(opcodes.contains(&HEAD_EVENT), "{opcodes:?}");
        assert_eq!(opcodes.last(), Some(&HEADS_DONE_EVENT));

        // A tag switch: waybar must see the new active workspace.
        server
            .state
            .sync_workspace_monitors(&[(0, 0, 0, 64, 48, 0b10)]);
        assert_eq!(
            opcodes_for(&mut server, &mut client, workspaces).last(),
            Some(&WORKSPACES_DONE_EVENT)
        );
    }

    #[test]
    fn workspace_groups_follow_a_rebuilt_output_and_its_late_wl_output() {
        use crate::backend::wayland_udev::workspace_protocol::init_workspace_protocol;
        // ext_workspace_manager_v1.workspace_group/done and
        // ext_workspace_group_handle_v1.output_enter/removed.
        const WORKSPACE_GROUP_EVENT: u16 = 0;
        const WORKSPACES_DONE_EVENT: u16 = 2;
        const OUTPUT_ENTER_EVENT: u16 = 1;
        const GROUP_REMOVED_EVENT: u16 = 5;

        let mut server = Server::new();
        let display = server.display.handle();
        // The configured count: a publish re-sends groups of any other count.
        let tags_length = crate::config::CONFIG.load().tags_length();
        server.state.workspace_state = Some(init_workspace_protocol(&display, tags_length));
        // A KMS rebuild creates a fresh `Output` for the same connector.
        let old_output = test_output("WS-1");
        old_output.create_global::<JwmWaylandState>(&display);
        let new_output = test_output("WS-1");
        new_output.create_global::<JwmWaylandState>(&display);
        server.state.outputs = vec![old_output];
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let [old_global, new_global] = client.global_names("wl_output")[..] else {
            panic!("one wl_output global per Output");
        };
        let old_wl_output = client.bind_global(old_global, 4);
        let manager = client.bind("ext_workspace_manager_v1", 1);
        server.roundtrip();
        server
            .state
            .sync_workspace_monitors(&[(0, 0, 0, 64, 48, 0b1)]);
        server.roundtrip();
        let events = client.events();
        let groups = |events: &[(u32, u16, Vec<u32>)]| -> Vec<u32> {
            events
                .iter()
                .filter(|(sender, opcode, _)| {
                    *sender == manager && *opcode == WORKSPACE_GROUP_EVENT
                })
                .map(|(_, _, args)| args[0])
                .collect()
        };
        let entered = |events: &[(u32, u16, Vec<u32>)], group: u32| -> Vec<u32> {
            events
                .iter()
                .filter(|(sender, opcode, _)| *sender == group && *opcode == OUTPUT_ENTER_EVENT)
                .map(|(_, _, args)| args[0])
                .collect()
        };
        let [old_group] = groups(&events)[..] else {
            panic!("one group for the one output: {events:?}");
        };
        assert_eq!(entered(&events, old_group), [old_wl_output]);

        // The rebuild keeps the layout, so policy publishes nothing new; the
        // group must still move to the new output.
        server.state.outputs = vec![new_output];
        server.state.refresh_output_dependent_state();
        server.roundtrip();
        let events = client.events();
        assert!(
            events.contains(&(old_group, GROUP_REMOVED_EVENT, Vec::new())),
            "the replaced output's group is retired: {events:?}"
        );
        let [new_group] = groups(&events)[..] else {
            panic!("the new output gets a group: {events:?}");
        };
        assert!(entered(&events, new_group).is_empty());

        // waybar binds the new wl_output only after the rebuild.
        let new_wl_output = client.bind_global(new_global, 4);
        server.roundtrip();
        let events = client.events();
        assert_eq!(entered(&events, new_group), [new_wl_output]);
        assert_eq!(
            events
                .iter()
                .rfind(|(sender, _, _)| *sender == manager)
                .map(|(_, opcode, _)| *opcode),
            Some(WORKSPACES_DONE_EVENT)
        );
    }

    /// Regression: the refresh after a wlr-randr or kanshi Apply matched
    /// policy's last published monitors to the outputs by origin, but KMS
    /// has moved the outputs by then while policy has not published the new
    /// layout. Swapped outputs were sent each other's active tags.
    #[test]
    fn an_output_refresh_keeps_workspace_groups_of_moved_outputs() {
        use crate::backend::wayland_udev::workspace_protocol::init_workspace_protocol;

        let mut server = Server::new();
        let display = server.display.handle();
        let tags_length = crate::config::CONFIG.load().tags_length();
        server.state.workspace_state = Some(init_workspace_protocol(&display, tags_length));
        let left = test_output("WS-1");
        let right = test_output("WS-2");
        right.change_current_state(None, None, None, Some((64, 0).into()));
        server.state.outputs = vec![left.clone(), right.clone()];
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        client.bind("ext_workspace_manager_v1", 1);
        server.roundtrip();
        server
            .state
            .sync_workspace_monitors(&[(0, 0, 0, 64, 48, 0b1), (1, 64, 0, 64, 48, 0b10)]);
        server.roundtrip();
        client.events();

        // The Apply swapped the outputs; the KMS sync refreshes before policy
        // hears of the new layout.
        left.change_current_state(None, None, None, Some((64, 0).into()));
        right.change_current_state(None, None, None, Some((0, 0).into()));
        server.state.refresh_output_dependent_state();
        server.roundtrip();
        let events = client.events();
        assert!(
            events.is_empty(),
            "no group may take another output's tags: {events:?}"
        );
    }

    /// Regression: a toplevel's capture sessions learned of the window's
    /// close only on their next `create_frame`, so a paused portal or OBS
    /// stream kept showing a frozen window as live.
    #[test]
    fn closing_a_captured_window_stops_its_idle_capture_session() {
        use crate::backend::wayland_udev::image_copy_capture::{
            authority_tests::App, init_image_copy_capture,
        };
        // ext_image_copy_capture_session_v1.done/stopped.
        const SESSION_DONE: u16 = 4;
        const SESSION_STOPPED: u16 = 5;
        // xdg_toplevel.destroy.
        const TOPLEVEL_DESTROY: u16 = 0;

        let mut server = Server::new();
        let display = server.display.handle();
        server.state.image_capture_pending = Some(init_image_copy_capture(&display));
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        // A role alone is not capturable. Exercise the real configure/ACK,
        // SHM buffer attach and commit mapping path before creating authority.
        let mut app = App::new(&mut server);
        let window = app.window;
        assert!(server.state.mapped_windows.contains(&window));
        let list = client.bind("ext_foreign_toplevel_list_v1", 1);
        let sources = client.bind("ext_foreign_toplevel_image_capture_source_manager_v1", 1);
        let capture = client.bind("ext_image_copy_capture_manager_v1", 1);
        server.roundtrip();
        let handle = client
            .events()
            .into_iter()
            .find(|(sender, opcode, _)| *sender == list && *opcode == 0)
            .map(|(_, _, args)| args[0])
            .expect("the list announces the window");
        let source = client.new_id();
        client.request(sources, 0, &[source, handle]);
        let session = client.new_id();
        client.request(capture, 0, &[session, source, 0]);
        assert_eq!(
            opcodes_for(&mut server, &mut client, session).last(),
            Some(&SESSION_DONE)
        );
        assert!(server.state.toplevel_capture_sessions.contains_key(&window));

        // No frame is in flight when the window closes.
        app.client.request(app.toplevel, TOPLEVEL_DESTROY, &[]);
        assert_eq!(
            opcodes_for(&mut server, &mut client, session),
            [SESSION_STOPPED]
        );
        assert!(server.state.toplevel_capture_sessions.is_empty());
    }

    #[test]
    fn every_window_retirement_stops_its_capture_sessions() {
        let production = super::production_state_source();
        // The helper is the only place a window's geometry, the liveness key
        // of its capture sessions, is dropped.
        assert_eq!(
            production.matches("window_geometry.remove(").count(),
            1,
            "retire a window's geometry through `retire_window_geometry`"
        );
        for (name, call) in [
            ("remove_wayland_window", "self.retire_window_geometry(win)"),
            ("unmapped_window", "self.retire_window_geometry(win_id)"),
            ("destroyed_window", "self.retire_window_geometry(win_id)"),
        ] {
            let body = production
                .split_once(&format!("    fn {name}("))
                .unwrap_or_else(|| panic!("{name} exists"))
                .1
                .split_once("\n    fn ")
                .map_or("", |(body, _)| body);
            assert!(
                body.contains(call),
                "{name} must stop the window's captures"
            );
        }
    }

    #[test]
    fn workspaces_follow_the_configured_tag_count() {
        let production = super::production_state_source();
        let call = production
            .split_once("init_workspace_protocol(")
            .expect("ext-workspace is initialised")
            .1
            .split_once(';')
            .expect("the call ends")
            .0;
        assert!(
            call.contains("cfg.tags_length()"),
            "taskbars must see the configured tags, not a fixed nine: {call}"
        );
    }

    /// Regression: the workspace count was fixed when the global was
    /// created, so after a config reload that changed `tags_length`
    /// taskbars kept offering the old number of workspaces (a click past
    /// the new count activated a tag policy no longer has). The next
    /// publish now re-sends each group with the configured count.
    #[test]
    fn workspace_publish_follows_a_reloaded_tag_count() {
        use crate::backend::wayland_udev::workspace_protocol::init_workspace_protocol;
        // ext_workspace_manager_v1.workspace_group/workspace/done and
        // ext_workspace_group_handle_v1.removed.
        const WORKSPACE_GROUP_EVENT: u16 = 0;
        const WORKSPACE_EVENT: u16 = 1;
        const WORKSPACES_DONE_EVENT: u16 = 2;
        const GROUP_REMOVED_EVENT: u16 = 5;

        let configured = crate::config::CONFIG.load().tags_length();
        // The count the global was created with, before the reload.
        let stale = if configured > 1 { configured - 1 } else { 2 };
        let mut server = Server::new();
        let display = server.display.handle();
        server.state.workspace_state = Some(init_workspace_protocol(&display, stale));
        server.state.outputs = vec![test_output("WS-1")];
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let manager = client.bind("ext_workspace_manager_v1", 1);
        server.roundtrip();
        let announced = |events: &[(u32, u16, Vec<u32>)], opcode: u16| -> Vec<u32> {
            events
                .iter()
                .filter(|(sender, event, _)| *sender == manager && *event == opcode)
                .map(|(_, _, args)| args[0])
                .collect()
        };
        let events = client.events();
        let [old_group] = announced(&events, WORKSPACE_GROUP_EVENT)[..] else {
            panic!("one group for the one output: {events:?}");
        };
        assert_eq!(announced(&events, WORKSPACE_EVENT).len(), stale);

        server
            .state
            .sync_workspace_monitors(&[(0, 0, 0, 64, 48, 0b1)]);
        server.roundtrip();
        let events = client.events();
        assert!(
            events.contains(&(old_group, GROUP_REMOVED_EVENT, Vec::new())),
            "the group with the old count is retired: {events:?}"
        );
        let [new_group] = announced(&events, WORKSPACE_GROUP_EVENT)[..] else {
            panic!("the output gets one group with the new count: {events:?}");
        };
        assert_ne!(new_group, old_group);
        assert_eq!(announced(&events, WORKSPACE_EVENT).len(), configured);
        assert_eq!(
            events
                .iter()
                .rfind(|(sender, _, _)| *sender == manager)
                .map(|(_, opcode, _)| *opcode),
            Some(WORKSPACES_DONE_EVENT)
        );
        assert_eq!(
            server
                .state
                .workspace_state
                .as_ref()
                .map(|workspaces| workspaces.tags_length()),
            Some(configured)
        );

        // The count now matches: republishing sends nothing.
        server
            .state
            .sync_workspace_monitors(&[(0, 0, 0, 64, 48, 0b1)]);
        server.roundtrip();
        let events = client.events();
        assert!(
            events.iter().all(|(sender, _, _)| *sender != manager),
            "{events:?}"
        );
    }

    #[test]
    fn lock_surfaces_follow_an_output_resize_while_locked() {
        let mut server = Server::new();
        let output = test_output("LOCK-1");
        output.create_global::<JwmWaylandState>(&server.display.handle());
        server.state.outputs = vec![output.clone()];
        let mut client = RawClient::connect(&mut server, JwmClientState::default());
        let compositor = client.bind("wl_compositor", 6);
        let wl_output = client.bind("wl_output", 4);
        let manager = client.bind("ext_session_lock_manager_v1", 1);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let lock = request_lock(&mut server, &mut client, manager);
        let lock_surface = client.new_id();
        client.request(lock, GET_LOCK_SURFACE, &[lock_surface, surface, wl_output]);
        server.roundtrip();

        let configures = |server: &mut Server, client: &mut RawClient| -> Vec<(u32, u32)> {
            server.roundtrip();
            client
                .events()
                .into_iter()
                .filter(|(sender, opcode, _)| {
                    *sender == lock_surface && *opcode == LOCK_SURFACE_CONFIGURE_EVENT
                })
                .map(|(_, _, args)| (args[1], args[2]))
                .collect()
        };
        assert_eq!(configures(&mut server, &mut client), [(64, 48)]);

        // Unchanged layout: no redundant configure.
        server.state.refresh_output_dependent_state();
        assert!(configures(&mut server, &mut client).is_empty());

        // A modeset and a scale change while locked.
        output.change_current_state(
            Some(smithay::output::Mode {
                size: (256, 192).into(),
                refresh: 60_000,
            }),
            None,
            Some(smithay::output::Scale::Integer(2)),
            None,
        );
        server.state.refresh_output_dependent_state();
        assert_eq!(configures(&mut server, &mut client), [(128, 96)]);
    }
}

#[cfg(test)]
mod popup_input_authority_tests {
    use super::*;

    #[test]
    fn only_the_delivered_client_can_consume_a_key_serial() {
        let now = Instant::now();
        let mut keys = RecentPopupKeys::default();
        keys.observe(65, true, 7, Some(1u8), now);
        assert!(!keys.consume(7, &2, now));
        assert!(!keys.consume(8, &1, now));
        assert!(keys.consume(7, &1, now));
    }

    #[test]
    fn a_key_serial_cannot_reopen_an_ended_popup_chain() {
        let now = Instant::now();
        let mut keys = RecentPopupKeys::default();
        keys.observe(65, true, 7, Some(1u8), now);
        assert!(keys.consume(7, &1, now));
        assert!(!keys.consume(7, &1, now));
        assert!(!popup_input_authorized(false, false, false, false));
    }

    #[test]
    fn stale_and_capacity_evicted_serials_are_not_authority() {
        let now = Instant::now();
        let mut keys = RecentPopupKeys::default();
        keys.observe(65, true, 7, Some(1u8), now);
        assert!(!keys.consume(
            7,
            &1,
            now + RecentPopupKeys::<u8>::MAX_AGE + Duration::from_nanos(1)
        ));
        for serial in 0..=16 {
            keys.observe(65, true, serial, Some(1), now);
        }
        assert_eq!(keys.entries.len(), 16);
        assert!(!keys.consume(0, &1, now));
        assert!(keys.consume(16, &1, now));
    }

    #[test]
    fn intercepted_absorbed_release_locked_or_unknown_grab_cannot_authorize() {
        assert!(popup_key_delivery_candidate(true, true, false));
        for (known, forwarded, locked) in [
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            assert!(!popup_key_delivery_candidate(known, forwarded, locked));
        }
        let mut keys = RecentPopupKeys::default();
        let now = Instant::now();
        keys.observe(65, false, 7, Some(1), now);
        assert!(!keys.consume(7, &1, now));
    }

    #[test]
    fn gtk_key_up_and_key_down_consume_one_delivery_in_either_order() {
        for (first, other) in [(16, 17), (17, 16)] {
            let now = Instant::now();
            let mut keys = RecentPopupKeys::default();
            keys.observe(65, true, 16, Some(1), now);
            keys.observe(65, false, 17, Some(1), now);
            assert_eq!(keys.entries.len(), 1);
            assert!(!keys.consume(first, &2, now));
            assert!(keys.consume(first, &1, now));
            assert!(!keys.consume(other, &1, now));
            assert!(!keys.consume(first, &1, now));
        }
        let now = Instant::now();
        let mut keys = RecentPopupKeys::default();
        keys.observe(65, true, 16, Some(1), now);
        assert!(keys.consume(16, &1, now));
        keys.observe(65, false, 17, Some(1), now);
        assert!(!keys.consume(17, &1, now));
    }

    #[test]
    fn popup_release_requires_the_same_key_client_and_continuous_focus() {
        let now = Instant::now();
        for recipient in [None, Some(2)] {
            let mut keys = RecentPopupKeys::default();
            keys.observe(65, true, 16, Some(1), now);
            keys.observe(65, false, 17, recipient, now);
            assert!(!keys.consume(17, &1, now));
            assert!(!keys.consume(17, &2, now));
            keys.observe(65, false, 18, Some(1), now);
            assert!(!keys.consume(18, &1, now));
        }
        let mut keys = RecentPopupKeys::default();
        keys.observe(65, true, 16, Some(1), now);
        keys.observe(36, false, 17, Some(1), now);
        assert!(!keys.consume(17, &1, now));
        keys.focus_changed();
        keys.observe(65, false, 18, Some(1), now);
        assert!(!keys.consume(18, &1, now));
        keys.observe(36, true, 19, Some(1), now);
        keys.observe(36, false, 20, Some(1), now);
        keys.focus_changed();
        assert!(!keys.consume(20, &1, now));
    }

    #[test]
    fn popup_release_cannot_extend_the_original_deadline() {
        let now = Instant::now();
        let expires = now + RecentPopupKeys::<u8>::MAX_AGE;
        let mut keys = RecentPopupKeys::default();
        keys.observe(65, true, 16, Some(1u8), now);
        keys.observe(65, false, 17, Some(1u8), expires);
        assert!(!keys.consume(17, &1, expires + Duration::from_nanos(1)));
    }

    #[test]
    fn pointer_touch_keyboard_and_live_nested_chain_are_supported() {
        assert!(popup_input_authorized(false, true, false, false));
        assert!(popup_input_authorized(false, false, true, false));
        assert!(popup_input_authorized(false, false, false, true));
        assert!(popup_input_authorized(true, false, false, false));
        assert!(!popup_input_authorized(false, false, false, false));
    }

    #[test]
    fn all_three_real_backend_key_paths_record_delivery() {
        assert!(include_str!("backend.rs").contains("input.borrow_mut().receive(state, event)"));
        assert!(include_str!("libinput_dispatch.rs").contains("keyboard_input::key(state,"));
        for source in [
            include_str!("keyboard_input.rs"),
            include_str!("../wayland_nested/input.rs"),
        ] {
            assert!(source.contains("desktop_key("));
        }
        assert!(include_str!("../wayland_key_ops.rs").contains("state.keyboard_input_for_popup("));
        for source in [
            include_str!("../wayland_winit/backend.rs"),
            include_str!("../wayland_x11/backend.rs"),
        ] {
            assert_eq!(source.matches("nested::process_input(").count(), 1);
        }
    }
    #[test]
    fn only_the_current_live_nested_chain_can_reuse_its_serial() {
        // Implicit pointer authority expires on release (real PointerHandle
        // regression in tests/smithay_touch_cancel.rs). A live explicit child
        // chain may nevertheless continue its own current interaction.
        assert!(popup_chain_serial_authorized(true, Some(7), 7));
        assert!(!popup_chain_serial_authorized(false, Some(7), 7));
        assert!(!popup_chain_serial_authorized(true, None, 7));
        assert!(!popup_chain_serial_authorized(true, Some(8), 7));
    }
}

#[path = "popup_click.rs"]
mod popup_click;

#[path = "virtual_keyboard.rs"]
mod virtual_keyboard;
use virtual_keyboard::VirtualKeyboardDelivery;

#[cfg(test)]
mod presentation_generation_tests {
    use super::next_presentation_generation;

    #[test]
    fn pause_resume_never_reuses_a_submission_generation() {
        assert_eq!(next_presentation_generation(Some(1)), Some(2));
        assert_ne!(next_presentation_generation(Some(1)), Some(1));
    }

    #[test]
    fn exhausted_presentation_generation_is_permanently_fail_closed() {
        assert_eq!(next_presentation_generation(Some(u64::MAX)), None);
        assert_eq!(next_presentation_generation(None), None);
    }
}

/// Source for structural assertions whose needles also occur in the tests.
#[cfg(test)]
pub(crate) fn production_state_source() -> &'static str {
    // A production struct or function may contain test-only fields or branches.
    include_str!("state.rs")
        .split_once("\n#[cfg(test)]\nmod xwayland_moveresize_tests {")
        .expect("Wayland state test modules follow the main implementation")
        .0
}
