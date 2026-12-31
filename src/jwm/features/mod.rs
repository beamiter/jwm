//! 特殊功能模块
//!
//! 这个模块包含了窗口管理器的各种特殊功能：
//! - screenshot: 交互式截图选择
//! - overview: 3D 窗口切换器
//! - recording: 屏幕录制
//! - audio_recording: 内置麦克风录音
//! - magnifier: 放大镜
//! - toggles: 所有特性的切换函数

// Without media-audio only the state surface is exercised; the capture
// helpers stay for the gated engines.
pub(crate) mod agent_sessions;
#[cfg_attr(not(feature = "media-audio"), allow(dead_code))]
pub mod audio_recording;
pub mod calendar;
pub mod capture;
pub mod capture_plan;
mod capture_region;
pub mod celestial_bookmarks;
pub mod clipboard;
pub mod connectivity;
pub mod deferred_grab;
mod expose_compare;
pub mod expose_plan;
mod expose_search;
mod expose_transfer;
pub(crate) mod gif_recording;
pub(crate) mod live_activity;
pub(crate) use crate::external_command;
pub mod idle;
pub mod launcher;
pub mod layout_picker;
pub mod magnifier;
pub mod media;
pub mod media_library;
mod media_playback;
pub mod monitor_lock;
pub mod native_root;
pub mod notifications;
pub mod overview;
pub mod overview_plan;
pub mod pairing;
pub mod power;
pub mod recording;
pub mod recording_plan;
pub mod resources;
pub mod screenshot;
pub(crate) mod scroll_screenshot;
mod search_terms;
pub mod session;
pub mod shell_hub;
pub mod switcher;
mod sysfs;
pub mod system_controls;
pub mod system_ui;
pub mod tags_overview;
pub(crate) mod theme_preview;
pub mod toggles;
pub(crate) mod touchpad;
pub mod wallpaper;
pub mod wallpaper_colors;
pub(crate) mod wallpaper_controls;
pub mod wallpaper_rotation;
mod window_query;
pub mod workscenes;

pub use audio_recording::AudioRecordingState;
pub use calendar::CalendarView;
pub use capture::{CaptureInteractionState, CaptureTarget};
pub use capture_plan::{
    CaptureCompletion, CaptureExecution, CapturePlan, execute_capture_plan, plan_capture_completion,
};
pub use clipboard::{ClipboardEntry, ClipboardHistory};
pub use connectivity::{
    BluetoothDevice, BluetoothState, ConnectivityState, LinkKind, NetworkState, WifiNetwork,
};
pub use deferred_grab::{DeferredGrab, DeferredGrabAction};
pub use expose_plan::ExposeAction;
pub use layout_picker::LayoutPickerState;
pub use magnifier::MagnifierState;
pub use media::{MediaCommand, MediaState, MediaStatus, PlaybackStatus, PlayerDetail};
pub use monitor_lock::{LockedMonitor, MonitorLockState};
pub use notifications::{NotificationCenter, NotificationRecord, NotificationRequest};
pub use overview::OverviewState;
pub use overview_plan::CyclePlan;
pub use pairing::{PairingPhase, PairingSession};
pub use power::{BatteryState, ChargeStatus, LowBatteryWarner};
pub use recording::RecordingState;
pub use recording_plan::FinalizationPlan;
pub use resources::{MemoryUsage, ResourceState, Throughput};
pub use screenshot::ScreenshotState;
pub use session::SessionAction;
pub use shell_hub::ShellHubRoute;
pub use system_ui::{
    ControlCenterInputs, ControlKind, LockScope, MonitorDirection, MonitorLayoutEntry, PromptKind,
    SLIDER_STEP, SystemUiState,
};
pub use tags_overview::{TagClientFrame, TagsOverviewState};

/// Durable diagnostics for runtime compositor hand-offs.
///
/// This is deliberately WM-owned rather than renderer-owned: a failed enable
/// can leave no renderer from which IPC could retrieve the failure details.
#[derive(Debug, Default)]
pub struct CompositorTransitionState {
    pub attempts: u64,
    pub last_requested_active: Option<bool>,
    pub last_attempt_unix_ms: Option<u64>,
    pub last_success: Option<bool>,
    pub last_error: Option<String>,
}

impl CompositorTransitionState {
    pub(crate) fn begin(&mut self, requested_active: bool, unix_ms: Option<u64>) {
        self.attempts = self.attempts.saturating_add(1);
        self.last_requested_active = Some(requested_active);
        self.last_attempt_unix_ms = unix_ms;
        self.last_success = None;
        self.last_error = None;
    }

    pub(crate) fn succeed(&mut self) {
        self.last_success = Some(true);
        self.last_error = None;
    }

    pub(crate) fn fail(&mut self, error: impl Into<String>) {
        self.last_success = Some(false);
        self.last_error = Some(error.into());
    }
}

/// The unique observation capability for this logical recording request.
/// Kept outside clonable RecordingState so snapshots cannot consume its result.
#[derive(Debug)]
pub(crate) struct PendingRecordingStart {
    pub(crate) receipt: crate::backend::recording_admission::RecordingStartReceipt,
    pub(crate) stopped_standalone_audio: bool,
}

/// 所有特性的组合状态
#[derive(Debug, Default)]
pub struct FeatureStates {
    /// A proposal exists only while the switcher is choosing a partner.
    pub(crate) snap_assist: Option<crate::jwm::layout::SnapPairLayout>,
    /// The last confirmed pair is revalidated against both live frames.
    pub(crate) snap_pair: Option<crate::jwm::layout::SnapPair>,
    /// Original geometry for independent floating snaps, keyed by client lifetime.
    pub(crate) snap_returns: crate::jwm::layout::SnapReturns,
    pub(crate) pair_input: crate::jwm::snap_pair::PairInput,
    pub(crate) agent_sessions: agent_sessions::AgentSessions,
    pub(crate) pointer_scroll: crate::jwm::scroll_input::WmScrollState,
    pub touchpad: touchpad::TouchpadGestures,
    /// Runtime compositor hand-off diagnostics retained even while the
    /// renderer is absent.
    pub compositor_transition: CompositorTransitionState,
    pub audio_recording: AudioRecordingState,
    pub capture: CaptureInteractionState,
    /// A request that needs the pointer, parked until whoever holds it — a
    /// status bar mid-click, most often — lets go. See `deferred_grab`.
    pub deferred_grab: Option<DeferredGrab>,
    pub screenshot: ScreenshotState,
    pub(crate) scroll_capture: Option<scroll_screenshot::ScrollCapture>,
    /// Completion watchers for queued screenshot captures, one per capture.
    /// The workers only wait for the compositor's PNG publish (and run the
    /// clipboard hand-off); the frame tick turns their outcomes into toasts.
    pub screenshot_completions: Vec<screenshot::ScreenshotCompletionJob>,
    pub overview: OverviewState,
    pub recording: RecordingState,
    pub(crate) recording_preferences: gif_recording::RecordingPreferences,
    pub(crate) gif_exports: Vec<gif_recording::GifExport>,
    pub(crate) recording_start: Option<PendingRecordingStart>,
    pub(crate) recording_stops: crate::backend::recording_completion::RecordingStopObservations,
    pub magnifier: MagnifierState,
    /// Last known MPRIS player, pushed in by the bridge. Not a mode.
    pub media: MediaStatus,
    /// Latest battery reading, refreshed by the poll in `tick_animations`.
    pub battery: Option<BatteryState>,
    /// Latest CPU/memory/network reading, refreshed on its own interval by
    /// the same tick.
    pub resources: ResourceState,
    pub resource_sampler: resources::ResourceSampler,
    /// Clipboard history. Memory only, never written to disk.
    pub clipboard: ClipboardHistory,
    /// Last complete set of slow Shell Hub controls. The panel itself only
    /// reads this memory; external tools are sampled by `control_snapshot_job`.
    pub control_snapshot: Option<system_controls::ControlCenterSnapshot>,
    /// One coalesced background refresh. The epoch travels with the value so
    /// a read started before a user mutation cannot roll that mutation back.
    pub control_snapshot_job:
        Option<connectivity::BackgroundJob<(u64, system_controls::ControlCenterSnapshot)>>,
    pub control_snapshot_refreshed_at: Option<std::time::Instant>,
    pub control_snapshot_epoch: u64,
    /// Optimistic volume/brightness values on screen while the controls
    /// worker applies the real change off the event thread, plus the OSD
    /// bookkeeping its read-backs resolve against. See
    /// `system_controls::ControlFeedback`.
    pub control_feedback: system_controls::ControlFeedback,
    /// Latest Wi-Fi/Bluetooth reading, refreshed on the same poll and
    /// whenever the control center opens.
    pub connectivity: ConnectivityState,
    /// Background Wi-Fi/Bluetooth state read, if one is in flight. nmcli can
    /// block for seconds, so the poll never runs on the event loop.
    pub connectivity_poll: Option<connectivity::BackgroundJob<ConnectivityState>>,
    /// Scan running for an open Wi-Fi picker, if any.
    pub wifi_scan: Option<connectivity::BackgroundJob<Vec<WifiNetwork>>>,
    /// Connection attempt running for an open Wi-Fi picker, if any.
    pub wifi_connect: Option<connectivity::WifiJoinJob>,
    /// Profile delete running from the Wi-Fi picker, if any. A delete is not
    /// a join — no picker close, no join log — so it cannot ride
    /// `wifi_connect`; the frame tick's connectivity poll adopts the outcome
    /// instead. The slot deliberately survives closing the picker: the
    /// completion re-read still lands the truth on the control-center row.
    pub wifi_forget: Option<connectivity::BackgroundJob<Result<String, String>>>,
    /// Device list being read for an open Bluetooth picker, if any.
    pub bluetooth_scan: Option<connectivity::BackgroundJob<Vec<BluetoothDevice>>>,
    /// Connect/disconnect running for an open Bluetooth picker, if any.
    pub bluetooth_action: Option<connectivity::BackgroundJob<Result<String, String>>>,
    /// Live pairing session driven by the one-shot `jwm-bridge pair` helper,
    /// if any. Dropping it (panel closed, timed out) is how pairing cancels;
    /// the helper notices through the cancel broadcast or its own deadlines.
    pub bluetooth_pairing: Option<pairing::PairingSession>,
    /// Colour extraction running for a wallpaper, if any.
    pub wallpaper_theme: Option<connectivity::BackgroundJob<Option<wallpaper_colors::Palette>>>,
    /// Missing source reported by the latest colour extraction worker.
    pub(crate) missing_wallpaper: wallpaper_colors::MissingWallpaper,
    /// The wallpaper the last extraction was started for, so a config apply
    /// that changed something else does not decode the same picture again.
    /// Explicit refresh/file reload invalidates it without touching the last palette.
    pub themed_wallpaper: String,
    /// Last observed local date and the enabled daily rotation check deadline.
    pub wallpaper_rotation: wallpaper_rotation::WallpaperRotationState,
    /// Session-only ownership of a celestial tour. Never part of the tag layout.
    pub(crate) celestial_tour: Option<crate::jwm::mouse_handler::CelestialTour>,
    /// Session-only 3D celestial scene/camera bookmarks (bounded to 32 entries).
    pub(crate) celestial_bookmarks: celestial_bookmarks::CelestialBookmarkStore,
    pub(crate) dynamic_wallpaper: crate::backend::compositor_common::dynamic_wallpaper::Clock,
    pub(crate) dynamic_theme_cadence: wallpaper_colors::DynamicThemeCadence,
    /// The palette in use and the wallpaper it came from, published over IPC
    /// so the status bar can match it. The two travel together because a
    /// wallpaper with no colour to take leaves the previous palette in place,
    /// and reporting the new picture beside the old colours would be a lie.
    pub wallpaper_palette: Option<(String, wallpaper_colors::Palette)>,
    /// Which low-battery warning has already been posted.
    pub low_battery: LowBatteryWarner,
    /// Bounded history behind the notification center. Not a mode: it
    /// survives `disable_all` and never counts as an active feature.
    /// Persisted across restarts; see `notifications::HISTORY_FILE`.
    pub notifications: NotificationCenter,
    /// Built-in lock screen, application launcher, and display layout UI.
    pub system_ui: SystemUiState,
    /// Left-button capture is tied to the current panel, never to a row index.
    pub(crate) system_ui_button_down: Option<crate::backend::api::SystemUiButton>,
    /// X11 keeps the panel grab until this physical Escape key is released.
    pub(crate) system_ui_escape: Option<(u8, &'static str)>,
    pub(crate) workscene_preview: Option<workscenes::WorkscenePlan>,
    /// Temporary Theme-page publication. Closing or replacing the page rolls
    /// it back only while it still owns the live configuration revision.
    pub(crate) theme_preview: Option<theme_preview::ThemePreview>,
    /// Which monitors are behind a lock shade. Not a mode and not a panel:
    /// it outlives every panel, including the unlock prompt that lifts it.
    /// See [`monitor_lock`].
    pub monitor_lock: MonitorLockState,
    /// Last complete application catalog. Immutable sharing makes opening the
    /// launcher and cloning its render state independent of catalog size.
    pub launcher_catalog: std::sync::Arc<[system_ui::LaunchEntry]>,
    /// A desktop-entry/PATH scan in flight. It deliberately survives closing
    /// the launcher so the completed catalog is ready on the next opening.
    pub launcher_catalog_job:
        Option<connectivity::BackgroundJob<std::sync::Arc<[system_ui::LaunchEntry]>>>,
    /// Completion time of the last catalog scan, for the bounded stale-while-
    /// revalidate policy in the launcher opener.
    pub launcher_catalog_refreshed_at: Option<std::time::Instant>,
    /// Bounded worker catalogs and launch admission for native media playback.
    pub media_library: media_library::MediaLibrary,
    /// The directory listing for an open wallpaper picker: the resolved
    /// directory and the images in it. A large folder or a network mount
    /// can take seconds to read, so the picker opens scanning and the frame
    /// tick fills it in; a picker closed meanwhile drops the answer.
    pub wallpaper_listing: Option<connectivity::BackgroundJob<wallpaper::WallpaperListing>>,
    /// An explicit F5 joins the pending scan and refreshes image contents once
    /// its rows are adopted. Ordinary picker opening only scans the library.
    pub wallpaper_refresh_pending: bool,
    /// A completed scan replaced the row targets since the last panel sync.
    /// HEIC clock repaints do not change which action a key or click selects.
    pub(crate) wallpaper_listing_dirty: bool,
    /// Cancels obsolete scans when the picker closes or is replaced.
    pub wallpaper_scan_cancellation: Option<wallpaper::ScanCancellation>,
    /// Compositor-off root wallpaper decode, if one is in flight.
    pub native_root_job: Option<connectivity::BackgroundJob<Option<native_root::NativeRootPixels>>>,
    /// Fingerprint of the native root picture last requested, so a still
    /// desktop does not decode the same file every tick.
    pub native_root_key: String,
    /// Throttled worker-side file checks and serialized native-root decoding.
    pub native_root_schedule: native_root::NativeRootSchedule,
    /// A page opened from the Shell Hub returns there on Escape. Directly
    /// opened panels still close normally.
    pub system_ui_return_to_hub: bool,
    /// The modifiers held when the Alt+Tab switcher opened; releasing one of
    /// them commits the gesture. Meaningful only while the
    /// `ListKind::WindowSwitcher` panel is up — the shared close and
    /// hand-over paths clear it.
    pub window_switcher_mods: crate::backend::common_define::Mods,
    /// Exact application identity and short label held for one Alt+Tab gesture.
    pub(crate) switcher_app: Option<switcher::SwitcherApp>,
    /// Frozen application IDs for a grouped keyboard gesture.
    pub(crate) switcher_groups: Option<switcher::SwitcherGroups>,
    /// The compositor was started only to render the current built-in system
    /// UI. Closing the panel (or unlocking) returns to non-composited mode.
    pub system_ui_temporary_compositor: bool,
    /// Peek 模式 (Boss Key) - 所有窗口淡出
    pub peek_active: bool,
    /// Expose / Mission Control 模式
    pub expose_active: bool,
    /// Ordered identities of the cells published to the compositor.
    pub(crate) expose_client_keys: expose_plan::ExposeGrid,
    /// Annotation (屏幕标注) 模式
    pub annotation_active: bool,
    /// Annotation 正在绘制中（鼠标按住）
    pub annotation_drawing: bool,
}

impl FeatureStates {
    pub fn new() -> Self {
        Self {
            // Startup restores the history the last run left on disk; every
            // later mutation saves it back. A missing or damaged file is an
            // empty history, never a startup failure.
            notifications: NotificationCenter::load(),
            recording_preferences: gif_recording::RecordingPreferences::load(),
            ..Self::default()
        }
    }

    /// 检查是否有任何特殊模式激活
    pub fn has_active_feature(&self) -> bool {
        self.screenshot.active
            || self.recording.selecting_region
            || self.system_ui.is_active()
            || self.overview.active
            || self.recording.active
            || self.audio_recording.active
            || self.magnifier.enabled
            || self.peek_active
            || self.expose_active
            || self.annotation_active
    }

    /// 禁用所有特性（紧急退出）
    pub fn disable_all(&mut self) {
        self.screenshot.cancel();
        self.scroll_capture = None;
        self.capture = CaptureInteractionState::default();
        self.system_ui.cancel();
        self.system_ui_button_down = None;
        self.system_ui_escape = None;
        self.system_ui_return_to_hub = false;
        self.overview.deactivate();
        self.recording_start = None;
        self.recording_stops.clear();
        self.recording.cancel();
        let _ = self.audio_recording.stop();
        self.magnifier.disable();
        // No IPC access from here: the helper outlives this state by at most
        // its own prompt/wall-clock deadlines, then exits on its own.
        self.bluetooth_pairing = None;
        self.peek_active = false;
        self.expose_active = false;
        self.expose_client_keys.clear();
        self.annotation_active = false;
        self.annotation_drawing = false;
        // `monitor_lock` is deliberately untouched. Every mode above hides
        // the desktop *from the user* and an escape hatch has to clear them;
        // a lock shade hides one monitor *from the room*, and dropping it
        // here would turn a panic key into "show everything".
    }

    /// 切换 Peek 模式
    pub fn toggle_peek(&mut self) {
        self.peek_active = !self.peek_active;
    }

    /// 切换 Expose 模式
    pub fn toggle_expose(&mut self) {
        self.expose_active = !self.expose_active;
        self.expose_client_keys.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::CompositorTransitionState;

    #[test]
    fn compositor_transition_state_replaces_stale_failure_on_next_attempt() {
        let mut state = CompositorTransitionState::default();

        state.begin(true, Some(10));
        state.fail("renderer unavailable");
        assert_eq!(state.attempts, 1);
        assert_eq!(state.last_success, Some(false));
        assert_eq!(state.last_error.as_deref(), Some("renderer unavailable"));

        state.begin(false, Some(20));
        assert_eq!(state.attempts, 2);
        assert_eq!(state.last_requested_active, Some(false));
        assert_eq!(state.last_attempt_unix_ms, Some(20));
        assert_eq!(state.last_success, None);
        assert_eq!(state.last_error, None);

        state.succeed();
        assert_eq!(state.last_success, Some(true));
        assert_eq!(state.last_error, None);
    }

    #[test]
    fn compositor_transition_attempt_counter_saturates() {
        let mut state = CompositorTransitionState {
            attempts: u64::MAX,
            ..CompositorTransitionState::default()
        };
        state.begin(true, None);
        assert_eq!(state.attempts, u64::MAX);
    }
}
