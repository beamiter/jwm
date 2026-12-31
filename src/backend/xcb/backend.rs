//! Native X11 backend implemented with the `xcb` crate.
//!
//! This backend owns a real `xcb::Connection` and implements the full JWM
//! backend trait surface directly on top of XCB. Window management, EWMH,
//! input and primary event dispatch are handled natively. The
//! compositor path reuses the shared X11 compositor layer so both X11
//! backends expose the same higher-level feature surface.

use crate::backend::api::InteractionAction;
use crate::backend::api::{
    AllowMode, AllowedAction, Backend, BackendEvent, Capabilities, CloseResult, ColorAllocator,
    CompositorBenchmark, CursorProvider, DisplayControl, EventHandler, EwmhFacade, EwmhFeature,
    Geometry, HitTarget, IconData, InputOps, KeyOps, ManagedUnmapReason, MaximizeAxes,
    MinimizedRestoreState, MotifWmHints, NetWmAction, NetWmState, NormalHints, NotifyMode,
    OutputInfo, OutputOps, PropertyKind, PropertyOps, RenderScheduler, ResizeEdge, RestartProperty,
    ScreenInfo, StackMode, StrutPartial, VrrCapabilities, WindowAttributes, WindowChanges,
    WindowHandoffIdentity, WindowOps, WindowType, WmHints,
};
use crate::backend::common_define::{
    ArgbColor, ColorScheme, CursorHandle, EventMaskBits, KeySym, Mods, OutputId, Pixel, SchemeType,
    StdCursorKind, WindowId,
};
use crate::backend::error::{BackendContextExt, BackendError};
use crate::backend::x11::scheduling;
use crate::backend::x11::text_layouts::{TextLayouts, xcb_text};
use crate::backend::x11::wm::compositor_delegation::X11CompositorDesiredState;
use crate::backend::x11::wm::event_bridge::{
    CompositorEventSources, compositor_event_ops, initial_remote_capture_op,
};
use crate::backend::x11::wm::iconify::IconifyCoordinator;
use crate::backend::x11::wm::interactive_resize::{
    interactive_move_origin, interactive_resize_geometry,
};
use crate::backend::x11::wm::key_grabs::{
    GrabBinding, GrabRequests, InstalledGrabs, NativeGrab, ResolvedGrabs,
};
use crate::backend::x11::wm::key_repeat::{ClassicKeyRepeat, KeyIdentity, RawKeyEvent};
use crate::backend::x11::wm::managed_unmap::{
    ManagedUnmapDisposition, ManagedUnmapTracker, SharedManagedUnmaps,
};
use crate::backend::x11::wm::map_notify::{MapNotification, MapNotifications};
use crate::backend::x11::wm::pointer_event_drain::PointerEventDrain;
use crate::backend::x11::wm::pointer_motion::coalesce_pointer_motion;
use crate::backend::x11::wm::title_updates::{TitleKey, TitleUpdates, title_key};
use crate::backend::x11::wm::{
    AllowedActionAtoms, ClientMessageAtoms, ClientMessageKind, DEFAULT_OUTPUT_REFRESH_MHZ,
    EwmhFeatureAtoms, NetWmStateAtoms, PropertyKindAtoms, ProtocolErrorClass,
    SUPPORTED_EWMH_FEATURES, SigchldBlockedForSpawns, WindowTypeAtoms, atom_for_allowed_action,
    atom_for_ewmh_feature, atom_for_net_wm_state, build_output_info, classify_client_message,
    decode_text_property, expand_net_wm_state_requests, fallback_output,
    floating_restore::{
        FLOATING_RESTORE_V1_LONG_LENGTH, decode_floating_restore_v1, encode_floating_restore_v1,
    },
    forwards_property_notify, lock_modifier_combinations,
    maximize_restore::{
        MAXIMIZE_RESTORE_V1_LONG_LENGTH, decode_maximize_restore_v1, encode_maximize_restore_v1,
    },
    minimized_restore::{
        MINIMIZED_RESTORE_V1_LONG_LENGTH, decode_minimized_restore_v1, encode_minimized_restore_v1,
    },
    net_wm_ping_message, net_wm_state_from_atom, net_wm_sync_request_message, output_at,
    parse_gtk_frame_extents, parse_icon_data, parse_motif_hints, parse_normal_hints,
    parse_opaque_region, parse_strut, parse_strut_partial, parse_wm_class, parse_wm_hints,
    primary_refresh, property_kind_from_atom, protocol_error_log_level, protocol_supported,
    restack_window_changes, stack_mode_from_index, stack_mode_to_index,
    unclassified_client_message_event, window_changes_from_configure_request_parts,
    window_type_from_atom, with_maximize_atoms, wm_delete_window_message,
};
use crate::backend::xcb::batch::{XcbRequestBatcher, compositor_registration_snapshots};
use crate::backend::xcb::compositor_protocol::{
    XcbCompositorProtocol, XcbSharedCompositor, XcbSharedCompositorConnection,
    create_shared_compositor_connection,
};
use crate::backend::xcb::present::load_present_manager as load_xcb_present_manager;
use calloop::signals::{Signal, Signals};
use calloop::{
    Dispatcher, EventLoop, EventSource, Interest, Mode, Poll, PostAction, Readiness, Token,
    TokenFactory,
    timer::{TimeoutAction, Timer},
};
use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use xcb::{Cookie, Raw, Xid, XidNew, x};

use crate::sync_ext::MutexExt;

type XcbResult<T> = Result<T, BackendError>;

#[derive(Clone, Copy)]
struct XcbAtoms {
    xrootpmap_id: x::Atom,
    esetroot_pmap_id: x::Atom,
    wm_protocols: x::Atom,
    wm_delete_window: x::Atom,
    wm_take_focus: x::Atom,
    wm_state: x::Atom,
    jwm_restart_state_v1: x::Atom,
    jwm_restart_generation_v1: x::Atom,
    jwm_minimized_restore_v1: x::Atom,
    jwm_maximize_restore_v1: x::Atom,
    jwm_floating_v1: x::Atom,
    wm_transient_for: x::Atom,
    wm_class: x::Atom,
    wm_hints: x::Atom,
    wm_normal_hints: x::Atom,
    wm_size_hints: x::Atom,
    utf8_string: x::Atom,
    string: x::Atom,
    cardinal: x::Atom,
    atom: x::Atom,
    window: x::Atom,
    net_active_window: x::Atom,
    net_supported: x::Atom,
    net_wm_name: x::Atom,
    net_wm_pid: x::Atom,
    net_wm_state: x::Atom,
    net_supporting_wm_check: x::Atom,
    net_wm_state_fullscreen: x::Atom,
    net_wm_state_maximized_vert: x::Atom,
    net_wm_state_maximized_horz: x::Atom,
    net_wm_state_hidden: x::Atom,
    net_wm_state_above: x::Atom,
    net_wm_state_below: x::Atom,
    net_wm_state_demands_attention: x::Atom,
    net_wm_state_sticky: x::Atom,
    net_wm_state_skip_taskbar: x::Atom,
    net_wm_state_skip_pager: x::Atom,
    net_wm_window_type: x::Atom,
    net_wm_window_type_desktop: x::Atom,
    net_wm_window_type_splash: x::Atom,
    net_wm_window_type_utility: x::Atom,
    net_wm_window_type_menu: x::Atom,
    net_wm_window_type_dialog: x::Atom,
    net_wm_window_type_toolbar: x::Atom,
    net_wm_window_type_dock: x::Atom,
    net_wm_window_type_popup_menu: x::Atom,
    net_wm_window_type_dropdown_menu: x::Atom,
    net_wm_window_type_tooltip: x::Atom,
    net_wm_window_type_combo: x::Atom,
    net_wm_window_type_dnd: x::Atom,
    net_wm_window_type_notification: x::Atom,
    net_client_list: x::Atom,
    net_client_list_stacking: x::Atom,
    net_client_info: x::Atom,
    net_current_desktop: x::Atom,
    net_number_of_desktops: x::Atom,
    net_desktop_names: x::Atom,
    net_desktop_viewport: x::Atom,
    net_close_window: x::Atom,
    net_restack_window: x::Atom,
    net_wm_ping: x::Atom,
    wm_change_state: x::Atom,
    net_wm_sync_request: x::Atom,
    net_wm_sync_request_counter: x::Atom,
    net_wm_user_time: x::Atom,
    #[allow(dead_code)]
    net_wm_user_time_window: x::Atom,
    net_wm_icon: x::Atom,
    net_wm_bypass_compositor: x::Atom,
    jwm_remote_capture_owner: x::Atom,
    net_wm_opaque_region: x::Atom,
    net_wm_strut: x::Atom,
    net_wm_strut_partial: x::Atom,
    net_wm_moveresize: x::Atom,
    net_frame_extents: x::Atom,
    net_wm_allowed_actions: x::Atom,
    net_wm_action_move: x::Atom,
    net_wm_action_resize: x::Atom,
    net_wm_action_minimize: x::Atom,
    net_wm_action_maximize_horz: x::Atom,
    net_wm_action_maximize_vert: x::Atom,
    net_wm_action_fullscreen: x::Atom,
    net_wm_action_close: x::Atom,
    net_wm_action_stick: x::Atom,
    net_wm_action_above: x::Atom,
    net_wm_action_below: x::Atom,
    net_workarea: x::Atom,
    motif_wm_hints: x::Atom,
    gtk_frame_extents: x::Atom,
    #[allow(dead_code)]
    compound_text: x::Atom,
}

impl XcbAtoms {
    fn intern(conn: &xcb::Connection, name: &[u8]) -> XcbResult<x::Atom> {
        let cookie = conn.send_request(&x::InternAtom {
            only_if_exists: false,
            name,
        });
        conn.wait_for_reply(cookie)
            .map(|r| r.atom())
            .map_err(xcb_err)
    }

    fn new(conn: &xcb::Connection) -> XcbResult<Self> {
        Ok(Self {
            xrootpmap_id: Self::intern(conn, b"_XROOTPMAP_ID")?,
            esetroot_pmap_id: Self::intern(conn, b"ESETROOT_PMAP_ID")?,
            wm_protocols: Self::intern(conn, b"WM_PROTOCOLS")?,
            wm_delete_window: Self::intern(conn, b"WM_DELETE_WINDOW")?,
            wm_take_focus: Self::intern(conn, b"WM_TAKE_FOCUS")?,
            wm_state: Self::intern(conn, b"WM_STATE")?,
            jwm_restart_state_v1: Self::intern(conn, b"_JWM_RESTART_STATE_V1")?,
            jwm_restart_generation_v1: Self::intern(conn, b"_JWM_RESTART_GENERATION_V1")?,
            jwm_minimized_restore_v1: Self::intern(conn, b"_JWM_MINIMIZED_RESTORE_V1")?,
            jwm_maximize_restore_v1: Self::intern(conn, b"_JWM_MAXIMIZE_RESTORE_V1")?,
            jwm_floating_v1: Self::intern(conn, b"_JWM_FLOATING_V1")?,
            wm_transient_for: x::ATOM_WM_TRANSIENT_FOR,
            wm_class: x::ATOM_WM_CLASS,
            wm_hints: x::ATOM_WM_HINTS,
            wm_normal_hints: x::ATOM_WM_NORMAL_HINTS,
            wm_size_hints: Self::intern(conn, b"WM_SIZE_HINTS")?,
            utf8_string: Self::intern(conn, b"UTF8_STRING")?,
            string: x::ATOM_STRING,
            cardinal: x::ATOM_CARDINAL,
            atom: x::ATOM_ATOM,
            window: x::ATOM_WINDOW,
            net_active_window: Self::intern(conn, b"_NET_ACTIVE_WINDOW")?,
            net_supported: Self::intern(conn, b"_NET_SUPPORTED")?,
            net_wm_name: Self::intern(conn, b"_NET_WM_NAME")?,
            net_wm_pid: Self::intern(conn, b"_NET_WM_PID")?,
            net_wm_state: Self::intern(conn, b"_NET_WM_STATE")?,
            net_supporting_wm_check: Self::intern(conn, b"_NET_SUPPORTING_WM_CHECK")?,
            net_wm_state_fullscreen: Self::intern(conn, b"_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_maximized_vert: Self::intern(conn, b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_maximized_horz: Self::intern(conn, b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_state_hidden: Self::intern(conn, b"_NET_WM_STATE_HIDDEN")?,
            net_wm_state_above: Self::intern(conn, b"_NET_WM_STATE_ABOVE")?,
            net_wm_state_below: Self::intern(conn, b"_NET_WM_STATE_BELOW")?,
            net_wm_state_demands_attention: Self::intern(conn, b"_NET_WM_STATE_DEMANDS_ATTENTION")?,
            net_wm_state_sticky: Self::intern(conn, b"_NET_WM_STATE_STICKY")?,
            net_wm_state_skip_taskbar: Self::intern(conn, b"_NET_WM_STATE_SKIP_TASKBAR")?,
            net_wm_state_skip_pager: Self::intern(conn, b"_NET_WM_STATE_SKIP_PAGER")?,
            net_wm_window_type: Self::intern(conn, b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_desktop: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
            net_wm_window_type_splash: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_SPLASH")?,
            net_wm_window_type_utility: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_UTILITY")?,
            net_wm_window_type_menu: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_MENU")?,
            net_wm_window_type_dialog: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            net_wm_window_type_toolbar: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_TOOLBAR")?,
            net_wm_window_type_dock: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_DOCK")?,
            net_wm_window_type_popup_menu: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
            net_wm_window_type_dropdown_menu: Self::intern(
                conn,
                b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
            )?,
            net_wm_window_type_tooltip: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_TOOLTIP")?,
            net_wm_window_type_combo: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_COMBO")?,
            net_wm_window_type_dnd: Self::intern(conn, b"_NET_WM_WINDOW_TYPE_DND")?,
            net_wm_window_type_notification: Self::intern(
                conn,
                b"_NET_WM_WINDOW_TYPE_NOTIFICATION",
            )?,
            net_client_list: Self::intern(conn, b"_NET_CLIENT_LIST")?,
            net_client_list_stacking: Self::intern(conn, b"_NET_CLIENT_LIST_STACKING")?,
            net_client_info: Self::intern(conn, b"_NET_CLIENT_INFO")?,
            net_current_desktop: Self::intern(conn, b"_NET_CURRENT_DESKTOP")?,
            net_number_of_desktops: Self::intern(conn, b"_NET_NUMBER_OF_DESKTOPS")?,
            net_desktop_names: Self::intern(conn, b"_NET_DESKTOP_NAMES")?,
            net_desktop_viewport: Self::intern(conn, b"_NET_DESKTOP_VIEWPORT")?,
            net_close_window: Self::intern(conn, b"_NET_CLOSE_WINDOW")?,
            net_restack_window: Self::intern(conn, b"_NET_RESTACK_WINDOW")?,
            net_wm_ping: Self::intern(conn, b"_NET_WM_PING")?,
            wm_change_state: Self::intern(conn, b"WM_CHANGE_STATE")?,
            net_wm_sync_request: Self::intern(conn, b"_NET_WM_SYNC_REQUEST")?,
            net_wm_sync_request_counter: Self::intern(conn, b"_NET_WM_SYNC_REQUEST_COUNTER")?,
            net_wm_user_time: Self::intern(conn, b"_NET_WM_USER_TIME")?,
            net_wm_user_time_window: Self::intern(conn, b"_NET_WM_USER_TIME_WINDOW")?,
            net_wm_icon: Self::intern(conn, b"_NET_WM_ICON")?,
            net_wm_bypass_compositor: Self::intern(conn, b"_NET_WM_BYPASS_COMPOSITOR")?,
            jwm_remote_capture_owner: Self::intern(conn, b"_JWM_REMOTE_CAPTURE_OWNER")?,
            net_wm_opaque_region: Self::intern(conn, b"_NET_WM_OPAQUE_REGION")?,
            net_wm_strut: Self::intern(conn, b"_NET_WM_STRUT")?,
            net_wm_strut_partial: Self::intern(conn, b"_NET_WM_STRUT_PARTIAL")?,
            net_wm_moveresize: Self::intern(conn, b"_NET_WM_MOVERESIZE")?,
            net_frame_extents: Self::intern(conn, b"_NET_FRAME_EXTENTS")?,
            net_wm_allowed_actions: Self::intern(conn, b"_NET_WM_ALLOWED_ACTIONS")?,
            net_wm_action_move: Self::intern(conn, b"_NET_WM_ACTION_MOVE")?,
            net_wm_action_resize: Self::intern(conn, b"_NET_WM_ACTION_RESIZE")?,
            net_wm_action_minimize: Self::intern(conn, b"_NET_WM_ACTION_MINIMIZE")?,
            net_wm_action_maximize_horz: Self::intern(conn, b"_NET_WM_ACTION_MAXIMIZE_HORZ")?,
            net_wm_action_maximize_vert: Self::intern(conn, b"_NET_WM_ACTION_MAXIMIZE_VERT")?,
            net_wm_action_fullscreen: Self::intern(conn, b"_NET_WM_ACTION_FULLSCREEN")?,
            net_wm_action_close: Self::intern(conn, b"_NET_WM_ACTION_CLOSE")?,
            net_wm_action_stick: Self::intern(conn, b"_NET_WM_ACTION_STICK")?,
            net_wm_action_above: Self::intern(conn, b"_NET_WM_ACTION_ABOVE")?,
            net_wm_action_below: Self::intern(conn, b"_NET_WM_ACTION_BELOW")?,
            net_workarea: Self::intern(conn, b"_NET_WORKAREA")?,
            motif_wm_hints: Self::intern(conn, b"_MOTIF_WM_HINTS")?,
            gtk_frame_extents: Self::intern(conn, b"_GTK_FRAME_EXTENTS")?,
            compound_text: Self::intern(conn, b"COMPOUND_TEXT")?,
        })
    }

    fn atom_for_state(&self, state: NetWmState) -> x::Atom {
        atom_for_net_wm_state(state, self.state_atoms())
    }

    fn state_from_atom(&self, atom: x::Atom) -> Option<NetWmState> {
        net_wm_state_from_atom(atom, self.state_atoms())
    }

    fn state_atoms(&self) -> NetWmStateAtoms<x::Atom> {
        NetWmStateAtoms {
            fullscreen: self.net_wm_state_fullscreen,
            maximized_vert: self.net_wm_state_maximized_vert,
            maximized_horz: self.net_wm_state_maximized_horz,
            hidden: self.net_wm_state_hidden,
            above: self.net_wm_state_above,
            below: self.net_wm_state_below,
            demands_attention: self.net_wm_state_demands_attention,
            sticky: self.net_wm_state_sticky,
            skip_taskbar: self.net_wm_state_skip_taskbar,
            skip_pager: self.net_wm_state_skip_pager,
        }
    }

    fn window_type_atoms(&self) -> WindowTypeAtoms<x::Atom> {
        WindowTypeAtoms {
            desktop: self.net_wm_window_type_desktop,
            dock: self.net_wm_window_type_dock,
            toolbar: self.net_wm_window_type_toolbar,
            menu: self.net_wm_window_type_menu,
            utility: self.net_wm_window_type_utility,
            splash: self.net_wm_window_type_splash,
            dialog: self.net_wm_window_type_dialog,
            dropdown_menu: self.net_wm_window_type_dropdown_menu,
            popup_menu: self.net_wm_window_type_popup_menu,
            tooltip: self.net_wm_window_type_tooltip,
            notification: self.net_wm_window_type_notification,
            combo: self.net_wm_window_type_combo,
            dnd: self.net_wm_window_type_dnd,
        }
    }

    fn allowed_action_atoms(&self) -> AllowedActionAtoms<x::Atom> {
        AllowedActionAtoms {
            move_: self.net_wm_action_move,
            resize: self.net_wm_action_resize,
            minimize: self.net_wm_action_minimize,
            maximize_horz: self.net_wm_action_maximize_horz,
            maximize_vert: self.net_wm_action_maximize_vert,
            fullscreen: self.net_wm_action_fullscreen,
            close: self.net_wm_action_close,
            stick: self.net_wm_action_stick,
            above: self.net_wm_action_above,
            below: self.net_wm_action_below,
        }
    }

    fn feature_atoms(&self) -> EwmhFeatureAtoms<x::Atom> {
        EwmhFeatureAtoms {
            active_window: self.net_active_window,
            supported: self.net_supported,
            wm_name: self.net_wm_name,
            wm_state: self.net_wm_state,
            supporting_wm_check: self.net_supporting_wm_check,
            wm_state_fullscreen: self.net_wm_state_fullscreen,
            wm_state_maximized_vert: self.net_wm_state_maximized_vert,
            wm_state_maximized_horz: self.net_wm_state_maximized_horz,
            wm_state_hidden: self.net_wm_state_hidden,
            wm_state_above: self.net_wm_state_above,
            wm_state_below: self.net_wm_state_below,
            wm_state_demands_attention: self.net_wm_state_demands_attention,
            wm_state_sticky: self.net_wm_state_sticky,
            wm_state_skip_taskbar: self.net_wm_state_skip_taskbar,
            wm_state_skip_pager: self.net_wm_state_skip_pager,
            client_list: self.net_client_list,
            client_list_stacking: self.net_client_list_stacking,
            client_info: self.net_client_info,
            wm_window_type: self.net_wm_window_type,
            wm_window_type_dialog: self.net_wm_window_type_dialog,
            current_desktop: self.net_current_desktop,
            number_of_desktops: self.net_number_of_desktops,
            desktop_names: self.net_desktop_names,
            desktop_viewport: self.net_desktop_viewport,
            wm_moveresize: self.net_wm_moveresize,
            frame_extents: self.net_frame_extents,
            wm_allowed_actions: self.net_wm_allowed_actions,
            workarea: self.net_workarea,
            close_window: self.net_close_window,
            restack_window: self.net_restack_window,
            wm_ping: self.net_wm_ping,
            wm_user_time: self.net_wm_user_time,
            wm_icon: self.net_wm_icon,
            wm_bypass_compositor: self.net_wm_bypass_compositor,
            wm_opaque_region: self.net_wm_opaque_region,
        }
    }

    fn property_kind_atoms(&self) -> PropertyKindAtoms<x::Atom> {
        PropertyKindAtoms {
            wm_transient_for: self.wm_transient_for,
            wm_normal_hints: self.wm_normal_hints,
            wm_hints: self.wm_hints,
            wm_name: x::ATOM_WM_NAME,
            net_wm_name: self.net_wm_name,
            wm_class: self.wm_class,
            net_wm_window_type: self.net_wm_window_type,
            wm_protocols: self.wm_protocols,
            net_wm_strut: self.net_wm_strut,
            net_wm_strut_partial: self.net_wm_strut_partial,
            motif_wm_hints: self.motif_wm_hints,
            gtk_frame_extents: self.gtk_frame_extents,
            net_wm_bypass_compositor: self.net_wm_bypass_compositor,
            jwm_remote_capture_owner: self.jwm_remote_capture_owner,
            net_wm_opaque_region: self.net_wm_opaque_region,
            net_wm_icon: self.net_wm_icon,
            net_wm_user_time: self.net_wm_user_time,
        }
    }

    fn client_message_atoms(&self) -> ClientMessageAtoms<u32> {
        ClientMessageAtoms {
            net_wm_state: self.net_wm_state.resource_id(),
            net_active_window: self.net_active_window.resource_id(),
            net_close_window: self.net_close_window.resource_id(),
            net_wm_moveresize: self.net_wm_moveresize.resource_id(),
            wm_protocols: self.wm_protocols.resource_id(),
            net_wm_ping: self.net_wm_ping.resource_id(),
            wm_change_state: self.wm_change_state.resource_id(),
        }
    }
}

#[derive(Clone, Default)]
struct XcbIdRegistry {
    next: Arc<AtomicU64>,
    x_to_wid: Arc<RwLock<HashMap<u32, WindowId>>>,
    wid_to_x: Arc<RwLock<HashMap<WindowId, u32>>>,
    // Raw events consumed behind a native resize fence remain in server order
    // for the ordinary event source. Uncertain history permanently denies resize.
    deferred_raw: Arc<Mutex<VecDeque<xcb::Event>>>,
    resize_uncertain: Arc<AtomicBool>,
}

impl XcbIdRegistry {
    fn new(start: u64) -> Self {
        Self {
            next: Arc::new(AtomicU64::new(start)),
            x_to_wid: Arc::new(RwLock::new(HashMap::new())),
            wid_to_x: Arc::new(RwLock::new(HashMap::new())),
            deferred_raw: Default::default(),
            resize_uncertain: Default::default(),
        }
    }

    fn lifecycle_window(event: &xcb::Event) -> Option<x::Window> {
        match event {
            xcb::Event::X(x::Event::UnmapNotify(event)) => Some(event.window()),
            xcb::Event::X(x::Event::ReparentNotify(event)) => Some(event.window()),
            xcb::Event::X(x::Event::DestroyNotify(event)) => Some(event.window()),
            _ => None,
        }
    }

    fn mark_resize_uncertain(&self) {
        self.resize_uncertain.store(true, Ordering::Release);
    }

    fn pop_resize_deferred(&self) -> Option<xcb::Event> {
        self.deferred_raw
            .lock()
            .unwrap_or_else(|poison| {
                self.mark_resize_uncertain();
                poison.into_inner()
            })
            .pop_front()
    }

    /// Observe raw lifecycle events before normalization or prefetch. Reparent
    /// events ignored by higher layers still invalidate the native challenge.
    /// Failure only disables resize: never swallow the ordinary event.
    fn observe_resize_raw(&self, conn: &xcb::Connection, event: &xcb::Event) {
        let Some(window) = Self::lifecycle_window(event) else {
            return;
        };
        let invalidated = (|| -> XcbResult<()> {
            let atom = resize_challenge_atom(conn)?;
            if atom != x::ATOM_NONE {
                delete_resize_challenge(conn, window, atom)?;
            }
            Ok(())
        })();
        if invalidated.is_err() {
            self.mark_resize_uncertain();
        }
    }

    /// Caller holds a checked GrabServer. Keep all events for normal dispatch,
    /// including events already retained by an earlier fence.
    fn fence_resize_lifecycle(
        &self,
        conn: &xcb::Connection,
        target: x::Window,
        atom: x::Atom,
    ) -> XcbResult<()> {
        if self.resize_uncertain.load(Ordering::Acquire) {
            return Err(BackendError::Message(
                "resize lifecycle history uncertain".into(),
            ));
        }
        let mut queued = self.deferred_raw.lock().map_err(|_| {
            self.mark_resize_uncertain();
            BackendError::Message("resize lifecycle queue poisoned".into())
        })?;
        // The checked grab reply has already ordered the native queue. Polling
        // queued events does not wait for clients blocked behind our grab.
        let outcome = Self::drain_resize_events(&mut queued, target, || {
            conn.poll_for_queued_event().map_err(xcb_err)
        });
        match outcome {
            Ok(false) => Ok(()),
            Ok(true) => {
                if let Err(error) = delete_resize_challenge(conn, target, atom) {
                    self.mark_resize_uncertain();
                    return Err(error);
                }
                Err(BackendError::Message(
                    "resize window lifecycle expired".into(),
                ))
            }
            Err(error) => {
                self.mark_resize_uncertain();
                let _ = delete_resize_challenge(conn, target, atom);
                Err(error)
            }
        }
    }

    fn drain_resize_events(
        queued: &mut VecDeque<xcb::Event>,
        target: x::Window,
        mut poll: impl FnMut() -> XcbResult<Option<xcb::Event>>,
    ) -> XcbResult<bool> {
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
        // Do not consume a 257th event which cannot be preserved. Even an
        // exactly-full queue is conservatively uncertain until backend restart.
        Err(BackendError::Message(
            "resize lifecycle queue budget exhausted".into(),
        ))
    }

    fn intern(&self, win: x::Window) -> WindowId {
        let raw = win.resource_id();
        if let Some(id) = self.x_to_wid.read().unwrap().get(&raw).copied() {
            return id;
        }
        let mut x_to_wid = self.x_to_wid.write().unwrap();
        if let Some(id) = x_to_wid.get(&raw).copied() {
            return id;
        }
        let id = WindowId::from_raw(self.next.fetch_add(1, Ordering::Relaxed));
        x_to_wid.insert(raw, id);
        self.wid_to_x.write().unwrap().insert(id, raw);
        id
    }

    fn window(&self, id: WindowId) -> XcbResult<x::Window> {
        self.wid_to_x
            .read()
            .unwrap()
            .get(&id)
            .copied()
            .map(x::Window::new)
            .ok_or(BackendError::NotFound("WindowId not mapped to XCB window"))
    }

    fn x11(&self, id: WindowId) -> XcbResult<u32> {
        self.wid_to_x
            .read()
            .unwrap()
            .get(&id)
            .copied()
            .ok_or(BackendError::NotFound("WindowId not mapped to X11 window"))
    }

    fn intern_raw(&self, raw: u32) -> WindowId {
        self.intern(x::Window::new(raw))
    }

    /// Resolve only an XID already seen by this backend. Never intern handoff
    /// input: it is decoded before the managed-client table validates it.
    fn existing_window(&self, raw: u32) -> Option<WindowId> {
        self.x_to_wid.read().unwrap().get(&raw).copied()
    }

    fn all_x11_windows(&self) -> Vec<(u32, WindowId)> {
        self.x_to_wid
            .read()
            .unwrap()
            .iter()
            .map(|(&raw, &id)| (raw, id))
            .collect()
    }

    fn remove_id(&self, id: WindowId) {
        if let Some(raw) = self.wid_to_x.write().unwrap().remove(&id) {
            self.x_to_wid.write().unwrap().remove(&raw);
        }
    }
}

fn resize_challenge_atom(conn: &xcb::Connection) -> XcbResult<x::Atom> {
    conn.wait_for_reply(conn.send_request(&x::InternAtom {
        only_if_exists: true,
        name: b"_JWM_REMOTE_RESIZE_CHALLENGE",
    }))
    .map(|reply| reply.atom())
    .map_err(xcb_err)
}

fn delete_resize_challenge(
    conn: &xcb::Connection,
    window: x::Window,
    property: x::Atom,
) -> XcbResult<()> {
    match conn.send_and_check_request(&x::DeleteProperty { window, property }) {
        Ok(()) => Ok(()),
        // A destroyed object has no surviving property. No other error proves
        // that the challenge was actually retired.
        Err(xcb::ProtocolError::X(x::Error::Window(_), _)) => Ok(()),
        Err(error) => Err(xcb_err(error)),
    }
}

fn read_resize_challenge(
    conn: &xcb::Connection,
    window: x::Window,
    property: x::Atom,
) -> XcbResult<Option<[u8; 32]>> {
    let reply = conn
        .wait_for_reply(conn.send_request(&x::GetProperty {
            delete: false,
            window,
            property,
            r#type: x::ATOM_STRING,
            long_offset: 0,
            long_length: 8,
        }))
        .map_err(xcb_err)?;
    if reply.r#type() != x::ATOM_STRING
        || reply.format() != 8
        || reply.bytes_after() != 0
        || reply.value::<u8>().len() != 32
    {
        return Ok(None);
    }
    Ok(reply.value::<u8>().try_into().ok())
}

/// No IPC, arbitrary callback or capture wait runs while the X server is held.
/// Submit release and flush even when an earlier checked query failed.
fn with_resize_server_grab<T>(
    conn: &xcb::Connection,
    ids: &XcbIdRegistry,
    operation: impl FnOnce() -> XcbResult<T>,
) -> XcbResult<T> {
    if let Err(error) = conn.send_and_check_request(&x::GrabServer {}) {
        ids.mark_resize_uncertain();
        // A failed check can leave acquisition uncertain. Always submit the
        // release even when the checked grab round trip itself failed.
        let _ = conn.send_and_check_request(&x::UngrabServer {});
        let _ = conn.flush();
        return Err(xcb_err(error));
    }
    let result = operation();
    let release = conn
        .send_and_check_request(&x::UngrabServer {})
        .map_err(xcb_err);
    let flush = conn.flush().map_err(xcb_err);
    if release.is_err() || flush.is_err() {
        ids.mark_resize_uncertain();
    }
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

pub struct XcbBackend {
    conn: Arc<xcb::Connection>,
    gesture_host: crate::application::X11GestureHost,
    root: x::Window,
    root_id: WindowId,
    ids: XcbIdRegistry,
    atoms: XcbAtoms,
    caps: Capabilities,
    managed_unmaps: SharedManagedUnmaps,
    iconify: IconifyCoordinator,
    window_ops: Box<dyn WindowOps>,
    input_ops: Box<dyn InputOps>,
    property_ops: Box<dyn PropertyOps>,
    output_ops: Box<dyn OutputOps>,
    key_ops: Box<XcbKeyOps>,
    ewmh: Option<Box<dyn EwmhFacade>>,
    cursor_provider: Box<dyn CursorProvider>,
    color_allocator: Box<dyn ColorAllocator>,
    pending: VecDeque<BackendEvent>,
    pointer_drain: Arc<PointerEventDrain>,
    interaction: Option<XcbInteraction>,
    shared_compositor_conn: Option<Arc<XcbSharedCompositorConnection>>,
    compositor: Option<XcbSharedCompositor>,
    compositor_desired: X11CompositorDesiredState,
    compositor_loop_signal: Option<calloop::LoopSignal>,
    clipboard: Option<super::clipboard::Clipboard>,
    benchmark_auto_exit: bool,
    scratch_x11_scene: Vec<(u32, i32, i32, u32, u32)>,
    native_root_pixmap: Option<u32>,
    pair_input_window: Option<x::Window>,
    pair_input_rect: Option<[i32; 4]>,
}

struct XcbInteraction {
    win: WindowId,
    start_geom: Geometry,
    start_root_x: f64,
    start_root_y: f64,
    action: InteractionAction,
    current_x: i32,
    current_y: i32,
    current_w: u32,
    current_h: u32,
}

struct XcbLoopData<'a> {
    backend: &'a mut XcbBackend,
    handler: &'a mut dyn EventHandler,
    should_exit: bool,
    /// True when the timer consumed compositor work that was already pending;
    /// a later X event clears it to retain immediate damage handling.
    compositor_frame_consumed_this_dispatch: bool,
    update_requested: bool,
    update_ran_this_dispatch: bool,
    handler_readiness_registered: bool,
}

/// Bound the amount of XCB work performed in one calloop dispatch.  libxcb may
/// move an arbitrarily large socket backlog into its userspace queue while
/// returning a single event, so draining until `None` can starve timers and
/// rendering even though the source itself is non-blocking.
const XCB_EVENT_BATCH_LIMIT: usize = 64;

enum XcbBatchPoll<T, E> {
    Event(T),
    Empty,
    Skipped,
    Fatal(E),
}

/// Collect at most one fair dispatch batch.  Every poll attempt consumes the
/// budget, including ignored protocol errors, so a stream of malformed events
/// cannot turn this into an unbounded loop either.  Any prefetched overflow is
/// kept in order for the next synthetic wakeup.
fn collect_xcb_event_batch<T, E>(
    prefetched: &mut Vec<T>,
    mut poll: impl FnMut() -> XcbBatchPoll<T, E>,
    title_key: impl Fn(&T) -> Option<TitleKey>,
) -> Result<Vec<T>, E> {
    let mut events = Vec::with_capacity(XCB_EVENT_BATCH_LIMIT);
    let prefetched_count = prefetched.len().min(XCB_EVENT_BATCH_LIMIT);
    let mut titles = TitleUpdates::default();
    for event in prefetched.drain(..prefetched_count) {
        let key = title_key(&event);
        events.extend(titles.push(Some(event), key).into_iter().flatten());
    }

    for _ in prefetched_count..XCB_EVENT_BATCH_LIMIT {
        match poll() {
            XcbBatchPoll::Event(event) => {
                let key = title_key(&event);
                events.extend(titles.push(Some(event), key).into_iter().flatten());
            }
            XcbBatchPoll::Empty => break,
            XcbBatchPoll::Skipped => events.extend(titles.push(None, None).into_iter().flatten()),
            XcbBatchPoll::Fatal(error) => return Err(error),
        }
    }

    events.extend(titles.finish());
    Ok(events)
}

/// Inspect the typed raw event before any mapping/filtering or batching.
/// `response_type()` preserves the SendEvent high bit in XCB's wire header.
fn raw_key_event(event: &xcb::Event) -> RawKeyEvent {
    match event {
        xcb::Event::X(x::Event::KeyPress(event)) => RawKeyEvent::Press(KeyIdentity {
            keycode: event.detail(),
            time: event.time(),
            event: event.event().resource_id(),
            root: event.root().resource_id(),
            synthetic: event.response_type() & 0x80 != 0,
        }),
        xcb::Event::X(x::Event::KeyRelease(event)) => RawKeyEvent::Release(KeyIdentity {
            keycode: event.detail(),
            time: event.time(),
            event: event.event().resource_id(),
            root: event.root().resource_id(),
            synthetic: event.response_type() & 0x80 != 0,
        }),
        _ => RawKeyEvent::Other,
    }
}

fn pointer_release_event(target: HitTarget, event: &x::ButtonReleaseEvent) -> BackendEvent {
    BackendEvent::ButtonRelease {
        target,
        detail: event.detail(),
        time: event.time(),
        root_x: f64::from(event.root_x()),
        root_y: f64::from(event.root_y()),
    }
}

#[cfg(test)]
mod key_repeat_tests {
    use super::{
        ClassicKeyRepeat, KeyIdentity, RawKeyEvent, XCB_EVENT_BATCH_LIMIT, XcbBatchPoll,
        collect_xcb_event_batch, raw_key_event,
    };
    use xcb::{Raw, Xid, XidNew, x};

    fn key_event(press: bool, identity: KeyIdentity) -> xcb::Event {
        let event = x::KeyPressEvent::new(
            identity.keycode,
            identity.time,
            x::Window::new(identity.root),
            x::Window::new(identity.event),
            x::Window::none(),
            0,
            0,
            0,
            0,
            x::KeyButMask::empty(),
            true,
        );
        // SAFETY: the constructor owns a malloc-backed core key event.
        // KeyRelease has the identical wire layout. Only its first byte is
        // changed, then ownership passes to the matching typed event exactly once.
        unsafe {
            let raw = event.into_raw();
            raw.cast::<u8>()
                .write((if press { 2 } else { 3 }) | if identity.synthetic { 0x80 } else { 0 });
            xcb::Event::X(if press {
                x::Event::KeyPress(x::KeyPressEvent::from_raw(raw))
            } else {
                x::Event::KeyRelease(x::KeyReleaseEvent::from_raw(raw))
            })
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
            xcb::Event::X(x::Event::FocusOut(x::FocusOutEvent::new(
                x::NotifyDetail::Nonlinear,
                x::Window::new(10),
                x::NotifyMode::Normal,
            ))),
            xcb::Event::X(x::Event::UnmapNotify(x::UnmapNotifyEvent::new(
                x::Window::new(1),
                x::Window::new(10),
                false,
            ))),
        ] {
            let mut repeat = ClassicKeyRepeat::default();
            assert!(!repeat.observe(raw_key_event(&key_event(false, identity()))));
            assert!(!repeat.observe(raw_key_event(&intervening)));
            assert!(!repeat.observe(raw_key_event(&key_event(true, identity()))));
        }
    }

    #[test]
    fn repeat_identity_survives_batch_boundary_and_empty_poll() {
        let mut repeat = ClassicKeyRepeat::default();
        let mut prefetched = Vec::new();
        let mut count = 0;
        let first = collect_xcb_event_batch(
            &mut prefetched,
            || {
                count += 1;
                let event = if count == XCB_EVENT_BATCH_LIMIT {
                    key_event(false, identity())
                } else {
                    key_event(
                        true,
                        KeyIdentity {
                            keycode: 40,
                            ..identity()
                        },
                    )
                };
                let is_repeat = repeat.observe(raw_key_event(&event));
                XcbBatchPoll::<_, ()>::Event((event, is_repeat))
            },
            |_| None,
        )
        .unwrap();
        assert_eq!(first.len(), XCB_EVENT_BATCH_LIMIT);
        let empty =
            collect_xcb_event_batch(&mut prefetched, || XcbBatchPoll::<_, ()>::Empty, |_| None)
                .unwrap();
        assert!(empty.is_empty());
        let event = key_event(true, identity());
        let is_repeat = repeat.observe(raw_key_event(&event));
        // Model the before_sleep prefetch, already observed before dispatch.
        prefetched.push((event, is_repeat));
        let next =
            collect_xcb_event_batch(&mut prefetched, || XcbBatchPoll::<_, ()>::Empty, |_| None)
                .unwrap();
        assert_eq!(next.len(), 1);
        assert!(next[0].1);
    }
}

fn raw_map_notification(event: &xcb::Event) -> Option<MapNotification> {
    let xcb::Event::X(x::Event::MapNotify(event)) = event else {
        return None;
    };
    Some(MapNotification {
        window: event.window().resource_id(),
        delivery: event.event().resource_id(),
        sequence: event.sequence(),
        override_redirect: event.override_redirect(),
        synthetic: event.response_type() & 0x80 != 0,
    })
}

/// calloop source for XCB's socket plus its userspace event queue.
///
/// A synchronous reply can consume a ClientMessage from the socket and leave
/// it in libxcb's queue.  At that point the fd is no longer readable, so a
/// generic fd source can sleep indefinitely even though an event is ready.
struct XcbEventSource {
    conn: Arc<xcb::Connection>,
    pointer_drain: Arc<PointerEventDrain>,
    prefetched: Vec<(xcb::Event, bool)>,
    resize_ids: XcbIdRegistry,
    key_repeat: ClassicKeyRepeat,
    map_notifications: MapNotifications,
    title_atom: x::Atom,
    wake_token: Option<Token>,
}

enum XcbSourceEvent {
    Events(Vec<(xcb::Event, bool)>),
    PointerEventsDrained(u64),
}

/// The log level for an asynchronous protocol error, graded by the rule the
/// x11rb transport shares (see `protocol_error_log_level`): the routine race
/// with a client that just unmapped or destroyed its window stays at debug,
/// and everything else, a bad request from JWM, is a warning. Closing a window
/// during a layout pass used to log its `BadWindow` as an error.
fn xcb_async_protocol_error_level(error: &xcb::ProtocolError) -> log::Level {
    let (class, major_opcode) = match error {
        xcb::ProtocolError::X(x::Error::Window(error), _) => {
            (ProtocolErrorClass::Window, error.major_opcode())
        }
        xcb::ProtocolError::X(x::Error::Drawable(error), _) => {
            (ProtocolErrorClass::Drawable, error.major_opcode())
        }
        xcb::ProtocolError::X(x::Error::Pixmap(error), _) => {
            (ProtocolErrorClass::Pixmap, error.major_opcode())
        }
        xcb::ProtocolError::X(x::Error::Match(error), _) => {
            (ProtocolErrorClass::Match, error.major_opcode())
        }
        xcb::ProtocolError::Damage(xcb::damage::Error::BadDamage(_), _) => {
            (ProtocolErrorClass::Damage, 0)
        }
        _ => (ProtocolErrorClass::Other, 0),
    };
    protocol_error_log_level(class, major_opcode)
}

impl XcbEventSource {
    fn new(conn: Arc<xcb::Connection>, pointer_drain: Arc<PointerEventDrain>, root: u32) -> Self {
        Self {
            conn,
            pointer_drain,
            prefetched: Vec::new(),
            resize_ids: XcbIdRegistry::default(),
            key_repeat: ClassicKeyRepeat::default(),
            map_notifications: MapNotifications::new(root),
            title_atom: x::ATOM_NONE,
            wake_token: None,
        }
    }

    fn with_title_atom(mut self, atom: x::Atom) -> Self {
        self.title_atom = atom;
        self
    }

    fn with_resize_ids(mut self, ids: XcbIdRegistry) -> Self {
        self.resize_ids = ids;
        self
    }

    fn prefetch_queued_before_sleep(&mut self) -> XcbResult<bool> {
        let mut remaining = XCB_EVENT_BATCH_LIMIT;
        self.prefetch_queued_with_budget(&mut remaining)
    }

    fn prefetch_queued_with_budget(&mut self, remaining: &mut usize) -> XcbResult<bool> {
        if !self.prefetched.is_empty() {
            return Ok(true);
        }

        while *remaining > 0 {
            *remaining -= 1;
            let polled = match self.resize_ids.pop_resize_deferred() {
                Some(event) => Ok(Some(event)),
                None => self.conn.poll_for_queued_event(),
            };
            match polled {
                Ok(Some(event)) => {
                    self.resize_ids.observe_resize_raw(&self.conn, &event);
                    let repeat = self.key_repeat.observe(raw_key_event(&event));
                    if self
                        .map_notifications
                        .duplicate(raw_map_notification(&event))
                    {
                        continue;
                    }
                    let event = (event, repeat);
                    self.prefetched.push(event);
                    return Ok(true);
                }
                Ok(None) => return Ok(false),
                // Preserve the old event loop's handling of asynchronous X11
                // protocol errors: log the error and continue draining rather
                // than terminating the window manager.
                Err(error) => {
                    self.resize_ids.mark_resize_uncertain();
                    self.key_repeat.observe(RawKeyEvent::Other);
                    self.map_notifications.duplicate(None);
                    log::log!(
                        xcb_async_protocol_error_level(&error),
                        "queued XCB event error (continuing): {error}"
                    );
                }
            }
        }

        // The scan only saw errors or duplicate notifications. Schedule one fair
        // dispatch rather than continuing to spin here; process_events and the
        // next before_sleep pass will resume the remaining libxcb queue.
        Ok(true)
    }
}

impl EventSource for XcbEventSource {
    type Event = XcbSourceEvent;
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
        let conn = &self.conn;
        let resize_ids = &self.resize_ids;
        let key_repeat = &mut self.key_repeat;
        let map_notifications = &mut self.map_notifications;
        let title_atom = self.title_atom;
        let mut remaining =
            XCB_EVENT_BATCH_LIMIT - self.prefetched.len().min(XCB_EVENT_BATCH_LIMIT);
        let events = collect_xcb_event_batch(
            &mut self.prefetched,
            || {
                remaining -= 1;
                let polled = match resize_ids.pop_resize_deferred() {
                    Some(event) => Ok(Some(event)),
                    None => conn.poll_for_event(),
                };
                match polled {
                    Ok(Some(event)) => {
                        resize_ids.observe_resize_raw(conn, &event);
                        let repeat = key_repeat.observe(raw_key_event(&event));
                        if map_notifications.duplicate(raw_map_notification(&event)) {
                            XcbBatchPoll::Skipped
                        } else {
                            XcbBatchPoll::Event((event, repeat))
                        }
                    }
                    Ok(None) => XcbBatchPoll::Empty,
                    Err(xcb::Error::Protocol(error)) => {
                        resize_ids.mark_resize_uncertain();
                        key_repeat.observe(RawKeyEvent::Other);
                        map_notifications.duplicate(None);
                        log::log!(
                            xcb_async_protocol_error_level(&error),
                            "XCB event error (continuing): {error}"
                        );
                        XcbBatchPoll::Skipped
                    }
                    Err(xcb::Error::Connection(error)) => {
                        resize_ids.mark_resize_uncertain();
                        key_repeat.observe(RawKeyEvent::Other);
                        map_notifications.duplicate(None);
                        XcbBatchPoll::Fatal(xcb_err(error))
                    }
                }
            },
            |(event, _)| {
                let xcb::Event::X(x::Event::PropertyNotify(event)) = event else {
                    return None;
                };
                title_key(
                    event.window().resource_id(),
                    event.atom().resource_id(),
                    event.state() == x::Property::NewValue,
                    event.response_type() & 0x80 != 0,
                    title_atom.resource_id(),
                    x::ATOM_WM_NAME.resource_id(),
                )
            },
        )?;
        if !events.is_empty() {
            callback(XcbSourceEvent::Events(events), &mut ());
        }
        // Delivering the batch may perform synchronous replies and prefetch
        // more input. Only the post-callback empty check can satisfy a probe.
        if self.pointer_drain.requested() {
            let empty = !self.prefetch_queued_with_budget(&mut remaining)?;
            if let Some(token) = self.pointer_drain.complete_if_empty(empty) {
                callback(XcbSourceEvent::PointerEventsDrained(token), &mut ());
            }
        }
        Ok(PostAction::Continue)
    }

    fn before_sleep(&mut self) -> calloop::Result<Option<(Readiness, Token)>> {
        if !self
            .prefetch_queued_before_sleep()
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
        let token = token_factory.token();
        self.wake_token = Some(token);
        let fd = unsafe { BorrowedFd::borrow_raw(self.conn.as_raw_fd()) };
        // SAFETY: the Arc-owned XCB connection (and therefore its fd) outlives
        // this event source's registration with calloop.
        unsafe { poll.register(fd, Interest::READ, Mode::Level, token) }
    }

    fn reregister(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        let token = token_factory.token();
        self.wake_token = Some(token);
        let fd = unsafe { BorrowedFd::borrow_raw(self.conn.as_raw_fd()) };
        poll.reregister(fd, Interest::READ, Mode::Level, token)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        let fd = unsafe { BorrowedFd::borrow_raw(self.conn.as_raw_fd()) };
        poll.unregister(fd)?;
        self.wake_token = None;
        Ok(())
    }
}

/// Expose every raw ConfigureNotify to XComposite while retaining only the
/// final same-window event for the WM's heavier layout bookkeeping.
fn observe_and_coalesce_configure(
    pending: &mut Option<BackendEvent>,
    event: BackendEvent,
    mut observe: impl FnMut(&BackendEvent),
) -> Option<BackendEvent> {
    let BackendEvent::WindowConfigured { window, .. } = &event else {
        unreachable!("configure coalescer received a non-configure event");
    };
    observe(&event);
    let flushed = match pending {
        Some(BackendEvent::WindowConfigured {
            window: previous, ..
        }) if previous != window => pending.take(),
        _ => None,
    };
    *pending = Some(event);
    flushed
}

impl XcbLoopData<'_> {
    fn dispatch_backend_event(
        &mut self,
        event: BackendEvent,
        left_button_held: bool,
        pending_motion: &mut Option<BackendEvent>,
        pending_configure: &mut Option<BackendEvent>,
        context: &str,
    ) {
        match &event {
            BackendEvent::MotionNotify { .. } => {
                self.flush_pending_configure(pending_configure, context);
                for motion in coalesce_pointer_motion(pending_motion, event, left_button_held)
                    .into_iter()
                    .flatten()
                {
                    self.deliver_backend_event(motion, context);
                }
            }
            BackendEvent::WindowConfigured { .. } => {
                self.flush_pending_motion(pending_motion, context);
                // The WM only needs the final geometry in a same-window burst,
                // but XComposite replaces the backing pixmap on *every*
                // resize. Feed each ConfigureNotify to the compositor before
                // coalescing so an A -> B -> A burst cannot hide that
                // invalidation and leave an old EGLImage bound indefinitely.
                let flushed =
                    observe_and_coalesce_configure(pending_configure, event, |configure| {
                        self.backend.compositor_handle_event(configure)
                    });
                if let Some(previous) = flushed {
                    self.deliver_backend_event_after_compositor(previous, context);
                }
            }
            _ => {
                self.flush_pending_motion(pending_motion, context);
                self.flush_pending_configure(pending_configure, context);
                self.deliver_backend_event(event, context);
            }
        }
    }

    fn flush_pending_motion(&mut self, pending_motion: &mut Option<BackendEvent>, context: &str) {
        if let Some(event) = pending_motion.take() {
            self.deliver_backend_event(event, context);
        }
    }

    fn flush_pending_configure(
        &mut self,
        pending_configure: &mut Option<BackendEvent>,
        context: &str,
    ) {
        if let Some(event) = pending_configure.take() {
            self.deliver_backend_event_after_compositor(event, context);
        }
    }

    fn deliver_backend_event(&mut self, event: BackendEvent, context: &str) {
        self.backend.compositor_handle_event(&event);
        self.deliver_backend_event_after_compositor(event, context);
    }

    fn deliver_backend_event_after_compositor(&mut self, event: BackendEvent, context: &str) {
        let destroyed_window = match &event {
            BackendEvent::WindowDestroyed(win) => Some(*win),
            _ => None,
        };
        let event = self.backend.enrich_event_with_output(event);
        if let Err(err) = self.handler.handle_event(self.backend, event) {
            log::error!("Error handling {context}: {err:?}");
        }
        self.backend.cleanup_destroyed_window(destroyed_window);
    }
}

fn commit_owned_root_pixmap(
    conn: &xcb::Connection,
    root: x::Window,
    properties: [x::Atom; 2],
    owned: &mut Option<u32>,
    pixmap: x::Pixmap,
) -> XcbResult<()> {
    conn.send_and_check_request(&x::ChangeWindowAttributes {
        window: root,
        value_list: &[x::Cw::BackPixmap(pixmap)],
    })
    .map_err(xcb_err)?;
    conn.send_and_check_request(&x::ClearArea {
        exposures: false,
        window: root,
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    })
    .map_err(xcb_err)?;
    for property in properties {
        conn.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window: root,
            property,
            r#type: x::ATOM_PIXMAP,
            data: &[pixmap.resource_id()],
        })
        .map_err(xcb_err)?;
    }
    let previous = owned.replace(pixmap.resource_id());
    // Root properties may be stale or name a reused XID. They do not prove
    // resource ownership; KillClient could terminate us or an unrelated app.
    // Only a pixmap created and tracked by this backend is ours to release.
    if let Some(old) = previous.filter(|old| *old != pixmap.resource_id()) {
        let _ = conn.send_and_check_request(&x::FreePixmap {
            pixmap: x::Pixmap::new(old),
        });
    }
    conn.flush().map_err(xcb_err)
}

impl XcbBackend {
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
        static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *CACHE.get_or_init(|| {
            env::var("JWM_DEBUG_DRAG")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
        })
    }

    fn restore_installed_root_pixmap(&self) -> XcbResult<()> {
        let Some(pixmap) = self.native_root_pixmap else {
            return Ok(());
        };
        self.apply_root_background_pixmap(pixmap)
    }

    fn apply_root_background_pixmap(&self, pixmap: u32) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::ChangeWindowAttributes {
                window: self.root,
                value_list: &[x::Cw::BackPixmap(x::Pixmap::new(pixmap))],
            })
            .map_err(xcb_err)?;
        self.conn
            .send_and_check_request(&x::ClearArea {
                exposures: false,
                window: self.root,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            })
            .map_err(xcb_err)?;
        self.conn.flush().map_err(xcb_err)
    }

    fn install_composed_root_wallpaper(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> XcbResult<()> {
        use crate::backend::x11::root_wallpaper::{put_image_rows, rgba_to_bgra_le};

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

        let (depth, bits_per_pixel, lsb_first) = {
            let setup = self.conn.get_setup();
            let screen = setup
                .roots()
                .find(|screen| screen.root() == self.root)
                .ok_or(BackendError::NotFound("XCB screen"))?;
            let depth = screen.root_depth();
            let bits_per_pixel = setup
                .pixmap_formats()
                .iter()
                .find(|format| format.depth() == depth)
                .map(|format| format.bits_per_pixel())
                .unwrap_or(32);
            (
                depth,
                bits_per_pixel,
                setup.image_byte_order() == x::ImageOrder::LsbFirst,
            )
        };
        if bits_per_pixel != 32 {
            return Err(BackendError::Message(format!(
                "native root wallpaper needs 32-bit pixmap packing, root depth {depth} is {bits_per_pixel} bpp"
            )));
        }

        let mut packed = rgba_to_bgra_le(rgba);
        if !lsb_first {
            for pixel in packed.chunks_exact_mut(4) {
                pixel.reverse();
            }
        }

        let pixmap: x::Pixmap = self.conn.generate_id();
        self.conn
            .send_and_check_request(&x::CreatePixmap {
                depth,
                pid: pixmap,
                drawable: x::Drawable::Window(self.root),
                width: width as u16,
                height: height as u16,
            })
            .map_err(xcb_err)?;
        let gc: x::Gcontext = self.conn.generate_id();
        self.conn
            .send_and_check_request(&x::CreateGc {
                cid: gc,
                drawable: x::Drawable::Pixmap(pixmap),
                value_list: &[],
            })
            .map_err(xcb_err)?;
        let max_bytes = usize::try_from(self.conn.get_maximum_request_length())
            .unwrap_or(65535)
            .saturating_mul(4);
        let rows = put_image_rows(max_bytes, width);
        let row_bytes = width as usize * 4;
        let mut y = 0u32;
        while y < height {
            let count = (height - y).min(rows);
            let start = y as usize * row_bytes;
            let end = start + count as usize * row_bytes;
            let dst_y = i16::try_from(y).map_err(|_| {
                BackendError::Message("native root wallpaper row is outside i16".into())
            })?;
            self.conn
                .send_and_check_request(&x::PutImage {
                    format: x::ImageFormat::ZPixmap,
                    drawable: x::Drawable::Pixmap(pixmap),
                    gc,
                    width: width as u16,
                    height: count as u16,
                    dst_x: 0,
                    dst_y,
                    left_pad: 0,
                    depth,
                    data: &packed[start..end],
                })
                .map_err(xcb_err)?;
            y += count;
        }
        self.conn
            .send_and_check_request(&x::FreeGc { gc })
            .map_err(xcb_err)?;

        commit_owned_root_pixmap(
            &self.conn,
            self.root,
            [self.atoms.xrootpmap_id, self.atoms.esetroot_pmap_id],
            &mut self.native_root_pixmap,
            pixmap,
        )
    }

    pub fn new() -> XcbResult<Self> {
        let gesture_host = crate::application::X11GestureHost::from_env();
        // Before any worker thread exists: the compositor, clipboard and tray
        // threads started below must inherit a blocked SIGCHLD, or one of them
        // can swallow the signal `run`'s signalfd is waiting for.
        let _sigchld_blocked = SigchldBlockedForSpawns::new();
        let (conn, screen_num) = xcb::Connection::connect_with_extensions(
            None,
            &[],
            &[
                xcb::Extension::Composite,
                xcb::Extension::RandR,
                xcb::Extension::Shape,
                xcb::Extension::Damage,
                xcb::Extension::Present,
                xcb::Extension::XFixes,
                xcb::Extension::Render,
                xcb::Extension::ScreenSaver,
                xcb::Extension::Xkb,
            ],
        )
        .map_err(xcb_err)?;
        let conn = Arc::new(conn);
        let (root, screen_width, screen_height, default_colormap, min_keycode, max_keycode) = {
            let setup = conn.get_setup();
            let screen = setup
                .roots()
                .nth(screen_num as usize)
                .ok_or(BackendError::NotFound("XCB screen"))?;
            (
                screen.root(),
                screen.width_in_pixels() as i32,
                screen.height_in_pixels() as i32,
                screen.default_colormap(),
                setup.min_keycode(),
                setup.max_keycode(),
            )
        };

        let ids = XcbIdRegistry::new(1);
        let root_id = ids.intern(root);
        let atoms = XcbAtoms::new(&conn)?;
        let caps = Capabilities {
            can_warp_pointer: true,
            supports_client_list: true,
        };

        let numlock_mask = Arc::new(RwLock::new(None));
        let managed_unmaps = Arc::new(Mutex::new(ManagedUnmapTracker::default()));
        let window_ops = Box::new(XcbWindowOps::new(
            conn.clone(),
            ids.clone(),
            atoms,
            root,
            numlock_mask.clone(),
            managed_unmaps.clone(),
        ));
        let pointer_drain = Arc::new(PointerEventDrain::default());
        let input_ops = Box::new(XcbInputOps::new(
            conn.clone(),
            ids.clone(),
            root,
            pointer_drain.clone(),
        ));
        let property_ops = Box::new(XcbPropertyOps::new(conn.clone(), ids.clone(), atoms));
        let output_ops = Box::new(XcbOutputOps::new(
            conn.clone(),
            root,
            screen_width,
            screen_height,
        ));
        let key_ops = Box::new(XcbKeyOps::new(
            conn.clone(),
            ids.clone(),
            min_keycode,
            max_keycode,
            numlock_mask,
        ));
        let ewmh = Some(
            Box::new(XcbEwmh::new(conn.clone(), ids.clone(), atoms, root)) as Box<dyn EwmhFacade>,
        );
        let cursor_provider = Box::new(XcbCursorProvider::new(conn.clone(), ids.clone(), root)?);
        let color_allocator = Box::new(XcbColorAllocator::new(conn.clone(), default_colormap));

        let _ = conn.check_request(conn.send_request_checked(&xcb::randr::SelectInput {
            window: root,
            enable: xcb::randr::NotifyMask::SCREEN_CHANGE
                | xcb::randr::NotifyMask::OUTPUT_CHANGE
                | xcb::randr::NotifyMask::CRTC_CHANGE
                | xcb::randr::NotifyMask::RESOURCE_CHANGE,
        }));

        let compositor_enabled = crate::config::effective_x11_compositor_enabled(
            crate::config::CONFIG.load().compositor_enabled(),
        );

        let refresh = primary_refresh(&output_ops.enumerate_outputs());
        log::info!(
            "xcb backend: primary monitor refresh rate: {:.3}Hz ({}Hz compositor policy)",
            refresh.millihz as f64 / 1000.0,
            refresh.hz
        );

        let shared_compositor_conn = if compositor_enabled {
            match create_shared_compositor_connection(conn.clone()) {
                Ok(comp_conn) => Some(comp_conn),
                Err(e) => {
                    log::warn!("XCB backend: failed to create shared compositor wrapper: {e}");
                    None
                }
            }
        } else {
            None
        };

        let compositor = if compositor_enabled {
            let _ = Self::prime_compositor_event_extensions(&conn);
            match shared_compositor_conn.clone() {
                Some(comp_conn) => match XcbSharedCompositor::new(
                    comp_conn,
                    root.resource_id(),
                    screen_width as u32,
                    screen_height as u32,
                    refresh.hz,
                ) {
                    Ok(c) => {
                        log::info!("XCB backend: GPU compositor initialized successfully");
                        let mut c = c;
                        c.set_present_manager(load_xcb_present_manager(conn.clone()));
                        Self::seed_remote_capture_state(
                            &conn,
                            root,
                            atoms.jwm_remote_capture_owner,
                            &mut c,
                        );
                        Some(c)
                    }
                    Err(e) => {
                        let error = BackendError::Message(e).with_context(
                            crate::backend::error::BackendErrorContext::new(
                                "xcb",
                                crate::backend::error::ErrorBoundary::Renderer,
                                "initialize GPU compositor",
                            ),
                        );
                        log::warn!("XCB backend: falling back to non-composited mode: {error}");
                        None
                    }
                },
                None => None,
            }
        } else {
            log::info!("XCB backend: compositor disabled (set JWM_COMPOSITOR=1 to enable)");
            // Keep whatever is already on the root until the native wallpaper
            // path installs `behavior.wallpaper`.
            let _ = conn.flush();
            None
        };

        let mut backend = Self {
            conn,
            gesture_host,
            root,
            root_id,
            ids,
            atoms,
            caps,
            managed_unmaps,
            iconify: IconifyCoordinator::default(),
            window_ops,
            input_ops,
            property_ops,
            output_ops,
            key_ops,
            ewmh,
            cursor_provider,
            color_allocator,
            pending: VecDeque::new(),
            pointer_drain,
            interaction: None,
            shared_compositor_conn,
            compositor,
            compositor_desired: X11CompositorDesiredState::default(),
            compositor_loop_signal: None,
            clipboard: None,
            benchmark_auto_exit: false,
            scratch_x11_scene: Vec::new(),
            native_root_pixmap: None,
            pair_input_window: None,
            pair_input_rect: None,
        };
        // Watch CLIPBOARD on its own connection and thread. Failing here
        // costs the clipboard history, not the session.
        match super::clipboard::Clipboard::start(None) {
            Ok(clipboard) => backend.clipboard = Some(clipboard),
            Err(error) => log::warn!("clipboard: history unavailable: {error}"),
        }

        backend.compositor_auto_configure_hdr();
        Ok(backend)
    }

    fn compositor_overlay_raw(&self) -> Option<u32> {
        self.compositor.as_ref().map(|c| c.overlay_window())
    }

    fn is_compositor_overlay(&self, window: x::Window) -> bool {
        self.compositor_overlay_raw()
            .is_some_and(|overlay| overlay == window.resource_id())
    }

    fn prime_compositor_event_extensions(conn: &xcb::Connection) -> XcbResult<()> {
        XcbCompositorProtocol::new(conn).prime_extensions()
    }

    fn shared_compositor_connection(&mut self) -> XcbResult<Arc<XcbSharedCompositorConnection>> {
        if let Some(conn) = &self.shared_compositor_conn {
            return Ok(conn.clone());
        }

        let conn = create_shared_compositor_connection(self.conn.clone())?;
        self.shared_compositor_conn = Some(conn.clone());
        Ok(conn)
    }

    fn cleanup_destroyed_window(&mut self, win: Option<WindowId>) {
        if let Some(win) = win {
            self.ids.remove_id(win);
        }
    }

    fn compositor_auto_configure_hdr(&mut self) {
        let cfg = crate::config::CONFIG.load();
        let behavior = cfg.behavior();
        if !behavior.hdr_enabled {
            return;
        }

        if let Some(output_id) = self.query_primary_randr_output() {
            if let Some(caps) = self.query_output_edid_hdr(xcb::randr::Output::new(output_id)) {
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

                let _ = self.set_output_hdr_properties(output_id, true);
            } else {
                log::info!("HDR enabled but display EDID has no HDR metadata; using SDR EOTF");
            }
        }
    }

    fn query_primary_randr_output(&self) -> Option<u32> {
        let cookie = self
            .conn
            .send_request(&xcb::randr::GetScreenResourcesCurrent { window: self.root });
        let resources = self.conn.wait_for_reply(cookie).ok()?;

        let mut info_cookies = Vec::with_capacity(resources.outputs().len());
        for &output in resources.outputs() {
            let cookie = self.conn.send_request(&xcb::randr::GetOutputInfo {
                output,
                config_timestamp: 0,
            });
            info_cookies.push((output, cookie));
        }

        for (output, cookie) in info_cookies {
            let info = self.conn.wait_for_reply(cookie).ok()?;
            if info.crtc() != xcb::randr::Crtc::none()
                && info.connection() == xcb::randr::Connection::Connected
            {
                return Some(output.resource_id());
            }
        }

        None
    }

    fn query_output_edid_hdr(
        &self,
        output: xcb::randr::Output,
    ) -> Option<crate::backend::edid::EdidHdrCapabilities> {
        let atom = XcbAtoms::intern(&self.conn, b"EDID").ok()?;
        let cookie = self.conn.send_request(&xcb::randr::GetOutputProperty {
            output,
            property: atom,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 256,
            delete: false,
            pending: false,
        });
        let reply = self.conn.wait_for_reply(cookie).ok()?;
        crate::backend::edid::parse_edid_hdr_from_bytes(xcb_edid_bytes(&reply)?)
    }

    fn replay_compositor_desired_state(&mut self, compositor: &mut XcbSharedCompositor) {
        let ids = &self.ids;
        let plan = self
            .compositor_desired
            .replay_plan(|window| ids.x11(window).ok());
        plan.apply(compositor);
    }

    /// Raw window named by JWM's root `_JWM_REMOTE_CAPTURE_OWNER` marker, or
    /// `None` when the marker is missing, names `None`, or cannot be read.
    fn read_remote_capture_owner(
        conn: &xcb::Connection,
        root: x::Window,
        atom: x::Atom,
    ) -> Option<u32> {
        let owner = *get_u32s(conn, root, atom, x::ATOM_WINDOW).first()?;
        (owner != x::WINDOW_NONE.resource_id()).then_some(owner)
    }

    /// Tell a freshly created compositor about a remote-capture lease that is
    /// already held. It otherwise hears of one only when the marker changes,
    /// so a lease taken before startup or before a runtime re-enable let
    /// fullscreen unredirect freeze the remote view until jwm-remote
    /// republished it. Runs before the compositor's first frame.
    fn seed_remote_capture_state(
        conn: &xcb::Connection,
        root: x::Window,
        atom: x::Atom,
        compositor: &mut XcbSharedCompositor,
    ) {
        let owner = Self::read_remote_capture_owner(conn, root, atom);
        let op = initial_remote_capture_op(owner, |owner| {
            let cookie = conn.send_request(&x::GetWindowAttributes {
                window: x::Window::new(owner),
            });
            conn.wait_for_reply(cookie).is_ok()
        });
        compositor.apply_event_op(root.resource_id(), op);
    }

    fn register_existing_windows_with_compositor(&self, compositor: &mut XcbSharedCompositor) {
        let overlay = compositor.overlay_window();
        let windows: Vec<_> = self
            .ids
            .all_x11_windows()
            .into_iter()
            .filter(|(x11w, _)| *x11w != self.root.resource_id() && *x11w != overlay)
            .collect();

        if windows.is_empty() {
            return;
        }

        match compositor_registration_snapshots(
            &self.conn,
            windows.iter().map(|&(native, _)| native),
            crate::backend::x11::wm::batch::MetadataAtoms {
                bypass_compositor: self.atoms.net_wm_bypass_compositor,
                frame_extents: self.atoms.gtk_frame_extents,
                state: self.atoms.net_wm_state,
                fullscreen: self
                    .atoms
                    .atom_for_state(NetWmState::Fullscreen)
                    .resource_id(),
            },
        ) {
            Ok(snapshots) => {
                let mut registered = 0usize;
                for (x11w, wid) in &windows {
                    if let Some(snapshot) = snapshots.get(x11w) {
                        let (x, y, w, h) = snapshot.geometry;
                        compositor.add_window(*x11w, x as i32, y as i32, w as u32, h as u32);
                        self.apply_compositor_window_metadata_with_attributes(
                            compositor,
                            *x11w,
                            *wid,
                            snapshot.override_redirect,
                            Some(&snapshot.metadata),
                        );
                        registered += 1;
                    }
                }
                log::info!(
                    "XCB backend: compositor registered {registered} existing windows via batched snapshots"
                );
                return;
            }
            Err(e) => {
                log::warn!(
                    "XCB backend: batched window snapshot failed: {e:?}; falling back to individual queries"
                );
            }
        }

        let mut registered = 0usize;
        for (x11w, wid) in windows {
            if let Ok(geom) = self.window_ops.get_geometry(wid) {
                compositor.add_window(x11w, geom.x, geom.y, geom.w, geom.h);
                self.apply_compositor_window_metadata(compositor, x11w, wid);
                registered += 1;
            }
        }

        log::info!("XCB backend: compositor registered {registered} existing windows");
    }

    fn apply_compositor_window_metadata(
        &self,
        compositor: &mut XcbSharedCompositor,
        x11w: u32,
        wid: WindowId,
    ) {
        self.apply_compositor_window_metadata_with_attributes(compositor, x11w, wid, None, None);
    }

    fn apply_compositor_window_metadata_with_attributes(
        &self,
        compositor: &mut XcbSharedCompositor,
        x11w: u32,
        wid: WindowId,
        override_redirect: Option<bool>,
        metadata: Option<&crate::backend::x11::wm::batch::WindowMetadata>,
    ) {
        let cls = metadata
            .and_then(|value| value.class.as_deref())
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| std::borrow::Cow::Owned(self.property_ops.get_class(wid).1));
        if !cls.is_empty() {
            compositor.set_window_class(x11w, &cls);
        }
        let override_redirect = override_redirect
            .or_else(|| {
                self.window_ops
                    .get_window_attributes(wid)
                    .ok()
                    .map(|attr| attr.override_redirect)
            })
            .unwrap_or(false);
        if override_redirect {
            compositor.set_window_override_redirect(x11w, true);
        }
        if let Some(value) = metadata
            .and_then(|value| value.bypass_compositor)
            .unwrap_or_else(|| self.property_ops.get_bypass_compositor(wid))
        {
            compositor.set_window_bypass_compositor(x11w, value);
        }
        if let Some([l, r, t, b]) = metadata
            .and_then(|value| value.frame_extents)
            .unwrap_or_else(|| self.property_ops.get_gtk_frame_extents(wid))
        {
            compositor.set_frame_extents(x11w, l, r, t, b);
        }
        if metadata
            .and_then(|value| value.fullscreen)
            .unwrap_or_else(|| self.property_ops.is_fullscreen(wid))
        {
            compositor.set_window_fullscreen(x11w, true);
        }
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
        let remote_root = self.root;
        let remote_atom = self.atoms.jwm_remote_capture_owner;
        let remote_capture_owner =
            || Self::read_remote_capture_owner(&remote_conn, remote_root, remote_atom);
        let Some(compositor) = self.compositor.as_mut() else {
            return;
        };
        let overlay = compositor.overlay_window();
        let root = self.root.resource_id();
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
        for op in compositor_event_ops(event, root, overlay, &sources) {
            compositor.apply_event_op(root, op);
        }
    }

    fn map_event(&mut self, event: xcb::Event, repeat: bool) -> Option<BackendEvent> {
        match event {
            xcb::Event::X(x::Event::MapRequest(ev)) => {
                if self.is_compositor_overlay(ev.window()) {
                    return None;
                }
                Some(BackendEvent::WindowCreated(self.ids.intern(ev.window())))
            }
            xcb::Event::X(x::Event::MapNotify(ev)) => {
                if self.is_compositor_overlay(ev.window()) {
                    return None;
                }
                Some(BackendEvent::WindowMapped(self.ids.intern(ev.window())))
            }
            xcb::Event::X(x::Event::UnmapNotify(ev)) => {
                if self.is_compositor_overlay(ev.window()) {
                    return None;
                }
                match self.managed_unmaps.lock_safe().classify(
                    self.root.resource_id(),
                    ev.window().resource_id(),
                    ev.event().resource_id(),
                    ev.sequence(),
                    ev.response_type() & 0x80 != 0,
                    ev.from_configure(),
                ) {
                    ManagedUnmapDisposition::ManagerOwned(reason) => {
                        Some(BackendEvent::WindowManagerUnmapped {
                            window: self.ids.intern(ev.window()),
                            reason,
                        })
                    }
                    ManagedUnmapDisposition::ManagerDuplicate => None,
                    ManagedUnmapDisposition::External => Some(BackendEvent::WindowUnmapped {
                        window: self.ids.intern(ev.window()),
                        from_configure: ev.from_configure(),
                    }),
                }
            }
            xcb::Event::X(x::Event::DestroyNotify(ev)) => {
                if self.is_compositor_overlay(ev.window()) {
                    return None;
                }
                self.managed_unmaps
                    .lock_safe()
                    .clear(ev.window().resource_id());
                Some(BackendEvent::WindowDestroyed(self.ids.intern(ev.window())))
            }
            xcb::Event::X(x::Event::ConfigureRequest(ev)) => {
                let mask = ev.value_mask();
                let changes = window_changes_from_configure_request_parts(
                    mask.contains(x::ConfigWindowMask::X)
                        .then_some(ev.x() as i32),
                    mask.contains(x::ConfigWindowMask::Y)
                        .then_some(ev.y() as i32),
                    mask.contains(x::ConfigWindowMask::WIDTH)
                        .then_some(ev.width() as u32),
                    mask.contains(x::ConfigWindowMask::HEIGHT)
                        .then_some(ev.height() as u32),
                    mask.contains(x::ConfigWindowMask::BORDER_WIDTH)
                        .then_some(ev.border_width() as u32),
                    mask.contains(x::ConfigWindowMask::SIBLING)
                        .then_some(self.ids.intern(ev.sibling())),
                    mask.contains(x::ConfigWindowMask::STACK_MODE)
                        .then_some(stack_mode_from_xcb(ev.stack_mode())),
                );
                Some(BackendEvent::ConfigureRequest {
                    window: self.ids.intern(ev.window()),
                    mask_bits: ev.value_mask().bits() as u16,
                    changes,
                })
            }
            xcb::Event::X(x::Event::ConfigureNotify(ev)) => {
                if self.is_compositor_overlay(ev.window()) {
                    return None;
                }
                Some(BackendEvent::WindowConfigured {
                    window: self.ids.intern(ev.window()),
                    x: ev.x() as i32,
                    y: ev.y() as i32,
                    width: ev.width() as u32,
                    height: ev.height() as u32,
                    border_width: ev.border_width() as u32,
                })
            }
            xcb::Event::X(x::Event::ButtonPress(ev)) => Some(BackendEvent::ButtonPress {
                target: self.hit_target(ev.event(), ev.child()),
                state: ev.state().bits() as u16,
                detail: ev.detail(),
                root_x: ev.root_x() as f64,
                root_y: ev.root_y() as f64,
                time: ev.time(),
            }),
            xcb::Event::X(x::Event::ButtonRelease(ev)) => Some(pointer_release_event(
                self.hit_target(ev.event(), ev.child()),
                &ev,
            )),
            xcb::Event::X(x::Event::MotionNotify(ev)) => Some(BackendEvent::MotionNotify {
                target: self.hit_target(ev.event(), ev.child()),
                root_x: ev.root_x() as f64,
                root_y: ev.root_y() as f64,
                time: ev.time(),
            }),
            xcb::Event::X(x::Event::EnterNotify(ev)) => Some(BackendEvent::EnterNotify {
                window: self.ids.intern(ev.event()),
                subwindow: if ev.child().is_none() {
                    None
                } else {
                    Some(self.ids.intern(ev.child()))
                },
                mode: notify_mode_from_xcb(ev.mode()),
                root_x: ev.root_x() as f64,
                root_y: ev.root_y() as f64,
            }),
            xcb::Event::X(x::Event::LeaveNotify(ev)) => Some(BackendEvent::LeaveNotify {
                window: self.ids.intern(ev.event()),
                mode: notify_mode_from_xcb(ev.mode()),
            }),
            xcb::Event::X(x::Event::FocusIn(ev)) => Some(BackendEvent::FocusIn {
                window: self.ids.intern(ev.event()),
            }),
            xcb::Event::X(x::Event::FocusOut(ev)) => Some(BackendEvent::FocusOut {
                window: self.ids.intern(ev.event()),
            }),
            xcb::Event::X(x::Event::Expose(ev)) => Some(BackendEvent::Expose {
                window: self.ids.intern(ev.window()),
            }),
            xcb::Event::X(x::Event::PropertyNotify(ev)) => {
                let kind = self.property_kind(ev.atom());
                // The same deletion allow-list as x11rb: a deleted strut, size
                // hint or transient-for must reach policy, and a deleted bypass
                // hint the compositor, or their old values stay in effect.
                if !forwards_property_notify(ev.state() == x::Property::Delete, kind) {
                    return None;
                }
                Some(BackendEvent::PropertyChanged {
                    window: self.ids.intern(ev.window()),
                    kind,
                })
            }
            xcb::Event::X(x::Event::KeyPress(ev)) => Some(BackendEvent::KeyPress {
                repeat,
                keycode: ev.detail(),
                state: ev.state().bits() as u16,
                time: ev.time(),
            }),
            xcb::Event::X(x::Event::KeyRelease(ev)) => Some(BackendEvent::KeyRelease {
                keycode: ev.detail(),
                state_after: None,
                time: ev.time(),
            }),
            xcb::Event::RandR(xcb::randr::Event::ScreenChangeNotify(_))
            | xcb::Event::RandR(xcb::randr::Event::Notify(_)) => {
                Some(BackendEvent::ScreenLayoutChanged)
            }
            xcb::Event::Damage(xcb::damage::Event::Notify(ev)) => {
                crate::backend::damage_diag::RAW.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(BackendEvent::DamageNotify {
                    // xcb's generated DAMAGE bindings keep `drawable` private because
                    // it is encoded as a Drawable union on the wire; read the raw
                    // 32-bit XID directly from the fixed event layout.
                    drawable: self
                        .ids
                        .intern_raw(unsafe { *(ev.as_raw() as *const u8).add(4).cast::<u32>() }),
                })
            }
            xcb::Event::Present(xcb::present::Event::CompleteNotify(ev)) => {
                Some(BackendEvent::PresentComplete {
                    window: self.ids.intern_raw(ev.window().resource_id()),
                    serial: ev.serial(),
                    msc: ev.msc(),
                    ust: ev.ust(),
                })
            }
            xcb::Event::Present(xcb::present::Event::IdleNotify(ev)) => {
                Some(BackendEvent::PresentIdle {
                    window: self.ids.intern_raw(ev.window().resource_id()),
                    serial: ev.serial(),
                    pixmap: ev.pixmap().resource_id(),
                })
            }
            xcb::Event::Shape(xcb::shape::Event::Notify(ev))
                if ev.shape_kind() == xcb::shape::Sk::Bounding =>
            {
                Some(BackendEvent::ShapeChanged {
                    window: self.ids.intern(ev.affected_window()),
                    shaped: ev.shaped(),
                })
            }
            xcb::Event::X(x::Event::MappingNotify(_))
                if self.key_ops.text_layouts.keyboard.is_none() =>
            {
                Some(BackendEvent::MappingNotify)
            }
            xcb::Event::Xkb(xcb::xkb::Event::MapNotify(ev))
                if self.key_ops.text_layouts.keyboard == Some(ev.device_id()) =>
            {
                Some(BackendEvent::MappingNotify)
            }
            xcb::Event::Xkb(xcb::xkb::Event::NewKeyboardNotify(ev))
                if self.key_ops.text_layouts.keyboard == Some(ev.device_id()) =>
            {
                Some(BackendEvent::MappingNotify)
            }
            xcb::Event::X(x::Event::ClientMessage(ev)) => self.map_client_message(ev),
            _ => None,
        }
    }

    fn hit_target(&self, event: x::Window, child: x::Window) -> HitTarget {
        match pointer_hit_window(
            self.root.resource_id(),
            self.compositor_overlay_raw(),
            event.resource_id(),
            child.resource_id(),
        ) {
            Some(window) => HitTarget::Surface(self.ids.intern_raw(window)),
            None => HitTarget::Background { output: None },
        }
    }

    fn property_kind(&self, atom: x::Atom) -> PropertyKind {
        property_kind_from_atom(atom, self.atoms.property_kind_atoms())
    }

    fn map_client_message(&mut self, ev: x::ClientMessageEvent) -> Option<BackendEvent> {
        // A ClientMessage names whatever XID its sender wrote into it, and no
        // DestroyNotify ever evicts a window that never existed: interning
        // here would let one client grow the id table without bound. A
        // message about a window this backend has never seen cannot be acted
        // on anyway, so it is dropped instead. (The tray selection window is
        // interned when the selection is acquired.)
        let window = self.ids.existing_window(ev.window().resource_id())?;
        let data = match ev.data() {
            x::ClientMessageData::Data32(d) => d,
            _ => {
                return Some(BackendEvent::ClientMessage {
                    window,
                    type_: ev.r#type().resource_id(),
                    data: [0; 5],
                    format: ev.format(),
                });
            }
        };
        match classify_client_message(
            ev.r#type().resource_id(),
            ev.format(),
            data,
            self.atoms.client_message_atoms(),
        ) {
            ClientMessageKind::WindowState {
                action,
                first,
                second,
                source,
            } => {
                let mut events =
                    expand_net_wm_state_requests(window, action, first, second, source, |atom| {
                        self.atoms.state_from_atom(x::Atom::new(atom))
                    });
                if events.is_empty() {
                    Some(BackendEvent::ClientMessage {
                        window,
                        type_: ev.r#type().resource_id(),
                        data,
                        format: ev.format(),
                    })
                } else {
                    for event in events.drain(1..) {
                        self.pending.push_back(event);
                    }
                    events.into_iter().next()
                }
            }
            ClientMessageKind::ActiveWindow => Some(BackendEvent::ActiveWindowMessage { window }),
            ClientMessageKind::CloseWindow => Some(BackendEvent::CloseWindowRequest { window }),
            ClientMessageKind::MoveResize { direction, button } => {
                // Drop a request whose button is no longer (or was never)
                // down: the drag would hold the pointer grab until some
                // later click.
                let mask = self
                    .input_ops
                    .query_pointer_root()
                    .map_or(0, |(_, _, mask, _)| mask);
                crate::backend::x11::wm::moveresize_button_held(direction, button, mask).then_some(
                    BackendEvent::MoveResizeRequest {
                        window,
                        direction,
                        button,
                    },
                )
            }
            // The pinged window travels in the payload, addressed to the
            // root: resolve it the same non-allocating way.
            ClientMessageKind::PingResponse { window } => Some(BackendEvent::PingResponse {
                window: self.ids.existing_window(window)?,
            }),
            // An iconify request is a minimise request; it reaches the window
            // manager as the same state change a pager's `_NET_WM_STATE_HIDDEN`
            // would, so both arrive at one handler.
            ClientMessageKind::Iconify => Some(BackendEvent::WindowStateRequest {
                window,
                action: NetWmAction::Add,
                state: NetWmState::Hidden,
            }),
            // A pager's desktop switch arrives here; see
            // `unclassified_client_message_event`.
            ClientMessageKind::Other => Some(unclassified_client_message_event(
                window,
                ev.window() == self.root,
                ev.r#type().resource_id(),
                ev.format(),
                data,
                self.atoms.net_current_desktop.resource_id(),
                crate::config::CONFIG.load().tags_length() as u32,
            )),
        }
    }

    fn enrich_event_with_output(&self, mut event: BackendEvent) -> BackendEvent {
        crate::backend::x11::wm::enrich_background_event(
            &mut event,
            |x, y| self.output_ops.output_at(x, y),
            || self.output_ops.invalidate_output_cache(),
        );
        event
    }

    fn query_output_vrr_capable(&self, output: u32) -> bool {
        let atom = match XcbAtoms::intern(&self.conn, b"vrr_capable") {
            Ok(atom) => atom,
            Err(_) => return false,
        };
        let cookie = self.conn.send_request(&xcb::randr::GetOutputProperty {
            output: xcb::randr::Output::new(output),
            property: atom,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 1,
            delete: false,
            pending: false,
        });
        let Ok(reply) = self.conn.wait_for_reply(cookie) else {
            return false;
        };
        match reply.format() {
            8 => reply.data::<u8>().first().copied().unwrap_or(0) != 0,
            32 => reply.data::<u32>().first().copied().unwrap_or(0) != 0,
            _ => false,
        }
    }

    fn set_output_hdr_properties(&self, output: u32, enable: bool) {
        let output = xcb::randr::Output::new(output);
        let Ok(max_bpc_atom) = XcbAtoms::intern(&self.conn, b"max_bpc") else {
            log::warn!("HDR: failed to intern max_bpc atom");
            let _ = self.conn.flush();
            return;
        };
        let max_bpc_value = if enable { 10u32 } else { 8u32 };
        if let Err(err) = self
            .conn
            .send_and_check_request(&xcb::randr::ChangeOutputProperty {
                output,
                property: max_bpc_atom,
                r#type: x::ATOM_INTEGER,
                mode: x::PropMode::Replace,
                data: &[max_bpc_value],
            })
        {
            log::warn!(
                "HDR: failed to set max_bpc={} on output 0x{:x}: {:?}",
                max_bpc_value,
                output.resource_id(),
                err
            );
        } else if enable {
            log::info!("HDR: set max_bpc=10 on output 0x{:x}", output.resource_id());
        } else {
            log::info!(
                "HDR: restored max_bpc=8 on output 0x{:x}",
                output.resource_id()
            );
        }

        if enable {
            match (
                XcbAtoms::intern(&self.conn, b"Colorspace"),
                XcbAtoms::intern(&self.conn, b"BT2020_RGB"),
            ) {
                (Ok(colorspace_atom), Ok(bt2020_atom)) => {
                    if let Err(err) =
                        self.conn
                            .send_and_check_request(&xcb::randr::ChangeOutputProperty {
                                output,
                                property: colorspace_atom,
                                r#type: x::ATOM_ATOM,
                                mode: x::PropMode::Replace,
                                data: &[bt2020_atom.resource_id()],
                            })
                    {
                        log::warn!(
                            "HDR: failed to set Colorspace=BT2020_RGB on output 0x{:x}: {:?}",
                            output.resource_id(),
                            err
                        );
                    } else {
                        log::info!(
                            "HDR: set Colorspace=BT2020_RGB on output 0x{:x}",
                            output.resource_id()
                        );
                    }
                }
                _ => {
                    log::warn!("HDR: failed to intern Colorspace/BT2020_RGB atoms");
                }
            }
        }

        let _ = self.conn.flush();
    }
}

crate::backend::x11::wm::compositor_delegation::delegate_compositor_capabilities!(
    XcbBackend,
    intern_raw = intern_raw
);

impl DisplayControl for XcbBackend {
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

    fn query_vrr_capabilities(&self, output: OutputId) -> Option<VrrCapabilities> {
        let config = crate::config::CONFIG.load();
        if !config.behavior().vrr_enabled
            || !self
                .output_ops
                .enumerate_outputs()
                .iter()
                .any(|candidate| candidate.id == output)
        {
            return None;
        }
        Some(VrrCapabilities {
            supported: self.query_output_vrr_capable(output.0 as u32),
            current_enabled: false,
            min_refresh_hz: config.behavior().vrr_min_fps,
            max_refresh_hz: config.behavior().vrr_max_fps,
            control: None,
        })
    }
    fn set_vrr_enabled(&mut self, _output: OutputId, _enabled: bool) -> XcbResult<()> {
        Err(BackendError::Unsupported(
            "X11 set_vrr_enabled not implemented",
        ))
    }
    fn set_hdr_metadata(&mut self, output: OutputId, enabled: bool) -> XcbResult<()> {
        self.set_output_hdr_properties(output.0 as u32, enabled);
        Ok(())
    }
}

impl RenderScheduler for XcbBackend {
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
            .map(|c| self.ids.intern_raw(c.overlay_window()))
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

impl Backend for XcbBackend {
    fn set_pair_input_region(&mut self, rect: Option<[f32; 4]>) {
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
        let result = (|| -> XcbResult<()> {
            let Some([x, y, w, h]) = rect else {
                if let Some(window) = self.pair_input_window {
                    self.conn
                        .send_and_check_request(&x::UnmapWindow { window })
                        .map_err(xcb_err)?;
                }
                self.conn.flush().map_err(xcb_err)?;
                return Ok(());
            };
            let window = if let Some(window) = self.pair_input_window {
                window
            } else {
                let window = self.conn.generate_id();
                self.conn
                    .send_and_check_request(&x::CreateWindow {
                        depth: 0,
                        wid: window,
                        parent: self.root,
                        x: x as i16,
                        y: y as i16,
                        width: w as u16,
                        height: h as u16,
                        border_width: 0,
                        class: x::WindowClass::InputOnly,
                        visual: 0,
                        value_list: &[
                            x::Cw::OverrideRedirect(true),
                            x::Cw::EventMask(
                                x::EventMask::BUTTON_PRESS
                                    | x::EventMask::BUTTON_RELEASE
                                    | x::EventMask::POINTER_MOTION,
                            ),
                        ],
                    })
                    .map_err(xcb_err)?;
                self.pair_input_window = Some(window);
                window
            };
            self.conn
                .send_and_check_request(&x::ConfigureWindow {
                    window,
                    value_list: &[
                        x::ConfigWindow::X(x),
                        x::ConfigWindow::Y(y),
                        x::ConfigWindow::Width(w as u32),
                        x::ConfigWindow::Height(h as u32),
                        x::ConfigWindow::StackMode(x::StackMode::Above),
                    ],
                })
                .map_err(xcb_err)?;
            self.conn
                .send_and_check_request(&x::MapWindow { window })
                .map_err(xcb_err)?;
            self.conn.flush().map_err(xcb_err)?;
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
            .map(super::clipboard::Clipboard::image_sender)
    }

    fn drain_clipboard(&mut self) -> Vec<crate::backend::clipboard_offer::CapturedClipboard> {
        self.clipboard
            .as_ref()
            .map(super::clipboard::Clipboard::drain_captured)
            .unwrap_or_default()
    }

    fn idle_millis(&mut self) -> Option<u64> {
        // The extension is what makes this answerable at all: the window
        // manager only receives the events it grabbed, so a session spent
        // typing into one client would otherwise look idle. It is named at
        // connect time; a server without it answers with an error here.
        let cookie = self.conn.send_request(&xcb::screensaver::QueryInfo {
            drawable: x::Drawable::Window(self.root),
        });
        let info = self.conn.wait_for_reply(cookie).ok()?;
        Some(u64::from(info.ms_since_user_input()))
    }

    fn suppress_server_screensaver(&mut self) -> bool {
        // A zero timeout disables the server's blanker; the rest is left at
        // whatever the server prefers.
        match self.conn.send_and_check_request(&x::SetScreenSaver {
            timeout: 0,
            interval: 0,
            prefer_blanking: x::Blanking::Default,
            allow_exposures: x::Exposures::Default,
        }) {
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
        Some(self.root_id)
    }

    fn window_handoff_identity(&self, window: WindowId) -> Option<WindowHandoffIdentity> {
        self.ids.x11(window).ok().map(WindowHandoffIdentity::X11)
    }

    fn resolve_window_handoff_identity(&self, identity: WindowHandoffIdentity) -> Option<WindowId> {
        match identity {
            WindowHandoffIdentity::X11(x11) => self.ids.existing_window(x11),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn check_existing_wm(&self) -> XcbResult<()> {
        self.window_ops
            .change_event_mask(self.root_id, EventMaskBits::SUBSTRUCTURE_REDIRECT.bits())
            .map_err(|e| {
                BackendError::Message(format!("Another window manager is already running: {e}"))
            })
    }

    fn set_compositor_enabled(&mut self, enabled: bool) -> XcbResult<bool> {
        let currently_enabled = self.compositor.is_some();
        if enabled == currently_enabled {
            return Ok(false);
        }

        if !enabled {
            self.prepare_iconify_compositor_disable()?;
            log::info!("XCB backend: compositor disabled at runtime");
            self.compositor.take();
            self.restore_installed_root_pixmap()?;
            return Ok(true);
        }

        let screen = self.output_ops.screen_info();
        Self::prime_compositor_event_extensions(&self.conn)?;
        let comp_conn = self.shared_compositor_connection()?;
        let mut compositor = XcbSharedCompositor::new(
            comp_conn,
            self.root.resource_id(),
            screen.width as u32,
            screen.height as u32,
            primary_refresh(&self.output_ops.enumerate_outputs()).hz,
        )
        .map_err(BackendError::Message)
        .backend_context(
            "xcb",
            crate::backend::error::ErrorBoundary::Renderer,
            "initialize GPU compositor",
        )?;
        compositor.set_present_manager(load_xcb_present_manager(self.conn.clone()));
        compositor.start_frame_feedback();
        if let Some(signal) = self.compositor_loop_signal.clone() {
            compositor.set_event_loop_signal(signal);
        }
        self.replay_compositor_desired_state(&mut compositor);
        Self::seed_remote_capture_state(
            &self.conn,
            self.root,
            self.atoms.jwm_remote_capture_owner,
            &mut compositor,
        );
        self.register_existing_windows_with_compositor(&mut compositor);
        self.compositor = Some(compositor);
        self.service_pending_iconify_admissions();
        self.compositor_auto_configure_hdr();
        Ok(true)
    }

    fn has_partial_damage(&self) -> bool {
        self.compositor
            .as_ref()
            .is_some_and(|c| c.has_partial_damage())
    }

    fn set_partial_damage(&mut self, enabled: bool) -> XcbResult<bool> {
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
    ) -> XcbResult<bool> {
        if self.compositor.is_none() {
            return Ok(false);
        }

        let mut x11_scene = std::mem::take(&mut self.scratch_x11_scene);
        x11_scene.clear();
        x11_scene.reserve(scene.len());
        x11_scene.extend(scene.iter().filter_map(|&(wid_raw, x, y, w, h)| {
            let wid = WindowId::from_raw(wid_raw);
            self.ids.x11(wid).ok().map(|x11w| (x11w, x, y, w, h))
        }));
        let focused_x11 = focused_window.and_then(|raw| self.ids.x11(WindowId::from_raw(raw)).ok());
        let root = self.root.resource_id();
        let compositor = self.compositor.as_mut().unwrap();
        compositor.ensure_scene_windows_tracked(&x11_scene, root, scene.len());

        let _ = self.conn.flush();
        let rendered = compositor.render_frame(&x11_scene, focused_x11);
        self.scratch_x11_scene = x11_scene;
        self.service_pending_iconify_admissions();
        Ok(rendered)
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
    fn cursor_provider(&mut self) -> &mut dyn CursorProvider {
        &mut *self.cursor_provider
    }
    fn color_allocator(&mut self) -> &mut dyn ColorAllocator {
        &mut *self.color_allocator
    }

    fn register_wm(&mut self, name: &str) -> XcbResult<()> {
        if let Some(ewmh) = self.ewmh.as_ref() {
            // GDK refreshes its capability cache when this WM becomes known.
            ewmh.declare_supported(&supported_features())?;
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.start_frame_feedback();
            }
            let _ = ewmh.setup_supporting_wm_check(name)?;
        }
        Ok(())
    }

    fn cleanup(&mut self) -> XcbResult<()> {
        self.compositor.take();
        self.cursor_provider.cleanup()?;
        self.color_allocator.free_all_theme_pixels()?;
        if let Some(ewmh) = self.ewmh.as_ref() {
            let _ = ewmh.reset_root_properties();
        }
        self.conn.flush().map_err(xcb_err)
    }

    fn on_focused_client_changed(&mut self, win: Option<WindowId>) -> XcbResult<()> {
        let focused = if let Some(w) = win {
            let native = self.ids.window(w)?;
            let properties = super::focus::query(
                &self.conn,
                native,
                self.atoms.wm_hints,
                self.atoms.wm_protocols,
                self.atoms.wm_take_focus,
            )
            .ok();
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
                        &self.conn,
                        native,
                        self.atoms.wm_protocols,
                        self.atoms.wm_take_focus,
                    );
                }
                Some(_) => {}
                None => {
                    let _ = self.window_ops.send_take_focus(w);
                }
            }
            Some(native.resource_id())
        } else {
            self.window_ops.set_input_focus_root()?;
            None
        };

        if let Some(ewmh) = self.ewmh.as_ref() {
            match win {
                Some(w) => ewmh.set_active_window(w)?,
                None => ewmh.clear_active_window()?,
            }
        }
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.redraw_for_focus(focused);
        }
        Ok(())
    }

    fn on_client_list_changed(
        &mut self,
        clients: &[WindowId],
        stack: &[WindowId],
    ) -> XcbResult<()> {
        if let Some(ewmh) = self.ewmh.as_ref() {
            ewmh.set_client_list(clients)?;
            ewmh.set_client_list_stacking(stack)?;
        }
        Ok(())
    }

    fn on_client_stacking_changed(&mut self, stack: &[WindowId]) -> XcbResult<()> {
        if let Some(ewmh) = self.ewmh.as_ref() {
            ewmh.set_client_list_stacking(stack)?;
        }
        Ok(())
    }

    fn on_desktop_changed(&mut self, current: u32, total: u32, names: &[&str]) -> XcbResult<()> {
        if let Some(ewmh) = self.ewmh.as_ref() {
            ewmh.set_desktop_info(current, total, names)?;
        }
        Ok(())
    }

    fn set_workarea(&mut self, areas: &[(i32, i32, u32, u32)]) -> XcbResult<()> {
        if let Some(ewmh) = self.ewmh.as_ref() {
            ewmh.set_workarea(areas)?;
        }
        Ok(())
    }

    fn begin_move(&mut self, win: WindowId) -> XcbResult<()> {
        let (geom, (rx, ry)) =
            super::interaction_start::query(&self.conn, self.ids.window(win)?, self.root)?;
        if Self::debug_drag_enabled() {
            log::info!(
                "[drag] begin_move win={:?} geom={:?} pointer=({:.1},{:.1})",
                win,
                geom,
                rx,
                ry
            );
        }
        let cursor = self.cursor_provider.get(StdCursorKind::Hand)?.0;
        self.input_ops.set_cursor(StdCursorKind::Hand)?;
        let mask = (EventMaskBits::BUTTON_RELEASE | EventMaskBits::POINTER_MOTION).bits();
        if self.input_ops.grab_pointer(mask, Some(cursor))? {
            self.interaction = Some(XcbInteraction {
                win,
                start_geom: geom,
                start_root_x: rx,
                start_root_y: ry,
                action: InteractionAction::Move,
                current_x: geom.x,
                current_y: geom.y,
                current_w: geom.w,
                current_h: geom.h,
            });
        } else if Self::debug_drag_enabled() {
            log::info!("[drag] begin_move grab_pointer failed win={:?}", win);
        }
        Ok(())
    }

    fn begin_resize(&mut self, win: WindowId, edge: ResizeEdge) -> XcbResult<()> {
        let (geom, (rx, ry)) =
            super::interaction_start::query(&self.conn, self.ids.window(win)?, self.root)?;
        if Self::debug_drag_enabled() {
            log::info!(
                "[drag] begin_resize win={:?} edge={:?} geom={:?}",
                win,
                edge,
                geom
            );
        }
        let cursor_kind = InteractionAction::Resize(edge).cursor_kind();
        let cursor = self.cursor_provider.get(cursor_kind)?.0;
        self.input_ops.set_cursor(cursor_kind)?;
        let mask = (EventMaskBits::BUTTON_RELEASE | EventMaskBits::POINTER_MOTION).bits();
        if self.input_ops.grab_pointer(mask, Some(cursor))? {
            self.interaction = Some(XcbInteraction {
                win,
                start_geom: geom,
                start_root_x: rx,
                start_root_y: ry,
                action: InteractionAction::Resize(edge),
                current_x: geom.x,
                current_y: geom.y,
                current_w: geom.w,
                current_h: geom.h,
            });
        } else if Self::debug_drag_enabled() {
            log::info!("[drag] begin_resize grab_pointer failed win={:?}", win);
        }
        Ok(())
    }

    fn begin_track(&mut self, win: WindowId, intent: InteractionAction) -> XcbResult<bool> {
        let (geom, (rx, ry)) =
            super::interaction_start::query(&self.conn, self.ids.window(win)?, self.root)?;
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
        let cursor = self.cursor_provider.get(cursor_kind)?.0;
        self.input_ops.set_cursor(cursor_kind)?;
        let mask = (EventMaskBits::BUTTON_RELEASE | EventMaskBits::POINTER_MOTION).bits();
        if self.input_ops.grab_pointer(mask, Some(cursor))? {
            self.interaction = Some(XcbInteraction {
                win,
                start_geom: geom,
                start_root_x: rx,
                start_root_y: ry,
                action: InteractionAction::Track,
                current_x: geom.x,
                current_y: geom.y,
                current_w: geom.w,
                current_h: geom.h,
            });
            return Ok(true);
        }
        if Self::debug_drag_enabled() {
            log::info!("[drag] begin_track grab_pointer failed win={:?}", win);
        }
        Ok(false)
    }

    fn apply_drag_start_motion(
        &mut self,
        win: WindowId,
        press: (f64, f64),
        current: (f64, f64),
        time: u32,
    ) -> XcbResult<()> {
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

    fn handle_motion(&mut self, x: f64, y: f64, _time: u32) -> XcbResult<bool> {
        if let Some(state) = self.interaction.as_mut() {
            let dx = (x - state.start_root_x) as i32;
            let dy = (y - state.start_root_y) as i32;
            match state.action {
                InteractionAction::Move => {
                    (state.current_x, state.current_y) =
                        interactive_move_origin(state.start_geom, dx, dy);
                    if Self::debug_drag_enabled() {
                        log::debug!(
                            "[drag] motion(move) win={:?} start=({},{}) dxdy=({},{}) -> pos=({},{}) keep_size=({}x{})",
                            state.win,
                            state.start_geom.x,
                            state.start_geom.y,
                            dx,
                            dy,
                            state.current_x,
                            state.current_y,
                            state.start_geom.w,
                            state.start_geom.h
                        );
                    }
                    self.window_ops
                        .set_position(state.win, state.current_x, state.current_y)?;
                }
                InteractionAction::Resize(edge) => {
                    let geometry = interactive_resize_geometry(state.start_geom, edge, dx, dy);
                    state.current_x = geometry.x;
                    state.current_y = geometry.y;
                    state.current_w = geometry.w;
                    state.current_h = geometry.h;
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
                            state.current_x,
                            state.current_y,
                            state.current_w,
                            state.current_h,
                            geometry.border
                        );
                    }
                    self.window_ops.configure(
                        state.win,
                        state.current_x,
                        state.current_y,
                        state.current_w,
                        state.current_h,
                        geometry.border,
                    )?;
                }
                // 追踪模式:窗口不动,Jwm 拿根坐标决定何时升级/如何预览。
                InteractionAction::Track => {}
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn handle_button_release(&mut self, _time: u32) -> XcbResult<bool> {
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
            self.interaction.take();
            self.input_ops.ungrab_pointer()?;
            self.input_ops.set_cursor(StdCursorKind::LeftPtr)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn interaction_geometry(&self) -> Option<(WindowId, i32, i32, u32, u32)> {
        let s = self.interaction.as_ref()?;
        Some((s.win, s.current_x, s.current_y, s.current_w, s.current_h))
    }

    fn interaction_action(&self) -> Option<InteractionAction> {
        self.interaction.as_ref().map(|s| s.action)
    }

    fn run(&mut self, handler: &mut dyn EventHandler) -> XcbResult<()> {
        let async_update_notifier = handler.async_update_notifier();
        if let Some(clipboard) = self.clipboard.as_ref() {
            clipboard.set_update_notifier(async_update_notifier);
        }
        let mut event_loop: EventLoop<XcbLoopData> = EventLoop::try_new()?;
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

        handle
            .insert_source(
                XcbEventSource::new(
                    self.conn.clone(),
                    self.pointer_drain.clone(),
                    self.root.resource_id(),
                )
                .with_resize_ids(self.ids.clone())
                .with_title_atom(self.atoms.net_wm_name),
                |event, _, data| {
                    data.compositor_frame_consumed_this_dispatch = false;
                    let events = match event {
                        XcbSourceEvent::Events(events) => events,
                        XcbSourceEvent::PointerEventsDrained(token) => {
                            if let Err(error) = data.handler.handle_event(
                                data.backend,
                                BackendEvent::PointerEventsDrained { token },
                            ) {
                                log::error!("Error handling pointer queue fence: {error}");
                            }
                            return;
                        }
                    };
                    let mut pending_motion = None;
                    let mut pending_configure = None;
                    for (event, repeat) in events {
                        let left_button_held = matches!(
                            &event,
                            xcb::Event::X(x::Event::MotionNotify(motion))
                                if motion.state().bits() & (1 << 8) != 0
                        );
                        if let Some(mapped) = data.backend.map_event(event, repeat) {
                            data.dispatch_backend_event(
                                mapped,
                                left_button_held,
                                &mut pending_motion,
                                &mut pending_configure,
                                "XCB event",
                            );
                        }
                        while let Some(mapped) = data.backend.pending.pop_front() {
                            data.dispatch_backend_event(
                                mapped,
                                false,
                                &mut pending_motion,
                                &mut pending_configure,
                                "queued XCB event",
                            );
                        }
                    }
                    data.flush_pending_motion(&mut pending_motion, "XCB event");
                    data.flush_pending_configure(&mut pending_configure, "XCB event");
                },
            )
            .map_err(|e| BackendError::Message(format!("Failed to insert XCB source: {e}")))?;

        let signals = Signals::new(&[Signal::SIGCHLD])?;
        handle
            .insert_source(signals, |event, _, data| {
                if event.signal() == Signal::SIGCHLD {
                    data.compositor_frame_consumed_this_dispatch = false;
                    if let Err(e) = data
                        .handler
                        .handle_event(data.backend, BackendEvent::ChildProcessExited)
                    {
                        log::error!("Error handling SIGCHLD: {e:?}");
                    }
                }
            })
            .map_err(|e| BackendError::Message(format!("Failed to insert Signal source: {e}")))?;

        let handler_readiness_registered = match handler.duplicate_update_readiness_fd() {
            Some(readiness_fd) => match handle.insert_source(
                calloop::generic::Generic::new(readiness_fd, Interest::READ, Mode::Level),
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

        let update_timer = Dispatcher::new(
            Timer::from_duration(scheduling::IDLE_UPDATE_INTERVAL),
            move |deadline, _, data: &mut XcbLoopData<'_>| {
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
                        log::error!("Error in update loop: {e:?}");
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
            .map_err(|e| BackendError::Message(format!("Failed to insert Timer source: {e}")))?;

        let setup_inotify = || -> Result<(), BackendError> {
            use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

            let config_path = crate::config::Config::get_default_config_path();
            let watch_dir = config_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| config_path.clone());
            let config_file_name = config_path.file_name().map(|n| n.to_os_string());

            let inotify = Inotify::init(InitFlags::IN_NONBLOCK)
                .map_err(|e| BackendError::Message(format!("Failed to init inotify: {e}")))?;
            inotify
                .add_watch(
                    &watch_dir,
                    AddWatchFlags::IN_CLOSE_WRITE
                        | AddWatchFlags::IN_MOVED_TO
                        | AddWatchFlags::IN_CREATE,
                )
                .map_err(|e| {
                    BackendError::Message(format!("Failed to watch config dir {watch_dir:?}: {e}"))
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
                        let relevant =
                            events.iter().any(|ev| match (&config_file_name, &ev.name) {
                                (Some(want), Some(got)) => got == want,
                                _ => true,
                            });
                        if relevant {
                            data.compositor_frame_consumed_this_dispatch = false;
                            if let Err(e) = data
                                .handler
                                .handle_event(data.backend, BackendEvent::ConfigChanged)
                            {
                                log::error!("Error handling ConfigChanged: {e:?}");
                            }
                        }
                        Ok(calloop::PostAction::Continue)
                    },
                )
                .map_err(|e| {
                    BackendError::Message(format!("Failed to insert inotify source: {e}"))
                })?;
            Ok(())
        };

        if let Err(e) = setup_inotify() {
            log::warn!("Failed to set up config file watching: {e}. Falling back to polling.");
        } else {
            log::info!("Config file hot-reload enabled via inotify");
        }

        let mut data = XcbLoopData {
            backend: self,
            handler,
            should_exit: false,
            compositor_frame_consumed_this_dispatch: false,
            update_requested: false,
            update_ran_this_dispatch: false,
            handler_readiness_registered,
        };
        while !data.should_exit {
            data.compositor_frame_consumed_this_dispatch = false;
            data.update_ran_this_dispatch = false;
            // Shared with x11rb: continuous frame work uses the adaptive timer,
            // X damage renders immediately, and recording supplies its own
            // idle deadline.
            let timeout = scheduling::dispatch_timeout(
                data.backend
                    .pending_frame_interval(data.handler.needs_tick()),
                data.backend.compositor_frame_deadline(),
            );
            event_loop.dispatch(timeout, &mut data)?;
            let mut post_update_anchor = None;
            if data.update_requested && !data.update_ran_this_dispatch {
                data.update_requested = false;
                data.update_ran_this_dispatch = true;
                post_update_anchor = Some(std::time::Instant::now());
                let compositor_pending_before_update = data.backend.compositor_needs_render();
                match data.handler.update(data.backend) {
                    Ok(()) => {
                        data.compositor_frame_consumed_this_dispatch =
                            compositor_pending_before_update;
                    }
                    Err(error) => {
                        data.compositor_frame_consumed_this_dispatch = false;
                        log::error!("Error in readiness-driven update: {error:?}");
                    }
                }
                if data.handler.should_exit() {
                    data.should_exit = true;
                }
            }
            data.update_requested = false;
            if !data.should_exit && !data.compositor_frame_consumed_this_dispatch {
                data.handler.render_compositor_immediate(data.backend);
            }
            if data.backend.benchmark_auto_exit && data.backend.compositor_benchmark_is_complete() {
                if let Some(report) = data.backend.compositor_benchmark_report() {
                    println!("{report}");
                }
                data.should_exit = true;
                // Once: a resumed run loop must not print it and leave again.
                data.backend.benchmark_auto_exit = false;
            }
            if !data.should_exit {
                let now = std::time::Instant::now();
                let frame_interval = data
                    .backend
                    .pending_frame_interval(data.handler.needs_tick());
                let handler_wakeup = data.handler.next_wakeup();
                let idle_poll_required = scheduling::idle_poll_required(
                    data.backend.has_compositor(),
                    data.handler_readiness_registered,
                    data.handler.async_update_readiness_healthy(),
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
                    handle.update(&update_timer_token)?;
                }
            }
        }
        Ok(())
    }
}

struct XcbWindowOps {
    conn: Arc<xcb::Connection>,
    ids: XcbIdRegistry,
    atoms: XcbAtoms,
    root: x::Window,
    batcher: XcbRequestBatcher,
    numlock_mask: Arc<RwLock<Option<x::ModMask>>>,
    managed_unmaps: SharedManagedUnmaps,
}

impl XcbWindowOps {
    fn new(
        conn: Arc<xcb::Connection>,
        ids: XcbIdRegistry,
        atoms: XcbAtoms,
        root: x::Window,
        numlock_mask: Arc<RwLock<Option<x::ModMask>>>,
        managed_unmaps: SharedManagedUnmaps,
    ) -> Self {
        Self {
            conn,
            ids,
            atoms,
            root,
            batcher: XcbRequestBatcher::new(),
            numlock_mask,
            managed_unmaps,
        }
    }

    fn win(&self, win: WindowId) -> XcbResult<x::Window> {
        self.ids.window(win)
    }

    fn send_configure_notify(
        &self,
        win: WindowId,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        border: u32,
    ) -> XcbResult<()> {
        let window = self.win(win)?;
        let event = x::ConfigureNotifyEvent::new(
            window,
            window,
            x::WINDOW_NONE,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            border as u16,
            false,
        );
        // ConfigureNotify is advisory ICCCM bookkeeping after the actual
        // ConfigureWindow request. Waiting for a checked request here adds a
        // server round-trip per layout/drag update. Queue it and let the
        // existing request batcher flush it with the geometry change, just as
        // the X11RB backend does.
        self.conn.send_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(window),
            event_mask: x::EventMask::STRUCTURE_NOTIFY,
            event: &event,
        });
        self.batcher.mark_op(&self.conn)
    }

    fn detect_numlock_mask(&self) -> x::ModMask {
        if let Some(mask) = *self.numlock_mask.read().unwrap() {
            return mask;
        }

        let cookie = self.conn.send_request(&x::GetKeyboardMapping {
            first_keycode: self.conn.get_setup().min_keycode(),
            count: self
                .conn
                .get_setup()
                .max_keycode()
                .saturating_sub(self.conn.get_setup().min_keycode())
                .saturating_add(1),
        });
        let Ok(mapping) = self.conn.wait_for_reply(cookie) else {
            return self.store_numlock_mask(x::ModMask::empty());
        };
        // Zero (an empty keymap) would make `chunks` panic.
        let keysyms_per_keycode = usize::from(mapping.keysyms_per_keycode()).max(1);
        let min_keycode = self.conn.get_setup().min_keycode();
        let mut numlock_keycodes = [false; 256];
        let mut has_numlock_keycode = false;
        for (idx, symbols) in mapping.keysyms().chunks(keysyms_per_keycode).enumerate() {
            if symbols.contains(&0xff7f) {
                let keycode = min_keycode.saturating_add(idx as u8);
                numlock_keycodes[keycode as usize] = true;
                has_numlock_keycode = true;
            }
        }
        if !has_numlock_keycode {
            return self.store_numlock_mask(x::ModMask::empty());
        }

        let cookie = self.conn.send_request(&x::GetModifierMapping {});
        let Ok(reply) = self.conn.wait_for_reply(cookie) else {
            return self.store_numlock_mask(x::ModMask::empty());
        };
        let keycodes_per_modifier = usize::from(reply.keycodes_per_modifier()).max(1);
        let mask = reply
            .keycodes()
            .chunks(keycodes_per_modifier)
            .enumerate()
            .find_map(|(idx, chunk)| {
                chunk
                    .iter()
                    .filter(|&&code| code != 0)
                    .any(|&code| numlock_keycodes[code as usize])
                    .then(|| match idx {
                        3 => x::ModMask::N1,
                        4 => x::ModMask::N2,
                        5 => x::ModMask::N3,
                        6 => x::ModMask::N4,
                        7 => x::ModMask::N5,
                        _ => x::ModMask::N2,
                    })
            })
            .unwrap_or_else(x::ModMask::empty);
        self.store_numlock_mask(mask)
    }

    fn numlock_mask(&self) -> x::ModMask {
        if let Some(mask) = *self.numlock_mask.read().unwrap() {
            return mask;
        }
        self.detect_numlock_mask()
    }

    fn store_numlock_mask(&self, mask: x::ModMask) -> x::ModMask {
        *self.numlock_mask.write().unwrap() = Some(mask);
        mask
    }
}

impl WindowOps for XcbWindowOps {
    fn configure_remote_resize(
        &self,
        win: WindowId,
        challenge: [u8; 32],
        expected: Geometry,
        target: Geometry,
    ) -> XcbResult<()> {
        if target.x != expected.x
            || target.y != expected.y
            || target.border != expected.border
            || expected.border != 0
            || target.w == 0
            || target.h == 0
            || target.w > 16_384
            || target.h > 16_384
            || u64::from(target.w) * u64::from(target.h) > 64 * 1024 * 1024
        {
            return Err(BackendError::Message(
                "remote resize cannot move/redecorate a window or exceed capture limits".into(),
            ));
        }
        let window = self.win(win)?;
        let atom = resize_challenge_atom(&self.conn)?;
        if atom == x::ATOM_NONE {
            return Err(BackendError::Message("resize challenge missing".into()));
        }
        with_resize_server_grab(&self.conn, &self.ids, || {
            self.ids.fence_resize_lifecycle(&self.conn, window, atom)?;
            let proof = read_resize_challenge(&self.conn, window, atom)?;
            let attrs = self
                .conn
                .wait_for_reply(self.conn.send_request(&x::GetWindowAttributes { window }))
                .map_err(xcb_err)?;
            let geometry = self
                .conn
                .wait_for_reply(self.conn.send_request(&x::GetGeometry {
                    drawable: x::Drawable::Window(window),
                }))
                .map_err(xcb_err)?;
            let tree = self
                .conn
                .wait_for_reply(self.conn.send_request(&x::QueryTree { window }))
                .map_err(xcb_err)?;
            if proof != Some(challenge)
                || tree.parent() != self.root
                || tree.root() != self.root
                || attrs.override_redirect()
                || attrs.class() != x::WindowClass::InputOutput
                || attrs.map_state() != x::MapState::Viewable
                || (
                    i32::from(geometry.x()),
                    i32::from(geometry.y()),
                    u32::from(geometry.width()),
                    u32::from(geometry.height()),
                    u32::from(geometry.border_width()),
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
            self.conn
                .send_and_check_request(&x::ConfigureWindow {
                    window,
                    value_list: &[
                        x::ConfigWindow::Width(target.w),
                        x::ConfigWindow::Height(target.h),
                    ],
                })
                .map_err(xcb_err)?;
            self.send_configure_notify(win, target.x, target.y, target.w, target.h, target.border)?;
            Ok(())
        })
    }

    fn set_position(&self, win: WindowId, x: i32, y: i32) -> XcbResult<()> {
        if XcbBackend::debug_drag_enabled() {
            log::debug!("[drag] x11 set_position win={:?} x={} y={}", win, x, y);
        }
        self.apply_window_changes(
            win,
            WindowChanges {
                x: Some(x),
                y: Some(y),
                ..Default::default()
            },
        )
    }

    fn configure(
        &self,
        win: WindowId,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        border: u32,
    ) -> XcbResult<()> {
        if XcbBackend::debug_drag_enabled() {
            log::debug!(
                "[drag] x11 configure win={:?} x={} y={} w={} h={} border={}",
                win,
                x,
                y,
                w,
                h,
                border
            );
        }
        self.apply_window_changes(
            win,
            WindowChanges {
                x: Some(x),
                y: Some(y),
                width: Some(w),
                height: Some(h),
                border_width: Some(border),
                ..Default::default()
            },
        )?;
        self.send_configure_notify(win, x, y, w, h, border)
    }

    fn set_decoration_style(
        &self,
        win: WindowId,
        border_width: u32,
        border_color: Pixel,
    ) -> XcbResult<()> {
        let w = self.win(win)?;
        self.conn.send_request(&x::ChangeWindowAttributes {
            window: w,
            value_list: &[x::Cw::BorderPixel(border_color.0)],
        });
        self.batcher.mark_op(&self.conn)?;
        self.apply_window_changes(
            win,
            WindowChanges {
                border_width: Some(border_width),
                ..Default::default()
            },
        )
    }

    fn raise_window(&self, win: WindowId) -> XcbResult<()> {
        self.apply_window_changes(
            win,
            WindowChanges {
                stack_mode: Some(StackMode::Above),
                ..Default::default()
            },
        )
    }

    fn map_window(&self, win: WindowId) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::MapWindow {
                window: self.win(win)?,
            })
            .map_err(xcb_err)
    }

    fn unmap_window(&self, win: WindowId) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::UnmapWindow {
                window: self.win(win)?,
            })
            .map_err(xcb_err)
    }

    fn unmap_managed_window(&self, win: WindowId, reason: ManagedUnmapReason) -> XcbResult<()> {
        let window = self.win(win)?;
        let mut managed_unmaps = self.managed_unmaps.lock_safe();
        managed_unmaps
            .ensure_capacity(window.resource_id())
            .map_err(|error| BackendError::Other(Box::new(error)))?;
        let cookie = self.conn.send_request_checked(&x::UnmapWindow { window });
        let sequence = cookie.sequence();
        self.conn.check_request(cookie).map_err(xcb_err)?;
        managed_unmaps
            .record(window.resource_id(), sequence, reason)
            .expect("managed-unmap capacity changed while holding its lock");
        Ok(())
    }

    fn close_window(&self, win: WindowId) -> XcbResult<CloseResult> {
        let w = self.win(win)?;
        let protocols = get_atoms_with_length(
            &self.conn,
            w,
            self.atoms.wm_protocols,
            self.atoms.atom,
            MAX_PROTOCOL_ATOMS,
        );
        if protocol_supported(&protocols, self.atoms.wm_delete_window) {
            let event = x::ClientMessageEvent::new(
                w,
                self.atoms.wm_protocols,
                x::ClientMessageData::Data32(wm_delete_window_message(
                    self.atoms.wm_delete_window.resource_id(),
                )),
            );
            self.conn
                .send_and_check_request(&x::SendEvent {
                    propagate: false,
                    destination: x::SendEventDest::Window(w),
                    event_mask: x::EventMask::NO_EVENT,
                    event: &event,
                })
                .map_err(xcb_err)?;
            self.conn.flush().map_err(xcb_err)?;
            Ok(CloseResult::Graceful)
        } else {
            self.kill_client(win)?;
            Ok(CloseResult::Forced)
        }
    }

    fn set_input_focus(&self, win: WindowId) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::SetInputFocus {
                revert_to: x::InputFocus::Parent,
                focus: self.win(win)?,
                time: x::CURRENT_TIME,
            })
            .map_err(xcb_err)
    }

    fn set_input_focus_root(&self) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::SetInputFocus {
                revert_to: x::InputFocus::PointerRoot,
                focus: self.root,
                time: x::CURRENT_TIME,
            })
            .map_err(xcb_err)
    }

    fn get_window_attributes(&self, win: WindowId) -> XcbResult<WindowAttributes> {
        let cookie = self.conn.send_request(&x::GetWindowAttributes {
            window: self.win(win)?,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        Ok(WindowAttributes {
            override_redirect: reply.override_redirect(),
            map_state_viewable: reply.map_state() == x::MapState::Viewable,
        })
    }

    fn get_geometry(&self, win: WindowId) -> XcbResult<Geometry> {
        let cookie = self.conn.send_request(&x::GetGeometry {
            drawable: x::Drawable::Window(self.win(win)?),
        });
        let r = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        Ok(Geometry {
            x: r.x() as i32,
            y: r.y() as i32,
            w: r.width() as u32,
            h: r.height() as u32,
            border: r.border_width() as u32,
        })
    }

    fn scan_windows(&self) -> XcbResult<Vec<WindowId>> {
        let cookie = self.conn.send_request(&x::QueryTree { window: self.root });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        Ok(reply
            .children()
            .iter()
            .map(|&w| self.ids.intern(w))
            .collect())
    }

    fn flush(&self) -> XcbResult<()> {
        self.batcher.flush(&self.conn)
    }

    fn kill_client(&self, win: WindowId) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::KillClient {
                resource: self.win(win)?.resource_id(),
            })
            .map_err(xcb_err)
    }

    fn apply_window_changes(&self, win: WindowId, changes: WindowChanges) -> XcbResult<()> {
        let mut values = Vec::new();
        if let Some(x) = changes.x {
            values.push(x::ConfigWindow::X(x));
        }
        if let Some(y) = changes.y {
            values.push(x::ConfigWindow::Y(y));
        }
        if let Some(w) = changes.width {
            values.push(x::ConfigWindow::Width(w));
        }
        if let Some(h) = changes.height {
            values.push(x::ConfigWindow::Height(h));
        }
        if let Some(b) = changes.border_width {
            values.push(x::ConfigWindow::BorderWidth(b));
        }
        if let Some(sibling) = changes.sibling {
            values.push(x::ConfigWindow::Sibling(self.win(sibling)?));
        }
        if let Some(mode) = changes.stack_mode {
            values.push(x::ConfigWindow::StackMode(stack_mode_to_xcb(mode)));
        }
        if values.is_empty() {
            return Ok(());
        }
        self.conn.send_request(&x::ConfigureWindow {
            window: self.win(win)?,
            value_list: &values,
        });
        self.batcher.mark_op(&self.conn)
    }

    fn ungrab_all_buttons(&self, win: WindowId) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::UngrabButton {
                button: x::ButtonIndex::Any,
                grab_window: self.win(win)?,
                modifiers: x::ModMask::ANY,
            })
            .map_err(xcb_err)?;
        self.conn.flush().map_err(xcb_err)
    }

    fn grab_button_any_anymod(&self, win: WindowId, mask: u32) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::GrabButton {
                owner_events: false,
                grab_window: self.win(win)?,
                event_mask: event_mask_from_bits(mask),
                // Freeze this focus click until shared dispatch replays it or consumes it.
                pointer_mode: x::GrabMode::Sync,
                keyboard_mode: x::GrabMode::Async,
                confine_to: x::WINDOW_NONE,
                cursor: x::CURSOR_NONE,
                button: x::ButtonIndex::Any,
                modifiers: x::ModMask::ANY,
            })
            .map_err(xcb_err)?;
        self.conn.flush().map_err(xcb_err)
    }

    fn grab_button(&self, win: WindowId, btn: u8, mask: u32, mods: Mods) -> XcbResult<()> {
        let Some(button) = button_index(btn) else {
            log::warn!(
                "[xcb] mouse button {btn} cannot be grabbed by the XCB backend; binding skipped"
            );
            return Ok(());
        };
        let window = self.win(win)?;
        let base = mods_to_xcb(mods);
        let numlock = self.numlock_mask();
        let combos = lock_modifier_combinations(base, x::ModMask::LOCK, numlock);
        for modifiers in combos {
            self.conn
                .send_and_check_request(&x::GrabButton {
                    owner_events: false,
                    grab_window: window,
                    event_mask: event_mask_from_bits(mask),
                    pointer_mode: x::GrabMode::Async,
                    keyboard_mode: x::GrabMode::Async,
                    confine_to: x::WINDOW_NONE,
                    cursor: x::CURSOR_NONE,
                    button,
                    modifiers,
                })
                .map_err(xcb_err)?;
        }
        self.conn.flush().map_err(xcb_err)
    }

    fn change_event_mask(&self, win: WindowId, mask: u32) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::ChangeWindowAttributes {
                window: self.win(win)?,
                value_list: &[x::Cw::EventMask(event_mask_from_bits(mask))],
            })
            .map_err(xcb_err)
    }

    fn release_client_events(&self, win: WindowId) -> XcbResult<bool> {
        let window = self.win(win)?;
        match self
            .conn
            .send_and_check_request(&x::ChangeWindowAttributes {
                window,
                value_list: &[x::Cw::EventMask(x::EventMask::NO_EVENT)],
            }) {
            Ok(()) => Ok(true),
            Err(xcb::ProtocolError::X(x::Error::Window(error), _))
                if error.bad_value() == window.resource_id() =>
            {
                Ok(false)
            }
            Err(error) => Err(xcb_err(error)),
        }
    }

    fn add_event_mask(&self, win: WindowId, mask: u32) -> XcbResult<()> {
        let window = self.win(win)?;
        let cookie = self.conn.send_request(&x::GetWindowAttributes { window });
        let attributes = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let events = attributes.your_event_mask() | event_mask_from_bits(mask);
        self.conn
            .send_and_check_request(&x::ChangeWindowAttributes {
                window,
                value_list: &[x::Cw::EventMask(events)],
            })
            .map_err(xcb_err)
    }

    fn get_tree_child(&self, win: WindowId) -> XcbResult<Vec<WindowId>> {
        let cookie = self.conn.send_request(&x::QueryTree {
            window: self.win(win)?,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        Ok(reply
            .children()
            .iter()
            .map(|&w| self.ids.intern(w))
            .collect())
    }

    fn supports_take_focus(&self, win: WindowId) -> XcbResult<bool> {
        let w = self.win(win)?;
        let protocols = get_atoms_with_length(
            &self.conn,
            w,
            self.atoms.wm_protocols,
            self.atoms.atom,
            MAX_PROTOCOL_ATOMS,
        );
        Ok(protocol_supported(&protocols, self.atoms.wm_take_focus))
    }

    fn send_take_focus(&self, win: WindowId) -> XcbResult<bool> {
        let w = self.win(win)?;
        let protocols = get_atoms_with_length(
            &self.conn,
            w,
            self.atoms.wm_protocols,
            self.atoms.atom,
            MAX_PROTOCOL_ATOMS,
        );
        if !protocol_supported(&protocols, self.atoms.wm_take_focus) {
            return Ok(false);
        }
        super::focus::send(
            &self.conn,
            w,
            self.atoms.wm_protocols,
            self.atoms.wm_take_focus,
        )?;
        Ok(true)
    }

    fn restack_windows(&self, windows: &[WindowId]) -> XcbResult<()> {
        for (window, changes) in restack_window_changes(windows) {
            if self.ids.window(window).is_ok() {
                self.apply_window_changes(window, changes)?;
            }
        }
        Ok(())
    }

    fn shape_select_input(&self, win: WindowId) -> XcbResult<()> {
        let w = self.win(win)?;
        self.conn
            .send_and_check_request(&xcb::shape::SelectInput {
                destination_window: w,
                enable: true,
            })
            .map_err(xcb_err)
    }

    fn get_window_shaped(&self, win: WindowId) -> bool {
        let w = match self.win(win) {
            Ok(w) => w,
            Err(_) => return false,
        };
        let cookie = self.conn.send_request(&xcb::shape::QueryExtents {
            destination_window: w,
        });
        match self.conn.wait_for_reply(cookie) {
            Ok(reply) => reply.bounding_shaped(),
            Err(_) => false,
        }
    }
}

struct XcbInputOps {
    conn: Arc<xcb::Connection>,
    ids: XcbIdRegistry,
    root: x::Window,
    pointer_drain: Arc<PointerEventDrain>,
}

impl XcbInputOps {
    fn new(
        conn: Arc<xcb::Connection>,
        ids: XcbIdRegistry,
        root: x::Window,
        pointer_drain: Arc<PointerEventDrain>,
    ) -> Self {
        Self {
            conn,
            ids,
            root,
            pointer_drain,
        }
    }
}

impl InputOps for XcbInputOps {
    fn request_pointer_event_drain(&self) -> Option<u64> {
        Some(self.pointer_drain.request())
    }
    fn set_cursor(&self, _kind: StdCursorKind) -> XcbResult<()> {
        Ok(())
    }

    fn update_grab_cursor(&self, cursor: Option<u64>) -> XcbResult<()> {
        let event_mask = x::EventMask::BUTTON_PRESS
            | x::EventMask::BUTTON_RELEASE
            | x::EventMask::POINTER_MOTION;
        self.conn
            .send_and_check_request(&x::ChangeActivePointerGrab {
                cursor: cursor.map_or(x::CURSOR_NONE, |c| x::Cursor::new(c as u32)),
                time: x::CURRENT_TIME,
                event_mask,
            })
            .map_err(xcb_err)?;
        Ok(())
    }

    fn get_pointer_position(&self) -> XcbResult<(f64, f64)> {
        let (x, y, _, _) = self.query_pointer_root()?;
        Ok((x as f64, y as f64))
    }

    fn window_under_pointer(&self) -> XcbResult<Option<WindowId>> {
        let cookie = self
            .conn
            .send_request(&x::QueryPointer { window: self.root });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let child = reply.child();
        Ok((child != x::WINDOW_NONE).then(|| self.ids.intern(child)))
    }

    fn grab_pointer(&self, mask: u32, cursor: Option<u64>) -> XcbResult<bool> {
        let event_mask = if mask != 0 {
            event_mask_from_bits(mask)
        } else {
            x::EventMask::BUTTON_RELEASE | x::EventMask::POINTER_MOTION
        };
        let cookie = self.conn.send_request(&x::GrabPointer {
            owner_events: false,
            grab_window: self.root,
            event_mask,
            pointer_mode: x::GrabMode::Async,
            keyboard_mode: x::GrabMode::Async,
            confine_to: x::WINDOW_NONE,
            cursor: cursor.map_or(x::CURSOR_NONE, |c| x::Cursor::new(c as u32)),
            time: x::CURRENT_TIME,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        Ok(reply.status() == x::GrabStatus::Success)
    }

    fn ungrab_pointer(&self) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::UngrabPointer {
                time: x::CURRENT_TIME,
            })
            .map_err(xcb_err)
    }

    fn warp_pointer(&self, x: f64, y: f64) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::WarpPointer {
                src_window: x::WINDOW_NONE,
                dst_window: self.root,
                src_x: 0,
                src_y: 0,
                src_width: 0,
                src_height: 0,
                dst_x: x as i16,
                dst_y: y as i16,
            })
            .map_err(xcb_err)
    }

    fn query_pointer_root(&self) -> XcbResult<(i32, i32, u16, u16)> {
        let cookie = self
            .conn
            .send_request(&x::QueryPointer { window: self.root });
        let r = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        Ok((
            r.root_x() as i32,
            r.root_y() as i32,
            r.mask().bits() as u16,
            0,
        ))
    }

    fn warp_pointer_to_window(&self, win: WindowId, x: i16, y: i16) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::WarpPointer {
                src_window: x::WINDOW_NONE,
                dst_window: self.ids.window(win)?,
                src_x: 0,
                src_y: 0,
                src_width: 0,
                src_height: 0,
                dst_x: x,
                dst_y: y,
            })
            .map_err(xcb_err)
    }

    fn allow_events(&self, mode: AllowMode, time: u32) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::AllowEvents {
                mode: match mode {
                    AllowMode::AsyncPointer => x::Allow::AsyncPointer,
                    AllowMode::ReplayPointer => x::Allow::ReplayPointer,
                    AllowMode::SyncPointer => x::Allow::SyncPointer,
                    AllowMode::AsyncKeyboard => x::Allow::AsyncKeyboard,
                    AllowMode::ReplayKeyboard => x::Allow::ReplayKeyboard,
                    AllowMode::SyncKeyboard => x::Allow::SyncKeyboard,
                    AllowMode::AsyncBoth => x::Allow::AsyncBoth,
                    AllowMode::SyncBoth => x::Allow::SyncBoth,
                },
                time,
            })
            .map_err(xcb_err)
    }
}

struct XcbPropertyOps {
    conn: Arc<xcb::Connection>,
    ids: XcbIdRegistry,
    atoms: XcbAtoms,
}

impl XcbPropertyOps {
    fn new(conn: Arc<xcb::Connection>, ids: XcbIdRegistry, atoms: XcbAtoms) -> Self {
        Self { conn, ids, atoms }
    }

    fn win(&self, win: WindowId) -> XcbResult<x::Window> {
        self.ids.window(win)
    }

    fn get_text_property(&self, win: WindowId, property: x::Atom) -> Option<String> {
        let Ok(w) = self.win(win) else {
            return None;
        };
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: w,
            property,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            // GetProperty lengths count 32-bit units, not bytes.
            long_length: MAX_TEXT_PROPERTY_BYTES / 4,
        });
        self.conn.wait_for_reply(cookie).ok().and_then(|r| {
            if r.format() != 8 {
                return None;
            }
            decode_text_property(
                r.value::<u8>(),
                r.r#type(),
                self.atoms.utf8_string,
                self.atoms.string,
            )
        })
    }

    fn get_string(&self, win: WindowId, property: x::Atom) -> String {
        self.get_text_property(win, property).unwrap_or_default()
    }

    /// A failed reply is an error. An incomplete list is returned as None:
    /// queries can treat it as absent, but a writer must never replace it.
    fn read_net_wm_state_atoms_checked(
        &self,
        window: x::Window,
    ) -> XcbResult<Option<Vec<x::Atom>>> {
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window,
            property: self.atoms.net_wm_state,
            r#type: self.atoms.atom,
            long_offset: 0,
            long_length: MAX_ATOM_LIST_ITEMS,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let values = if reply.format() == 32 {
            reply.value::<u32>()
        } else {
            &[]
        };
        Ok(decode_net_wm_state_list(
            reply.r#type(),
            self.atoms.atom,
            reply.format(),
            reply.length(),
            reply.bytes_after(),
            values,
        )
        .map(|atoms| atoms.into_iter().map(x::Atom::new).collect()))
    }
}

impl PropertyOps for XcbPropertyOps {
    fn remote_resize_challenge(&self, win: WindowId) -> XcbResult<Option<[u8; 32]>> {
        let window = self.win(win)?;
        let atom = resize_challenge_atom(&self.conn)?;
        if atom == x::ATOM_NONE {
            return Ok(None);
        }
        with_resize_server_grab(&self.conn, &self.ids, || {
            self.ids.fence_resize_lifecycle(&self.conn, window, atom)?;
            let tree = self
                .conn
                .wait_for_reply(self.conn.send_request(&x::QueryTree { window }))
                .map_err(xcb_err)?;
            if tree.parent() != tree.root() {
                return Ok(None);
            }
            read_resize_challenge(&self.conn, window, atom)
        })
    }

    fn get_restart_property(
        &self,
        win: WindowId,
        property: RestartProperty,
    ) -> XcbResult<Option<Vec<u8>>> {
        let atom = match property {
            RestartProperty::Snapshot => self.atoms.jwm_restart_state_v1,
            RestartProperty::ClientGeneration => self.atoms.jwm_restart_generation_v1,
        };
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: self.win(win)?,
            property: atom,
            r#type: self.atoms.string,
            long_offset: 0,
            long_length: property.maximum_bytes().div_ceil(4) as u32,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let value = if reply.format() == 8 {
            reply.value::<u8>()
        } else {
            &[]
        };
        Ok(property
            .valid_reply(
                reply.r#type() == self.atoms.string,
                reply.format(),
                reply.length(),
                reply.bytes_after(),
                value,
            )
            .then(|| value.to_vec()))
    }

    fn set_restart_property(
        &self,
        win: WindowId,
        property: RestartProperty,
        value: &[u8],
    ) -> XcbResult<()> {
        let maximum_bytes = usize::try_from(self.conn.get_maximum_request_length())
            .unwrap_or(0)
            .saturating_mul(4);
        if !property.valid_write(value, maximum_bytes) {
            return Err(BackendError::Message(
                "invalid or oversized X11 restart property".into(),
            ));
        }
        let atom = match property {
            RestartProperty::Snapshot => self.atoms.jwm_restart_state_v1,
            RestartProperty::ClientGeneration => self.atoms.jwm_restart_generation_v1,
        };
        self.conn
            .send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: self.win(win)?,
                property: atom,
                r#type: self.atoms.string,
                data: value,
            })
            .map_err(xcb_err)
    }

    fn clear_restart_property(&self, win: WindowId, property: RestartProperty) -> XcbResult<()> {
        let atom = match property {
            RestartProperty::Snapshot => self.atoms.jwm_restart_state_v1,
            RestartProperty::ClientGeneration => self.atoms.jwm_restart_generation_v1,
        };
        self.conn
            .send_and_check_request(&x::DeleteProperty {
                window: self.win(win)?,
                property: atom,
            })
            .map_err(xcb_err)
    }

    fn get_title(&self, win: WindowId) -> String {
        let title = self.get_string(win, self.atoms.net_wm_name);
        if title.is_empty() {
            self.get_string(win, x::ATOM_WM_NAME)
        } else {
            title
        }
    }

    fn get_class(&self, win: WindowId) -> (String, String) {
        let Ok(w) = self.win(win) else {
            return (String::new(), String::new());
        };
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: w,
            property: self.atoms.wm_class,
            r#type: self.atoms.string,
            long_offset: 0,
            long_length: 256,
        });
        let Ok(reply) = self.conn.wait_for_reply(cookie) else {
            return (String::new(), String::new());
        };
        if reply.r#type() == self.atoms.string
            && reply.format() == 8
            && !reply.value::<u8>().is_empty()
        {
            parse_wm_class(reply.value::<u8>())
        } else {
            (String::new(), String::new())
        }
    }

    fn get_window_types(&self, win: WindowId) -> Vec<WindowType> {
        let Ok(w) = self.win(win) else {
            return Vec::new();
        };
        let atoms: Vec<x::Atom> = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_window_type,
            self.atoms.atom,
            MAX_ATOM_LIST_ITEMS,
        )
        .into_iter()
        .map(x::Atom::new)
        .collect();
        let mut result = atoms
            .into_iter()
            .map(|a| window_type_from_atom(a, self.atoms.window_type_atoms()))
            .filter(|wt| *wt != WindowType::Unknown)
            .collect::<Vec<_>>();
        if result.is_empty() {
            if self.transient_for(win).is_some() {
                result.push(WindowType::Dialog);
            } else {
                result.push(WindowType::Normal);
            }
        }
        result
    }

    fn is_fullscreen(&self, win: WindowId) -> bool {
        // The flag query, not a lenient list read, so both transports
        // decode the list the same way and a failed reply reads as unset.
        self.has_net_wm_state_flag(win, NetWmState::Fullscreen)
            .unwrap_or(false)
    }

    fn set_fullscreen_state(&self, win: WindowId, on: bool) -> XcbResult<()> {
        self.set_net_wm_state_flag(win, NetWmState::Fullscreen, on)
    }

    fn transient_for(&self, win: WindowId) -> Option<WindowId> {
        let w = self.win(win).ok()?;
        get_windows(
            &self.conn,
            w,
            self.atoms.wm_transient_for,
            self.atoms.window,
        )
        .first()
        .copied()
        .and_then(|transient| {
            if transient.resource_id() == 0 || transient == w {
                None
            } else {
                Some(self.ids.intern(transient))
            }
        })
    }

    fn get_wm_hints(&self, win: WindowId) -> Option<WmHints> {
        let w = self.win(win).ok()?;
        let values = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.wm_hints,
            self.atoms.wm_hints,
            MAX_WM_HINTS_ITEMS,
        );
        parse_wm_hints(&values)
    }

    fn set_urgent_hint(&self, win: WindowId, urgent: bool) -> XcbResult<()> {
        let w = self.win(win)?;
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: w,
            property: self.atoms.wm_hints,
            r#type: self.atoms.wm_hints,
            long_offset: 0,
            long_length: MAX_WM_HINTS_ITEMS,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let values = if reply.format() == 32 {
            reply.value::<u32>()
        } else {
            &[]
        };
        let data = crate::backend::x11::wm::wm_hints_with_urgency(
            reply.r#type().resource_id(),
            self.atoms.wm_hints.resource_id(),
            reply.format(),
            reply.bytes_after(),
            values,
            urgent,
        )
        .ok_or_else(|| {
            BackendError::Message("incomplete or malformed WM_HINTS; refusing replacement".into())
        })?;
        change_u32s(
            &self.conn,
            w,
            self.atoms.wm_hints,
            self.atoms.wm_hints,
            &data,
        )
    }

    fn fetch_normal_hints(&self, win: WindowId) -> XcbResult<Option<NormalHints>> {
        let w = self.win(win)?;
        let v = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.wm_normal_hints,
            self.atoms.wm_size_hints,
            MAX_WM_NORMAL_HINTS_ITEMS,
        );
        Ok(parse_normal_hints(&v))
    }

    fn set_window_strut_top(
        &self,
        win: WindowId,
        top: u32,
        start_x: u32,
        end_x: u32,
    ) -> XcbResult<()> {
        let w = self.win(win)?;
        change_u32s(
            &self.conn,
            w,
            self.atoms.net_wm_strut,
            self.atoms.cardinal,
            &[0, 0, top, 0],
        )?;
        change_u32s(
            &self.conn,
            w,
            self.atoms.net_wm_strut_partial,
            self.atoms.cardinal,
            &[0, 0, top, 0, 0, 0, 0, 0, start_x, end_x, 0, 0],
        )
    }

    fn set_window_type_dock(&self, win: WindowId) -> XcbResult<()> {
        change_u32s(
            &self.conn,
            self.win(win)?,
            self.atoms.net_wm_window_type,
            self.atoms.atom,
            &[self.atoms.net_wm_window_type_dock.resource_id()],
        )
    }

    fn set_window_strut(&self, win: WindowId, partial: &[u32; 12]) -> XcbResult<()> {
        let window = self.win(win)?;
        change_u32s(
            &self.conn,
            window,
            self.atoms.net_wm_strut,
            self.atoms.cardinal,
            &partial[..4],
        )?;
        change_u32s(
            &self.conn,
            window,
            self.atoms.net_wm_strut_partial,
            self.atoms.cardinal,
            partial,
        )
    }

    fn clear_window_strut(&self, win: WindowId) -> XcbResult<()> {
        let w = self.win(win)?;
        self.conn
            .send_and_check_request(&x::DeleteProperty {
                window: w,
                property: self.atoms.net_wm_strut,
            })
            .map_err(xcb_err)?;
        self.conn
            .send_and_check_request(&x::DeleteProperty {
                window: w,
                property: self.atoms.net_wm_strut_partial,
            })
            .map_err(xcb_err)
    }

    fn get_wm_state(&self, win: WindowId) -> XcbResult<i64> {
        let w = self.win(win)?;
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: w,
            property: self.atoms.wm_state,
            r#type: self.atoms.wm_state,
            long_offset: 0,
            long_length: MAX_WM_STATE_ITEMS,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let values = if reply.format() == 32 {
            reply.value::<u32>()
        } else {
            &[]
        };
        Ok(decode_wm_state_property(
            reply.r#type(),
            self.atoms.wm_state,
            reply.format(),
            reply.length(),
            reply.bytes_after(),
            values,
        ))
    }

    fn set_wm_state(&self, win: WindowId, state: i64) -> XcbResult<()> {
        change_u32s(
            &self.conn,
            self.win(win)?,
            self.atoms.wm_state,
            self.atoms.wm_state,
            &[state as u32, 0],
        )
    }

    fn get_minimized_restore_state(
        &self,
        win: WindowId,
    ) -> XcbResult<Option<MinimizedRestoreState>> {
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: self.win(win)?,
            property: self.atoms.jwm_minimized_restore_v1,
            r#type: self.atoms.cardinal,
            long_offset: 0,
            long_length: MINIMIZED_RESTORE_V1_LONG_LENGTH,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let words: &[u32] = if reply.format() == 32 {
            reply.value::<u32>()
        } else {
            &[]
        };
        Ok(decode_minimized_restore_v1(
            reply.r#type(),
            self.atoms.cardinal,
            reply.format(),
            reply.bytes_after(),
            words,
        ))
    }

    fn set_minimized_restore_state(
        &self,
        win: WindowId,
        state: MinimizedRestoreState,
    ) -> XcbResult<()> {
        let words = encode_minimized_restore_v1(state)
            .ok_or_else(|| BackendError::Message("invalid minimized restore state".to_string()))?;
        change_u32s(
            &self.conn,
            self.win(win)?,
            self.atoms.jwm_minimized_restore_v1,
            self.atoms.cardinal,
            &words,
        )
    }

    fn clear_minimized_restore_state(&self, win: WindowId) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::DeleteProperty {
                window: self.win(win)?,
                property: self.atoms.jwm_minimized_restore_v1,
            })
            .map_err(xcb_err)
    }

    fn get_maximize_restore_state(
        &self,
        win: WindowId,
    ) -> XcbResult<Option<crate::backend::api::MaximizeRestoreState>> {
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: self.win(win)?,
            property: self.atoms.jwm_maximize_restore_v1,
            r#type: self.atoms.cardinal,
            long_offset: 0,
            long_length: MAXIMIZE_RESTORE_V1_LONG_LENGTH,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let words: &[u32] = if reply.format() == 32 {
            reply.value::<u32>()
        } else {
            &[]
        };
        Ok(decode_maximize_restore_v1(
            reply.r#type(),
            self.atoms.cardinal,
            reply.format(),
            reply.bytes_after(),
            words,
        ))
    }

    fn set_maximize_restore_state(
        &self,
        win: WindowId,
        state: crate::backend::api::MaximizeRestoreState,
    ) -> XcbResult<()> {
        let words = encode_maximize_restore_v1(state)
            .ok_or_else(|| BackendError::Message("invalid maximize restore state".to_string()))?;
        change_u32s(
            &self.conn,
            self.win(win)?,
            self.atoms.jwm_maximize_restore_v1,
            self.atoms.cardinal,
            &words,
        )
    }

    fn clear_maximize_restore_state(&self, win: WindowId) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::DeleteProperty {
                window: self.win(win)?,
                property: self.atoms.jwm_maximize_restore_v1,
            })
            .map_err(xcb_err)
    }

    fn get_floating_restore_state(
        &self,
        win: WindowId,
    ) -> XcbResult<Option<crate::backend::api::FloatingRestoreState>> {
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: self.win(win)?,
            property: self.atoms.jwm_floating_v1,
            r#type: self.atoms.cardinal,
            long_offset: 0,
            long_length: FLOATING_RESTORE_V1_LONG_LENGTH,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let words: &[u32] = if reply.format() == 32 {
            reply.value::<u32>()
        } else {
            &[]
        };
        Ok(decode_floating_restore_v1(
            reply.r#type(),
            self.atoms.cardinal,
            reply.format(),
            reply.bytes_after(),
            words,
        ))
    }

    fn set_floating_restore_state(
        &self,
        win: WindowId,
        state: crate::backend::api::FloatingRestoreState,
    ) -> XcbResult<()> {
        let words = encode_floating_restore_v1(state)
            .ok_or_else(|| BackendError::Message("invalid floating restore state".to_string()))?;
        change_u32s(
            &self.conn,
            self.win(win)?,
            self.atoms.jwm_floating_v1,
            self.atoms.cardinal,
            &words,
        )
    }

    fn clear_floating_restore_state(&self, win: WindowId) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::DeleteProperty {
                window: self.win(win)?,
                property: self.atoms.jwm_floating_v1,
            })
            .map_err(xcb_err)
    }

    fn set_client_info_props(&self, win: WindowId, tags: u32, monitor_num: u32) -> XcbResult<()> {
        change_u32s(
            &self.conn,
            self.win(win)?,
            self.atoms.net_client_info,
            self.atoms.cardinal,
            &[tags, monitor_num],
        )
    }

    fn get_window_strut_partial(&self, win: WindowId) -> Option<StrutPartial> {
        let w = self.win(win).ok()?;
        let v = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_strut_partial,
            self.atoms.cardinal,
            MAX_STRUT_PARTIAL_ITEMS,
        );
        if let Some(strut) = parse_strut_partial(&v) {
            return Some(strut);
        }
        let fallback = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_strut,
            self.atoms.cardinal,
            MAX_STRUT_ITEMS,
        );
        parse_strut(&fallback)
    }

    fn get_window_pid(&self, win: WindowId) -> Option<u32> {
        let w = self.win(win).ok()?;
        get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_pid,
            self.atoms.cardinal,
            MAX_SINGLE_U32_ITEMS,
        )
        .first()
        .copied()
    }

    fn set_net_wm_state_flag(&self, win: WindowId, state: NetWmState, on: bool) -> XcbResult<()> {
        let w = self.win(win)?;
        let atom = self.atoms.atom_for_state(state);
        let mut states = self
            .read_net_wm_state_atoms_checked(w)?
            .ok_or_else(|| BackendError::Message("malformed _NET_WM_STATE".into()))?;
        let has = states.contains(&atom);
        if on && !has {
            states.push(atom);
        } else if !on && has {
            states.retain(|a| *a != atom);
        } else {
            // Already as requested; x11rb skips the same write.
            return Ok(());
        }
        let raw: Vec<u32> = states.iter().map(Xid::resource_id).collect();
        change_u32s(
            &self.conn,
            w,
            self.atoms.net_wm_state,
            self.atoms.atom,
            &raw,
        )
    }

    /// Both axes in one checked read-modify-write: two per-axis writes
    /// would let a pager observe the half-maximized state in between, and
    /// a republish of unchanged state sends no PropertyNotify at all.
    fn set_maximized_state(&self, win: WindowId, axes: MaximizeAxes) -> XcbResult<()> {
        let w = self.win(win)?;
        let vert = self.atoms.atom_for_state(NetWmState::MaximizedVert);
        let horz = self.atoms.atom_for_state(NetWmState::MaximizedHorz);
        let current = self
            .read_net_wm_state_atoms_checked(w)?
            .ok_or_else(|| BackendError::Message("malformed _NET_WM_STATE".into()))?;
        let next = with_maximize_atoms(&current, vert, horz, axes);
        if next == current {
            return Ok(());
        }
        let raw: Vec<u32> = next.iter().map(Xid::resource_id).collect();
        change_u32s(
            &self.conn,
            w,
            self.atoms.net_wm_state,
            self.atoms.atom,
            &raw,
        )
    }

    fn initial_net_wm_state(
        &self,
        win: WindowId,
    ) -> XcbResult<crate::backend::api::InitialNetWmState> {
        let states = self
            .read_net_wm_state_atoms_checked(self.win(win)?)?
            .unwrap_or_default();
        crate::backend::api::InitialNetWmState::read(|flag| {
            Ok(states.contains(&self.atoms.atom_for_state(flag)))
        })
    }

    fn has_net_wm_state_flag(&self, win: WindowId, state: NetWmState) -> XcbResult<bool> {
        let w = self.win(win)?;
        let atom = self.atoms.atom_for_state(state);
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: false,
            window: w,
            property: self.atoms.net_wm_state,
            r#type: self.atoms.atom,
            long_offset: 0,
            long_length: MAX_ATOM_LIST_ITEMS,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let values = if reply.format() == 32 {
            reply.value::<u32>()
        } else {
            &[]
        };
        Ok(decode_net_wm_state_flag(
            reply.r#type(),
            self.atoms.atom,
            reply.format(),
            reply.length(),
            reply.bytes_after(),
            values,
            atom.resource_id(),
        ))
    }

    fn set_frame_extents(
        &self,
        win: WindowId,
        left: u32,
        right: u32,
        top: u32,
        bottom: u32,
    ) -> XcbResult<()> {
        change_u32s(
            &self.conn,
            self.win(win)?,
            self.atoms.net_frame_extents,
            self.atoms.cardinal,
            &[left, right, top, bottom],
        )
    }

    fn set_allowed_actions(&self, win: WindowId, actions: &[AllowedAction]) -> XcbResult<()> {
        let raw = actions
            .iter()
            .map(|action| {
                atom_for_allowed_action(*action, self.atoms.allowed_action_atoms()).resource_id()
            })
            .collect::<Vec<_>>();
        change_u32s(
            &self.conn,
            self.win(win)?,
            self.atoms.net_wm_allowed_actions,
            self.atoms.atom,
            &raw,
        )
    }

    fn send_ping(&self, win: WindowId, timestamp: u32) -> XcbResult<bool> {
        let w = self.win(win)?;
        let protocols = get_atoms_with_length(
            &self.conn,
            w,
            self.atoms.wm_protocols,
            self.atoms.atom,
            MAX_PROTOCOL_ATOMS,
        );
        if !protocol_supported(&protocols, self.atoms.net_wm_ping) {
            return Ok(false);
        }
        let event = x::ClientMessageEvent::new(
            w,
            self.atoms.wm_protocols,
            x::ClientMessageData::Data32(net_wm_ping_message(
                self.atoms.net_wm_ping.resource_id(),
                timestamp,
                w.resource_id(),
            )),
        );
        self.conn
            .send_and_check_request(&x::SendEvent {
                propagate: false,
                destination: x::SendEventDest::Window(w),
                event_mask: x::EventMask::NO_EVENT,
                event: &event,
            })
            .map_err(xcb_err)?;
        self.conn.flush().map_err(xcb_err)?;
        Ok(true)
    }

    fn get_user_time(&self, win: WindowId) -> Option<u32> {
        let w = self.win(win).ok()?;
        get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_user_time,
            self.atoms.cardinal,
            MAX_SINGLE_U32_ITEMS,
        )
        .first()
        .copied()
    }

    fn get_net_wm_icon(&self, win: WindowId) -> Option<Vec<IconData>> {
        let w = self.win(win).ok()?;
        let values = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_icon,
            self.atoms.cardinal,
            MAX_ICON_ITEMS_U32,
        );
        parse_icon_data(&values)
    }

    fn get_bypass_compositor(&self, win: WindowId) -> Option<u32> {
        let w = self.win(win).ok()?;
        get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_bypass_compositor,
            self.atoms.cardinal,
            MAX_SINGLE_U32_ITEMS,
        )
        .first()
        .copied()
    }

    fn get_opaque_region(&self, win: WindowId) -> Option<Vec<(i32, i32, u32, u32)>> {
        let w = self.win(win).ok()?;
        let values = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_opaque_region,
            self.atoms.cardinal,
            MAX_OPAQUE_REGION_ITEMS_U32,
        );
        parse_opaque_region(&values)
    }

    fn get_motif_hints(&self, win: WindowId) -> Option<MotifWmHints> {
        let w = self.win(win).ok()?;
        let values = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.motif_wm_hints,
            x::ATOM_ANY,
            MAX_MOTIF_HINTS_ITEMS,
        );
        parse_motif_hints(&values)
    }

    fn get_gtk_frame_extents(&self, win: WindowId) -> Option<[u32; 4]> {
        let w = self.win(win).ok()?;
        let values = get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.gtk_frame_extents,
            self.atoms.cardinal,
            MAX_GTK_FRAME_EXTENTS_ITEMS,
        );
        parse_gtk_frame_extents(&values)
    }

    fn get_sync_counter(&self, win: WindowId) -> Option<u32> {
        let w = self.win(win).ok()?;
        get_u32s_with_length(
            &self.conn,
            w,
            self.atoms.net_wm_sync_request_counter,
            self.atoms.cardinal,
            MAX_SINGLE_U32_ITEMS,
        )
        .first()
        .copied()
    }

    fn send_sync_request(&self, win: WindowId, _counter: u32, value: u64) -> XcbResult<()> {
        let w = self.win(win)?;
        let event = x::ClientMessageEvent::new(
            w,
            self.atoms.wm_protocols,
            x::ClientMessageData::Data32(net_wm_sync_request_message(
                self.atoms.net_wm_sync_request.resource_id(),
                x::CURRENT_TIME,
                value,
            )),
        );
        self.conn
            .send_and_check_request(&x::SendEvent {
                propagate: false,
                destination: x::SendEventDest::Window(w),
                event_mask: x::EventMask::NO_EVENT,
                event: &event,
            })
            .map_err(xcb_err)?;
        self.conn.flush().map_err(xcb_err)
    }
}

fn xcb_edid_bytes(reply: &xcb::randr::GetOutputPropertyReply) -> Option<&[u8]> {
    // The typed XCB accessor panics for a nonempty 16/32-bit property.
    // A malformed connector property is unavailable metadata, never a crash.
    if reply.format() != 8 || reply.bytes_after() != 0 {
        return None;
    }
    let data = reply.data::<u8>();
    (data.len() >= 128).then_some(data)
}

type OutputSnapshot = (Vec<OutputInfo>, bool);

struct XcbOutputOps {
    conn: Arc<xcb::Connection>,
    root: x::Window,
    width: i32,
    height: i32,
    // The list and provenance must describe the same RandR observation.
    cached_outputs: Mutex<Option<OutputSnapshot>>,
}

impl XcbOutputOps {
    fn new(conn: Arc<xcb::Connection>, root: x::Window, width: i32, height: i32) -> Self {
        Self {
            conn,
            root,
            width,
            height,
            cached_outputs: Mutex::new(None),
        }
    }

    fn calc_refresh_mhz(mode: &xcb::randr::ModeInfo) -> u32 {
        crate::backend::x11::wm::mode_refresh_millihz(
            mode.dot_clock,
            mode.htotal,
            mode.vtotal,
            mode.mode_flags.contains(xcb::randr::ModeFlag::INTERLACE),
            mode.mode_flags.contains(xcb::randr::ModeFlag::DOUBLE_SCAN),
        )
    }

    fn query_output_hdr_capable(&self, output: xcb::randr::Output) -> bool {
        let atom = match XcbAtoms::intern(&self.conn, b"max_bpc") {
            Ok(atom) => atom,
            Err(_) => return true,
        };
        let cookie = self.conn.send_request(&xcb::randr::GetOutputProperty {
            output,
            property: atom,
            r#type: x::ATOM_INTEGER,
            long_offset: 0,
            long_length: 1,
            delete: false,
            pending: false,
        });
        let Ok(reply) = self.conn.wait_for_reply(cookie) else {
            return true;
        };
        if reply.format() != 32 || reply.data::<u32>().is_empty() {
            return true;
        }
        reply.data::<u32>()[0] >= 10
    }

    fn query_output_edid_hdr(
        &self,
        output: xcb::randr::Output,
    ) -> Option<crate::backend::edid::EdidHdrCapabilities> {
        let atom = XcbAtoms::intern(&self.conn, b"EDID").ok()?;
        let cookie = self.conn.send_request(&xcb::randr::GetOutputProperty {
            output,
            property: atom,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 256,
            delete: false,
            pending: false,
        });
        let reply = self.conn.wait_for_reply(cookie).ok()?;
        crate::backend::edid::parse_edid_hdr_from_bytes(xcb_edid_bytes(&reply)?)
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

    fn query_outputs_internal(&self) -> OutputSnapshot {
        let version_cookie = self.conn.send_request(&xcb::randr::QueryVersion {
            major_version: 1,
            minor_version: 5,
        });
        if let Ok(version) = self.conn.wait_for_reply(version_cookie) {
            if version.major_version() > 1
                || (version.major_version() == 1 && version.minor_version() >= 5)
            {
                let cookie = self.conn.send_request(&xcb::randr::GetMonitors {
                    window: self.root,
                    get_active: true,
                });
                if let Ok(reply) = self.conn.wait_for_reply(cookie) {
                    // The Current variant, as on x11rb: the probing request
                    // re-reads every connector's EDID over DDC, and this runs
                    // on the WM thread after every layout-change invalidation.
                    let resources_cookie = self
                        .conn
                        .send_request(&xcb::randr::GetScreenResourcesCurrent { window: self.root });
                    let modes = self
                        .conn
                        .wait_for_reply(resources_cookie)
                        .ok()
                        .map(|r| r.modes().to_vec())
                        .unwrap_or_default();

                    let mut outputs = Vec::new();
                    let mut info_cookies = Vec::new();
                    for (idx, monitor) in reply.monitors().enumerate() {
                        if monitor.width() == 0 || monitor.height() == 0 {
                            continue;
                        }
                        let first_output = monitor.outputs().first().copied();
                        let id = first_output
                            .map(|output| OutputId(output.resource_id() as u64))
                            .unwrap_or(OutputId(idx as u64));
                        outputs.push(build_output_info(
                            id,
                            String::new(),
                            monitor.x() as i32,
                            monitor.y() as i32,
                            monitor.width() as i32,
                            monitor.height() as i32,
                            DEFAULT_OUTPUT_REFRESH_MHZ,
                            false,
                            None,
                        ));
                        if let Some(output) = first_output {
                            let output_idx = outputs.len() - 1;
                            info_cookies.push((
                                output_idx,
                                output,
                                self.conn.send_request(&xcb::randr::GetOutputInfo {
                                    output,
                                    config_timestamp: 0,
                                }),
                            ));
                        }
                    }

                    let mut authoritative = true;
                    let mut crtc_cookies = Vec::new();
                    for (idx, output, cookie) in info_cookies {
                        if let Ok(info) = self.conn.wait_for_reply(cookie) {
                            authoritative &= info.status() == xcb::randr::SetConfig::Success;
                            if let Some(output_info) = outputs.get_mut(idx) {
                                if let Ok(name) = String::from_utf8(info.name().to_vec()) {
                                    if !name.is_empty() {
                                        output_info.name = name;
                                    }
                                }
                            }
                            if info.crtc() != xcb::randr::Crtc::none() {
                                crtc_cookies.push((
                                    idx,
                                    output,
                                    self.conn.send_request(&xcb::randr::GetCrtcInfo {
                                        crtc: info.crtc(),
                                        config_timestamp: 0,
                                    }),
                                ));
                            }
                        }
                    }

                    for (idx, output, cookie) in crtc_cookies {
                        if let Ok(crtc_info) = self.conn.wait_for_reply(cookie) {
                            if let Some(output_info) = outputs.get_mut(idx) {
                                output_info.refresh_rate = modes
                                    .iter()
                                    .find(|mode| mode.id == crtc_info.mode().resource_id())
                                    .map(Self::calc_refresh_mhz)
                                    .unwrap_or(DEFAULT_OUTPUT_REFRESH_MHZ);
                                let caps = self.query_output_edid_hdr(output);
                                output_info.hdr_capable =
                                    self.query_output_hdr_capable(output) || caps.is_some();
                                output_info.hdr_metadata = caps;
                            }
                        }
                    }

                    // Only successful GetOutputInfo replies for a monitor's
                    // actual first output can set a name before this point.
                    authoritative &= outputs.iter().all(|output| !output.name.is_empty());
                    for (idx, output) in outputs.iter_mut().enumerate() {
                        if output.name.is_empty() {
                            output.name = format!("Monitor-{idx}");
                        }
                        // Names arrive after the batched GetOutputInfo replies.
                        // build_output_info initially received an empty name,
                        // so finish the identity too before caching or exposing
                        // the output to restart/layout matching.
                        output.identity = crate::backend::api::OutputIdentity::connector_only(
                            output.name.clone(),
                        );
                    }
                    if !outputs.is_empty() {
                        return (outputs, authoritative);
                    }
                }
            }
        }

        let cookie = self
            .conn
            .send_request(&xcb::randr::GetScreenResourcesCurrent { window: self.root });
        if let Ok(resources) = self.conn.wait_for_reply(cookie) {
            let mut authoritative = true;
            let modes = resources.modes().to_vec();
            let mut outputs = Vec::new();
            let mut crtc_cookies = Vec::with_capacity(resources.crtcs().len());
            for (idx, &crtc) in resources.crtcs().iter().enumerate() {
                let info_cookie = self.conn.send_request(&xcb::randr::GetCrtcInfo {
                    crtc,
                    config_timestamp: 0,
                });
                crtc_cookies.push((idx, crtc, info_cookie));
            }
            for (idx, crtc, info_cookie) in crtc_cookies {
                let Ok(info) = self.conn.wait_for_reply(info_cookie) else {
                    // Keep partial legacy results, but do not treat a missing
                    // CRTC reply as evidence that an output disconnected.
                    authoritative = false;
                    continue;
                };
                authoritative &= info.status() == xcb::randr::SetConfig::Success;
                if info.width() == 0 || info.height() == 0 {
                    continue;
                }
                let refresh = modes
                    .iter()
                    .find(|mode| mode.id == info.mode().resource_id())
                    .map(Self::calc_refresh_mhz)
                    .unwrap_or(DEFAULT_OUTPUT_REFRESH_MHZ);
                let first_output = info.outputs().first().copied();
                let id = first_output
                    .map(|output| OutputId(output.resource_id() as u64))
                    .unwrap_or(OutputId(crtc.resource_id() as u64));
                let name = first_output
                    .and_then(|output| {
                        self.conn
                            .wait_for_reply(self.conn.send_request(&xcb::randr::GetOutputInfo {
                                output,
                                config_timestamp: 0,
                            }))
                            .ok()
                            .and_then(|info| {
                                authoritative &= info.status() == xcb::randr::SetConfig::Success;
                                String::from_utf8(info.name().to_vec()).ok()
                            })
                    })
                    .filter(|name| !name.is_empty());
                authoritative &= name.is_some();
                let name = name.unwrap_or_else(|| format!("CRTC-{}", idx));
                let (hdr_capable, hdr_metadata) = if let Some(output) = first_output {
                    let caps = self.query_output_edid_hdr(output);
                    (
                        self.query_output_hdr_capable(output) || caps.is_some(),
                        caps,
                    )
                } else {
                    (false, None)
                };
                outputs.push(build_output_info(
                    id,
                    name,
                    info.x() as i32,
                    info.y() as i32,
                    info.width() as i32,
                    info.height() as i32,
                    refresh,
                    hdr_capable,
                    hdr_metadata,
                ));
            }
            if !outputs.is_empty() {
                return (outputs, authoritative);
            }
        }

        (
            vec![fallback_output("Default", self.width, self.height)],
            false,
        )
    }

    fn output_to_crtc(&self, output_id: u32) -> Option<xcb::randr::Crtc> {
        let cookie = self
            .conn
            .send_request(&xcb::randr::GetScreenResourcesCurrent { window: self.root });
        let resources = self.conn.wait_for_reply(cookie).ok()?;
        if resources
            .crtcs()
            .iter()
            .any(|crtc| crtc.resource_id() == output_id)
        {
            return Some(xcb::randr::Crtc::new(output_id));
        }
        for output in resources.outputs() {
            if output.resource_id() != output_id {
                continue;
            }
            let info = self
                .conn
                .wait_for_reply(self.conn.send_request(&xcb::randr::GetOutputInfo {
                    output: *output,
                    config_timestamp: 0,
                }))
                .ok()?;
            if info.crtc() != xcb::randr::Crtc::none() {
                return Some(info.crtc());
            }
        }
        None
    }
}

impl OutputOps for XcbOutputOps {
    fn enumerate_outputs(&self) -> Vec<OutputInfo> {
        self.enumerate_outputs_with_provenance().0
    }

    fn enumerate_outputs_with_provenance(&self) -> OutputSnapshot {
        self.with_cached_outputs(Clone::clone)
    }

    fn screen_info(&self) -> ScreenInfo {
        ScreenInfo {
            width: self.width,
            height: self.height,
        }
    }

    fn output_at(&self, x: i32, y: i32) -> Option<OutputId> {
        self.with_cached_outputs(|(outputs, _)| output_at(outputs, x, y))
    }

    fn invalidate_output_cache(&self) {
        if let Ok(mut cache) = self.cached_outputs.lock() {
            *cache = None;
        }
    }

    fn set_gamma_ramp(
        &self,
        output: OutputId,
        red: &[u16],
        green: &[u16],
        blue: &[u16],
    ) -> Result<(), BackendError> {
        if let Some(crtc) = self.output_to_crtc(output.0 as u32) {
            self.conn
                .send_and_check_request(&xcb::randr::SetCrtcGamma {
                    crtc,
                    red,
                    green,
                    blue,
                })
                .map_err(xcb_err)?;
            self.conn.flush().map_err(xcb_err)?;
        }
        Ok(())
    }

    fn get_gamma_ramp(&self, output: OutputId) -> Option<(Vec<u16>, Vec<u16>, Vec<u16>)> {
        let crtc = self.output_to_crtc(output.0 as u32)?;
        let reply = self
            .conn
            .wait_for_reply(self.conn.send_request(&xcb::randr::GetCrtcGamma { crtc }))
            .ok()?;
        Some((
            reply.red().to_vec(),
            reply.green().to_vec(),
            reply.blue().to_vec(),
        ))
    }
}

struct XcbGrabRequests<'a>(&'a xcb::Connection);

impl GrabRequests for XcbGrabRequests<'_> {
    type Error = BackendError;

    fn grab(&mut self, key: NativeGrab, binding: GrabBinding) -> XcbResult<bool> {
        match self.0.send_and_check_request(&x::GrabKey {
            owner_events: false,
            grab_window: x::Window::new(key.root),
            modifiers: x::ModMask::from_bits_truncate(key.modifiers.into()),
            key: key.keycode,
            pointer_mode: x::GrabMode::Async,
            keyboard_mode: x::GrabMode::Async,
        }) {
            Ok(()) => {
                // xcb_request_check reports protocol errors separately from
                // connection failure; do not cache a dead connection as success.
                self.0.has_error().map_err(xcb_err)?;
                Ok(true)
            }
            Err(error) if binding.critical => Err(BackendError::Message(format!(
                "Eva key grab failed: {error}"
            ))),
            Err(error) => {
                log::warn!(
                    "XCB grab_key failed (keysym=0x{:x}, keycode={}, mods=0x{:x}): {:?}",
                    binding.keysym,
                    key.keycode,
                    key.modifiers,
                    error
                );
                Ok(false)
            }
        }
    }

    fn ungrab(&mut self, key: NativeGrab) -> XcbResult<()> {
        self.0
            .send_and_check_request(&x::UngrabKey {
                key: key.keycode,
                grab_window: x::Window::new(key.root),
                modifiers: x::ModMask::from_bits_truncate(key.modifiers.into()),
            })
            .map_err(xcb_err)?;
        self.0.has_error().map_err(xcb_err)
    }

    fn clear_root(&mut self, root: u32) -> XcbResult<()> {
        self.0
            .send_and_check_request(&x::UngrabKey {
                key: 0,
                grab_window: x::Window::new(root),
                modifiers: x::ModMask::ANY,
            })
            .map_err(xcb_err)?;
        self.0.has_error().map_err(xcb_err)
    }
}

struct XcbKeyOps {
    conn: Arc<xcb::Connection>,
    text_layouts: TextLayouts,
    ids: XcbIdRegistry,
    min_keycode: u8,
    max_keycode: u8,
    keymap: RwLock<Option<Arc<XcbKeymap>>>,
    numlock_mask: Arc<RwLock<Option<x::ModMask>>>,
    passive_grabs: Mutex<InstalledGrabs>,
}

impl XcbKeyOps {
    fn new(
        conn: Arc<xcb::Connection>,
        ids: XcbIdRegistry,
        min_keycode: u8,
        max_keycode: u8,
        numlock_mask: Arc<RwLock<Option<x::ModMask>>>,
    ) -> Self {
        Self {
            text_layouts: xcb_text::subscribe(&conn).unwrap_or_default(),
            conn,
            ids,
            min_keycode,
            max_keycode,
            keymap: RwLock::new(None),
            numlock_mask,
            passive_grabs: Mutex::new(InstalledGrabs::default()),
        }
    }

    fn load_keymap(&self) -> XcbResult<Arc<XcbKeymap>> {
        if let Some(map) = self.keymap.read().unwrap().clone() {
            return Ok(map);
        }

        let count = self
            .max_keycode
            .saturating_sub(self.min_keycode)
            .saturating_add(1);
        let cookie = self.conn.send_request(&x::GetKeyboardMapping {
            first_keycode: self.min_keycode,
            count,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        // Zero (an empty keymap) would make `chunks` panic.
        let per = usize::from(reply.keysyms_per_keycode()).max(1);
        let mut primary_keysym_to_keycodes: HashMap<KeySym, Vec<u8>> = HashMap::new();
        let mut keysym_to_keycodes: HashMap<KeySym, Vec<u8>> = HashMap::new();
        let mut keycode_to_levels = HashMap::new();

        for (idx, symbols) in reply.keysyms().chunks(per).enumerate() {
            let keycode = self.min_keycode.saturating_add(idx as u8);
            if let Some(&primary) = symbols.first().filter(|&&sym| sym != 0) {
                keycode_to_levels.insert(keycode, [primary, symbols.get(1).copied().unwrap_or(0)]);
                primary_keysym_to_keycodes
                    .entry(primary)
                    .or_default()
                    .push(keycode);
            }
            for &sym in symbols.iter().filter(|&&sym| sym != 0) {
                keysym_to_keycodes.entry(sym).or_default().push(keycode);
            }
        }

        let map = Arc::new(XcbKeymap {
            primary_keysym_to_keycodes,
            keysym_to_keycodes,
            keycode_to_levels,
        });
        *self.keymap.write().unwrap() = Some(map.clone());
        Ok(map)
    }

    fn numlock_mask(&self) -> x::ModMask {
        if let Some(mask) = *self.numlock_mask.read().unwrap() {
            return mask;
        }

        let mask = self.detect_numlock_mask().unwrap_or(x::ModMask::empty());
        *self.numlock_mask.write().unwrap() = Some(mask);
        mask
    }

    fn detect_numlock_mask(&self) -> XcbResult<x::ModMask> {
        let keymap = self.load_keymap()?;
        let Some(numlock_keys) = keymap.keysym_to_keycodes.get(&0xff7f) else {
            return Ok(x::ModMask::empty());
        };

        let cookie = self.conn.send_request(&x::GetModifierMapping {});
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        let per = usize::from(reply.keycodes_per_modifier()).max(1);
        for (idx, chunk) in reply.keycodes().chunks(per).enumerate() {
            if chunk
                .iter()
                .filter(|&&code| code != 0)
                .any(|code| numlock_keys.contains(code))
            {
                return Ok(match idx {
                    3 => x::ModMask::N1,
                    4 => x::ModMask::N2,
                    5 => x::ModMask::N3,
                    6 => x::ModMask::N4,
                    7 => x::ModMask::N5,
                    _ => x::ModMask::N2,
                });
            }
        }

        Ok(x::ModMask::empty())
    }

    fn resolve_key_grabs(
        &self,
        root: WindowId,
        bindings: &[(Mods, KeySym)],
    ) -> XcbResult<ResolvedGrabs> {
        let root = self.ids.window(root)?;
        let keymap = self.load_keymap()?;
        let numlock = self.numlock_mask();
        let mut desired = ResolvedGrabs::new(root.resource_id());
        for &(mods, keysym) in bindings {
            let Some(keycodes) = keymap.primary_keysym_to_keycodes.get(&keysym) else {
                log::warn!("XCB: no keycode found for keysym 0x{keysym:x}");
                continue;
            };
            let critical = (keysym == crate::backend::common_define::keys::KEY_Escape
                && mods.is_empty())
                || (keysym == crate::backend::common_define::keys::KEY_Return
                    && mods == (Mods::ALT | Mods::CONTROL));
            let base = mods_to_xcb(mods);
            let combos = lock_modifier_combinations(base, x::ModMask::LOCK, numlock);
            for &key in keycodes {
                for modifiers in combos {
                    desired.add(key, modifiers.bits() as u16, keysym, critical);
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
    ) -> XcbResult<()> {
        let mut requests = XcbGrabRequests(&self.conn);
        let mut installed = self.passive_grabs.lock_safe();
        if replace {
            installed.replace(&mut requests, |_| self.resolve_key_grabs(root, bindings))?;
        } else {
            installed.add(&mut requests, |_| self.resolve_key_grabs(root, bindings))?;
        }
        self.conn.flush().map_err(xcb_err)
    }
}

#[derive(Clone)]
struct XcbKeymap {
    primary_keysym_to_keycodes: HashMap<KeySym, Vec<u8>>,
    keysym_to_keycodes: HashMap<KeySym, Vec<u8>>,
    keycode_to_levels: HashMap<u8, [KeySym; 2]>,
}

impl KeyOps for XcbKeyOps {
    fn grab_keys(&self, root: WindowId, bindings: &[(Mods, KeySym)]) -> XcbResult<()> {
        self.update_key_grabs(root, bindings, false)
    }

    fn clear_key_grabs(&self, root: WindowId) -> XcbResult<()> {
        let root = self.ids.window(root)?.resource_id();
        self.passive_grabs
            .lock_safe()
            .clear_root(&mut XcbGrabRequests(&self.conn), root)
    }

    fn replace_key_grabs(&self, root: WindowId, bindings: &[(Mods, KeySym)]) -> XcbResult<()> {
        self.update_key_grabs(root, bindings, true)
    }

    fn grab_keyboard(&self, root: WindowId) -> XcbResult<()> {
        let cookie = self.conn.send_request(&x::GrabKeyboard {
            owner_events: false,
            grab_window: self.ids.window(root)?,
            time: x::CURRENT_TIME,
            pointer_mode: x::GrabMode::Async,
            keyboard_mode: x::GrabMode::Async,
        });
        let reply = self.conn.wait_for_reply(cookie).map_err(xcb_err)?;
        // A refused grab replies successfully with a non-Success status.
        // Reading it is what makes "never show a pretend lock the keyboard is
        // not actually grabbed for" true rather than aspirational.
        if reply.status() != x::GrabStatus::Success {
            return Err(BackendError::Message(format!(
                "keyboard grab refused: {:?}",
                reply.status()
            )));
        }
        self.conn.flush().map_err(xcb_err)?;
        Ok(())
    }

    fn modal_key_release_needs_grab(&self) -> bool {
        true
    }

    fn modal_key_still_down(&self, code: u8) -> bool {
        self.conn
            .wait_for_reply(self.conn.send_request(&x::QueryKeymap {}))
            .is_ok_and(|reply| crate::backend::x11::wm::key_repeat::held(reply.keys(), code))
    }

    fn ungrab_keyboard(&self) -> XcbResult<()> {
        self.conn
            .send_and_check_request(&x::UngrabKeyboard {
                time: x::CURRENT_TIME,
            })
            .map_err(xcb_err)?;
        self.conn.flush().map_err(xcb_err)
    }

    fn clean_mods(&self, raw_state: u16) -> Mods {
        mods_from_bits_with_numlock(raw_state, self.numlock_mask())
    }

    fn keysym_from_keycode(&mut self, keycode: u8) -> XcbResult<KeySym> {
        let keymap = self.load_keymap()?;
        Ok(keymap
            .keycode_to_levels
            .get(&keycode)
            .map_or(0, |levels| levels[0]))
    }

    fn second_level_keysym(&self, keycode: u8) -> Option<KeySym> {
        let map = self.keymap.read().ok()?;
        let sym = map.as_ref()?.keycode_to_levels.get(&keycode)?[1];
        (sym != 0).then_some(sym)
    }

    fn mapped_text_keysym(&mut self, keycode: u8, state: u16) -> Option<KeySym> {
        self.text_layouts.symbol(keycode, state)
    }

    fn clear_cache(&mut self) {
        *self.keymap.write().unwrap() = None;
        *self.numlock_mask.write().unwrap() = None;
        self.text_layouts.refresh(|| xcb_text::read(&self.conn));
    }
}

struct XcbEwmh {
    conn: Arc<xcb::Connection>,
    ids: XcbIdRegistry,
    atoms: XcbAtoms,
    root: x::Window,
}

impl XcbEwmh {
    fn new(
        conn: Arc<xcb::Connection>,
        ids: XcbIdRegistry,
        atoms: XcbAtoms,
        root: x::Window,
    ) -> Self {
        Self {
            conn,
            ids,
            atoms,
            root,
        }
    }
}

impl EwmhFacade for XcbEwmh {
    fn set_active_window(&self, win: WindowId) -> XcbResult<()> {
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_active_window,
            self.atoms.window,
            &[self.ids.window(win)?.resource_id()],
        )
    }

    fn clear_active_window(&self) -> XcbResult<()> {
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_active_window,
            self.atoms.window,
            &[x::Window::none().resource_id()],
        )
    }

    fn set_client_list(&self, list: &[WindowId]) -> XcbResult<()> {
        let raw = list
            .iter()
            .filter_map(|w| self.ids.window(*w).ok())
            .map(|w| w.resource_id())
            .collect::<Vec<_>>();
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_client_list,
            self.atoms.window,
            &raw,
        )
    }

    fn set_client_list_stacking(&self, list: &[WindowId]) -> XcbResult<()> {
        let raw = list
            .iter()
            .filter_map(|w| self.ids.window(*w).ok())
            .map(|w| w.resource_id())
            .collect::<Vec<_>>();
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_client_list_stacking,
            self.atoms.window,
            &raw,
        )
    }

    fn setup_supporting_wm_check(&self, wm_name: &str) -> XcbResult<WindowId> {
        let win: x::Window = self.conn.generate_id();
        self.conn
            .send_and_check_request(&x::CreateWindow {
                depth: x::COPY_FROM_PARENT as u8,
                wid: win,
                parent: self.root,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                border_width: 0,
                class: x::WindowClass::InputOutput,
                visual: x::COPY_FROM_PARENT,
                value_list: &[
                    x::Cw::OverrideRedirect(true),
                    x::Cw::EventMask(x::EventMask::EXPOSURE | x::EventMask::KEY_PRESS),
                ],
            })
            .map_err(xcb_err)?;
        change_u32s(
            &self.conn,
            win,
            self.atoms.net_supporting_wm_check,
            self.atoms.window,
            &[win.resource_id()],
        )?;
        change_bytes(
            &self.conn,
            win,
            self.atoms.net_wm_name,
            self.atoms.utf8_string,
            wm_name.as_bytes(),
        )?;
        change_bytes(
            &self.conn,
            win,
            x::ATOM_WM_NAME,
            self.atoms.string,
            wm_name.as_bytes(),
        )?;
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_supporting_wm_check,
            self.atoms.window,
            &[win.resource_id()],
        )?;
        Ok(self.ids.intern(win))
    }

    fn declare_supported(&self, features: &[EwmhFeature]) -> XcbResult<()> {
        let raw = features
            .iter()
            .filter_map(|f| feature_atom(self.atoms, *f))
            .map(|a| a.resource_id())
            .collect::<Vec<_>>();
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_supported,
            self.atoms.atom,
            &raw,
        )
    }

    fn reset_root_properties(&self) -> XcbResult<()> {
        for property in [
            self.atoms.net_active_window,
            self.atoms.net_client_list,
            self.atoms.net_supported,
            self.atoms.net_client_list_stacking,
            self.atoms.net_supporting_wm_check,
            self.atoms.net_current_desktop,
            self.atoms.net_number_of_desktops,
            self.atoms.net_desktop_names,
            self.atoms.net_desktop_viewport,
        ] {
            let _ = self.conn.send_and_check_request(&x::DeleteProperty {
                window: self.root,
                property,
            });
        }
        Ok(())
    }

    fn set_desktop_info(&self, current: u32, total: u32, names: &[&str]) -> XcbResult<()> {
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_current_desktop,
            self.atoms.cardinal,
            &[current],
        )?;
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_number_of_desktops,
            self.atoms.cardinal,
            &[total],
        )?;
        let name_bytes = crate::backend::ewmh_properties::desktop_names(names);
        change_bytes(
            &self.conn,
            self.root,
            self.atoms.net_desktop_names,
            self.atoms.utf8_string,
            &name_bytes,
        )?;
        let viewports = crate::backend::ewmh_properties::desktop_viewports(total);
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_desktop_viewport,
            self.atoms.cardinal,
            &viewports,
        )
    }

    fn set_workarea(&self, areas: &[(i32, i32, u32, u32)]) -> XcbResult<()> {
        let raw = crate::backend::ewmh_properties::workarea_values(areas);
        change_u32s(
            &self.conn,
            self.root,
            self.atoms.net_workarea,
            self.atoms.cardinal,
            &raw,
        )
    }
}

struct XcbColorAllocator {
    conn: Arc<xcb::Connection>,
    colormap: x::Colormap,
    cache: HashMap<u32, Pixel>,
    schemes: HashMap<SchemeType, ColorScheme>,
}

impl XcbColorAllocator {
    fn new(conn: Arc<xcb::Connection>, colormap: x::Colormap) -> Self {
        Self {
            conn,
            colormap,
            cache: HashMap::new(),
            schemes: HashMap::new(),
        }
    }

    fn ensure_pixel(&mut self, color: ArgbColor) -> XcbResult<Pixel> {
        if let Some(p) = self.cache.get(&color.value).copied() {
            return Ok(p);
        }
        let (_, r, g, b) = color.components();
        let cookie = self.conn.send_request(&x::AllocColor {
            cmap: self.colormap,
            red: (r as u16) << 8,
            green: (g as u16) << 8,
            blue: (b as u16) << 8,
        });
        let pixel = Pixel(self.conn.wait_for_reply(cookie).map_err(xcb_err)?.pixel());
        self.cache.insert(color.value, pixel);
        Ok(pixel)
    }
}

impl ColorAllocator for XcbColorAllocator {
    fn set_scheme(&mut self, t: SchemeType, s: ColorScheme) {
        self.schemes.insert(t, s);
    }

    fn allocate_schemes_pixels(&mut self) -> XcbResult<()> {
        let colors: Vec<_> = self
            .schemes
            .values()
            .flat_map(|s| [s.fg, s.bg, s.border])
            .collect();
        for color in colors {
            let _ = self.ensure_pixel(color)?;
        }
        Ok(())
    }

    fn get_border_pixel_of(&mut self, t: SchemeType) -> XcbResult<Pixel> {
        let scheme = self
            .schemes
            .get(&t)
            .ok_or(BackendError::NotFound("scheme not found"))?
            .clone();
        self.ensure_pixel(scheme.border)
    }

    fn free_all_theme_pixels(&mut self) -> XcbResult<()> {
        if self.cache.is_empty() {
            return Ok(());
        }
        let pixels: Vec<u32> = self.cache.values().map(|p| p.0).collect();
        self.conn
            .send_and_check_request(&x::FreeColors {
                cmap: self.colormap,
                plane_mask: 0,
                pixels: &pixels,
            })
            .map_err(xcb_err)?;
        self.cache.clear();
        Ok(())
    }
}

struct XcbCursorProvider {
    conn: Arc<xcb::Connection>,
    ids: XcbIdRegistry,
    /// A drawable on the target screen used to allocate the ARGB pixmaps.
    root: x::Window,
    /// Legacy core "cursor" font, used when the theme has no image for a kind.
    font: x::Font,
    /// XRENDER a8r8g8b8 picture format id; `None` disables themed cursors.
    argb_format: Option<xcb::render::Pictformat>,
    /// Whether the server's image byte order is LSB-first (the common case).
    lsb_first: bool,
    /// Live Xcursor theme/size loader shared with the other backends.
    images: crate::backend::xcursor_theme::XcursorImages,
    cache: HashMap<StdCursorKind, x::Cursor>,
}

impl XcbCursorProvider {
    fn new(conn: Arc<xcb::Connection>, ids: XcbIdRegistry, root: x::Window) -> XcbResult<Self> {
        let font: x::Font = conn.generate_id();
        conn.send_and_check_request(&x::OpenFont {
            fid: font,
            name: b"cursor",
        })
        .map_err(xcb_err)?;
        let lsb_first = conn.get_setup().image_byte_order() == x::ImageOrder::LsbFirst;
        let argb_format = Self::query_argb_format(&conn);
        if argb_format.is_none() {
            log::info!("[cursor] XRENDER ARGB32 format unavailable; using legacy glyph cursors");
        }
        let images = crate::backend::xcursor_theme::XcursorImages::from_config();
        log::info!(
            "[cursor] xcb theme={:?} size={}px",
            images.theme_name(),
            images.size()
        );
        // Publish to clients so their own windows share the pointer (the WM's
        // themed cursor only covers root + frames it owns).
        sync_xcursor_resources(&conn, root, images.theme_name(), images.size());
        Ok(Self {
            conn,
            ids,
            root,
            font,
            argb_format,
            lsb_first,
            images,
            cache: HashMap::new(),
        })
    }

    /// Locate the standard a8r8g8b8 (premultiplied) picture format, if RENDER
    /// is present.
    fn query_argb_format(conn: &xcb::Connection) -> Option<xcb::render::Pictformat> {
        let reply = conn
            .wait_for_reply(conn.send_request(&xcb::render::QueryPictFormats {}))
            .ok()?;
        reply
            .formats()
            .iter()
            .find(|f| {
                let d = f.direct();
                f.r#type() == xcb::render::PictType::Direct
                    && f.depth() == 32
                    && d.alpha_mask == 0xff
                    && d.alpha_shift == 24
                    && d.red_shift == 16
                    && d.green_shift == 8
                    && d.blue_shift == 0
            })
            .map(|f| f.id())
    }

    /// Build a themed ARGB cursor for `kind`, or `None` to fall back to the
    /// glyph font (no RENDER, no theme image, or an upload error).
    fn build_themed_cursor(&mut self, kind: StdCursorKind) -> Option<x::Cursor> {
        let format = self.argb_format?;
        let img = self.images.resolve(kind, 1)?;
        match self.upload_cursor(format, &img) {
            Ok(cursor) => Some(cursor),
            Err(e) => {
                log::warn!("[cursor] themed upload failed for {kind:?}: {e}; using glyph fallback");
                None
            }
        }
    }

    /// Upload a resolved ARGB image as an XRENDER cursor and return its id.
    fn upload_cursor(
        &self,
        format: xcb::render::Pictformat,
        img: &crate::backend::xcursor_theme::ResolvedCursor,
    ) -> XcbResult<x::Cursor> {
        let w = img.width as u16;
        let h = img.height as u16;

        // The image is little-endian ARGB ([B,G,R,A]); on an MSB-first server
        // each pixel must be byte-reversed to [A,R,G,B].
        let data: std::borrow::Cow<'_, [u8]> = if self.lsb_first {
            std::borrow::Cow::Borrowed(&img.pixels_argb_le)
        } else {
            let mut swapped = img.pixels_argb_le.clone();
            for px in swapped.chunks_exact_mut(4) {
                px.reverse();
            }
            std::borrow::Cow::Owned(swapped)
        };

        let pixmap: x::Pixmap = self.conn.generate_id();
        self.conn
            .send_and_check_request(&x::CreatePixmap {
                depth: 32,
                pid: pixmap,
                drawable: x::Drawable::Window(self.root),
                width: w,
                height: h,
            })
            .map_err(xcb_err)?;

        let gc: x::Gcontext = self.conn.generate_id();
        self.conn
            .send_and_check_request(&x::CreateGc {
                cid: gc,
                drawable: x::Drawable::Pixmap(pixmap),
                value_list: &[],
            })
            .map_err(xcb_err)?;
        self.conn
            .send_and_check_request(&x::PutImage {
                format: x::ImageFormat::ZPixmap,
                drawable: x::Drawable::Pixmap(pixmap),
                gc,
                width: w,
                height: h,
                dst_x: 0,
                dst_y: 0,
                left_pad: 0,
                depth: 32,
                data: &data,
            })
            .map_err(xcb_err)?;
        let _ = self.conn.send_and_check_request(&x::FreeGc { gc });

        let picture: xcb::render::Picture = self.conn.generate_id();
        self.conn
            .send_and_check_request(&xcb::render::CreatePicture {
                pid: picture,
                drawable: x::Drawable::Pixmap(pixmap),
                format,
                value_list: &[],
            })
            .map_err(xcb_err)?;

        let cursor: x::Cursor = self.conn.generate_id();
        self.conn
            .send_and_check_request(&xcb::render::CreateCursor {
                cid: cursor,
                source: picture,
                x: img.xhot as u16,
                y: img.yhot as u16,
            })
            .map_err(xcb_err)?;

        let _ = self
            .conn
            .send_and_check_request(&xcb::render::FreePicture { picture });
        let _ = self.conn.send_and_check_request(&x::FreePixmap { pixmap });
        Ok(cursor)
    }

    fn glyph(kind: StdCursorKind) -> u16 {
        match kind {
            StdCursorKind::LeftPtr => 68,
            StdCursorKind::Hand => 58,
            StdCursorKind::XTerm => 152,
            StdCursorKind::Watch => 150,
            StdCursorKind::Crosshair => 34,
            StdCursorKind::Fleur => 52,
            StdCursorKind::HDoubleArrow => 108,
            StdCursorKind::VDoubleArrow => 116,
            StdCursorKind::TopLeftCorner => 134,
            StdCursorKind::TopRightCorner => 136,
            StdCursorKind::BottomLeftCorner => 12,
            StdCursorKind::BottomRightCorner => 14,
            StdCursorKind::Sizing => 120,
        }
    }
}

impl CursorProvider for XcbCursorProvider {
    fn preload_common(&mut self) -> XcbResult<()> {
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

    fn get(&mut self, kind: StdCursorKind) -> XcbResult<CursorHandle> {
        if let Some(c) = self.cache.get(&kind).copied() {
            return Ok(CursorHandle(c.resource_id() as u64));
        }
        let cursor = match self.build_themed_cursor(kind) {
            Some(c) => c,
            None => {
                let cursor: x::Cursor = self.conn.generate_id();
                let glyph = Self::glyph(kind);
                self.conn
                    .send_and_check_request(&x::CreateGlyphCursor {
                        cid: cursor,
                        source_font: self.font,
                        mask_font: self.font,
                        source_char: glyph,
                        mask_char: glyph + 1,
                        fore_red: 0,
                        fore_green: 0,
                        fore_blue: 0,
                        back_red: 65535,
                        back_green: 65535,
                        back_blue: 65535,
                    })
                    .map_err(xcb_err)?;
                cursor
            }
        };
        self.cache.insert(kind, cursor);
        Ok(CursorHandle(cursor.resource_id() as u64))
    }

    fn reload_theme(&mut self) -> XcbResult<bool> {
        if !self.images.reload_from_config() {
            return Ok(false);
        }
        // Drop cursors built from the previous theme/size; they are rebuilt
        // lazily on the next get(). Freeing a cursor still installed on a window
        // is safe — the server keeps displaying it until replaced.
        for cursor in self.cache.values().copied() {
            let _ = self.conn.send_and_check_request(&x::FreeCursor { cursor });
        }
        self.cache.clear();
        log::info!(
            "[cursor] xcb reloaded theme={:?} size={}px",
            self.images.theme_name(),
            self.images.size()
        );
        // Re-publish so clients launched after the reload pick up the new theme.
        sync_xcursor_resources(
            &self.conn,
            self.root,
            self.images.theme_name(),
            self.images.size(),
        );
        Ok(true)
    }

    fn apply(&mut self, window_id: WindowId, kind: StdCursorKind) -> XcbResult<()> {
        let cursor = x::Cursor::new(self.get(kind)?.0 as u32);
        self.conn
            .send_and_check_request(&x::ChangeWindowAttributes {
                window: self.ids.window(window_id)?,
                value_list: &[x::Cw::Cursor(cursor)],
            })
            .map_err(xcb_err)
    }

    fn cleanup(&mut self) -> XcbResult<()> {
        for cursor in self.cache.values().copied() {
            let _ = self.conn.send_and_check_request(&x::FreeCursor { cursor });
        }
        let _ = self
            .conn
            .send_and_check_request(&x::CloseFont { font: self.font });
        Ok(())
    }
}

fn event_mask_from_bits(bits: u32) -> x::EventMask {
    let mut mask = x::EventMask::empty();
    if bits & EventMaskBits::BUTTON_PRESS.bits() != 0 {
        mask |= x::EventMask::BUTTON_PRESS;
    }
    if bits & EventMaskBits::BUTTON_RELEASE.bits() != 0 {
        mask |= x::EventMask::BUTTON_RELEASE;
    }
    if bits & EventMaskBits::POINTER_MOTION.bits() != 0 {
        mask |= x::EventMask::POINTER_MOTION;
    }
    if bits & EventMaskBits::ENTER_WINDOW.bits() != 0 {
        mask |= x::EventMask::ENTER_WINDOW;
    }
    if bits & EventMaskBits::LEAVE_WINDOW.bits() != 0 {
        mask |= x::EventMask::LEAVE_WINDOW;
    }
    if bits & EventMaskBits::PROPERTY_CHANGE.bits() != 0 {
        mask |= x::EventMask::PROPERTY_CHANGE;
    }
    if bits & EventMaskBits::STRUCTURE_NOTIFY.bits() != 0 {
        mask |= x::EventMask::STRUCTURE_NOTIFY;
    }
    if bits & EventMaskBits::SUBSTRUCTURE_REDIRECT.bits() != 0 {
        mask |= x::EventMask::SUBSTRUCTURE_REDIRECT;
    }
    if bits & EventMaskBits::SUBSTRUCTURE_NOTIFY.bits() != 0 {
        mask |= x::EventMask::SUBSTRUCTURE_NOTIFY;
    }
    if bits & EventMaskBits::FOCUS_CHANGE.bits() != 0 {
        mask |= x::EventMask::FOCUS_CHANGE;
    }
    if bits & EventMaskBits::KEY_RELEASE.bits() != 0 {
        mask |= x::EventMask::KEY_RELEASE;
    }
    if bits & EventMaskBits::BUTTON_MOTION.bits() != 0 {
        mask |= x::EventMask::BUTTON_MOTION;
    }
    mask
}

#[cfg(test)]
mod event_mask_tests {
    use super::*;

    #[test]
    fn button_motion_bit_maps_to_the_x11_mask() {
        let mapped = event_mask_from_bits(EventMaskBits::BUTTON_MOTION.bits());
        assert!(mapped.contains(x::EventMask::BUTTON_MOTION));
        assert!(!mapped.contains(x::EventMask::POINTER_MOTION));
    }
}

fn mods_to_xcb(mods: Mods) -> x::ModMask {
    let mut mask = x::ModMask::empty();
    if mods.contains(Mods::SHIFT) {
        mask |= x::ModMask::SHIFT;
    }
    if mods.contains(Mods::CONTROL) {
        mask |= x::ModMask::CONTROL;
    }
    if mods.contains(Mods::ALT) {
        mask |= x::ModMask::N1;
    }
    if mods.contains(Mods::MOD2) || mods.contains(Mods::NUMLOCK) {
        mask |= x::ModMask::N2;
    }
    if mods.contains(Mods::MOD3) {
        mask |= x::ModMask::N3;
    }
    if mods.contains(Mods::SUPER) {
        mask |= x::ModMask::N4;
    }
    if mods.contains(Mods::MOD5) {
        mask |= x::ModMask::N5;
    }
    if mods.contains(Mods::CAPS) {
        mask |= x::ModMask::LOCK;
    }
    mask
}

fn mods_from_bits_with_numlock(bits: u16, numlock_mask: x::ModMask) -> Mods {
    let bits = bits as u32;
    let mut mods = Mods::empty();
    if bits & x::ModMask::SHIFT.bits() != 0 {
        mods |= Mods::SHIFT;
    }
    if bits & x::ModMask::CONTROL.bits() != 0 {
        mods |= Mods::CONTROL;
    }
    if bits & x::ModMask::N1.bits() != 0 {
        mods |= Mods::ALT;
    }
    if bits & x::ModMask::N2.bits() != 0 && !numlock_mask.contains(x::ModMask::N2) {
        mods |= Mods::MOD2;
    }
    if bits & x::ModMask::N3.bits() != 0 && !numlock_mask.contains(x::ModMask::N3) {
        mods |= Mods::MOD3;
    }
    if bits & x::ModMask::N4.bits() != 0 {
        mods |= Mods::SUPER;
    }
    if bits & x::ModMask::N5.bits() != 0 && !numlock_mask.contains(x::ModMask::N5) {
        mods |= Mods::MOD5;
    }
    if bits & x::ModMask::LOCK.bits() != 0 {
        mods |= Mods::CAPS;
    }
    if bits & numlock_mask.bits() != 0 {
        mods |= Mods::NUMLOCK;
    }
    mods
}

/// The XCB button index for a configured button, or `None` when the XCB
/// protocol bindings cannot name it.
///
/// rust-xcb only models buttons 1-5. Mapping anything else to `Any` turned a
/// binding for the mouse's back button into a grab of every button, so plain
/// clicks went to the window manager instead of the client.
fn button_index(btn: u8) -> Option<x::ButtonIndex> {
    match btn {
        1 => Some(x::ButtonIndex::N1),
        2 => Some(x::ButtonIndex::N2),
        3 => Some(x::ButtonIndex::N3),
        4 => Some(x::ButtonIndex::N4),
        5 => Some(x::ButtonIndex::N5),
        _ => None,
    }
}

fn stack_mode_to_xcb(mode: StackMode) -> x::StackMode {
    match stack_mode_to_index(mode) {
        0 => x::StackMode::Above,
        1 => x::StackMode::Below,
        2 => x::StackMode::TopIf,
        3 => x::StackMode::BottomIf,
        4 => x::StackMode::Opposite,
        _ => x::StackMode::Above,
    }
}

fn stack_mode_from_xcb(mode: x::StackMode) -> StackMode {
    stack_mode_from_index(match mode {
        x::StackMode::Above => 0,
        x::StackMode::Below => 1,
        x::StackMode::TopIf => 2,
        x::StackMode::BottomIf => 3,
        x::StackMode::Opposite => 4,
    })
    .unwrap_or(StackMode::Above)
}

/// The window a pointer event hit, as a raw XID, or None for the
/// background. The root selects ButtonPress, ButtonRelease and
/// PointerMotion, so a press on a client that does not select ButtonPress
/// itself propagates to the root with `child` naming the top-level under
/// the pointer. Reporting that as Background would turn a click on the
/// client into a root click (tab-strip activation, ClkRootWin bindings).
/// Mirrors x11rb's `hit_target_from_pointer_event`.
fn pointer_hit_window(root: u32, overlay: Option<u32>, event: u32, child: u32) -> Option<u32> {
    let is_overlay = |window: u32| overlay == Some(window);
    if event != root && !is_overlay(event) {
        return Some(event);
    }
    // A zero child is XCB_WINDOW_NONE: the pointer is over the root itself.
    (child != 0 && !is_overlay(child)).then_some(child)
}

fn notify_mode_from_xcb(mode: x::NotifyMode) -> NotifyMode {
    match mode {
        x::NotifyMode::Grab => NotifyMode::Grab,
        x::NotifyMode::Ungrab => NotifyMode::Ungrab,
        _ => NotifyMode::Normal,
    }
}

fn get_windows(
    conn: &xcb::Connection,
    window: x::Window,
    property: x::Atom,
    ty: x::Atom,
) -> Vec<x::Window> {
    get_u32s(conn, window, property, ty)
        .into_iter()
        .map(x::Window::new)
        .collect()
}

const MAX_U32_PROPERTY_ITEMS: u32 = 4096;
use crate::backend::ewmh_properties::MAX_ICON_ITEMS_U32;
use crate::backend::ewmh_properties::MAX_OPAQUE_REGION_ITEMS_U32;
const MAX_TEXT_PROPERTY_BYTES: u32 = 256 * 1024;
pub(super) const MAX_ATOM_LIST_ITEMS: u32 = 4096;
const MAX_PROTOCOL_ATOMS: u32 = 1024;
const MAX_WM_HINTS_ITEMS: u32 = 20;
const MAX_WM_NORMAL_HINTS_ITEMS: u32 = 18;
const MAX_WM_STATE_ITEMS: u32 = 2;
const MAX_STRUT_ITEMS: u32 = 4;
const MAX_STRUT_PARTIAL_ITEMS: u32 = 12;
const MAX_MOTIF_HINTS_ITEMS: u32 = 5;
const MAX_GTK_FRAME_EXTENTS_ITEMS: u32 = 4;
const MAX_SINGLE_U32_ITEMS: u32 = 1;

fn complete_u32_property<'a>(
    actual_type: x::Atom,
    expected_type: x::Atom,
    format: u8,
    reply_length: u32,
    bytes_after: u32,
    values: &'a [u32],
    max_items: u32,
) -> Option<&'a [u32]> {
    let value_len = u32::try_from(values.len()).ok()?;
    (actual_type == expected_type
        && format == 32
        && reply_length == value_len
        && bytes_after == 0
        && value_len <= max_items)
        .then_some(values)
}

fn decode_wm_state_property(
    actual_type: x::Atom,
    expected_type: x::Atom,
    format: u8,
    reply_length: u32,
    bytes_after: u32,
    values: &[u32],
) -> i64 {
    complete_u32_property(
        actual_type,
        expected_type,
        format,
        reply_length,
        bytes_after,
        values,
        MAX_WM_STATE_ITEMS,
    )
    .filter(|values| values.len() == MAX_WM_STATE_ITEMS as usize)
    .and_then(|values| values.first())
    .copied()
    .map(i64::from)
    .unwrap_or(-1)
}

pub(super) fn decode_net_wm_state_flag(
    actual_type: x::Atom,
    expected_type: x::Atom,
    format: u8,
    reply_length: u32,
    bytes_after: u32,
    values: &[u32],
    state_atom: u32,
) -> bool {
    complete_u32_property(
        actual_type,
        expected_type,
        format,
        reply_length,
        bytes_after,
        values,
        MAX_ATOM_LIST_ITEMS,
    )
    .is_some_and(|values| values.contains(&state_atom))
}

/// Decode a `_NET_WM_STATE` reply for a read-modify-write that will REPLACE
/// the property, with the same policy as the x11rb transport:
///
/// - Absent, or not an ATOM list: `Some(vec![])`.
/// - A complete ATOM list (`complete_u32_property(.., MAX_ATOM_LIST_ITEMS)`):
///   `Some(values)`.
/// - An ATOM list that cannot be read whole: `None`, because writing back
///   only the part that was read would drop the client's remaining states.
fn decode_net_wm_state_list(
    actual_type: x::Atom,
    expected_type: x::Atom,
    format: u8,
    reply_length: u32,
    bytes_after: u32,
    values: &[u32],
) -> Option<Vec<u32>> {
    // A window that never had a state list (NONE) is the common case at
    // manage time. A wrong-typed value is not an EWMH state list either, and
    // a GetProperty for ATOM answers it with no value, so there is nothing
    // of the client's to keep. The WM owns _NET_WM_STATE once it manages the
    // window: the next write replaces the value with a well-formed ATOM
    // list, while refusing it would fail every later maximize, fullscreen
    // and minimize publish for the window.
    if actual_type != expected_type {
        return Some(Vec::new());
    }
    complete_u32_property(
        actual_type,
        expected_type,
        format,
        reply_length,
        bytes_after,
        values,
        MAX_ATOM_LIST_ITEMS,
    )
    .map(<[u32]>::to_vec)
}

fn get_u32s(conn: &xcb::Connection, window: x::Window, property: x::Atom, ty: x::Atom) -> Vec<u32> {
    get_u32s_with_length(conn, window, property, ty, MAX_U32_PROPERTY_ITEMS)
}

fn get_atoms_with_length(
    conn: &xcb::Connection,
    window: x::Window,
    property: x::Atom,
    ty: x::Atom,
    long_length: u32,
) -> Vec<x::Atom> {
    get_u32s_with_length(conn, window, property, ty, long_length)
        .into_iter()
        .map(x::Atom::new)
        .collect()
}

fn get_u32s_with_length(
    conn: &xcb::Connection,
    window: x::Window,
    property: x::Atom,
    ty: x::Atom,
    long_length: u32,
) -> Vec<u32> {
    let cookie = conn.send_request(&x::GetProperty {
        delete: false,
        window,
        property,
        r#type: ty,
        long_offset: 0,
        long_length,
    });
    conn.wait_for_reply(cookie)
        .ok()
        .filter(|r| r.format() == 32)
        .map(|r| r.value::<u32>().to_vec())
        .unwrap_or_default()
}

fn change_u32s(
    conn: &xcb::Connection,
    window: x::Window,
    property: x::Atom,
    ty: x::Atom,
    data: &[u32],
) -> XcbResult<()> {
    conn.send_and_check_request(&x::ChangeProperty {
        mode: x::PropMode::Replace,
        window,
        property,
        r#type: ty,
        data,
    })
    .map_err(xcb_err)
}

fn change_bytes(
    conn: &xcb::Connection,
    window: x::Window,
    property: x::Atom,
    ty: x::Atom,
    data: &[u8],
) -> XcbResult<()> {
    conn.send_and_check_request(&x::ChangeProperty {
        mode: x::PropMode::Replace,
        window,
        property,
        r#type: ty,
        data,
    })
    .map_err(xcb_err)
}

/// The X resource database is small in ordinary sessions. Refuse a truncated
/// read rather than overwriting unrelated client resources with a prefix.
const MAX_RESOURCE_MANAGER_BYTES: usize = 1024 * 1024;

fn complete_resource_manager(
    actual_type: u32,
    string_type: u32,
    format: u8,
    bytes_after: u32,
    bytes: &[u8],
) -> Option<&[u8]> {
    if bytes_after != 0 || bytes.len() > MAX_RESOURCE_MANAGER_BYTES {
        return None;
    }
    if actual_type == 0 && format == 0 && bytes.is_empty() {
        return Some(bytes);
    }
    (actual_type == string_type && format == 8).then_some(bytes)
}

/// Preserve unrelated resources byte-for-byte, including Latin-1 and logical
/// continuation lines. Only complete, top-level Xcursor assignments are replaced.
fn merge_xcursor_resources(existing: &[u8], theme: &str, size: u32) -> Option<Vec<u8>> {
    if existing.len() > MAX_RESOURCE_MANAGER_BYTES
        || theme.len() > 4096
        || theme
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b'\\')
        || !(1..=512).contains(&size)
    {
        return None;
    }
    let mut result = Vec::with_capacity(existing.len().saturating_add(theme.len() + 64));
    let mut continued = false;
    let mut replacing = false;
    for line in existing.split_inclusive(|byte| *byte == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        if !continued {
            let key = body.split(|byte| *byte == b':').next().unwrap_or_default();
            let key = key.trim_ascii();
            replacing = key == b"Xcursor.theme" || key == b"Xcursor.size";
        }
        if !replacing {
            result.extend_from_slice(line);
        }
        continued = body.iter().rev().take_while(|byte| **byte == b'\\').count() % 2 == 1;
    }
    // A dangling continuation would consume our first appended assignment.
    // Do not repair a malformed external database by guessing its intent.
    if continued {
        return None;
    }
    if !result.is_empty() && !result.ends_with(b"\n") {
        result.push(b'\n');
    }
    result
        .extend_from_slice(format!("Xcursor.theme:\t{theme}\nXcursor.size:\t{size}\n").as_bytes());
    (result.len() <= MAX_RESOURCE_MANAGER_BYTES).then_some(result)
}

#[cfg(test)]
mod cursor_resource_rewrite_tests {
    use super::*;

    #[test]
    fn resource_reply_rejects_incomplete_or_wrongly_typed_data() {
        assert_eq!(complete_resource_manager(0, 31, 0, 0, b""), Some(&b""[..]));
        assert_eq!(
            complete_resource_manager(31, 31, 8, 0, b"a"),
            Some(&b"a"[..])
        );
        assert!(complete_resource_manager(31, 31, 8, 4, b"a").is_none());
        assert!(complete_resource_manager(31, 31, 32, 0, b"a").is_none());
        assert!(complete_resource_manager(99, 31, 8, 0, b"a").is_none());
        assert!(complete_resource_manager(0, 31, 0, 0, b"a").is_none());
        assert!(
            complete_resource_manager(31, 31, 8, 0, &vec![0; MAX_RESOURCE_MANAGER_BYTES + 1])
                .is_none()
        );
    }

    #[test]
    fn unrelated_bytes_and_continuations_are_preserved() {
        let original = b"! comment\n\nXft.label:\t\xff\nOther.value: first\\\nXcursor.theme: part of Other.value\nXcursor.theme: old\\\n theme continuation\nXcursor.size: 16\nLast.resource: yes";
        let next = merge_xcursor_resources(original, "NewTheme", 32).unwrap();
        assert_eq!(next, b"! comment\n\nXft.label:\t\xff\nOther.value: first\\\nXcursor.theme: part of Other.value\nLast.resource: yes\nXcursor.theme:\tNewTheme\nXcursor.size:\t32\n");
    }

    #[test]
    fn cursor_values_cannot_add_resources_or_escape_the_record() {
        for theme in [
            "bad\nXft.dpi: 1",
            "bad\rvalue",
            "bad\0value",
            "bad\\",
            "bad\tvalue",
        ] {
            assert!(merge_xcursor_resources(b"Xft.dpi: 96\n", theme, 24).is_none());
        }
        assert!(merge_xcursor_resources(b"Other: trailing\\", "default", 24).is_none());
        assert!(merge_xcursor_resources(b"", "default", 0).is_none());
        assert!(merge_xcursor_resources(b"", "default", 513).is_none());
        assert!(
            merge_xcursor_resources(&vec![b'x'; MAX_RESOURCE_MANAGER_BYTES], "default", 24)
                .is_none()
        );
    }
}

/// Merge the resolved Xcursor `theme`/`size` into the root window's
/// `RESOURCE_MANAGER` (the xrdb resource database). X11 cursors are a per-window
/// attribute the WM cannot override on a client's own content window; instead
/// libXcursor in each client reads `Xcursor.theme`/`Xcursor.size` from this
/// database, so publishing them here is how the session theme reaches inside
/// application windows. Every other resource line is preserved — only the two
/// `Xcursor.*` entries are rewritten.
fn sync_xcursor_resources(conn: &xcb::Connection, root: x::Window, theme: &str, size: u32) {
    let cookie = conn.send_request(&x::GetProperty {
        delete: false,
        window: root,
        property: x::ATOM_RESOURCE_MANAGER,
        r#type: x::ATOM_STRING,
        long_offset: 0,
        long_length: (MAX_RESOURCE_MANAGER_BYTES / 4) as u32,
    });
    let reply = match conn.wait_for_reply(cookie) {
        Ok(reply) => reply,
        Err(error) => {
            log::warn!("[cursor] leaving RESOURCE_MANAGER unchanged after read failure: {error}");
            return;
        }
    };
    let bytes = if reply.format() == 8 {
        reply.value::<u8>()
    } else {
        &[]
    };
    let Some(existing) = complete_resource_manager(
        reply.r#type().resource_id(),
        x::ATOM_STRING.resource_id(),
        reply.format(),
        reply.bytes_after(),
        bytes,
    ) else {
        log::warn!("[cursor] leaving malformed or oversized RESOURCE_MANAGER unchanged");
        return;
    };
    let Some(out) = merge_xcursor_resources(existing, theme, size) else {
        log::warn!(
            "[cursor] leaving RESOURCE_MANAGER unchanged: unsafe cursor value or resource size"
        );
        return;
    };
    if let Err(e) = change_bytes(conn, root, x::ATOM_RESOURCE_MANAGER, x::ATOM_STRING, &out) {
        log::warn!("[cursor] failed to publish Xcursor.* to RESOURCE_MANAGER: {e}");
    } else {
        log::info!("[cursor] published Xcursor.theme={theme:?} size={size}px to RESOURCE_MANAGER");
    }
}

fn supported_features() -> Vec<EwmhFeature> {
    SUPPORTED_EWMH_FEATURES.to_vec()
}

fn feature_atom(atoms: XcbAtoms, feature: EwmhFeature) -> Option<x::Atom> {
    Some(atom_for_ewmh_feature(feature, atoms.feature_atoms()))
}

pub(super) fn xcb_err<E>(err: E) -> BackendError
where
    E: std::error::Error + Send + Sync + 'static,
{
    BackendError::Other(Box::new(err))
}

#[cfg(test)]
mod parity_tests {
    use super::{
        XCB_EVENT_BATCH_LIMIT, XcbBatchPoll, XcbIdRegistry, collect_xcb_event_batch,
        decode_net_wm_state_flag, decode_net_wm_state_list, decode_wm_state_property,
        observe_and_coalesce_configure, pointer_hit_window,
    };
    use crate::backend::api::BackendEvent;
    use crate::backend::common_define::WindowId;
    use std::collections::BTreeSet;
    use xcb::x;

    const X11RB_BACKEND_SRC: &str = include_str!("../x11rb/backend.rs");
    const X11RB_MOD_SRC: &str = include_str!("../x11rb/mod.rs");
    const X11RB_ADAPTERS_SRC: &str = include_str!("../x11rb/shared_x11_adapters.rs");
    const XCB_BACKEND_SRC: &str = include_str!("backend.rs");
    const XCB_COMPOSITOR_PROTOCOL_SRC: &str = include_str!("compositor_protocol.rs");
    const X11_COMPOSITOR_DELEGATION_SRC: &str = include_str!("../x11/wm/compositor_delegation.rs");
    const X11_ICONIFY_SRC: &str = include_str!("../x11/wm/iconify.rs");
    const X11_COMPOSITOR_MOD_SRC: &str = include_str!("../x11/compositor/mod.rs");
    const X11_COMPOSITOR_INIT_SRC: &str = include_str!("../x11/compositor/init.rs");
    const X11_COMPOSITOR_EFFECTS_SRC: &str = include_str!("../x11/compositor/effects.rs");
    const X11_COMPOSITOR_FEATURES_SRC: &str = include_str!("../x11/compositor/features.rs");
    const X11_COMPOSITOR_RENDER_SRC: &str = include_str!("../x11/compositor/render.rs");
    const X11_COMPOSITOR_TFP_SRC: &str = include_str!("../x11/compositor/tfp.rs");
    const X11_COMPOSITOR_GLX_SRC: &str = include_str!("../x11/compositor/platform/glx.rs");
    const X11_COMPOSITOR_EXPOSE_SRC: &str = include_str!("../x11/compositor/expose.rs");
    const X11_COMPOSITOR_POSTPROCESS_SRC: &str = include_str!("../x11/compositor/postprocess.rs");

    #[test]
    fn both_transports_read_text_and_keymaps_within_their_bounds() {
        // Needles are assembled at runtime so this test cannot match itself.
        let units = format!("MAX_TEXT_PROPERTY_BYTES {} 4", "/");
        // GetProperty counts 32-bit units: passing the byte cap fetched 1 MiB
        // titles on every PropertyNotify.
        for source in [X11RB_BACKEND_SRC, XCB_BACKEND_SRC] {
            assert!(source.contains(&units));
        }
        // A server reporting zero keysyms per keycode (or keycodes per
        // modifier) must not reach `chunks(0)`, which panics.
        let guarded = format!("usize::from(mapping.{}).max(1)", "keysyms_per_keycode");
        assert!(X11RB_BACKEND_SRC.contains(&guarded));
        for width in ["keysyms_per_keycode", "keycodes_per_modifier"] {
            let unguarded = format!("{width}() as {}", "usize");
            assert!(!XCB_BACKEND_SRC.contains(&unguarded), "xcb: {unguarded}");
        }
        let unguarded = format!("mapping.{} as usize", "keysyms_per_keycode");
        assert!(!X11RB_BACKEND_SRC.contains(&unguarded));
    }

    #[test]
    fn native_title_notifications_preserve_refresh_boundaries() {
        use super::{PointerEventDrain, XcbEventSource, XcbSourceEvent};
        use std::sync::Arc;
        use xcb::Xid;
        let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (connection, screen) = xcb::Connection::connect(Some(server.name())).unwrap();
        let conn = Arc::new(connection);
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .unwrap()
            .root();
        let atom = |name: &[u8]| {
            conn.wait_for_reply(conn.send_request(&x::InternAtom {
                only_if_exists: false,
                name,
            }))
            .unwrap()
            .atom()
        };
        let title = atom(b"_NET_WM_NAME");
        let utf8 = atom(b"UTF8_STRING");
        conn.send_and_check_request(&x::ChangeWindowAttributes {
            window: root,
            value_list: &[x::Cw::EventMask(x::EventMask::SUBSTRUCTURE_NOTIFY)],
        })
        .unwrap();
        let windows: [x::Window; 2] = [conn.generate_id(), conn.generate_id()];
        for window in windows {
            conn.send_and_check_request(&x::CreateWindow {
                depth: 0,
                wid: window,
                parent: root,
                x: 0,
                y: 0,
                width: 40,
                height: 50,
                border_width: 0,
                class: x::WindowClass::InputOutput,
                visual: 0,
                value_list: &[x::Cw::EventMask(x::EventMask::PROPERTY_CHANGE)],
            })
            .unwrap();
        }
        let window = windows[0];
        for index in 0..20 {
            conn.send_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window,
                property: title,
                r#type: utf8,
                data: format!("terminal-{index}").as_bytes(),
            });
        }
        conn.wait_for_reply(conn.send_request(&x::GetInputFocus {}))
            .unwrap();
        let source = XcbEventSource::new(
            conn.clone(),
            Arc::new(PointerEventDrain::default()),
            root.resource_id(),
        )
        .with_title_atom(title);
        let mut event_loop = calloop::EventLoop::<Vec<Vec<u8>>>::try_new().unwrap();
        let read = conn.clone();
        let order = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed_order = order.clone();
        event_loop
            .handle()
            .insert_source(source, move |event, _, values| {
                if let XcbSourceEvent::Events(events) = event {
                    for (event, _) in events {
                        if let xcb::Event::X(x::Event::PropertyNotify(value)) = event {
                            let is_title = value.atom() == title || value.atom() == x::ATOM_WM_NAME;
                            observed_order
                                .borrow_mut()
                                .push(is_title.then_some(value.window().resource_id()));
                            if is_title {
                                let reply = read
                                    .wait_for_reply(read.send_request(&x::GetProperty {
                                        delete: false,
                                        window: value.window(),
                                        property: title,
                                        r#type: utf8,
                                        long_offset: 0,
                                        long_length: 1024,
                                    }))
                                    .unwrap();
                                values.push(reply.value::<u8>().to_vec());
                            }
                        }
                    }
                }
            })
            .unwrap();
        let mut values = Vec::new();
        event_loop
            .dispatch(std::time::Duration::ZERO, &mut values)
            .unwrap();
        eprintln!(
            "XCB 20 consecutive native title writes caused {} title reads",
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
            root.resource_id(),
            windows.map(|window| window.resource_id()),
            title.resource_id(),
            utf8.resource_id(),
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
        use super::{PointerEventDrain, XcbEventSource, XcbSourceEvent};
        use std::sync::Arc;
        use xcb::Xid;
        let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (connection, screen) = xcb::Connection::connect(Some(server.name())).unwrap();
        let conn = Arc::new(connection);
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .unwrap()
            .root();
        conn.send_and_check_request(&x::ChangeWindowAttributes {
            window: root,
            value_list: &[x::Cw::EventMask(x::EventMask::SUBSTRUCTURE_NOTIFY)],
        })
        .unwrap();
        let window: x::Window = conn.generate_id();
        conn.send_and_check_request(&x::CreateWindow {
            depth: 0,
            wid: window,
            parent: root,
            x: 5,
            y: 6,
            width: 40,
            height: 50,
            border_width: 0,
            class: x::WindowClass::InputOutput,
            visual: 0,
            value_list: &[x::Cw::EventMask(x::EventMask::STRUCTURE_NOTIFY)],
        })
        .unwrap();
        while conn.poll_for_event().unwrap().is_some() {}
        conn.send_and_check_request(&x::MapWindow { window })
            .unwrap();
        let mut raw = Vec::new();
        let mut deliveries = Vec::new();
        while let Some(event) = conn.poll_for_event().unwrap() {
            if let xcb::Event::X(x::Event::MapNotify(map)) = &event {
                assert_eq!(map.window(), window);
                deliveries.push((
                    map.event().resource_id(),
                    map.sequence(),
                    map.response_type(),
                ));
                raw.push((event, false));
            }
        }
        assert_eq!(
            raw.len(),
            2,
            "root and client subscriptions each deliver MapNotify"
        );
        assert!(
            deliveries
                .iter()
                .any(|&(event, _, _)| event == root.resource_id())
        );
        assert!(
            deliveries
                .iter()
                .any(|&(event, _, _)| event == window.resource_id())
        );
        assert_eq!(deliveries[0].1, deliveries[1].1);
        conn.send_and_check_request(&x::UnmapWindow { window })
            .unwrap();
        while conn.poll_for_event().unwrap().is_some() {}
        conn.send_and_check_request(&x::MapWindow { window })
            .unwrap();
        let source = XcbEventSource::new(
            conn.clone(),
            Arc::new(PointerEventDrain::default()),
            root.resource_id(),
        );
        let mut event_loop = calloop::EventLoop::<usize>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(source, |event, _, mapped| {
                if let XcbSourceEvent::Events(events) = event {
                    *mapped += events
                        .into_iter()
                        .filter(|(event, _)| matches!(event, xcb::Event::X(x::Event::MapNotify(_))))
                        .count();
                }
            })
            .unwrap();
        let mut mapped = 0;
        event_loop
            .dispatch(std::time::Duration::ZERO, &mut mapped)
            .unwrap();
        eprintln!("XCB native MapNotify deliveries {deliveries:?}, delivered map events {mapped}");
        assert_eq!(mapped, 1, "one mapping reaches compositor and policy once");
        conn.send_and_check_request(&x::UnmapWindow { window })
            .unwrap();
        conn.send_and_check_request(&x::MapWindow { window })
            .unwrap();
        event_loop
            .dispatch(std::time::Duration::ZERO, &mut mapped)
            .unwrap();
        assert_eq!(mapped, 2, "unmap/remap starts a new mapping lifetime");
        for delivery in [window, root] {
            conn.send_and_check_request(&x::SendEvent {
                propagate: false,
                destination: x::SendEventDest::Window(root),
                event_mask: x::EventMask::SUBSTRUCTURE_NOTIFY,
                event: &x::MapNotifyEvent::new(delivery, window, false),
            })
            .unwrap();
        }
        event_loop
            .dispatch(std::time::Duration::ZERO, &mut mapped)
            .unwrap();
        assert_eq!(mapped, 4, "synthetic maps retain both SendEvent deliveries");
    }

    #[test]
    fn native_pointer_queue_fence_preserves_release_payloads_and_reply_prefetch() {
        use super::{PointerEventDrain, XcbEventSource, XcbSourceEvent, pointer_release_event};
        use crate::backend::api::HitTarget;
        use std::sync::Arc;
        use std::time::Duration;
        use x11rb::protocol::xproto::{self, ConnectionExt, EventMask};
        use xcb::Xid;

        #[derive(Default)]
        struct Observed {
            releases: Vec<BackendEvent>,
            fences: Vec<(u64, usize)>,
            inject_on_motion: bool,
            injected_token: Option<u64>,
        }

        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = xcb::Connection::connect(Some(x11.name())).unwrap();
        let conn = Arc::new(conn);
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .unwrap()
            .root();
        conn.check_request(conn.send_request_checked(&x::ChangeWindowAttributes {
            window: root,
            value_list: &[x::Cw::EventMask(
                x::EventMask::BUTTON_RELEASE | x::EventMask::POINTER_MOTION,
            )],
        }))
        .unwrap();
        let (driver, _) = x11rb::connect(Some(x11.name())).unwrap();
        let driver = Arc::new(driver);
        let drain = Arc::new(PointerEventDrain::default());
        let source = XcbEventSource::new(conn.clone(), drain.clone(), root.resource_id());
        let mut event_loop = calloop::EventLoop::<Observed>::try_new().unwrap();
        let callback_conn = conn.clone();
        let callback_driver = driver.clone();
        let callback_drain = drain.clone();
        event_loop
            .handle()
            .insert_source(source, move |event, _, observed| {
                match event {
                    XcbSourceEvent::PointerEventsDrained(token) => {
                        observed.fences.push((token, observed.releases.len()));
                    }
                    XcbSourceEvent::Events(events) => {
                        for (event, _) in events {
                            match event {
                                xcb::Event::X(x::Event::ButtonRelease(release)) => {
                                    assert!(
                                        pointer_hit_window(
                                            root.resource_id(),
                                            None,
                                            release.event().resource_id(),
                                            release.child().resource_id()
                                        )
                                        .is_none()
                                    );
                                    observed.releases.push(pointer_release_event(
                                        HitTarget::Background { output: None },
                                        &release,
                                    ));
                                }
                                xcb::Event::X(x::Event::MotionNotify(_))
                                    if observed.inject_on_motion =>
                                {
                                    observed.inject_on_motion = false;
                                    callback_driver
                                        .send_event(
                                            false,
                                            root.resource_id(),
                                            EventMask::BUTTON_RELEASE,
                                            xproto::ButtonReleaseEvent {
                                                response_type: xproto::BUTTON_RELEASE_EVENT,
                                                detail: 3,
                                                root: root.resource_id(),
                                                event: root.resource_id(),
                                                root_x: -17,
                                                root_y: 213,
                                                time: 9999,
                                                same_screen: true,
                                                ..Default::default()
                                            },
                                        )
                                        .unwrap();
                                    callback_driver.get_input_focus().unwrap().reply().unwrap();
                                    // The synchronous callback fills libxcb's queue
                                    // after this dispatch collected its original batch.
                                    callback_conn
                                        .wait_for_reply(
                                            callback_conn.send_request(&x::GetInputFocus {}),
                                        )
                                        .unwrap();
                                    observed.injected_token = Some(callback_drain.request());
                                }
                                _ => {}
                            }
                        }
                    }
                }
            })
            .map_err(|error| error.error)
            .unwrap();

        for index in 0..65_u32 {
            driver
                .send_event(
                    false,
                    root.resource_id(),
                    EventMask::BUTTON_RELEASE,
                    xproto::ButtonReleaseEvent {
                        response_type: xproto::BUTTON_RELEASE_EVENT,
                        detail: (index % 3 + 1) as u8,
                        root: root.resource_id(),
                        event: root.resource_id(),
                        root_x: index as i16 - 200,
                        root_y: 317,
                        time: 1000 + index,
                        same_screen: true,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        driver.get_input_focus().unwrap().reply().unwrap();
        conn.wait_for_reply(conn.send_request(&x::GetInputFocus {}))
            .unwrap();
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
                detail, time, root_x, root_y, ..
            } if *detail == (index % 3 + 1) as u8 && *time == 1000 + index as u32
                && *root_x == index as f64 - 200.0 && *root_y == 317.0));
        }

        observed = Observed {
            inject_on_motion: true,
            ..Default::default()
        };
        driver
            .send_event(
                false,
                root.resource_id(),
                EventMask::POINTER_MOTION,
                xproto::MotionNotifyEvent {
                    response_type: xproto::MOTION_NOTIFY_EVENT,
                    root: root.resource_id(),
                    event: root.resource_id(),
                    root_x: 30,
                    root_y: 40,
                    same_screen: true,
                    ..Default::default()
                },
            )
            .unwrap();
        driver.get_input_focus().unwrap().reply().unwrap();
        conn.wait_for_reply(conn.send_request(&x::GetInputFocus {}))
            .unwrap();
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
    fn native_left_drag_motion_keeps_out_and_back_evidence_through_xcb_batching() {
        use super::{PointerEventDrain, XcbEventSource, XcbSourceEvent, coalesce_pointer_motion};
        use crate::backend::api::HitTarget;
        use std::sync::Arc;
        use std::time::Duration;
        use x11rb::protocol::xproto::{self, ConnectionExt, EventMask};
        use xcb::Xid;

        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = xcb::Connection::connect(Some(x11.name())).unwrap();
        let conn = Arc::new(conn);
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .unwrap()
            .root();
        conn.check_request(conn.send_request_checked(&x::ChangeWindowAttributes {
            window: root,
            value_list: &[x::Cw::EventMask(x::EventMask::POINTER_MOTION)],
        }))
        .unwrap();
        let (driver, _) = x11rb::connect(Some(x11.name())).unwrap();
        let mut source = XcbEventSource::new(
            conn.clone(),
            Arc::new(PointerEventDrain::default()),
            root.resource_id(),
        );
        for index in 0..65_u32 {
            driver
                .send_event(
                    false,
                    root.resource_id(),
                    EventMask::POINTER_MOTION,
                    xproto::MotionNotifyEvent {
                        response_type: xproto::MOTION_NOTIFY_EVENT,
                        root: root.resource_id(),
                        event: root.resource_id(),
                        root_x: if index == 32 { 300 } else { 100 },
                        root_y: 100,
                        state: xproto::KeyButMask::BUTTON1,
                        time: 1000 + index,
                        same_screen: true,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        driver.get_input_focus().unwrap().reply().unwrap();
        conn.wait_for_reply(conn.send_request(&x::GetInputFocus {}))
            .unwrap();
        assert!(source.prefetch_queued_before_sleep().unwrap());
        let mut event_loop = calloop::EventLoop::<Vec<BackendEvent>>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(source, |event, _, observed| {
                let XcbSourceEvent::Events(events) = event else {
                    return;
                };
                let mut pending_motion = None;
                for (event, _) in events {
                    if let xcb::Event::X(x::Event::MotionNotify(motion)) = event {
                        let held = motion.state().bits() & (1 << 8) != 0;
                        observed.extend(
                            coalesce_pointer_motion(
                                &mut pending_motion,
                                BackendEvent::MotionNotify {
                                    target: HitTarget::Background { output: None },
                                    root_x: f64::from(motion.root_x()),
                                    root_y: f64::from(motion.root_y()),
                                    time: motion.time(),
                                },
                                held,
                            )
                            .into_iter()
                            .flatten(),
                        );
                    }
                }
                observed.extend(pending_motion);
            })
            .map_err(|error| error.error)
            .unwrap();
        let mut observed = Vec::new();
        event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
        assert_eq!(
            observed.len(),
            64,
            "preserved left drag retains the raw fairness bound"
        );
        event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
        assert_eq!(observed.len(), 65);
        for (index, event) in observed.iter().enumerate() {
            assert!(
                matches!(event, BackendEvent::MotionNotify { root_x, root_y: 100.0, time, .. }
                if *root_x == if index == 32 { 300.0 } else { 100.0 } && *time == 1000 + index as u32)
            );
        }
        observed.clear();
        for root_x in [100, 300, 100] {
            driver
                .send_event(
                    false,
                    root.resource_id(),
                    EventMask::POINTER_MOTION,
                    xproto::MotionNotifyEvent {
                        response_type: xproto::MOTION_NOTIFY_EVENT,
                        root: root.resource_id(),
                        event: root.resource_id(),
                        root_x,
                        root_y: 100,
                        same_screen: true,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        driver.get_input_focus().unwrap().reply().unwrap();
        conn.wait_for_reply(conn.send_request(&x::GetInputFocus {}))
            .unwrap();
        event_loop.dispatch(Duration::ZERO, &mut observed).unwrap();
        assert_eq!(observed.len(), 1);
        assert!(matches!(
            observed[0],
            BackendEvent::MotionNotify { root_x: 100.0, .. }
        ));
    }

    #[test]
    fn root_pointer_warp_round_trip() {
        use super::{InputOps, XcbInputOps};
        use std::sync::Arc;
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let display = x11.name();
        let (conn, screen) = xcb::Connection::connect(Some(display)).unwrap();
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .unwrap()
            .root();
        let ops = XcbInputOps::new(
            Arc::new(conn),
            XcbIdRegistry::new(1),
            root,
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
    fn native_lookup_survives_reordered_interning_without_allocating_unknown_xids() {
        let root = 0x100;
        let target = 0x200;
        let other = 0x300;

        let old = XcbIdRegistry::new(1);
        old.intern_raw(root);
        let old_target = old.intern_raw(target);
        old.intern_raw(other);

        let fresh = XcbIdRegistry::new(1);
        fresh.intern_raw(root);
        fresh.intern_raw(other);
        let fresh_target = fresh.intern_raw(target);

        assert_ne!(old_target, fresh_target);
        assert_eq!(fresh.existing_window(target), Some(fresh_target));
        assert_eq!(fresh.existing_window(0x400), None);
        assert_eq!(
            fresh.intern_raw(0x500).raw(),
            4,
            "lookup must not consume an id"
        );
    }

    /// This module, from its own `cfg(test)` attribute on. `XCB_BACKEND_SRC`
    /// is the file the module lives in, so a needle found in here says
    /// nothing about production code. The marker is assembled at compile
    /// time from two halves so that neither this comment nor the helper is
    /// the last occurrence of it.
    fn own_test_module() -> &'static str {
        let marker = concat!("#[cfg(", "test)]");
        let start = XCB_BACKEND_SRC
            .rfind(marker)
            .expect("this test module carries the cfg(test) marker");
        &XCB_BACKEND_SRC[start..]
    }

    /// A needle for a clause that must exist in production code, assembled
    /// at runtime by the caller and proven absent from this module before
    /// use: a written-out needle scanned over the whole of `XCB_BACKEND_SRC`
    /// finds itself at its own line, and the xcb half of the check passes no
    /// matter what the production code says.
    fn guarded_production_needle(needle: String) -> String {
        assert!(
            !own_test_module().contains(&needle),
            "needle `{needle}` appears in this test module, so a whole-file scan would prove nothing"
        );
        needle
    }

    fn impl_body_after<'a>(src: &'a str, needle: &str) -> &'a str {
        let start = src
            .find(&needle)
            .unwrap_or_else(|| panic!("missing `{needle}`"));
        let body_start = src[start..]
            .find('{')
            .map(|idx| start + idx + 1)
            .unwrap_or_else(|| panic!("missing body for `{needle}`"));
        let mut depth = 1usize;
        let mut end = body_start;
        for (offset, ch) in src[body_start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = body_start + offset;
                        break;
                    }
                }
                _ => {}
            }
        }
        &src[body_start..end]
    }

    fn method_names(body: &str) -> BTreeSet<String> {
        body.lines()
            .filter_map(|line| {
                let trimmed = line.trim_start();
                let rest = trimmed.strip_prefix("fn ")?;
                let name = rest
                    .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                    .next()?;
                Some(name.to_string())
            })
            .collect()
    }

    fn x11rb_atom_names() -> BTreeSet<String> {
        let start = X11RB_MOD_SRC
            .find("pub Atoms: AtomsCookie")
            .expect("missing x11rb Atoms declaration");
        let body_start = X11RB_MOD_SRC[start..]
            .find('{')
            .map(|idx| start + idx + 1)
            .expect("missing x11rb Atoms body");
        let body_end = X11RB_MOD_SRC[body_start..]
            .find('}')
            .map(|idx| body_start + idx)
            .expect("missing x11rb Atoms body end");

        X11RB_MOD_SRC[body_start..body_end]
            .lines()
            .filter_map(|line| {
                let name = line.split("//").next()?.trim().trim_end_matches(',');
                (!name.is_empty()).then(|| name.to_string())
            })
            .collect()
    }

    fn xcb_atom_fields() -> BTreeSet<String> {
        let start = XCB_BACKEND_SRC
            .find("struct XcbAtoms")
            .expect("missing XcbAtoms");
        let body_start = XCB_BACKEND_SRC[start..]
            .find('{')
            .map(|idx| start + idx + 1)
            .expect("missing XcbAtoms body");
        let body_end = XCB_BACKEND_SRC[body_start..]
            .find('}')
            .map(|idx| body_start + idx)
            .expect("missing XcbAtoms body end");

        XCB_BACKEND_SRC[body_start..body_end]
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                let (name, ty) = line.split_once(':')?;
                ty.trim_start()
                    .starts_with("x::Atom")
                    .then(|| name.trim().to_string())
            })
            .collect()
    }

    fn x11rb_atom_to_xcb_field(atom: &str) -> String {
        atom.trim_start_matches('_').to_ascii_lowercase()
    }

    fn assert_same_methods(x11rb_needle: &str, xcb_needle: &str, label: &str, x11rb_only: &[&str]) {
        let x11rb = method_names(impl_body_after(X11RB_BACKEND_SRC, x11rb_needle));
        let xcb = method_names(impl_body_after(XCB_BACKEND_SRC, xcb_needle));

        let missing: Vec<_> = x11rb.difference(&xcb).map(String::as_str).collect();
        let extra: Vec<_> = xcb.difference(&x11rb).cloned().collect();

        assert!(
            missing == x11rb_only && extra.is_empty(),
            "{label} impl drift between x11rb and xcb; missing={missing:?} (expected {x11rb_only:?}), extra={extra:?}"
        );
    }

    #[test]
    fn xcb_backend_overrides_match_x11rb_backend() {
        assert_same_methods(
            "impl Backend for X11rbBackend",
            "impl Backend for XcbBackend",
            "Backend",
            // Only x11rb has the authenticated native-loss observer. XCB
            // must keep the trait default that rejects enrollment.
            &["native_x11_loss_tick"],
        );
    }

    #[test]
    fn x11_compositor_window_effect_overrides_stay_in_parity() {
        // The compositor capability trait impls are generated by one shared
        // macro, so parity holds by construction as long as both transports
        // invoke it instead of hand-writing impl blocks.
        let macro_call =
            guarded_production_needle(format!("{}!(", "delegate_compositor_capabilities"));
        for (label, source) in [("x11rb", X11RB_BACKEND_SRC), ("xcb", XCB_BACKEND_SRC)] {
            assert!(
                source.contains(&macro_call),
                "{label} must generate its compositor capability impls from the shared macro"
            );
            // Built at runtime so the needle does not match this test's own
            // source, which is part of XCB_BACKEND_SRC.
            let handwritten = format!("impl CompositorWindowEffects {}", "for");
            assert!(
                !source.contains(&handwritten),
                "{label} must not reintroduce a hand-written compositor capability impl"
            );
        }

        let body = impl_body_after(
            X11_COMPOSITOR_DELEGATION_SRC,
            "fn compositor_set_window_minimized",
        );
        assert!(
            body.contains("self.compositor_desired.set_minimized(window, minimized)")
                && body.contains("compositor.minimize_window(x11_window)")
                && body.contains("self.window_ops.get_geometry(window)")
                && body.contains(".add_window(x11_window")
                && body.contains("compositor.update_geometry("),
            "the shared minimize bridge must detach explicitly and rebuild the same XID from live geometry"
        );

        for method in [
            "fn compositor_ensure_minimized_window_visual",
            "fn compositor_set_window_dock_geometry",
        ] {
            let body = impl_body_after(X11_COMPOSITOR_DELEGATION_SRC, method);
            assert!(
                body.contains("self.compositor_desired")
                    && body.contains("self.window_ops.get_geometry(window)")
                    && body.contains(".add_window(x11_window"),
                "{method} must retain offline desired state and import a missing X pixmap for static minimized recapture"
            );
        }

        let preview_body = impl_body_after(
            X11_COMPOSITOR_DELEGATION_SRC,
            "fn compositor_set_minimized_window_preview",
        );
        assert!(
            preview_body.contains("let needs_import")
                && preview_body.contains("self.window_ops.get_geometry(window)")
                && preview_body.contains(".add_window(x11_window"),
            "the shared preview bridge must service an evicted minimized visual with one static pixmap import"
        );

        let forget_body = impl_body_after(
            X11_COMPOSITOR_DELEGATION_SRC,
            "fn compositor_forget_minimized_window_visual",
        );
        assert!(
            forget_body.contains("self.compositor_desired.retire_window(window)")
                && forget_body.contains("compositor.forget_minimized_window_visual(x11_window)")
                && !forget_body.contains("prepare_window_restore")
                && !forget_body.contains("get_geometry")
                && !forget_body.contains(".add_window("),
            "visual forget must retire replay/native resources without entering the restore bridge"
        );
    }

    #[test]
    fn both_x11_runtime_enable_paths_replay_desired_state_before_window_import() {
        for (label, source) in [("x11rb", X11RB_BACKEND_SRC), ("xcb", XCB_BACKEND_SRC)] {
            let body = impl_body_after(source, "fn set_compositor_enabled");
            let replay = body
                .find("self.replay_compositor_desired_state(&mut compositor)")
                .unwrap_or_else(|| panic!("{label} runtime enable must replay desired state"));
            let register = body
                .find("self.register_existing_windows_with_compositor(&mut compositor)")
                .unwrap_or_else(|| panic!("{label} runtime enable must import existing windows"));
            let install = body
                .find("self.compositor = Some(compositor)")
                .unwrap_or_else(|| panic!("{label} runtime enable must install the compositor"));
            let service = body
                .find("self.service_pending_iconify_admissions();")
                .unwrap_or_else(|| panic!("{label} runtime enable must service Iconic admission"));
            assert!(
                replay < register && register < install && install < service,
                "{label} must replay Dock/minimized intent, import hidden pixmaps, then service Iconic admission"
            );
        }
    }

    #[test]
    fn both_x11_transports_seed_a_held_remote_capture_lease_on_every_compositor_start() {
        // A compositor learns of remote capture only from marker changes, so
        // each place that creates one must read the lease that already exists.
        let seed = guarded_production_needle(format!("Self::{}(", "seed_remote_capture_state"));
        for (label, source, constructor) in [
            (
                "x11rb",
                X11RB_BACKEND_SRC,
                "pub fn new() -> Result<Self, BackendError>",
            ),
            ("xcb", XCB_BACKEND_SRC, "pub fn new() -> XcbResult<Self>"),
        ] {
            let seeding = impl_body_after(source, "fn seed_remote_capture_state");
            assert!(
                seeding.contains("initial_remote_capture_op(owner")
                    && seeding.contains("compositor.apply_event_op("),
                "{label} must seed through the shared remote-capture decision"
            );

            let startup = impl_body_after(source, constructor);
            assert!(
                startup.contains(&seed),
                "{label} startup must seed an already-held remote capture lease"
            );

            let enable = impl_body_after(source, "fn set_compositor_enabled");
            let replay = enable
                .find("self.replay_compositor_desired_state(&mut compositor)")
                .unwrap_or_else(|| panic!("{label} runtime enable must replay desired state"));
            let seeded = enable
                .find(&seed)
                .unwrap_or_else(|| panic!("{label} runtime enable must seed remote capture"));
            let install = enable
                .find("self.compositor = Some(compositor)")
                .unwrap_or_else(|| panic!("{label} runtime enable must install the compositor"));
            assert!(
                replay < seeded && seeded < install,
                "{label} must seed remote capture before the re-enabled compositor renders"
            );
        }
    }

    #[test]
    fn both_x11_transports_filter_property_deletions_through_the_shared_list() {
        // A dock that deletes `_NET_WM_STRUT_PARTIAL` must release its
        // reservation on either transport; xcb once dropped the deletion.
        for (label, arm) in [
            (
                "x11rb",
                impl_body_after(X11RB_BACKEND_SRC, "XEvent::PropertyNotify(e) =>"),
            ),
            (
                "xcb",
                impl_body_after(
                    XCB_BACKEND_SRC,
                    "xcb::Event::X(x::Event::PropertyNotify(ev)) =>",
                ),
            ),
        ] {
            assert!(
                arm.contains("forwards_property_notify("),
                "{label} PropertyNotify must use the shared deletion allow-list"
            );
        }
    }

    #[test]
    fn both_x11_transports_decode_pager_desktop_switches_the_same_way() {
        // `wmctrl -s N` and pager clicks reach policy only through the shared
        // decoder; the bare generic fallback dropped them.
        for (label, decoder) in [
            (
                "x11rb",
                impl_body_after(X11RB_BACKEND_SRC, "XEvent::ClientMessage(e) =>"),
            ),
            (
                "xcb",
                impl_body_after(XCB_BACKEND_SRC, "fn map_client_message("),
            ),
        ] {
            let fallback = decoder
                .find("ClientMessageKind::Other =>")
                .map(|at| &decoder[at..])
                .unwrap_or_else(|| panic!("{label} must handle unclassified messages"));
            assert!(
                fallback.starts_with(
                    "ClientMessageKind::Other => Some(unclassified_client_message_event("
                ),
                "{label} must route unclassified messages through the shared decoder"
            );
        }
    }

    /// A protocol error as libxcb hands it over: a 32-byte wire error, which
    /// the wrapper frees with `libc::free` when dropped.
    fn wire_error<E: xcb::Raw<xcb::ffi::xcb_generic_error_t>>(code: u8, major_opcode: u8) -> E {
        // SAFETY: `calloc` returns a zeroed 32-byte block, the size of every
        // X error, whose ownership passes to the wrapper; it frees the block
        // with `libc::free` on drop, matching this allocation.
        unsafe {
            let raw = libc::calloc(1, 32).cast::<u8>();
            assert!(!raw.is_null(), "allocate a wire error");
            raw.add(1).write(code);
            raw.add(10).write(major_opcode);
            E::from_raw(raw.cast())
        }
    }

    #[test]
    fn xcb_grades_async_protocol_errors_like_x11rb() {
        use super::xcb_async_protocol_error_level as level;
        use xcb::ProtocolError;

        let core = |error: x::Error| ProtocolError::X(error, None);
        // Racing a client that just destroyed or unmapped its window is
        // routine and stays at debug instead of logging an error.
        for (error, what) in [
            (core(x::Error::Window(wire_error(3, 18))), "BadWindow"),
            (core(x::Error::Drawable(wire_error(9, 12))), "BadDrawable"),
            (core(x::Error::Pixmap(wire_error(4, 0))), "BadPixmap"),
            (
                core(x::Error::Match(wire_error(8, 42))),
                "BadMatch from SetInputFocus",
            ),
            (
                core(x::Error::Match(wire_error(8, 12))),
                "BadMatch from ConfigureWindow",
            ),
            (
                ProtocolError::Damage(xcb::damage::Error::BadDamage(wire_error(0, 0)), None),
                "BadDamage",
            ),
        ] {
            assert_eq!(level(&error), log::Level::Debug, "{what}");
        }
        // A malformed request is JWM's own bug and must not be silent.
        for (error, what) in [
            (
                core(x::Error::Match(wire_error(8, 18))),
                "BadMatch from ChangeProperty",
            ),
            (core(x::Error::Value(wire_error(2, 18))), "BadValue"),
            (core(x::Error::Atom(wire_error(5, 18))), "BadAtom"),
        ] {
            assert_eq!(level(&error), log::Level::Warn, "{what}");
        }

        // The sleep hook delegates to the same bounded prefetch used by the
        // post-callback drain fence. Both polling sites grade errors alike.
        let sleep = impl_body_after(XCB_BACKEND_SRC, "fn prefetch_queued_before_sleep(");
        assert!(sleep.contains("self.prefetch_queued_with_budget(&mut remaining)"));
        let error_log = guarded_production_needle(format!("log::{}!(\"", "error"));
        for site in ["fn prefetch_queued_with_budget(", "fn process_events<F>("] {
            let body = impl_body_after(XCB_BACKEND_SRC, site);
            assert!(
                body.contains("xcb_async_protocol_error_level(&error)")
                    && !body.contains(&error_log),
                "{site} must grade asynchronous protocol errors"
            );
        }
    }

    #[test]
    fn xcb_backend_construction_blocks_sigchld_before_spawning_worker_threads() {
        // calloop's signalfd only sees SIGCHLD while every other thread keeps
        // it blocked, and the compositor and clipboard threads start
        // long before `run` creates the signal source.
        let new = impl_body_after(XCB_BACKEND_SRC, "pub fn new() -> XcbResult<Self>");
        let position = |needle: &str| {
            new.find(needle)
                .unwrap_or_else(|| panic!("the constructor no longer contains `{needle}`"))
        };
        let guard = position("let _sigchld_blocked = SigchldBlockedForSpawns::new();");
        for spawner in [
            "XcbSharedCompositor::new(",
            "super::clipboard::Clipboard::start(",
        ] {
            assert!(
                guard < position(spawner),
                "SIGCHLD must be blocked before `{spawner}` can start a thread"
            );
        }
    }

    #[test]
    fn shared_compositor_teardown_releases_the_overlay_by_root() {
        let drop_body = impl_body_after(
            X11_COMPOSITOR_MOD_SRC,
            "impl<C: CompositorConnection> Drop for Compositor<C>",
        );
        assert!(
            drop_body.contains("self.conn.release_overlay_window(self.root)"),
            "XCompositeReleaseOverlayWindow takes the root used to acquire the overlay"
        );
        assert!(
            !drop_body.contains("release_overlay_window(self.overlay_window)"),
            "the returned overlay XID is not a valid release argument"
        );

        let guard_body = impl_body_after(
            X11_COMPOSITOR_INIT_SRC,
            "impl<C: CompositorConnection> Drop for RedirectGuard<C>",
        );
        assert!(
            guard_body.contains("destroy_window_resource(owner)")
                && guard_body.contains("release_overlay_window(self.root)"),
            "failed initialization must release both the CM selection owner and overlay reference"
        );
    }

    #[test]
    fn both_x11_transports_destroy_a_partially_claimed_cm_owner() {
        let x11rb_claim =
            impl_body_after(X11RB_ADAPTERS_SRC, "fn claim_compositor_selection_owner");
        assert!(
            x11rb_claim.contains("destroy_window(sel_win)"),
            "x11rb must destroy an owner window when selection claim/flush fails"
        );

        let xcb_claim = impl_body_after(
            XCB_COMPOSITOR_PROTOCOL_SRC,
            "pub(crate) fn claim_compositor_selection",
        );
        assert!(
            xcb_claim.contains("DestroyWindow")
                && xcb_claim.contains("window: owner_window")
                && xcb_claim.contains("return Err(error)"),
            "xcb must destroy an owner window when selection claim/flush fails"
        );
    }

    #[test]
    fn x11rb_runtime_enable_publishes_the_new_overlay_and_reconfigures_hdr() {
        let body = impl_body_after(X11RB_BACKEND_SRC, "fn set_compositor_enabled");
        let publish = body
            .find(".store(compositor.overlay_window(), AtomicOrdering::Release)")
            .expect("x11rb runtime enable must publish its live overlay to the event source");
        let install = body
            .find("self.compositor = Some(compositor)")
            .expect("x11rb runtime enable must install the compositor");
        let hdr = body
            .find("self.compositor_auto_configure_hdr()")
            .expect("x11rb runtime enable must apply the same HDR policy as startup");
        assert!(
            publish < install && install < hdr,
            "publish overlay identity before events can observe the installed runtime compositor"
        );
        assert!(
            X11RB_BACKEND_SRC.contains("overlay_x11: Arc<AtomicU32>")
                && X11RB_BACKEND_SRC.contains("overlay_x11.load(Ordering::Acquire)")
                && body.contains("event_overlay_x11.store(0, AtomicOrdering::Release)"),
            "the long-lived x11rb event source must read overlay identity dynamically"
        );
    }

    #[test]
    fn both_x11_backends_wire_the_iconify_coordinator_at_the_same_boundaries() {
        let pending_batch = impl_body_after(
            X11_COMPOSITOR_DELEGATION_SRC,
            "fn service_pending_iconify_admissions",
        );
        assert!(
            pending_batch.contains("for window in self.iconify.awaiting_windows()")
                && pending_batch
                    .contains("if let Err(error) = self.service_iconify_admission_for(window)")
                && !pending_batch.contains("self.service_iconify_admission_for(window)?"),
            "late Iconic admission must isolate per-window failures instead of poisoning an already-live compositor or starving the batch"
        );

        let field = guarded_production_needle(format!("iconify: {},", "IconifyCoordinator"));
        let init =
            guarded_production_needle(format!("iconify: {}::default(),", "IconifyCoordinator"));
        for (label, source) in [("x11rb", X11RB_BACKEND_SRC), ("xcb", XCB_BACKEND_SRC)] {
            assert!(
                source.contains(&field) && source.contains(&init),
                "{label} must own and initialize backend-lifetime Iconic coordination"
            );

            let events = impl_body_after(source, "fn compositor_handle_event");
            let observe = events
                .find("self.observe_iconify_event(event)")
                .unwrap_or_else(|| panic!("{label} must observe Iconic lifecycle events"));
            let compositor_gate = events
                .find("let Some(compositor) = self.compositor.as_mut()")
                .unwrap_or_else(|| panic!("{label} must gate live compositor event work"));
            assert!(
                observe < compositor_gate,
                "{label} must acknowledge/retire Iconic state even while compositing is disabled"
            );

            let render = impl_body_after(source, "fn compositor_render_frame");
            let frame = render
                .find("compositor.render_frame(&x11_scene, focused_x11)")
                .unwrap_or_else(|| panic!("{label} must render the X11 scene"));
            let admission = render
                .find("self.service_pending_iconify_admissions();")
                .unwrap_or_else(|| panic!("{label} must retry pending Iconic admission"));
            assert!(
                frame < admission,
                "{label} must retry admission only after the frame can produce a CPU snapshot"
            );

            let toggle = impl_body_after(source, "fn set_compositor_enabled");
            let prepare = toggle
                .find("self.prepare_iconify_compositor_disable()?")
                .unwrap_or_else(|| panic!("{label} must prepare Iconic clients for teardown"));
            let drop_compositor = toggle
                .find("self.compositor.take()")
                .unwrap_or_else(|| panic!("{label} must drop its compositor"));
            assert!(
                prepare < drop_compositor,
                "{label} must complete checked remaps and reservation release before compositor teardown"
            );
        }
    }

    #[test]
    fn retained_recapture_crosses_current_context_before_both_admission_batches() {
        let render = impl_body_after(X11_COMPOSITOR_RENDER_SRC, "pub(crate) fn render_frame");
        let frame_marker = render
            .find("self.renderer_ctx(\"frame: make context current\")")
            .expect("X11 render must have an explicit frame make-current barrier");
        let context_guard = render[..frame_marker]
            .rfind("if !self.context_current")
            .expect("X11 render must guard a non-current frame context");
        let make_current = render[..frame_marker]
            .rfind("self.graphics.make_current()")
            .expect("X11 frame barrier must call make_current");
        let failed_return = render[frame_marker..]
            .find("return false;")
            .map(|offset| frame_marker + offset)
            .expect("failed make-current must return without rendering");
        let mark_current = render[failed_return..]
            .find("self.context_current = true;")
            .map(|offset| failed_return + offset)
            .expect("successful make-current must update context state");
        let recapture = render
            .find("self.service_iconic_snapshot_recaptures_current_context();")
            .expect("X11 render must service retained Iconic recaptures");
        assert!(
            context_guard < make_current
                && make_current < failed_return
                && failed_return < mark_current
                && mark_current < recapture,
            "failed make-current must return with demand intact; retained readback may run only after success"
        );

        let capture = impl_body_after(
            X11_COMPOSITOR_EFFECTS_SRC,
            "pub(super) fn cache_minimized_snapshot_from_texture",
        );
        let guard = capture
            .find("if !self.context_current")
            .expect("thumbnail capture must fail safe when the context is not current");
        let defer = capture
            .find("request_iconic_snapshot_recapture(x11_win)")
            .expect("a non-current thumbnail capture must be deferred");
        let stop = capture
            .find("return false;")
            .expect("a non-current thumbnail capture must stop before GL");
        let gl_capture = capture
            .find("capture_minimized_snapshot_from_texture(")
            .expect("current-context thumbnail capture implementation missing");
        assert!(
            guard < defer && defer < stop && stop < gl_capture,
            "context=false minimize must arm a later render without issuing thumbnail GL work"
        );

        for (label, method) in [
            ("explicit minimize", "pub(super) fn start_genie_animation"),
            (
                "late minimized settlement",
                "pub(super) fn settle_late_minimized_window",
            ),
        ] {
            let body = impl_body_after(X11_COMPOSITOR_EFFECTS_SRC, method);
            assert!(
                body.contains("request_iconic_snapshot_recapture(x11_win)")
                    && !body.contains("cache_minimized_snapshot_from_texture(")
                    && !body.contains("capture_minimized_snapshot_from_texture("),
                "{label} must only retain/arm; render-after-make-current owns thumbnail readback"
            );
        }

        let static_capture = impl_body_after(
            X11_COMPOSITOR_FEATURES_SRC,
            "fn arm_static_minimized_capture",
        );
        let retained_branch = static_capture
            .find("StaticMinimizedCapturePlan::RecaptureRetained =>")
            .expect("static capture must recognize retained recapture demand");
        let import_branch = static_capture[retained_branch..]
            .find("StaticMinimizedCapturePlan::ArmAndImport")
            .map(|offset| retained_branch + offset)
            .expect("retained branch must precede the pixmap-import branch");
        let retained_branch = &static_capture[retained_branch..import_branch];
        assert!(
            retained_branch.contains("self.needs_render = true")
                && !retained_branch.contains("cache_minimized_snapshot_from_texture(")
                && !retained_branch.contains("capture_minimized_snapshot_from_texture("),
            "RecaptureRetained must only schedule the current-context render service"
        );

        for (label, source) in [("x11rb", X11RB_BACKEND_SRC), ("xcb", XCB_BACKEND_SRC)] {
            let transport = impl_body_after(source, "fn compositor_render_frame");
            let frame = transport
                .find("compositor.render_frame(&x11_scene, focused_x11)")
                .unwrap_or_else(|| panic!("{label} must render the shared X11 compositor"));
            let admission = transport
                .find("self.service_pending_iconify_admissions();")
                .unwrap_or_else(|| panic!("{label} must service pending Iconic admission"));
            assert!(
                frame < admission,
                "{label} must reserve/pin/unmap only after current-context recapture returns"
            );
        }

        let reserve = impl_body_after(
            X11_COMPOSITOR_EFFECTS_SRC,
            "pub(crate) fn reserve_iconic_snapshot",
        );
        assert!(reserve.contains("reserve_current_iconic_snapshot("));
        assert!(
            !reserve.contains("service_iconic_snapshot_recaptures")
                && !reserve.contains("cache_minimized_snapshot_from_texture")
                && !reserve.contains("capture_minimized_snapshot_from_texture")
                && !reserve.contains("read_pixels"),
            "WM-facing Iconic reserve must remain a CPU-only transaction"
        );
    }

    #[test]
    fn shared_x11_iconify_bridge_preserves_generation_and_snapshot_ownership() {
        let admission = impl_body_after(
            X11_COMPOSITOR_DELEGATION_SRC,
            "fn service_iconify_admission_for",
        );
        let reserve = admission
            .find("reserve_iconic_snapshot(x11_window)")
            .expect("Iconic admission must reserve a CPU snapshot");
        let unmap = admission
            .find("unmap_managed_window(")
            .expect("Iconic admission must issue a managed unmap");
        let sent = admission
            .find("finish_checked_unmap(")
            .expect("Iconic admission must commit the checked unmap");
        assert!(
            reserve < unmap
                && unmap < sent
                && admission.contains("ManagedUnmapReason::IconifyRetain { generation }")
                && admission
                    .contains("release_iconic_snapshot_reservation(x11_window, generation)"),
            "admission must reserve first, send a generation-fenced checked unmap, and release only on send failure"
        );

        let observe = impl_body_after(X11_COMPOSITOR_DELEGATION_SRC, "fn observe_iconify_event");
        assert!(
            observe.contains("ManagedUnmapReason::IconifyRetain")
                && observe.contains("self.iconify.acknowledge(*window, *generation)")
                && observe.contains("from_configure: false")
                && observe.contains("self.iconify.retire(*window)"),
            "the shared event bridge must fence acknowledgements and retire external withdraw/destroy"
        );

        let cancel = impl_body_after(
            X11_COMPOSITOR_DELEGATION_SRC,
            "fn compositor_cancel_window_iconify",
        );
        let checked_map = cancel
            .find("let map_result = self.window_ops.map_window(window)")
            .expect("physical Iconic cancellation must map first");
        let transaction = cancel
            .find("finish_checked_cancel(")
            .expect("physical Iconic cancellation must use the shared transaction");
        let viewable = cancel
            .find("get_window_attributes(window)")
            .expect("physical Iconic cancellation must confirm viewability");
        assert!(
            checked_map < transaction
                && transaction < viewable
                && cancel.contains(".map_state_viewable")
                && cancel.contains("ViewabilityVerification::ConfirmedNotViewable")
                && cancel.contains("ViewabilityVerification::QueryError")
                && !cancel.contains("get_window_attributes(window)?")
                && !cancel.contains("release_iconic_snapshot_reservation"),
            "normal restore must preserve false versus query-error viewability before removing coordination and keep the sole CPU snapshot pinned"
        );
        let finish_cancel = impl_body_after(X11_ICONIFY_SRC, "pub(crate) fn finish_checked_cancel");
        let verify = finish_cancel
            .find("verify_viewable()")
            .expect("cancel transaction must verify the checked map");
        let confirmed_not_viewable = finish_cancel
            .find("ViewabilityVerification::ConfirmedNotViewable(error) => return Err(error)")
            .expect("confirmed-unmapped cancellation must return without another unmap");
        let query_error = finish_cancel
            .find("ViewabilityVerification::QueryError(error)")
            .expect("an attributes error must retain conservative rollback");
        let rollback = finish_cancel
            .find("rollback_unmap(window, generation)")
            .expect("unknown viewability must reverse the sent map");
        let remove = finish_cancel
            .find("finish_mapped_cancel(window, generation)")
            .expect("only a confirmed map may remove coordinator state");
        assert!(
            verify < confirmed_not_viewable
                && confirmed_not_viewable < query_error
                && query_error < rollback
                && rollback < remove
        );

        let disable = impl_body_after(
            X11_COMPOSITOR_DELEGATION_SRC,
            "fn prepare_iconify_compositor_disable",
        );
        let map = disable
            .find("window_ops.map_window(window)")
            .expect("compositor teardown must checked-map Iconic clients");
        let viewable = disable
            .find("window_ops.get_window_attributes(window)")
            .expect("compositor teardown must confirm ordered viewability");
        let release = disable
            .find("release_iconic_snapshot_reservation(x11_window, generation)")
            .expect("compositor teardown must release reservations");
        assert!(
            disable.contains("prepare_compositor_loss_transaction(")
                && map < viewable
                && viewable < release
                && disable.contains(".map_state_viewable")
                && disable.contains("ViewabilityVerification::ConfirmedNotViewable")
                && disable.contains("ViewabilityVerification::QueryError")
                && !disable.contains("get_window_attributes(window)?")
                && disable.contains("unmap_managed_window(")
                && disable.contains("ManagedUnmapReason::IconifyRetain"),
            "teardown must preserve false versus query-error viewability transactionally before releasing reservations"
        );

        let finish_unmap = impl_body_after(X11_ICONIFY_SRC, "pub(crate) fn finish_checked_unmap");
        assert!(
            finish_unmap.contains("release_failed_reservation()")
                && finish_unmap.contains("return Err(error)")
                && finish_unmap.contains("coordinator.mark_unmap_sent(window, generation)"),
            "failed async unmap must release its pin and remain Awaiting; only success commits UnmapSent"
        );

        let teardown = impl_body_after(
            X11_ICONIFY_SRC,
            "pub(crate) fn prepare_compositor_loss_transaction",
        );
        let map_all = teardown
            .find("map_window(window)")
            .expect("teardown transaction must map each client");
        let rollback = teardown
            .find("rollback_unmap(mapped_window, mapped_generation)")
            .expect("teardown transaction must roll back prior maps");
        let release_all = teardown
            .find("release_reservation(x11_window, generation)")
            .expect("teardown transaction must release pins after mapping");
        let requeue = teardown
            .find("mark_awaiting_after_compositor_loss(window, generation)")
            .expect("teardown transaction must requeue capture admission");
        assert!(
            map_all < rollback && rollback < release_all && release_all < requeue,
            "teardown failure must return through rollback before any pin release or phase mutation"
        );
        assert!(
            teardown.contains("let mut confirmed_viewable")
                && teardown.contains("ViewabilityVerification::ConfirmedNotViewable(error)")
                && teardown.contains("ViewabilityVerification::QueryError(error)"),
            "teardown rollback eligibility must be typed instead of treating an ordered false reply as an attributes query error"
        );
    }

    #[test]
    fn client_messages_resolve_windows_without_allocating_ids() {
        // A ClientMessage carries whatever XID its sender wrote, and a window
        // that never existed never gets the DestroyNotify that evicts it, so
        // interning at translation lets one client grow both id maps without
        // bound. Both transports must resolve, never allocate.
        let allocate = format!("ids.{}", "intern");
        let resolve = format!("ids.{}(", "existing_window");

        let xcb = impl_body_after(XCB_BACKEND_SRC, "fn map_client_message");
        assert!(
            !xcb.contains(&allocate) && xcb.contains(&resolve),
            "xcb ClientMessage translation must only resolve known windows"
        );

        let start = X11RB_BACKEND_SRC
            .find("XEvent::ClientMessage(e) =>")
            .expect("x11rb translates ClientMessage");
        let end = X11RB_BACKEND_SRC[start..]
            .find("XEvent::MappingNotify")
            .map(|offset| start + offset)
            .expect("MappingNotify follows ClientMessage in x11rb's translation");
        let x11rb = &X11RB_BACKEND_SRC[start..end];
        assert!(
            !x11rb.contains(&allocate) && x11rb.contains(&resolve),
            "x11rb ClientMessage translation must only resolve known windows"
        );

        // Neither WM backend hosts visible tray icons, so it must leave
        // ownership to a visible tray rather than swallowing its icons.
        for (label, source, constructor) in [
            (
                "x11rb",
                X11RB_BACKEND_SRC,
                "pub fn new() -> Result<Self, BackendError>",
            ),
            ("xcb", XCB_BACKEND_SRC, "pub fn new() -> XcbResult<Self>"),
        ] {
            let body = impl_body_after(source, constructor);
            assert!(
                !body.contains(".acquire_selection("),
                "{label} must not claim an invisible tray selection"
            );
        }
    }

    // The closing layer's fade gate used to be pinned here, by matching the
    // predicate's spelling in `retire_window` and `render_frame`. Both now ask
    // the single `close_fade_driven`, and the invariant moved to the module
    // that owns it: `x11::compositor::config::tests::
    // every_close_fade_site_asks_the_one_named_predicate` pins all six sites
    // and forbids a seventh from respelling it. It is not a transport-parity
    // question, so it does not belong in this module.

    #[test]
    fn thumbnail_passes_reset_the_sticky_window_uniforms() {
        // The window program's `desat` and ripple uniforms persist across
        // draws; the main pass sets them per window and leaves the last
        // window's values behind. Every pass that draws window textures
        // through that program outside the main pass must reset them before
        // its first draw, or a thumbnail's saturation depends on stacking
        // order — what the readback thumbnail already does.
        for (label, src, function, first_draw) in [
            (
                "capture_window_thumbnail",
                X11_COMPOSITOR_POSTPROCESS_SRC,
                "pub(crate) fn capture_window_thumbnail",
                "self.draw_arrays(",
            ),
            (
                "render_tags_grid_live_cell",
                X11_COMPOSITOR_RENDER_SRC,
                "unsafe fn render_tags_grid_live_cell",
                "for (window, norm) in &live.windows",
            ),
            (
                "paint_system_ui_preview",
                X11_COMPOSITOR_RENDER_SRC,
                "fn paint_system_ui_preview(",
                "self.draw_arrays(",
            ),
            (
                "render_expose",
                X11_COMPOSITOR_EXPOSE_SRC,
                "pub(super) fn render_expose",
                "for (index, miniature) in crate::backend::compositor_common::expose::paint_order(",
            ),
        ] {
            let body = impl_body_after(src, function);
            let draw = body
                .find(first_draw)
                .unwrap_or_else(|| panic!("{label} must draw window textures"));
            if label == "render_expose" {
                // The veil and shelf are not window textures. Require the
                // actual window paint traversal to bind and draw its texture.
                let binding = "self.gl.bind_texture(glow::TEXTURE_2D, Some(wt.gl_texture));";
                let bind = body
                    .find(binding)
                    .expect("Exposé must bind a window texture");
                assert!(
                    draw < bind
                        && body[bind + binding.len()..]
                            .trim_start()
                            .starts_with("self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);"),
                    "Exposé must draw the bound window texture"
                );
            }
            // Modal previews may use a color-corrected program. Its locations
            // belong to that program, so a reset on win_uniforms would be wrong.
            let (locations, bound) = if matches!(
                label,
                "render_tags_grid_live_cell" | "paint_system_ui_preview"
            ) {
                let binding = "let uniforms = self.bind_panel_preview();";
                let bound = body
                    .find(binding)
                    .unwrap_or_else(|| panic!("{label} must bind its preview program"));
                ("uniforms", bound + binding.len())
            } else {
                ("self.win_uniforms", 0)
            };
            for (name, value) in [
                ("desat", "0.0"),
                ("ripple_amplitude", "0.0"),
                ("ripple_progress", "-1.0"),
            ] {
                let needle = format!("uniform_1_f32({locations}.{name}.as_ref(), {value})");
                let reset = body
                    .find(&needle)
                    .unwrap_or_else(|| panic!("{label} must reset `{name}` before drawing"));
                assert!(
                    bound <= reset && reset < draw,
                    "{label} must reset `{name}` before its first window draw"
                );
            }
        }
    }

    #[test]
    fn both_x11_map_transports_are_checked_for_true_deiconify() {
        let macro_call =
            guarded_production_needle(format!("{}!(", "delegate_compositor_capabilities"));
        for (label, source) in [("x11rb", X11RB_BACKEND_SRC), ("xcb", XCB_BACKEND_SRC)] {
            assert!(
                source.contains(&macro_call),
                "{label} must instantiate the shared typed Iconic viewability transaction"
            );
        }

        let x11rb = impl_body_after(X11RB_BACKEND_SRC, "fn map_window");
        assert!(
            x11rb.contains("self.conn.map_window(w)?.check()?")
                && !x11rb.contains("self.conn.map_window(w)?;"),
            "x11rb MapWindow must synchronously check server errors"
        );
        let x11rb_attributes = impl_body_after(X11RB_BACKEND_SRC, "fn get_window_attributes");
        assert!(
            x11rb_attributes.contains("get_window_attributes(w)?.reply()?")
                && x11rb_attributes.contains("map_state == MapState::VIEWABLE"),
            "x11rb must await the same-connection attributes reply and report viewability"
        );

        let xcb = impl_body_after(XCB_BACKEND_SRC, "fn map_window");
        assert!(
            xcb.contains("send_and_check_request(&x::MapWindow"),
            "XCB MapWindow must synchronously check server errors"
        );
        let xcb_attributes = impl_body_after(XCB_BACKEND_SRC, "fn get_window_attributes");
        assert!(
            xcb_attributes.contains("wait_for_reply(cookie)")
                && xcb_attributes.contains("map_state() == x::MapState::Viewable"),
            "XCB must await the same-connection attributes reply and report viewability"
        );
    }

    #[test]
    fn both_x11_window_scans_query_the_selected_backend_root() {
        let x11rb = impl_body_after(X11RB_BACKEND_SRC, "fn scan_windows");
        assert!(
            x11rb.contains("query_tree(self.root_x11)") && !x11rb.contains("setup().roots[0].root"),
            "x11rb QueryTree must use the root selected by DISPLAY's screen number"
        );

        let xcb = impl_body_after(XCB_BACKEND_SRC, "fn scan_windows");
        assert!(
            xcb.contains("QueryTree { window: self.root }")
                || (xcb.contains("QueryTree") && xcb.contains("window: self.root")),
            "XCB QueryTree must use the backend's selected root"
        );
    }

    #[test]
    fn both_x11_event_bridges_retire_only_terminal_state_without_a_compositor() {
        for (label, source) in [("x11rb", X11RB_BACKEND_SRC), ("xcb", XCB_BACKEND_SRC)] {
            let body = impl_body_after(source, "fn compositor_handle_event");
            assert!(
                body.contains("from_configure: false"),
                "{label} configure-unmap must preserve durable minimized desired state"
            );
            let retire = body
                .find("self.compositor_desired.retire_window(*window)")
                .unwrap_or_else(|| panic!("{label} event bridge must retire desired state"));
            let optional_compositor = body
                .find("let Some(compositor) = self.compositor.as_mut()")
                .unwrap_or_else(|| panic!("{label} event bridge must gate live compositor work"));
            assert!(
                retire < optional_compositor,
                "{label} unmap/destroy retirement must run while the compositor is disabled"
            );
        }
    }

    #[test]
    fn xcb_ops_trait_methods_match_x11rb() {
        for (label, x11rb_needle, xcb_needle) in [
            (
                "WindowOps",
                "WindowOps for X11WindowOps",
                "WindowOps for XcbWindowOps",
            ),
            (
                "InputOps",
                "InputOpsTrait for X11InputOps",
                "InputOps for XcbInputOps",
            ),
            (
                "PropertyOps",
                "PropertyOpsTrait for X11PropertyOps",
                "PropertyOps for XcbPropertyOps",
            ),
            (
                "OutputOps",
                "OutputOps for X11OutputOps",
                "OutputOps for XcbOutputOps",
            ),
            ("KeyOps", "KeyOps for X11KeyOps", "KeyOps for XcbKeyOps"),
            (
                "EwmhFacade",
                "EwmhFacade for X11EwmhFacade",
                "EwmhFacade for XcbEwmh",
            ),
            (
                "ColorAllocator",
                "ColorAllocator for X11ColorAllocator",
                "ColorAllocator for XcbColorAllocator",
            ),
            (
                "CursorProvider",
                "CursorProvider for X11CursorProvider",
                "CursorProvider for XcbCursorProvider",
            ),
        ] {
            assert_same_methods(x11rb_needle, xcb_needle, label, &[]);
        }
    }

    #[test]
    fn xcb_atoms_cover_x11rb_wm_atoms() {
        let xcb = xcb_atom_fields();
        // These atoms belong to x11rb's public, reusable tray component.
        // Tray hosting is disabled in both WM backends; XCB removed its
        // private implementation instead of keeping unreachable code.
        let missing: Vec<_> = x11rb_atom_names()
            .into_iter()
            .filter(|atom| {
                !matches!(
                    atom.as_str(),
                    "MANAGER"
                        | "_NET_SYSTEM_TRAY_OPCODE"
                        | "_NET_SYSTEM_TRAY_ORIENTATION"
                        | "_NET_SYSTEM_TRAY_VISUAL"
                        | "_XEMBED"
                        | "_XEMBED_INFO"
                )
            })
            .filter(|atom| !xcb.contains(&x11rb_atom_to_xcb_field(atom)))
            .collect();

        assert!(
            missing.is_empty(),
            "XcbAtoms does not cover x11rb Atoms: {missing:?}"
        );
    }

    #[test]
    fn both_x11_property_backends_use_the_strict_shared_minimized_restore_codec() {
        for (label, source, atom_spelling) in [
            ("x11rb", X11RB_BACKEND_SRC, "_JWM_MINIMIZED_RESTORE_V1"),
            ("xcb", XCB_BACKEND_SRC, "jwm_minimized_restore_v1"),
        ] {
            let get = impl_body_after(source, "fn get_minimized_restore_state");
            assert!(
                get.contains(atom_spelling)
                    && get.contains("MINIMIZED_RESTORE_V1_LONG_LENGTH")
                    && get.contains("decode_minimized_restore_v1")
                    && get.contains("bytes_after")
                    && (get.contains("CARDINAL") || get.contains(".cardinal")),
                "{label} getter must validate the complete CARDINAL reply through the shared V1 codec"
            );

            let set = impl_body_after(source, "fn set_minimized_restore_state");
            assert!(
                set.contains(atom_spelling) && set.contains("encode_minimized_restore_v1"),
                "{label} setter must encode and replace the exact V1 property"
            );

            let clear = impl_body_after(source, "fn clear_minimized_restore_state");
            assert!(
                clear.contains(atom_spelling)
                    && (clear.contains("delete_property") || clear.contains("DeleteProperty")),
                "{label} clearer must delete the exact V1 property"
            );
        }
    }

    #[test]
    fn both_x11_property_backends_use_the_strict_shared_maximized_restore_codec() {
        for (label, source, atom_spelling) in [
            ("x11rb", X11RB_BACKEND_SRC, "_JWM_MAXIMIZE_RESTORE_V1"),
            ("xcb", XCB_BACKEND_SRC, "jwm_maximize_restore_v1"),
        ] {
            let get = impl_body_after(source, "fn get_maximize_restore_state");
            assert!(
                get.contains(atom_spelling)
                    && get.contains("MAXIMIZE_RESTORE_V1_LONG_LENGTH")
                    && get.contains("decode_maximize_restore_v1")
                    && get.contains("bytes_after")
                    && (get.contains("CARDINAL") || get.contains(".cardinal")),
                "{label} getter must validate the complete CARDINAL reply through the shared V1 codec"
            );

            let set = impl_body_after(source, "fn set_maximize_restore_state");
            assert!(
                set.contains(atom_spelling) && set.contains("encode_maximize_restore_v1"),
                "{label} setter must encode and replace the exact V1 property"
            );

            let clear = impl_body_after(source, "fn clear_maximize_restore_state");
            assert!(
                clear.contains(atom_spelling)
                    && (clear.contains("delete_property") || clear.contains("DeleteProperty")),
                "{label} clearer must delete the exact V1 property"
            );
        }
    }

    #[test]
    fn both_x11_property_backends_use_the_strict_shared_floating_restore_codec() {
        for (label, source, atom_spelling) in [
            ("x11rb", X11RB_BACKEND_SRC, "_JWM_FLOATING_V1"),
            ("xcb", XCB_BACKEND_SRC, "jwm_floating_v1"),
        ] {
            let get = impl_body_after(source, "fn get_floating_restore_state");
            assert!(
                get.contains(atom_spelling)
                    && get.contains("FLOATING_RESTORE_V1_LONG_LENGTH")
                    && get.contains("decode_floating_restore_v1")
                    && get.contains("bytes_after")
                    && (get.contains("CARDINAL") || get.contains(".cardinal")),
                "{label} getter must validate the complete CARDINAL reply through the shared V1 codec"
            );

            let set = impl_body_after(source, "fn set_floating_restore_state");
            assert!(
                set.contains(atom_spelling) && set.contains("encode_floating_restore_v1"),
                "{label} setter must encode and replace the exact V1 property"
            );

            let clear = impl_body_after(source, "fn clear_floating_restore_state");
            assert!(
                clear.contains(atom_spelling)
                    && (clear.contains("delete_property") || clear.contains("DeleteProperty")),
                "{label} clearer must delete the exact V1 property"
            );
        }
    }

    #[test]
    fn xcb_wm_state_decoder_accepts_only_a_complete_icccm_property() {
        let expected_type = x::ATOM_ATOM;
        let values = [3, 0];

        assert_eq!(
            decode_wm_state_property(expected_type, expected_type, 32, 2, 0, &values),
            3
        );
        assert_eq!(
            decode_wm_state_property(x::ATOM_CARDINAL, expected_type, 32, 2, 0, &values),
            -1,
            "a mismatched property type is not ICCCM WM_STATE"
        );
        assert_eq!(
            decode_wm_state_property(expected_type, expected_type, 16, 2, 0, &values),
            -1,
            "WM_STATE is a 32-bit property"
        );
        assert_eq!(
            decode_wm_state_property(expected_type, expected_type, 32, 1, 0, &values),
            -1,
            "the X11 reply length must agree with the decoded value"
        );
        assert_eq!(
            decode_wm_state_property(expected_type, expected_type, 32, 2, 4, &values),
            -1,
            "a truncated WM_STATE property cannot prove Iconic state"
        );
        assert_eq!(
            decode_wm_state_property(expected_type, expected_type, 32, 1, 0, &[3]),
            -1,
            "ICCCM WM_STATE contains both state and icon-window fields"
        );
    }

    #[test]
    fn xcb_net_wm_state_decoder_rejects_malformed_or_truncated_lists() {
        let expected_type = x::ATOM_ATOM;
        let target = 0x77;
        let values = [0x22, target];

        assert!(decode_net_wm_state_flag(
            expected_type,
            expected_type,
            32,
            2,
            0,
            &values,
            target,
        ));
        assert!(!decode_net_wm_state_flag(
            expected_type,
            expected_type,
            32,
            2,
            0,
            &values,
            0x99,
        ));
        for (actual_type, format, reply_length, bytes_after) in [
            (x::ATOM_CARDINAL, 32, 2, 0),
            (expected_type, 16, 2, 0),
            (expected_type, 32, 1, 0),
            (expected_type, 32, 2, 4),
        ] {
            assert!(
                !decode_net_wm_state_flag(
                    actual_type,
                    expected_type,
                    format,
                    reply_length,
                    bytes_after,
                    &values,
                    target,
                ),
                "invalid property metadata must not assert an EWMH state"
            );
        }
    }

    #[test]
    fn xcb_iconic_property_reads_propagate_checked_reply_errors() {
        for (method, decoder) in [
            ("fn get_wm_state", "decode_wm_state_property"),
            ("fn has_net_wm_state_flag", "decode_net_wm_state_flag"),
        ] {
            let body = impl_body_after(XCB_BACKEND_SRC, method);
            assert!(
                body.contains("send_request(&x::GetProperty")
                    && body.contains("wait_for_reply(cookie).map_err(xcb_err)?")
                    && body.contains("reply.r#type()")
                    && body.contains("reply.format()")
                    && body.contains("reply.length()")
                    && body.contains("reply.bytes_after()")
                    && body.contains(decoder),
                "XCB {method} must propagate GetProperty reply errors and validate the complete reply"
            );
            assert!(
                !body.contains("get_u32s") && !body.contains("get_atoms("),
                "XCB {method} must not use a helper that converts reply errors to an empty property"
            );
        }
    }

    /// Regression pin: xcb `is_fullscreen` once read `_NET_WM_STATE` through
    /// a lenient helper that checked only the format, so a truncated ATOM
    /// list (`bytes_after > 0`) with FULLSCREEN in its first chunk read as
    /// fullscreen on xcb and as not fullscreen on x11rb. Both transports
    /// must answer through the validating flag query.
    #[test]
    fn xcb_is_fullscreen_answers_through_the_validating_flag_query() {
        let body = impl_body_after(XCB_BACKEND_SRC, "fn is_fullscreen(");
        assert!(
            body.contains("has_net_wm_state_flag(") && body.contains("NetWmState::Fullscreen"),
            "XCB is_fullscreen must answer through has_net_wm_state_flag"
        );
        assert!(
            !body.contains("states(") && !body.contains("get_u32s"),
            "XCB is_fullscreen must not read the state list through a lenient helper"
        );
    }

    #[test]
    fn both_x11_property_backends_acknowledge_iconic_handoff_writes() {
        // A successful handoff mutation must mean that the X server accepted it,
        // not merely that the client library queued it.  Besides surfacing
        // BadWindow/BadAtom, the checked round trip orders any following
        // property read or physical Map/UnmapWindow on the same connection.
        for method in ["fn set_net_wm_state_atoms", "fn set_wm_state"] {
            let body = impl_body_after(X11RB_BACKEND_SRC, method);
            assert!(
                body.contains("change_property32(") && body.contains(".check()?"),
                "x11rb {method} must check its ChangeProperty VoidCookie"
            );
        }
        for method in [
            "fn set_minimized_restore_state",
            "fn clear_minimized_restore_state",
        ] {
            let body = impl_body_after(X11RB_BACKEND_SRC, method);
            assert!(
                body.contains("_JWM_MINIMIZED_RESTORE_V1") && body.contains(".check()?"),
                "x11rb {method} must check its V1 property VoidCookie"
            );
        }

        let change_u32s = impl_body_after(XCB_BACKEND_SRC, "fn change_u32s");
        assert!(
            change_u32s.contains("send_and_check_request(&x::ChangeProperty"),
            "XCB property mutations must keep using checked ChangeProperty requests"
        );
        for method in [
            "fn set_net_wm_state_flag",
            "fn set_wm_state",
            "fn set_minimized_restore_state",
        ] {
            assert!(
                impl_body_after(XCB_BACKEND_SRC, method).contains("change_u32s("),
                "XCB {method} must use the checked ChangeProperty helper"
            );
        }
        let clear = impl_body_after(XCB_BACKEND_SRC, "fn clear_minimized_restore_state");
        assert!(
            clear.contains("send_and_check_request(&x::DeleteProperty"),
            "XCB V1 cleanup must keep using checked DeleteProperty"
        );
    }

    #[test]
    fn both_x11_transports_publish_maximize_in_one_checked_write() {
        // Maximize is published as one read-modify-write of both axes. The
        // read must be checked: an unchecked helper turns a reply error into
        // an empty list, and the REPLACE that follows would wipe every other
        // state the client holds.
        let set_maximized = guarded_production_needle(format!("fn {}", "set_maximized_state"));
        let read_checked =
            guarded_production_needle(format!("{}(", "read_net_wm_state_atoms_checked"));
        let rewrite = guarded_production_needle(format!("{}(", "with_maximize_atoms"));
        let unchecked_read = format!("{}(", "get_atoms");

        let x11rb = impl_body_after(X11RB_BACKEND_SRC, &set_maximized);
        for clause in [
            format!("{}(", "get_net_wm_state_atoms"),
            rewrite.clone(),
            format!("{}(", "set_net_wm_state_atoms"),
        ] {
            assert!(
                x11rb.contains(&clause),
                "x11rb set_maximized_state must use `{clause}`"
            );
        }

        let xcb = impl_body_after(XCB_BACKEND_SRC, &set_maximized);
        for clause in [
            read_checked.clone(),
            rewrite.clone(),
            format!("{}(", "change_u32s"),
        ] {
            assert!(
                xcb.contains(&clause),
                "xcb set_maximized_state must use `{clause}`"
            );
        }
        assert!(
            !xcb.contains(&unchecked_read),
            "xcb set_maximized_state must not read through the error-swallowing helper"
        );

        let reader = impl_body_after(
            XCB_BACKEND_SRC,
            &format!("fn {}", "read_net_wm_state_atoms_checked"),
        );
        for clause in [
            format!("wait_for_reply(cookie).{}(xcb_err)?", "map_err"),
            format!("{}(", "decode_net_wm_state_list"),
        ] {
            assert!(
                reader.contains(&clause),
                "the checked _NET_WM_STATE reader must use `{clause}`"
            );
        }

        let flag = impl_body_after(XCB_BACKEND_SRC, &format!("fn {}", "set_net_wm_state_flag"));
        assert!(
            flag.contains(&read_checked) && !flag.contains(&unchecked_read),
            "xcb set_net_wm_state_flag must read the state list it replaces through the checked reader"
        );
    }

    #[test]
    fn xcb_net_wm_state_list_decoder_accepts_absent_and_rejects_malformed_lists() {
        let expected_type = x::ATOM_ATOM;
        let values = [0x22, 0x77];

        assert_eq!(
            decode_net_wm_state_list(x::ATOM_NONE, expected_type, 0, 0, 0, &[]),
            Some(vec![]),
            "a window without _NET_WM_STATE holds no states"
        );
        // Regression: a CARDINAL-typed _NET_WM_STATE was refused, so on xcb
        // such a window could never be maximized, fullscreened or hidden.
        // A GetProperty for ATOM answers it with its real type, its format,
        // no value and its size in `bytes_after`; x11rb reads it as absent.
        assert_eq!(
            decode_net_wm_state_list(x::ATOM_CARDINAL, expected_type, 32, 0, 8, &[]),
            Some(vec![]),
            "a wrong-typed value is not a state list to preserve"
        );
        assert_eq!(
            decode_net_wm_state_list(expected_type, expected_type, 32, 0, 0, &[]),
            Some(vec![])
        );
        assert_eq!(
            decode_net_wm_state_list(expected_type, expected_type, 32, 2, 0, &values),
            Some(values.to_vec())
        );
        for (actual_type, format, reply_length, bytes_after, label) in [
            (expected_type, 32, 2, 4, "a truncated list"),
            (expected_type, 8, 2, 0, "a byte-format property"),
            (expected_type, 32, 1, 0, "a mismatched reply length"),
        ] {
            assert_eq!(
                decode_net_wm_state_list(
                    actual_type,
                    expected_type,
                    format,
                    reply_length,
                    bytes_after,
                    &values,
                ),
                None,
                "{label} must not be written back as the client's state list"
            );
        }
    }

    #[test]
    fn xcb_pointer_hit_resolves_root_delivered_events_to_the_child_under_the_pointer() {
        let root = 0x100;
        let overlay = 0x900;
        let client = 0x200;

        // A press on a client that does not select ButtonPress reaches the
        // root with `child` naming the client; it is still a client click.
        assert_eq!(
            pointer_hit_window(root, Some(overlay), root, client),
            Some(client)
        );
        assert_eq!(
            pointer_hit_window(root, Some(overlay), overlay, client),
            Some(client)
        );
        assert_eq!(pointer_hit_window(root, None, root, client), Some(client));

        // Over the root itself, or with the overlay as the child, it is
        // background.
        assert_eq!(pointer_hit_window(root, Some(overlay), root, 0), None);
        assert_eq!(pointer_hit_window(root, Some(overlay), overlay, 0), None);
        assert_eq!(pointer_hit_window(root, Some(overlay), root, overlay), None);

        // An event delivered to a client names that client, whatever its
        // own child is.
        assert_eq!(
            pointer_hit_window(root, Some(overlay), client, 0x300),
            Some(client)
        );
        // Without a compositor, the old overlay XID is an ordinary window.
        assert_eq!(pointer_hit_window(root, None, overlay, 0), Some(overlay));
    }

    #[test]
    fn xcb_pointer_events_pass_their_child_to_the_hit_test() {
        // Parity with x11rb's `hit_target_from_pointer_event`: every pointer
        // event arm hands the event's child to the hit test, or a
        // root-delivered click on a client is reported as a root click.
        let hit =
            guarded_production_needle(format!("self.{}(ev.event(), ev.child())", "hit_target"));
        for event in ["ButtonPress", "ButtonRelease", "MotionNotify"] {
            let arm_needle = guarded_production_needle(format!("x::Event::{event}(ev)) =>"));
            let arm = impl_body_after(XCB_BACKEND_SRC, &arm_needle);
            assert!(
                arm.contains(&hit),
                "the xcb {event} mapping must hit-test with `{hit}`"
            );
        }
    }

    #[test]
    fn xcb_randr15_outputs_preserve_connector_identity_after_name_resolution() {
        use super::XcbOutputOps;
        use crate::backend::api::OutputOps;
        use crate::backend::common_define::OutputId;
        use std::sync::Arc;
        use xcb::Xid;

        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = xcb::Connection::connect(Some(x11.name())).unwrap();
        let conn = Arc::new(conn);
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .unwrap()
            .root();
        let version = conn
            .wait_for_reply(conn.send_request(&xcb::randr::QueryVersion {
                major_version: 1,
                minor_version: 5,
            }))
            .unwrap();
        assert!(
            version.major_version() > 1
                || (version.major_version() == 1 && version.minor_version() >= 5),
            "the regression must exercise RandR 1.5, not the CRTC fallback"
        );
        let monitors = conn
            .wait_for_reply(conn.send_request(&xcb::randr::GetMonitors {
                window: root,
                get_active: true,
            }))
            .unwrap();
        let expected: Vec<_> = monitors
            .monitors()
            .filter(|monitor| monitor.width() > 0 && monitor.height() > 0)
            .map(|monitor| {
                let output = *monitor
                    .outputs()
                    .first()
                    .expect("Xvfb's active monitor must have a connector");
                let info = conn
                    .wait_for_reply(conn.send_request(&xcb::randr::GetOutputInfo {
                        output,
                        config_timestamp: 0,
                    }))
                    .unwrap();
                let name = String::from_utf8(info.name().to_vec()).unwrap();
                assert!(
                    !name.is_empty(),
                    "the server must return a real output name"
                );
                (OutputId(output.resource_id() as u64), name)
            })
            .collect();
        assert!(!expected.is_empty(), "the RandR 1.5 path must have outputs");

        let ops = XcbOutputOps::new(Arc::clone(&conn), root, 800, 600);
        // Check the initial producer, its cached result and a fresh query:
        // restart and per-tag persistence consume this same OutputOps API.
        for invalidate in [false, false, true] {
            if invalidate {
                ops.invalidate_output_cache();
                assert!(ops.cached_outputs.lock().unwrap().is_none());
            }
            // Both the first lookup and subsequent hit tests must visit
            // the stored vector. Only the public enumeration owns a copy.
            let storage = ops.with_cached_outputs(|(outputs, _)| outputs.as_ptr());
            let (outputs, authoritative) = ops.enumerate_outputs_with_provenance();
            assert!(
                authoritative,
                "all RandR monitor IDs came from real output replies"
            );
            assert_eq!(outputs.len(), expected.len());
            assert_ne!(outputs.as_ptr(), storage);
            assert_eq!(
                ops.output_at(outputs[0].x, outputs[0].y),
                Some(outputs[0].id)
            );
            let cache = ops.cached_outputs.lock().unwrap();
            assert_eq!(cache.as_ref().unwrap().0.as_ptr(), storage);
            for (id, name) in &expected {
                let output = outputs.iter().find(|output| output.id == *id).unwrap();
                assert_eq!(&output.name, name);
                assert_eq!(&output.identity.connector, name);
                assert_eq!(&output.identity.stable_key, name);
            }
        }
    }

    #[test]
    fn xcb_output_queries_never_send_the_probing_screen_resources_request() {
        // GetScreenResources makes the server re-probe every connector
        // (EDID over DDC) and runs synchronously on the WM thread after every
        // layout-change cache invalidation. x11rb asks for the Current
        // variant everywhere; xcb must too.
        let production = &XCB_BACKEND_SRC[..XCB_BACKEND_SRC.len() - own_test_module().len()];
        let probing = guarded_production_needle(format!("randr::{} {{", "GetScreenResources"));
        let current =
            guarded_production_needle(format!("randr::{}Current {{", "GetScreenResources"));

        assert!(
            production.contains(&current),
            "xcb must still query RandR screen resources"
        );
        for (label, src) in [
            ("xcb backend", production),
            ("xcb compositor protocol", XCB_COMPOSITOR_PROTOCOL_SRC),
        ] {
            assert!(
                !src.contains(&probing),
                "the {label} must send `{current}`, not the probing `{probing}`"
            );
        }
        assert!(
            !X11RB_BACKEND_SRC.contains(&format!("{}(", "randr_get_screen_resources")),
            "x11rb must keep asking for the Current screen resources"
        );
    }

    #[test]
    fn xcb_normal_hints_use_wm_size_hints_type() {
        let start = XCB_BACKEND_SRC
            .find("fn fetch_normal_hints")
            .expect("missing fetch_normal_hints");
        let end = XCB_BACKEND_SRC[start..]
            .find("fn set_window_strut_top")
            .map(|idx| start + idx)
            .expect("missing function after fetch_normal_hints");
        let body = &XCB_BACKEND_SRC[start..end];

        assert!(
            body.contains("self.atoms.wm_normal_hints")
                && body.contains("self.atoms.wm_size_hints"),
            "WM_NORMAL_HINTS must be fetched with property=WM_NORMAL_HINTS and type=WM_SIZE_HINTS"
        );
    }

    #[test]
    fn xcb_destroy_notify_defers_id_cleanup_until_after_dispatch() {
        let start = XCB_BACKEND_SRC
            .find("xcb::Event::X(x::Event::DestroyNotify(ev))")
            .expect("missing DestroyNotify arm");
        let end = XCB_BACKEND_SRC[start..]
            .find("xcb::Event::X(x::Event::ConfigureRequest(ev))")
            .map(|idx| start + idx)
            .expect("missing ConfigureRequest arm after DestroyNotify");
        let destroy_arm = &XCB_BACKEND_SRC[start..end];

        assert!(
            !destroy_arm.contains("remove_id") && !destroy_arm.contains(".remove("),
            "DestroyNotify must keep the X11<->WindowId mapping alive until the event is dispatched"
        );
        assert!(
            {
                let backend_body = impl_body_after(XCB_BACKEND_SRC, "impl XcbBackend");
                backend_body.contains("fn cleanup_destroyed_window")
                    && backend_body.contains("self.ids.remove_id(win)")
            },
            "destroyed XCB window ids must be cleaned after event dispatch"
        );
    }

    #[test]
    fn x11rb_destroy_notify_defers_id_cleanup_until_after_dispatch() {
        let start = X11RB_BACKEND_SRC
            .find("XEvent::DestroyNotify(e)")
            .expect("missing x11rb DestroyNotify arm");
        let end = X11RB_BACKEND_SRC[start..]
            .find("XEvent::ConfigureNotify(e)")
            .map(|idx| start + idx)
            .expect("missing x11rb ConfigureNotify arm after DestroyNotify");
        let destroy_arm = &X11RB_BACKEND_SRC[start..end];

        assert!(
            !destroy_arm.contains("remove_x11") && !destroy_arm.contains("remove_id"),
            "DestroyNotify must keep the X11<->WindowId mapping alive until dispatch"
        );

        let backend_body = impl_body_after(X11RB_BACKEND_SRC, "impl X11rbBackend");
        assert!(
            backend_body.contains("fn cleanup_destroyed_window")
                && backend_body.contains("self.ids.remove_x11(x11)"),
            "x11rb backend must provide deferred destroyed-id cleanup"
        );
        assert!(
            X11RB_BACKEND_SRC.contains("data.backend.compositor_handle_event(&event)")
                && X11RB_BACKEND_SRC
                    .contains("data.backend.cleanup_destroyed_window(destroyed_window)"),
            "x11rb must clean destroyed ids only after compositor and event dispatch"
        );
    }

    #[test]
    fn both_x11_transports_classify_managed_unmaps_before_dispatch() {
        let x11rb_unmap = impl_body_after(X11RB_BACKEND_SRC, "fn unmap_managed_window");
        assert!(
            x11rb_unmap.contains("sequence_number()")
                && x11rb_unmap.contains("cookie.check()")
                && x11rb_unmap.contains(".record(w, sequence, reason)"),
            "x11rb must record the checked UnmapWindow cookie sequence and caller reason"
        );
        let x11rb_admission = x11rb_unmap
            .find(".ensure_capacity(w)")
            .expect("x11rb must admit managed unmaps before sending them");
        let x11rb_send = x11rb_unmap
            .find("self.conn.unmap_window(w)")
            .expect("x11rb must send UnmapWindow after admission");
        let x11rb_record = x11rb_unmap
            .find(".record(w, sequence, reason)")
            .expect("x11rb must record the checked request");
        assert!(
            x11rb_unmap.contains("let mut managed_unmaps = self.managed_unmaps.lock_safe()")
                && x11rb_admission < x11rb_send
                && x11rb_send < x11rb_record,
            "x11rb must hold one tracker lock across admission, send, and record"
        );

        let xcb_unmap = impl_body_after(XCB_BACKEND_SRC, "fn unmap_managed_window");
        assert!(
            xcb_unmap.contains("cookie.sequence()")
                && xcb_unmap.contains("check_request(cookie)")
                && xcb_unmap.contains(".record(window.resource_id(), sequence, reason)"),
            "XCB must record the checked UnmapWindow cookie sequence and caller reason"
        );
        let xcb_admission = xcb_unmap
            .find(".ensure_capacity(window.resource_id())")
            .expect("XCB must admit managed unmaps before sending them");
        let xcb_send = xcb_unmap
            .find("self.conn.send_request_checked(&x::UnmapWindow")
            .expect("XCB must send UnmapWindow after admission");
        let xcb_record = xcb_unmap
            .find(".record(window.resource_id(), sequence, reason)")
            .expect("XCB must record the checked request");
        assert!(
            xcb_unmap.contains("let mut managed_unmaps = self.managed_unmaps.lock_safe()")
                && xcb_admission < xcb_send
                && xcb_send < xcb_record,
            "XCB must hold one tracker lock across admission, send, and record"
        );

        for (label, source, unmap_start, destroy_start) in [
            (
                "x11rb",
                X11RB_BACKEND_SRC,
                "XEvent::UnmapNotify(e)",
                "XEvent::DestroyNotify(e)",
            ),
            (
                "xcb",
                XCB_BACKEND_SRC,
                "xcb::Event::X(x::Event::UnmapNotify(ev))",
                "xcb::Event::X(x::Event::DestroyNotify(ev))",
            ),
        ] {
            let unmap_pos = source.find(unmap_start).expect("missing UnmapNotify arm");
            let destroy_pos = source[unmap_pos..]
                .find(destroy_start)
                .map(|offset| unmap_pos + offset)
                .expect("missing following DestroyNotify arm");
            let unmap_arm = &source[unmap_pos..destroy_pos];
            assert!(
                unmap_arm.contains("managed_unmaps")
                    && unmap_arm.contains(".classify(")
                    && unmap_arm.contains("response_type")
                    && unmap_arm.contains("from_configure")
                    && unmap_arm.contains("ManagedUnmapDisposition::ManagerOwned(reason)")
                    && unmap_arm.contains("BackendEvent::WindowManagerUnmapped")
                    && unmap_arm.contains("reason,")
                    && unmap_arm.contains("ManagedUnmapDisposition::ManagerDuplicate => None"),
                "{label} must classify complete raw metadata, preserve either managed-unmap reason, and suppress the second delivery"
            );

            let destroy_tail = &source[destroy_pos..];
            let destroy_end = destroy_tail
                .find("ConfigureNotify")
                .or_else(|| destroy_tail.find("ConfigureRequest"))
                .expect("missing event arm after DestroyNotify");
            let destroy_arm = &destroy_tail[..destroy_end];
            assert!(
                destroy_arm.contains("managed_unmaps") && destroy_arm.contains(".clear("),
                "{label} DestroyNotify must invalidate managed-unmap markers"
            );
            assert!(
                !destroy_arm.contains("remove_x11") && !destroy_arm.contains("remove_id"),
                "{label} must retain the XID mapping until compositor/JWM dispatch"
            );
        }
    }

    #[test]
    fn xcb_event_dispatch_coalesces_motion_and_configure_notify() {
        let body = impl_body_after(XCB_BACKEND_SRC, "impl XcbLoopData<'_>");

        assert!(
            body.contains("pending_motion: &mut Option<BackendEvent>")
                && body.contains("pending_configure: &mut Option<BackendEvent>")
                && body.contains("BackendEvent::MotionNotify")
                && body.contains("BackendEvent::WindowConfigured"),
            "XCB dispatch should coalesce high-frequency motion and configure events"
        );
        assert!(
            body.contains("fn flush_pending_motion") && body.contains("fn flush_pending_configure"),
            "XCB dispatch must flush coalesced event types explicitly"
        );
        assert!(
            body.contains("self.backend.compositor_handle_event(&event)")
                && body.contains("self.deliver_backend_event_after_compositor(event, context)"),
            "every raw ConfigureNotify must reach the compositor before WM-side coalescing"
        );
    }

    #[test]
    fn both_x11_event_sources_wake_for_client_library_queues_before_sleep() {
        let x11rb_source =
            impl_body_after(X11RB_BACKEND_SRC, "impl EventSource for X11EventSource");
        assert!(
            x11rb_source.contains("const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true")
                && x11rb_source.contains("fn before_sleep")
                && x11rb_source.contains("prefetch_before_sleep()")
                && x11rb_source.contains("Readiness::EMPTY")
                && x11rb_source.contains("self.wake_token"),
            "x11rb must synthesize a calloop readiness event when its userspace queue is non-empty"
        );

        let x11rb_poll = impl_body_after(X11RB_BACKEND_SRC, "fn poll_event");
        assert!(
            x11rb_poll.contains("self.pending.pop_front()")
                && x11rb_poll.contains("poll_mapped_event_with_budget"),
            "x11rb must preserve pending order and use bounded raw polling"
        );
        let x11rb_bounded_poll =
            impl_body_after(X11RB_BACKEND_SRC, "fn poll_mapped_event_with_budget");
        assert!(
            x11rb_bounded_poll.contains("while *raw_attempts_remaining > 0")
                && x11rb_bounded_poll.contains("X11RawPoll::Ignored")
                && x11rb_bounded_poll.contains("X11BoundedPoll::BudgetExhausted"),
            "x11rb ignored raw events must consume a finite fairness budget"
        );
        let x11rb_prefetch = impl_body_after(X11RB_BACKEND_SRC, "fn prefetch_with_budget");
        assert!(
            x11rb_prefetch.contains("self.pending.push_front(event)")
                && x11rb_prefetch.contains("X11BoundedPoll::BudgetExhausted => Ok(true)"),
            "x11rb must preserve two-atom ordering and synthesize a continuation after raw-budget exhaustion"
        );
        let x11rb_process = impl_body_after(X11RB_BACKEND_SRC, "fn process_events");
        assert!(
            x11rb_process.contains("for _ in 0..X11_EVENT_DISPATCH_LIMIT")
                && x11rb_process.contains("raw_attempts_remaining"),
            "x11rb mapped-event dispatch must also be bounded"
        );

        let xcb_source = impl_body_after(XCB_BACKEND_SRC, "impl EventSource for XcbEventSource");
        assert!(
            xcb_source.contains("const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true")
                && xcb_source.contains("fn before_sleep")
                && xcb_source.contains("prefetch_queued_before_sleep()")
                && xcb_source.contains("Readiness::EMPTY")
                && xcb_source.contains("self.wake_token"),
            "XCB must synthesize a calloop readiness event when libxcb's queue is non-empty"
        );
        let xcb_prefetch = impl_body_after(XCB_BACKEND_SRC, "fn prefetch_queued_with_budget");
        assert!(
            xcb_prefetch.contains("self.conn.poll_for_queued_event()")
                && xcb_prefetch.contains("self.prefetched.push(event)"),
            "XCB before_sleep must poll and preserve events already buffered by libxcb"
        );
        let xcb_process = impl_body_after(XCB_BACKEND_SRC, "fn process_events");
        assert!(
            xcb_process.contains("collect_xcb_event_batch(")
                && xcb_process.contains("&mut self.prefetched")
                && xcb_process.contains("callback(XcbSourceEvent::Events(events), &mut ())"),
            "XCB dispatch must use the bounded batch while preserving its callback contract"
        );
        // Split the contract string so this assertion cannot satisfy itself
        // through include_str! when the production constructor is removed.
        let queue_aware_ctor = [
            ".insert_source(XcbEvent",
            "Source::new(self.conn.clone(),self.pointer_drain.clone(),self.root.resource_id(),)",
        ]
        .concat();
        let source = XCB_BACKEND_SRC.split_whitespace().collect::<String>();
        assert!(
            source.matches(&queue_aware_ctor).count() == 1,
            "the XCB backend must use its queue-aware source instead of a raw-fd-only Generic source"
        );
    }

    #[test]
    fn xcb_event_batches_bound_continuous_events_and_retryable_errors() {
        let mut prefetched = vec![0_usize];
        let mut poll_attempts = 0_usize;
        let batch: Vec<usize> = collect_xcb_event_batch(
            &mut prefetched,
            || {
                poll_attempts += 1;
                if poll_attempts.is_multiple_of(5) {
                    XcbBatchPoll::<usize, ()>::Skipped
                } else {
                    XcbBatchPoll::<usize, ()>::Event(poll_attempts)
                }
            },
            |_| None,
        )
        .expect("the synthetic poll stream has no fatal error");

        assert_eq!(poll_attempts, XCB_EVENT_BATCH_LIMIT - 1);
        assert!(batch.len() <= XCB_EVENT_BATCH_LIMIT);
        assert_eq!(batch.first(), Some(&0));
        assert!(prefetched.is_empty());
    }

    #[test]
    fn xcb_event_batches_preserve_prefetched_overflow_for_the_next_wakeup() {
        let mut prefetched = (0..XCB_EVENT_BATCH_LIMIT + 3).collect::<Vec<_>>();
        let mut poll_attempts = 0_usize;
        let batch: Vec<usize> = collect_xcb_event_batch(
            &mut prefetched,
            || {
                poll_attempts += 1;
                XcbBatchPoll::<usize, ()>::Empty
            },
            |_| None,
        )
        .expect("the synthetic poll stream has no fatal error");

        assert_eq!(batch, (0..XCB_EVENT_BATCH_LIMIT).collect::<Vec<_>>());
        assert_eq!(
            prefetched,
            vec![
                XCB_EVENT_BATCH_LIMIT,
                XCB_EVENT_BATCH_LIMIT + 1,
                XCB_EVENT_BATCH_LIMIT + 2
            ]
        );
        assert_eq!(poll_attempts, 0);
    }

    #[test]
    fn xcb_configure_coalescing_preserves_every_backing_transition() {
        let window = WindowId::from_raw(7);
        let configured = |width| BackendEvent::WindowConfigured {
            window,
            x: 10,
            y: 20,
            width,
            height: 600,
            border_width: 0,
        };
        let mut pending = None;
        let mut compositor_widths = Vec::new();

        for width in [800, 900, 800] {
            let flushed =
                observe_and_coalesce_configure(&mut pending, configured(width), |event| {
                    let BackendEvent::WindowConfigured { width, .. } = event else {
                        unreachable!();
                    };
                    compositor_widths.push(*width);
                });
            assert!(
                flushed.is_none(),
                "same-window ConfigureNotify should stay coalesced for the WM"
            );
        }

        assert_eq!(compositor_widths, [800, 900, 800]);
        assert!(matches!(
            pending,
            Some(BackendEvent::WindowConfigured { width: 800, .. })
        ));
    }

    #[test]
    fn xcb_button_grabs_share_cached_numlock_mask() {
        let new_body = impl_body_after(XCB_BACKEND_SRC, "pub fn new() -> XcbResult<Self>");
        assert!(
            new_body.contains("let numlock_mask = Arc::new(RwLock::new(None))")
                && new_body.contains("numlock_mask.clone()"),
            "XCB window and key ops should share one lazy NumLock cache"
        );

        let window_ops_struct_start = XCB_BACKEND_SRC
            .find("struct XcbWindowOps")
            .expect("missing XcbWindowOps struct");
        let window_ops_struct_end = XCB_BACKEND_SRC[window_ops_struct_start..]
            .find("impl XcbWindowOps")
            .map(|idx| window_ops_struct_start + idx)
            .expect("missing impl XcbWindowOps after struct");
        let window_ops_struct = &XCB_BACKEND_SRC[window_ops_struct_start..window_ops_struct_end];
        let window_ops_impl = impl_body_after(XCB_BACKEND_SRC, "impl XcbWindowOps");
        let trait_impl = impl_body_after(XCB_BACKEND_SRC, "impl WindowOps for XcbWindowOps");
        assert!(
            window_ops_struct.contains("numlock_mask: Arc<RwLock<Option<x::ModMask>>>")
                && window_ops_impl.contains("fn store_numlock_mask")
                && trait_impl.contains("let numlock = self.numlock_mask();"),
            "XCB button grabs should use the cached NumLock mask"
        );

        let key_ops_struct_start = XCB_BACKEND_SRC
            .find("struct XcbKeyOps")
            .expect("missing XcbKeyOps struct");
        let key_ops_struct_end = XCB_BACKEND_SRC[key_ops_struct_start..]
            .find("impl XcbKeyOps")
            .map(|idx| key_ops_struct_start + idx)
            .expect("missing impl XcbKeyOps after struct");
        let key_ops_struct = &XCB_BACKEND_SRC[key_ops_struct_start..key_ops_struct_end];
        let key_ops_trait_impl = impl_body_after(XCB_BACKEND_SRC, "impl KeyOps for XcbKeyOps");
        assert!(
            key_ops_struct.contains("numlock_mask: Arc<RwLock<Option<x::ModMask>>>")
                && key_ops_trait_impl.contains("*self.numlock_mask.write().unwrap() = None"),
            "MappingNotify cache clears should invalidate the shared NumLock mask"
        );
    }

    #[test]
    fn xcb_key_grabs_avoid_per_binding_keycode_vec() {
        let key_ops_impl = impl_body_after(XCB_BACKEND_SRC, "impl XcbKeyOps");
        let grab_keys_body = impl_body_after(key_ops_impl, "fn resolve_key_grabs");

        assert!(
            !grab_keys_body.contains("collect::<Vec"),
            "grab_keys should stream cached keycodes instead of allocating a Vec per binding"
        );
        assert!(
            grab_keys_body.contains("let combos = lock_modifier_combinations")
                && grab_keys_body.contains("keymap.primary_keysym_to_keycodes.get(&keysym)")
                && !grab_keys_body.contains("keycode_to_keysym.iter()"),
            "grab_keys should compute modifier combos once per binding and use the cached primary keysym index"
        );

        assert!(
            key_ops_impl.contains("primary_keysym_to_keycodes")
                && key_ops_impl.contains(".entry(primary)"),
            "XCB keymap should precompute a primary-keysym index to match x11rb grab semantics"
        );
    }

    #[test]
    fn xcb_keymap_cache_uses_arc_not_hashmap_clone() {
        let key_ops_struct_start = XCB_BACKEND_SRC
            .find("struct XcbKeyOps")
            .expect("missing XcbKeyOps struct");
        let key_ops_struct_end = XCB_BACKEND_SRC[key_ops_struct_start..]
            .find("impl XcbKeyOps")
            .map(|idx| key_ops_struct_start + idx)
            .expect("missing impl XcbKeyOps after struct");
        let key_ops_struct = &XCB_BACKEND_SRC[key_ops_struct_start..key_ops_struct_end];
        let key_ops_impl = impl_body_after(XCB_BACKEND_SRC, "impl XcbKeyOps");

        assert!(
            key_ops_struct.contains("keymap: RwLock<Option<Arc<XcbKeymap>>>"),
            "cached XCB keymap should be Arc-backed to avoid cloning HashMaps"
        );
        assert!(
            key_ops_impl.contains("fn load_keymap(&self) -> XcbResult<Arc<XcbKeymap>>")
                && key_ops_impl.contains("let map = Arc::new(XcbKeymap"),
            "load_keymap should clone an Arc on cache hits and store Arc<XcbKeymap>"
        );
    }

    #[test]
    fn xcb_numlock_detection_avoids_temporary_keycode_vectors() {
        let window_ops_impl = impl_body_after(XCB_BACKEND_SRC, "impl XcbWindowOps");
        let window_detect_start = window_ops_impl
            .find("fn detect_numlock_mask")
            .expect("missing XcbWindowOps detect_numlock_mask");
        let window_detect_end = window_ops_impl[window_detect_start..]
            .find("fn numlock_mask")
            .map(|idx| window_detect_start + idx)
            .expect("missing numlock_mask after window detect_numlock_mask");
        let window_detect_body = &window_ops_impl[window_detect_start..window_detect_end];

        assert!(
            !window_detect_body.contains("Vec::new()") && !window_detect_body.contains(".push("),
            "window-side NumLock detection should borrow keyboard mapping instead of collecting keycodes"
        );
        assert!(
            window_detect_body.contains("let keysyms_per_keycode")
                && window_detect_body.contains("let mut numlock_keycodes = [false; 256]")
                && window_detect_body.contains("numlock_keycodes[code as usize]"),
            "window-side NumLock detection should build a stack keycode table for modifier lookups"
        );

        let key_ops_impl = impl_body_after(XCB_BACKEND_SRC, "impl XcbKeyOps");
        let key_detect_start = key_ops_impl
            .find("fn detect_numlock_mask")
            .expect("missing XcbKeyOps detect_numlock_mask");
        let key_detect_body = &key_ops_impl[key_detect_start..];

        assert!(
            !key_detect_body.contains(".cloned().unwrap_or_default()"),
            "key-side NumLock detection should borrow cached keycode lists"
        );
        assert!(
            key_detect_body.contains("let Some(numlock_keys)")
                && key_detect_body.contains("keymap.keysym_to_keycodes.get(&0xff7f)"),
            "key-side NumLock detection should read NumLock keycodes directly from the cached keymap"
        );
    }

    #[test]
    fn xcb_and_x11rb_compositor_render_paths_share_lazy_tracking() {
        let xcb_backend_impl = impl_body_after(XCB_BACKEND_SRC, "impl Backend for XcbBackend");
        let xcb_render_start = xcb_backend_impl
            .find("fn compositor_render_frame")
            .expect("missing xcb compositor_render_frame");
        let xcb_after_signature = xcb_render_start + "fn compositor_render_frame".len();
        let xcb_render_end = xcb_backend_impl[xcb_after_signature..]
            .find("\n    fn ")
            .map(|idx| xcb_after_signature + idx)
            .expect("missing xcb function after compositor_render_frame");
        let xcb_render_body = &xcb_backend_impl[xcb_render_start..xcb_render_end];

        let x11rb_backend_impl =
            impl_body_after(X11RB_BACKEND_SRC, "impl Backend for X11rbBackend");
        let x11rb_render_start = x11rb_backend_impl
            .find("fn compositor_render_frame")
            .expect("missing x11rb compositor_render_frame");
        let x11rb_after_signature = x11rb_render_start + "fn compositor_render_frame".len();
        let x11rb_render_end = x11rb_backend_impl[x11rb_after_signature..]
            .find("\n    fn ")
            .map(|idx| x11rb_after_signature + idx)
            .expect("missing x11rb function after compositor_render_frame");
        let x11rb_render_body = &x11rb_backend_impl[x11rb_render_start..x11rb_render_end];

        assert!(
            xcb_render_body.contains("x11_scene.reserve(scene.len())")
                && x11rb_render_body.contains("x11_scene.reserve(scene.len())"),
            "XCB and x11rb compositor scene conversion should pre-reserve scratch capacity"
        );
        assert!(
            xcb_render_body.contains("ensure_scene_windows_tracked(&x11_scene")
                && x11rb_render_body.contains("ensure_scene_windows_tracked(&x11_scene"),
            "XCB and x11rb compositor render paths should share lazy tracking logic"
        );

        let render_impl = impl_body_after(
            X11_COMPOSITOR_RENDER_SRC,
            "impl<C: CompositorConnection> Compositor<C>",
        );
        assert!(
            render_impl.contains("fn ensure_scene_windows_tracked")
                && render_impl.contains("scratch_scene_info")
                && render_impl.contains("scene_info.reserve(scene.len())")
                && render_impl.contains("blur_dirty_wins.reserve(scene.len())")
                && render_impl.contains("blur_dirty_wins.sort_unstable()")
                && render_impl.contains("blur_dirty_wins.binary_search(&win).is_ok()")
                && render_impl.contains("tfp_order.reserve(scene.len())"),
            "shared X11 compositor render scratch buffers should reserve scene-sized capacity"
        );
        assert!(
            render_impl.contains("let periodic_60_frame = self.frame_stats.frame_count % 60 == 0")
                && render_impl.contains("if self.shader_hot_reload_enabled && periodic_60_frame")
                && render_impl.contains("if periodic_60_frame"),
            "shared X11 compositor render path should compute periodic frame checks once"
        );
        assert!(
            render_impl.contains("let mut has_dirty = pixmap_refresh_ready")
                && render_impl.contains("let mut needs_native_texture_sync = pixmap_refresh_ready")
                && render_impl.contains("if needs_native_texture_sync && !pixmaps_native_synced",)
                && !render_impl.contains("tfp_order.iter().any")
                && render_impl.contains("self.dirty_region_tracker.mark_dirty(dirty_rect)")
                && render_impl
                    .matches("dirty_region_tracker.mark_dirty")
                    .count()
                    == 1,
            "shared X11 compositor render path should combine dirty detection and dirty-rect marking"
        );
        assert!(
            render_impl.contains(
                "let mut damage_wakeup = std::mem::take(&mut self.damage_render_pending)"
            ) && render_impl
                .contains("damage_wakeup |= std::mem::take(&mut self.damage_render_pending)")
                && render_impl.contains("has_dirty |= damage_wakeup")
                && !render_impl
                    .contains("explicit_render |= std::mem::take(&mut self.damage_render_pending)")
                && render_impl.contains("partial_redraw_buffer_age()")
                && render_impl.contains("buffer_age_damage_history")
                && render_impl.contains("set_damage_region(&[")
                && render_impl.contains("intersect_gl_scissors(monitor_scissor, damage_scissor)")
                && X11_COMPOSITOR_TFP_SRC.contains("self.damage_render_pending = true"),
            "shared X11 compositor should keep damage wakeups incremental and repair recycled EGL buffers"
        );
        let partial_update = render_impl
            .find("set_damage_region(&[")
            .expect("missing EGL partial-update submission");
        let first_clear = render_impl
            .find("// Clear")
            .expect("missing first framebuffer clear");
        assert!(
            partial_update < first_clear,
            "EGL buffer damage must be submitted before the first drawing command"
        );
        let tfp_order_start = render_impl
            .find("Build priority-ordered window list")
            .expect("missing TFP order block");
        let tfp_order_end = render_impl[tfp_order_start..]
            .find("let mut tfp_budget_exhausted")
            .map(|idx| tfp_order_start + idx)
            .expect("missing TFP budget marker after order block");
        let tfp_order_body = &render_impl[tfp_order_start..tfp_order_end];
        assert!(
            tfp_order_body.contains("let mut focused_in_scene = false")
                && !tfp_order_body.contains("scene.iter().any"),
            "TFP update ordering should avoid an extra scene scan for the focused window"
        );

        let diagnostics_start = render_impl
            .find("Track render diagnostics only when debug logging is enabled")
            .expect("missing render diagnostics comment");
        let diagnostics_end = render_impl[diagnostics_start..]
            .find("Phase 2.3: Direct scanout check")
            .map(|idx| diagnostics_start + idx)
            .expect("missing direct scanout marker after diagnostics");
        let diagnostics_body = &render_impl[diagnostics_start..diagnostics_end];
        assert!(
            diagnostics_body.contains("if log::log_enabled!(log::Level::Debug)")
                && diagnostics_body.contains("observe_render_attempt(bench_frame_start)")
                && diagnostics_body.find("if log::log_enabled!(log::Level::Debug)")
                    < diagnostics_body.find("observe_render_attempt")
                && !diagnostics_body.contains("log::info!(")
                && !diagnostics_body.contains("SystemTime::now")
                && !diagnostics_body.contains("fetch_add("),
            "render diagnostics counters should stay behind the debug-log guard"
        );

        let compositor_struct_start = X11_COMPOSITOR_MOD_SRC
            .find("pub(crate) struct Compositor<C>")
            .expect("missing Compositor struct");
        let compositor_struct_end = X11_COMPOSITOR_MOD_SRC[compositor_struct_start..]
            .find("impl<C: CompositorConnection> Drop for Compositor<C>")
            .map(|idx| compositor_struct_start + idx)
            .expect("missing Compositor impl after struct");
        let compositor_struct =
            &X11_COMPOSITOR_MOD_SRC[compositor_struct_start..compositor_struct_end];
        let init_impl = impl_body_after(
            X11_COMPOSITOR_INIT_SRC,
            "impl<C: CompositorConnection> Compositor<C>",
        );
        let tfp_impl = impl_body_after(
            X11_COMPOSITOR_TFP_SRC,
            "impl<C: CompositorConnection> Compositor<C>",
        );
        let refresh_pixmaps_impl =
            impl_body_after(X11_COMPOSITOR_TFP_SRC, "pub(super) fn refresh_pixmaps");
        assert!(
            compositor_struct.contains("scratch_refresh_wins: Vec<u32>")
                && compositor_struct.contains("scratch_new_pixmaps: Vec<(u32, u32)>")
                && init_impl.contains("scratch_refresh_wins: Vec::new()")
                && init_impl.contains("scratch_new_pixmaps: Vec::new()"),
            "X11 compositor should own reusable scratch buffers for pixmap refresh batches"
        );
        assert!(
            tfp_impl.contains("std::mem::take(&mut self.scratch_refresh_wins)")
                && tfp_impl.contains("std::mem::take(&mut self.scratch_new_pixmaps)")
                && tfp_impl.contains("new_pixmaps.drain(..)")
                && tfp_impl.contains("self.scratch_refresh_wins = refresh_wins")
                && tfp_impl.contains("self.scratch_new_pixmaps = new_pixmaps"),
            "refresh_pixmaps should reuse compositor scratch Vecs"
        );
        assert!(
            tfp_impl.matches("get_window_visual_and_depth").count() == 1
                && tfp_impl.matches("get_window_depth").count() == 1
                && tfp_impl.contains("wt.visual")
                && tfp_impl.contains("wt.depth")
                && !tfp_impl.contains("get_window_visual(x11_win)"),
            "window format should be queried once and reused across pixmap refreshes"
        );
        assert!(
            refresh_pixmaps_impl.contains("self.create_window_gl_texture()")
                && refresh_pixmaps_impl.contains("std::mem::replace(&mut wt.gl_texture, texture)")
                && refresh_pixmaps_impl.contains("wt.binding.replace(binding)")
                && refresh_pixmaps_impl.contains("std::mem::replace(&mut wt.pixmap, pixmap)")
                && refresh_pixmaps_impl.find("std::mem::replace(&mut wt.gl_texture, texture)")
                    < refresh_pixmaps_impl.find("release_pixmap_binding"),
            "resize refresh must commit a complete candidate before releasing the old import"
        );
        assert!(
            !compositor_struct.contains("gpu_fence_sync_mgr")
                && !init_impl.contains("GPUFenceSyncManager::new()")
                && !render_impl.contains("register_fence")
                && !render_impl.contains("cleanup_old_fences")
                && !render_impl.contains("pending_fence")
                && !tfp_impl.contains("pending_fence"),
            "rendering should not create unconsumed per-window GPU fences"
        );
        let platform_impl = impl_body_after(X11_COMPOSITOR_GLX_SRC, "impl GlxPlatform");
        assert!(
            !platform_impl.contains("let attrs: Vec<i32> = vec!")
                && platform_impl.contains("let attrs = ["),
            "GLX pixmap attributes should use stack arrays instead of heap Vecs"
        );
    }
}

#[cfg(test)]
mod output_refresh_tests {
    use super::XcbOutputOps;
    use xcb::randr::{ModeFlag, ModeInfo};

    #[test]
    fn randr_refresh_uses_scan_flags_not_sync_polarity() {
        for (mode_flags, expected) in [
            (ModeFlag::HSYNC_POSITIVE | ModeFlag::VSYNC_POSITIVE, 60_000),
            (ModeFlag::HSYNC_NEGATIVE | ModeFlag::VSYNC_NEGATIVE, 60_000),
            (ModeFlag::INTERLACE, 120_000),
            (ModeFlag::DOUBLE_SCAN, 30_000),
        ] {
            let mode = ModeInfo {
                id: 1,
                width: 1920,
                height: 1080,
                dot_clock: 148_500_000,
                hsync_start: 2008,
                hsync_end: 2052,
                htotal: 2200,
                hskew: 0,
                vsync_start: 1084,
                vsync_end: 1089,
                vtotal: 1125,
                name_len: 0,
                mode_flags,
            };
            assert_eq!(XcbOutputOps::calc_refresh_mhz(&mode), expected);
        }
    }
}

#[cfg(test)]
mod edid_format_tests {
    use super::*;
    use xcb::Reply;

    fn reply(format: u8, bytes_after: u32) -> xcb::randr::GetOutputPropertyReply {
        // SAFETY: an aligned calloc-owned, complete 32+128 byte reply matching
        // libxcb's native-endian layout; Reply::drop frees it once.
        unsafe {
            let raw = libc::calloc(1, 160).cast::<u8>();
            assert!(!raw.is_null());
            *raw = 1;
            *raw.add(1) = format;
            raw.add(4).cast::<u32>().write(32);
            raw.add(12).cast::<u32>().write(bytes_after);
            raw.add(16)
                .cast::<u32>()
                .write(128 / (u32::from(format) / 8));
            xcb::randr::GetOutputPropertyReply::from_raw(raw)
        }
    }

    #[test]
    fn edid_property_format_is_checked_before_typed_access() {
        assert_eq!(xcb_edid_bytes(&reply(8, 0)).unwrap().len(), 128);
        assert!(xcb_edid_bytes(&reply(8, 4)).is_none());
        assert!(xcb_edid_bytes(&reply(16, 0)).is_none());
        assert!(xcb_edid_bytes(&reply(32, 0)).is_none());
    }
}

#[cfg(test)]
mod root_wallpaper_ownership_tests {
    use super::*;

    #[test]
    fn native_root_wallpaper_does_not_kill_unproven_property_owners() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = xcb::Connection::connect(Some(x11.name())).unwrap();
        let (foreign, _) = xcb::Connection::connect(Some(x11.name())).unwrap();
        let setup = conn.get_setup();
        let screen = setup.roots().nth(screen as usize).unwrap();
        let root = screen.root();
        let depth = screen.root_depth();
        let atoms = XcbAtoms::new(&conn).unwrap();
        let own_window: x::Window = conn.generate_id();
        let foreign_window: x::Window = foreign.generate_id();
        for (connection, window) in [(&conn, own_window), (&foreign, foreign_window)] {
            connection
                .send_and_check_request(&x::CreateWindow {
                    depth: 0,
                    wid: window,
                    parent: root,
                    x: 0,
                    y: 0,
                    width: 16,
                    height: 16,
                    border_width: 0,
                    class: x::WindowClass::InputOutput,
                    visual: 0,
                    value_list: &[],
                })
                .unwrap();
        }
        for stale in [own_window.resource_id(), foreign_window.resource_id()] {
            for property in [atoms.xrootpmap_id, atoms.esetroot_pmap_id] {
                conn.send_and_check_request(&x::ChangeProperty {
                    mode: x::PropMode::Replace,
                    window: root,
                    property,
                    r#type: x::ATOM_PIXMAP,
                    data: &[stale],
                })
                .unwrap();
            }
            let first: x::Pixmap = conn.generate_id();
            conn.send_and_check_request(&x::CreatePixmap {
                depth,
                pid: first,
                drawable: x::Drawable::Window(root),
                width: 2,
                height: 2,
            })
            .unwrap();
            let mut tracked = None;
            commit_owned_root_pixmap(
                &conn,
                root,
                [atoms.xrootpmap_id, atoms.esetroot_pmap_id],
                &mut tracked,
                first,
            )
            .unwrap();
            conn.wait_for_reply(conn.send_request(&x::GetGeometry {
                drawable: x::Drawable::Window(own_window),
            }))
            .unwrap();
            foreign
                .wait_for_reply(foreign.send_request(&x::GetGeometry {
                    drawable: x::Drawable::Window(foreign_window),
                }))
                .unwrap();
            assert_eq!(tracked, Some(first.resource_id()));
            commit_owned_root_pixmap(
                &conn,
                root,
                [atoms.xrootpmap_id, atoms.esetroot_pmap_id],
                &mut tracked,
                first,
            )
            .unwrap();
            conn.wait_for_reply(conn.send_request(&x::GetGeometry {
                drawable: x::Drawable::Pixmap(first),
            }))
            .unwrap();
            let replacement: x::Pixmap = conn.generate_id();
            conn.send_and_check_request(&x::CreatePixmap {
                depth,
                pid: replacement,
                drawable: x::Drawable::Window(root),
                width: 2,
                height: 2,
            })
            .unwrap();
            commit_owned_root_pixmap(
                &conn,
                root,
                [atoms.xrootpmap_id, atoms.esetroot_pmap_id],
                &mut tracked,
                replacement,
            )
            .unwrap();
            assert!(
                conn.wait_for_reply(conn.send_request(&x::GetGeometry {
                    drawable: x::Drawable::Pixmap(first)
                }))
                .is_err(),
                "only our tracked old pixmap is freed"
            );
            conn.wait_for_reply(conn.send_request(&x::GetGeometry {
                drawable: x::Drawable::Pixmap(replacement),
            }))
            .unwrap();
            foreign
                .wait_for_reply(foreign.send_request(&x::GetInputFocus {}))
                .unwrap();
            conn.send_and_check_request(&x::FreePixmap {
                pixmap: replacement,
            })
            .unwrap();
        }
    }
}

#[cfg(test)]
mod button_grab_tests {
    use super::button_index;
    use xcb::x;

    #[test]
    fn button_index_never_widens_a_binding_to_every_button() {
        assert!(matches!(button_index(1), Some(x::ButtonIndex::N1)));
        assert!(matches!(button_index(5), Some(x::ButtonIndex::N5)));
        assert!(button_index(0).is_none());
        assert!(button_index(8).is_none());
        assert!(button_index(9).is_none());
    }
}

#[cfg(test)]
mod resize_history_fence_xcb_tests {
    use super::*;

    fn unmap(window: u32) -> xcb::Event {
        xcb::Event::X(x::Event::UnmapNotify(x::UnmapNotifyEvent::new(
            x::Window::new(1),
            x::Window::new(window),
            false,
        )))
    }

    #[test]
    fn resize_history_fence_xcb_preserves_order_and_existing_lifetime_events() {
        let mut queue = VecDeque::from([unmap(5)]);
        let mut incoming = VecDeque::from([unmap(8), unmap(9)]);
        assert!(
            XcbIdRegistry::drain_resize_events(&mut queue, x::Window::new(5), || Ok(
                incoming.pop_front()
            ))
            .unwrap()
        );
        assert_eq!(
            queue
                .iter()
                .map(|event| XcbIdRegistry::lifecycle_window(event)
                    .unwrap()
                    .resource_id())
                .collect::<Vec<_>>(),
            [5, 8, 9]
        );
    }

    #[test]
    fn resize_history_fence_xcb_budget_does_not_consume_unretainable_event() {
        let mut queue = VecDeque::new();
        let mut polled = 0;
        assert!(
            XcbIdRegistry::drain_resize_events(&mut queue, x::Window::new(5), || {
                polled += 1;
                Ok(Some(unmap(8)))
            })
            .is_err()
        );
        assert_eq!(polled, 256);
        assert_eq!(queue.len(), 256);
        assert!(
            XcbIdRegistry::drain_resize_events(&mut queue, x::Window::new(5), || panic!(
                "full queue must not poll"
            ))
            .is_err()
        );
    }

    #[test]
    fn resize_history_fence_xcb_error_retains_already_polled_raw_events() {
        let mut queue = VecDeque::new();
        let mut polled = 0;
        assert!(
            XcbIdRegistry::drain_resize_events(&mut queue, x::Window::new(5), || {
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
        assert_eq!(
            XcbIdRegistry::lifecycle_window(&queue[0])
                .unwrap()
                .resource_id(),
            8
        );
    }

    #[test]
    fn resize_history_fence_xcb_uncertainty_is_shared_and_permanent() {
        let ids = XcbIdRegistry::new(1);
        let clone = ids.clone();
        ids.mark_resize_uncertain();
        assert!(clone.resize_uncertain.load(Ordering::Acquire));
        assert!(clone.pop_resize_deferred().is_none());
        assert!(ids.resize_uncertain.load(Ordering::Acquire));
    }

    struct NativeResizeFixture {
        // Keep the private server alive until both the connection and adapters
        // have dropped. Never connect through the operator's DISPLAY.
        conn: Arc<xcb::Connection>,
        root: x::Window,
        target: x::Window,
        id: WindowId,
        atom: x::Atom,
        ids: XcbIdRegistry,
        windows: XcbWindowOps,
        properties: XcbPropertyOps,
        _server: crate::backend::clipboard_offer::IsolatedXvfb,
    }

    impl NativeResizeFixture {
        fn new() -> Self {
            let server = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
            let (connection, screen) = xcb::Connection::connect(Some(server.name())).unwrap();
            let conn = Arc::new(connection);
            let root = conn
                .get_setup()
                .roots()
                .nth(screen as usize)
                .unwrap()
                .root();
            conn.send_and_check_request(&x::ChangeWindowAttributes {
                window: root,
                value_list: &[x::Cw::EventMask(x::EventMask::SUBSTRUCTURE_NOTIFY)],
            })
            .unwrap();
            let target: x::Window = conn.generate_id();
            conn.send_and_check_request(&x::CreateWindow {
                depth: 0,
                wid: target,
                parent: root,
                x: 10,
                y: 20,
                width: 32,
                height: 24,
                border_width: 0,
                class: x::WindowClass::InputOutput,
                visual: 0,
                value_list: &[],
            })
            .unwrap();
            conn.send_and_check_request(&x::MapWindow { window: target })
                .unwrap();
            let atom = conn
                .wait_for_reply(conn.send_request(&x::InternAtom {
                    only_if_exists: false,
                    name: b"_JWM_REMOTE_RESIZE_CHALLENGE",
                }))
                .unwrap()
                .atom();
            let ids = XcbIdRegistry::new(1);
            ids.intern(root);
            let id = ids.intern(target);
            let atoms = XcbAtoms::new(&conn).unwrap();
            let windows = XcbWindowOps::new(
                conn.clone(),
                ids.clone(),
                atoms,
                root,
                Arc::new(RwLock::new(None)),
                Arc::new(Mutex::new(ManagedUnmapTracker::default())),
            );
            let properties = XcbPropertyOps::new(conn.clone(), ids.clone(), atoms);
            // All initial events are creation/map, before any grant exists.
            while conn.poll_for_event().unwrap().is_some() {}
            let fixture = Self {
                conn,
                root,
                target,
                id,
                atom,
                ids,
                windows,
                properties,
                _server: server,
            };
            fixture.set_proof();
            fixture
        }

        fn set_proof(&self) {
            self.conn
                .send_and_check_request(&x::ChangeProperty {
                    mode: x::PropMode::Replace,
                    window: self.target,
                    property: self.atom,
                    r#type: x::ATOM_STRING,
                    data: &[17_u8; 32],
                })
                .unwrap();
        }

        fn initial_geometry() -> Geometry {
            Geometry {
                x: 10,
                y: 20,
                w: 32,
                h: 24,
                border: 0,
            }
        }

        fn requested_geometry() -> Geometry {
            Geometry {
                w: 48,
                h: 40,
                ..Self::initial_geometry()
            }
        }
    }

    #[test]
    #[ignore = "requires private Xvfb; run explicitly in native X11 CI"]
    fn resize_history_fence_xcb_native_apply_checks_nonce_and_complete_geometry() {
        let fixture = NativeResizeFixture::new();
        assert_eq!(
            fixture
                .properties
                .remote_resize_challenge(fixture.id)
                .unwrap(),
            Some([17; 32])
        );
        let initial = NativeResizeFixture::initial_geometry();
        let requested = NativeResizeFixture::requested_geometry();
        assert!(
            fixture
                .windows
                .configure_remote_resize(fixture.id, [18; 32], initial, requested)
                .is_err()
        );
        assert_eq!(fixture.windows.get_geometry(fixture.id).unwrap().w, 32);
        fixture
            .windows
            .configure_remote_resize(fixture.id, [17; 32], initial, requested)
            .unwrap();
        let actual = fixture.windows.get_geometry(fixture.id).unwrap();
        assert_eq!(
            (actual.x, actual.y, actual.w, actual.h, actual.border),
            (10, 20, 48, 40, 0)
        );
        // Cached expected geometry cannot apply a second operation.
        assert!(
            fixture
                .windows
                .configure_remote_resize(fixture.id, [17; 32], initial, requested)
                .is_err()
        );
        let shifted = Geometry { x: 11, ..requested };
        assert!(
            fixture
                .windows
                .configure_remote_resize(fixture.id, [17; 32], actual, shifted)
                .is_err()
        );
    }

    #[test]
    #[ignore = "requires private Xvfb; run explicitly in native X11 CI"]
    fn resize_history_fence_xcb_native_unmap_remap_revokes_even_restored_nonce() {
        let fixture = NativeResizeFixture::new();
        assert_eq!(
            fixture
                .properties
                .remote_resize_challenge(fixture.id)
                .unwrap(),
            Some([17; 32])
        );
        fixture
            .conn
            .send_and_check_request(&x::UnmapWindow {
                window: fixture.target,
            })
            .unwrap();
        fixture
            .conn
            .send_and_check_request(&x::MapWindow {
                window: fixture.target,
            })
            .unwrap();
        fixture.set_proof();
        assert!(
            fixture
                .windows
                .configure_remote_resize(
                    fixture.id,
                    [17; 32],
                    NativeResizeFixture::initial_geometry(),
                    NativeResizeFixture::requested_geometry()
                )
                .is_err()
        );
        assert_eq!(fixture.windows.get_geometry(fixture.id).unwrap().w, 32);
        assert_eq!(
            read_resize_challenge(&fixture.conn, fixture.target, fixture.atom).unwrap(),
            None
        );
        assert!(
            fixture
                .ids
                .deferred_raw
                .lock()
                .unwrap()
                .iter()
                .any(|event| XcbIdRegistry::lifecycle_window(event) == Some(fixture.target))
        );
    }

    #[test]
    #[ignore = "requires private Xvfb; run explicitly in native X11 CI"]
    fn resize_history_fence_xcb_native_prefetch_invalidates_before_dispatch() {
        let fixture = NativeResizeFixture::new();
        fixture
            .conn
            .send_and_check_request(&x::UnmapWindow {
                window: fixture.target,
            })
            .unwrap();
        fixture
            .conn
            .send_and_check_request(&x::MapWindow {
                window: fixture.target,
            })
            .unwrap();
        fixture.set_proof();
        let mut source = XcbEventSource::new(
            fixture.conn.clone(),
            Arc::new(PointerEventDrain::default()),
            fixture.root.resource_id(),
        )
        .with_resize_ids(fixture.ids.clone());
        assert!(source.prefetch_queued_before_sleep().unwrap());
        assert_eq!(source.prefetched.len(), 1);
        assert_eq!(
            XcbIdRegistry::lifecycle_window(&source.prefetched[0].0),
            Some(fixture.target)
        );
        assert_eq!(
            read_resize_challenge(&fixture.conn, fixture.target, fixture.atom).unwrap(),
            None
        );
        // The event remains available to the normal JWM event handler.
        assert_eq!(source.prefetched.len(), 1);
        assert!(!fixture.ids.resize_uncertain.load(Ordering::Acquire));
        assert_ne!(fixture.root, fixture.target);
    }

    #[test]
    fn resize_history_fence_xcb_tracks_reparent_and_destroy_before_normalization() {
        let root = x::Window::new(1);
        let target = x::Window::new(5);
        let reparent = xcb::Event::X(x::Event::ReparentNotify(x::ReparentNotifyEvent::new(
            root, target, root, 0, 0, false,
        )));
        let destroy = xcb::Event::X(x::Event::DestroyNotify(x::DestroyNotifyEvent::new(
            root, target,
        )));
        assert_eq!(XcbIdRegistry::lifecycle_window(&reparent), Some(target));
        assert_eq!(XcbIdRegistry::lifecycle_window(&destroy), Some(target));
    }

    #[test]
    #[ignore = "requires private Xvfb; run explicitly in native X11 CI"]
    fn resize_history_fence_xcb_native_destroy_exact_xid_reuse_cannot_restore_grant() {
        let fixture = NativeResizeFixture::new();
        assert_eq!(
            fixture
                .properties
                .remote_resize_challenge(fixture.id)
                .unwrap(),
            Some([17; 32])
        );
        fixture
            .conn
            .send_and_check_request(&x::DestroyWindow {
                window: fixture.target,
            })
            .unwrap();
        fixture
            .conn
            .send_and_check_request(&x::CreateWindow {
                depth: 0,
                wid: fixture.target,
                parent: fixture.root,
                x: 10,
                y: 20,
                width: 32,
                height: 24,
                border_width: 0,
                class: x::WindowClass::InputOutput,
                visual: 0,
                value_list: &[],
            })
            .unwrap();
        fixture
            .conn
            .send_and_check_request(&x::MapWindow {
                window: fixture.target,
            })
            .unwrap();
        fixture.set_proof();
        assert!(
            fixture
                .windows
                .configure_remote_resize(
                    fixture.id,
                    [17; 32],
                    NativeResizeFixture::initial_geometry(),
                    NativeResizeFixture::requested_geometry()
                )
                .is_err()
        );
        assert_eq!(fixture.windows.get_geometry(fixture.id).unwrap().w, 32);
        assert_eq!(
            read_resize_challenge(&fixture.conn, fixture.target, fixture.atom).unwrap(),
            None
        );
    }
}
