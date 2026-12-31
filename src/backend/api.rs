// src/backend/api.rs

use crate::backend::common_define::OutputId;
use crate::backend::common_define::{
    ColorScheme, CursorHandle, EventMaskBits, KeySym, Mods, Pixel, SchemeType, StdCursorKind,
    WindowId,
};
use crate::backend::error::BackendError;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::fmt::Debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompositorMetrics {
    /// Live graphics platform ("glx/opengl", "egl/gles3", ...), so perf
    /// baselines can label the renderer actually chosen at runtime.
    #[serde(default)]
    pub renderer_api: String,
    pub fps: f32,
    pub frame_count: u64,
    pub avg_frame_time_ms: f32,
    pub max_frame_time_ms: f32,
    pub min_frame_time_ms: f32,
    /// Recent frame-time tail latency, calculated over the compositor's
    /// bounded sample window. These distinguish smooth averages from jank.
    pub frame_time_p95_ms: f32,
    pub frame_time_p99_ms: f32,
    /// Legacy field name. Approximate percentage of one refresh budget
    /// spent on render work, not a hardware GPU utilization counter.
    pub gpu_load_percent: u32,
    pub cpu_load_percent: u32,
    pub draw_calls: u32,
    pub texture_memory_bytes: u64,
    pub blur_cache_hits: u64,
    pub blur_cache_misses: u64,
    pub blur_cache_hit_rate: f32,
    // P4: Temporal blur reuse metrics
    pub temporal_blur_reuse_count: u64,
    pub temporal_blur_total_count: u64,
    pub temporal_blur_reuse_rate: f32,
    pub dirty_regions_count: usize,
    pub dirty_fraction_percent: f32,
    pub window_count: usize,
    pub blur_quality: String,
    /// Configured intent on both backends.
    pub vrr_enabled: bool,
    /// Last confirmed KMS setting. X11 cannot observe this and reports false.
    pub vrr_active: bool,
    /// Target refresh (Hz), not a measurement of variable scanout timing.
    pub current_refresh_rate: u32,
    /// Timing boundary and number of samples in the rolling input window.
    /// An absent label is an older server or an unsupported measurement.
    #[serde(default)]
    pub input_latency_measurement: Option<String>,
    #[serde(default)]
    pub input_latency_samples: u32,
    pub input_latency_avg_ms: f32,
    pub input_latency_p50_ms: f32,
    pub input_latency_p95_ms: f32,
    pub input_latency_p99_ms: f32,
    // Phase 2-3: Optimization statistics
    pub direct_scanout_active: bool,
    pub direct_scanout_count: u64,
    pub direct_scanout_bypass_time_ms: u64,
    pub gl_state_changes_avoided: u32,
    pub profiling_enabled: bool,
    pub dirty_region_merge_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    Surface(WindowId),
    Background { output: Option<OutputId> },
}

/// The renderer may continue a deliberate throw, but must stop on a lost
/// grab. Only the WM knows whether release was a click over the whole path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstronomyDragEnd {
    Click,
    Release,
    Cancel,
}

/// A rectangle in the compositor's global physical-pixel coordinate space.
///
/// Bars use this for Dock slots and hover anchors.  Keeping the coordinate
/// contract at the backend boundary avoids making either compositor guess a
/// toolkit's logical scale or a Wayland surface's global position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompositorRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Floating window placement. Both rectangles are in the same output
/// coordinates and include the outer edges of the placement target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SnapHint {
    pub target: CompositorRect,
    pub work_area: CompositorRect,
}

/// Shared edge of a validated floating-window pair, in compositor coordinates.
/// During a drag only the proposed split changes until policy commits it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PairDivider {
    pub work_area: CompositorRect,
    pub split_x: f32,
    pub proposed_x: Option<f32>,
    pub hovered: bool,
    pub dragging: bool,
}

/// Actions on the last confirmed pair. Ratios are always left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairAction {
    Ratio(u8),
    Swap,
    Minimize,
    Detach,
    Undo,
    Save,
    Recall,
}

/// Stable application names and ratio, supplied by the saved-layout owner.
#[derive(Clone, Debug, PartialEq)]
pub struct PairMemoryPreview {
    pub left_app: String,
    pub right_app: String,
    pub left_percent: u8,
}

/// Presentation only. The WM keeps member identity and action ownership.
#[derive(Clone, Debug, PartialEq)]
pub struct PairPalette {
    pub divider: PairDivider,
    pub left_title: String,
    pub right_title: String,
    pub selected: PairAction,
    pub hovered: Option<PairAction>,
    pub pressed: Option<PairAction>,
    pub can_undo: bool,
    pub can_save: bool,
    pub can_recall: bool,
    pub memory: Option<PairMemoryPreview>,
}

/// Extra feedback for layout gestures. The ordinary snap target still
/// owns the primary rectangle, opacity, and screenshot exclusion.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutPreview {
    pub target: CompositorRect,
    pub kind: LayoutPreviewKind,
    pub peers: Vec<CompositorRect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutPreviewKind {
    Insert {
        slot: usize,
        total: usize,
        display: Option<i32>,
    },
    Swap,
    Promote,
}

/// A read-only group above a running task. The WM limits membership to
/// eligible clients on the same output and owns the hover lifetime.
#[derive(Debug, Clone, PartialEq)]
pub struct DockGroupPreview {
    pub anchor: CompositorRect,
    pub output: CompositorRect,
    pub windows: Vec<DockGroupItem>,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DockGroupItem {
    pub window: WindowId,
    pub title: String,
}

impl CompositorRect {
    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub fn normalized(self) -> Option<Self> {
        (self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0)
            .then_some(self)
    }

    #[must_use]
    pub fn center(self) -> (f32, f32) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputIdentity {
    pub connector: String,
    pub vendor: Option<String>,
    pub product_code: Option<u16>,
    pub serial_number: Option<u32>,
    pub monitor_name: Option<String>,
    pub monitor_serial: Option<String>,
    pub stable_key: String,
}

impl OutputIdentity {
    pub fn connector_only(connector: impl Into<String>) -> Self {
        let connector = connector.into();
        Self {
            stable_key: connector.clone(),
            connector,
            vendor: None,
            product_code: None,
            serial_number: None,
            monitor_name: None,
            monitor_serial: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct OutputInfo {
    pub id: OutputId,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f32,
    /// Active refresh in millihertz, or zero when unknown.
    pub refresh_rate: u32,
    /// `wl_output` transform numeric value (`0..=7`). `0` is normal.
    pub transform: i32,
    pub hdr_capable: bool,
    pub hdr_metadata: Option<crate::backend::edid::EdidHdrCapabilities>,
    pub identity: OutputIdentity,
    /// Physical panel size in millimetres. `(0, 0)` when the backend did not
    /// report one (X11/RandR without EDID size, headless, etc.).
    pub physical_width_mm: i32,
    pub physical_height_mm: i32,
    /// Preferred mode. Zeros mean "unknown / same as the current mode".
    pub preferred_width: i32,
    pub preferred_height: i32,
    pub preferred_refresh_mhz: u32,
}

/// A KMS transaction publishes per-output migration events. A RandR
/// helper only reports command completion and needs a fresh topology read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputLayoutRefresh {
    ViaOutputEvents,
    ReadNow,
}

/// A position-only edit. Width and height identify the mode the user saw
/// when opening the panel. They never request a mode change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputPlacement {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl OutputPlacement {
    pub fn active(outputs: &dyn OutputOps) -> Vec<Self> {
        outputs
            .enumerate_outputs()
            .into_iter()
            .filter(|o| !o.name.is_empty() && o.width > 0 && o.height > 0)
            .map(|o| Self {
                name: o.name,
                x: o.x,
                y: o.y,
                width: o.width,
                height: o.height,
            })
            .collect()
    }

    /// Hotplug and mode changes can race the open panel. Check the whole
    /// batch before a backend moves the first output.
    #[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev", test))]
    pub(crate) fn validate(requested: &[Self], live: &[Self]) -> Result<(), BackendError> {
        if requested.len() < 2 || live.len() != requested.len() {
            return Err(BackendError::Message(
                "Active displays changed. Reopen the layout panel.".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for entry in requested {
            if entry.name.is_empty()
                || !seen.insert(&entry.name)
                || entry.x < 0
                || entry.y < 0
                || entry.width <= 0
                || entry.height <= 0
                || entry.x.checked_add(entry.width).is_none()
                || entry.y.checked_add(entry.height).is_none()
            {
                return Err(BackendError::Message(
                    "Invalid display name or position".into(),
                ));
            }
            if !live.iter().any(|current| {
                current.name == entry.name
                    && current.width == entry.width
                    && current.height == entry.height
            }) {
                return Err(BackendError::Message(
                    "Active displays changed. Reopen the layout panel.".into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod output_placement_tests {
    use super::OutputPlacement;

    #[test]
    fn position_only_layout_revalidates_the_active_monitor_set() {
        let entry = |name: &str, x| OutputPlacement {
            name: name.into(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let active = [entry("DP-1", 0), entry("HDMI-A-1", 1920)];
        let mut layout = [entry("HDMI-A-1", 0), entry("DP-1", 1920)];
        OutputPlacement::validate(&layout, &active).unwrap();
        assert!(OutputPlacement::validate(&layout, &active[..1]).is_err());
        for invalid in [
            entry("DP-1", 0),
            entry("HDMI-A-2", 0),
            entry("HDMI-A-1", -1),
            entry("HDMI-A-1", i32::MAX),
            OutputPlacement {
                height: 720,
                ..entry("HDMI-A-1", 0)
            },
        ] {
            layout[0] = invalid;
            assert!(OutputPlacement::validate(&layout, &active).is_err());
        }
    }
}

/// Runtime policy for a single connector. Only Auto follows fullscreen content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VrrMode {
    Auto,
    On,
    Off,
}

impl VrrMode {
    pub const fn from_override(enabled: Option<bool>) -> Self {
        match enabled {
            None => Self::Auto,
            Some(true) => Self::On,
            Some(false) => Self::Off,
        }
    }

    pub const fn override_enabled(self) -> Option<bool> {
        match self {
            Self::Auto => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }
}

/// The status of the policy transaction, distinct from the observed CRTC value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VrrControlState {
    Unsupported,
    Inactive,
    AwaitingFrame,
    AwaitingFlip,
    AwaitingReadback,
    Confirmed,
    Rejected,
    Mismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct VrrControlStatus {
    pub mode: VrrMode,
    /// The most recent target evaluated by the frame loop for this request.
    pub target_enabled: Option<bool>,
    pub state: VrrControlState,
}

#[derive(Clone, Debug)]
pub struct VrrCapabilities {
    pub supported: bool,
    pub current_enabled: bool,
    pub min_refresh_hz: u32,
    pub max_refresh_hz: u32,
    /// Absent when another display server owns the CRTC.
    pub control: Option<VrrControlStatus>,
}

/// Per-CRTC KMS color pipeline capabilities. A `_size` of 0 indicates the LUT
/// hardware is absent (and the matching `_supported` flag will be false). When
/// `_supported` is true, `_size` is the number of `drm_color_lut` entries the
/// kernel expects in a `*_LUT` blob. Future SOTA work uses these to offload
/// the encode/decode/CTM passes from the GL shader to fixed-function hardware.
#[derive(Clone, Debug, Default)]
pub struct KmsColorPipelineCaps {
    pub degamma_lut_supported: bool,
    pub degamma_lut_size: u32,
    pub gamma_lut_supported: bool,
    pub gamma_lut_size: u32,
    pub ctm_supported: bool,
}

/// Snapshot of one surface's wp-color-management-v1 image description, used by
/// the diagnostic IPC. All numeric fields are taken directly from the protocol
/// (named enums as u32, luminances in the protocol's scaled form).
#[derive(Clone, Debug)]
pub struct ColorManagedSurfaceInfo {
    /// Stringified wl_surface ObjectId.
    pub surface_object_id: String,
    /// Compositor-assigned image-description identity (monotonic).
    pub identity: u64,
    pub tf_named: Option<u32>,
    pub tf_power: Option<u32>,
    pub primaries_named: Option<u32>,
    pub primaries: Option<[i32; 8]>,
    pub min_lum: Option<u32>,
    pub max_lum: Option<u32>,
    pub reference_lum: Option<u32>,
    pub mastering_primaries: Option<[i32; 8]>,
    pub mastering_min_lum: Option<u32>,
    pub mastering_max_lum: Option<u32>,
    pub max_cll: Option<u32>,
    pub max_fall: Option<u32>,
}

/// Snapshot of the compositor's blur pipeline state, used by the diagnostic
/// IPC. Lets you verify Hz→strength selection and reuse rate without HW.
#[derive(Clone, Debug, Default)]
pub struct BlurStatus {
    /// Current blur strength (downsample levels).
    pub current_strength: u32,
    /// Whether temporal blur reuse is enabled.
    pub temporal_enabled: bool,
    /// EMA of frames where prior blur was reused (0-100).
    pub temporal_reuse_rate_pct: f32,
    /// Live `blur_strength_by_hz` lookup table, sorted ascending by Hz.
    pub hz_table: Vec<(u32, u32)>,
    /// Live per-output refresh rates: (monitor_id, hz). Monitor 0 == primary.
    pub per_monitor_hz: Vec<(u32, u32)>,
    /// Per-monitor blur-quality overrides: (monitor_id, "Full"|"Reduced"|"Minimal").
    pub blur_quality_by_monitor: Vec<(u32, String)>,
    /// Whether the configured status bar is currently being frosted by the
    /// compositor. Lets automation tell "the bar looks flat" apart from "the
    /// bar was never in the frost path".
    pub status_bar_frosted: bool,
    /// Whether a captured frosted-glass backdrop is live and reusable. The
    /// backdrop survives frames that do not repaint the desktop, so this
    /// reports the cache the panels will actually draw from.
    pub glass_backdrop_valid: bool,
}

/// Snapshot of the WaterLily layer, used by the `get_waterlily_status` IPC.
/// Lets automation decide whether to toggle the effect and wait for frames
/// instead of blind-toggling and sleeping.
#[derive(Clone, Debug, Default)]
pub struct WaterlilyStatus {
    /// The user-facing effect toggle (`toggle_waterlily`).
    pub enabled: bool,
    /// True when the effect is enabled, a worker is connected, and a frame
    /// texture is on screen.
    pub active: bool,
    /// True while a WaterLily worker holds the wake socket.
    pub worker_connected: bool,
    /// Dimensions of the last uploaded frame, or zero before the first one.
    /// A depth above one means the worker publishes volumetric frames and the
    /// compositor is ray-marching them natively in 3D.
    pub frame_width: u32,
    pub frame_height: u32,
    pub frame_depth: u32,
    /// Sequence number of the last uploaded frame, or zero before the first.
    pub frame_sequence: u64,
    /// Last `waterlily_case` / `case …` request the compositor delivered to
    /// the worker (`next` kept as-is — the worker resolves it). `None` before
    /// any successful delivery.
    pub requested_case: Option<String>,
    /// Last `waterlily_palette` / `palette …` request delivered (`next` /
    /// `auto` kept as-is). `None` before any successful delivery.
    pub requested_palette: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirectScanoutOutputStatus {
    pub output_name: String,
    pub eligible: bool,
    pub reason: String,
    /// Latest matching DRM completion. Unknown after an invalidation and
    /// before the first provable framebuffer of an output generation.
    #[serde(default)]
    pub active: Option<bool>,
    /// Why an eligible surface was composited on the latest verified frame.
    /// Absent for normal desktop frames and before the first completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default)]
    pub current_window: Option<u64>,
    #[serde(default)]
    pub scanout_count: u64,
    /// Time on a direct client buffer between verified events on this head.
    #[serde(default)]
    pub bypass_time_ms: u64,
}

/// Last per-output presentation decision and actual submission outcome.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PresentationOutputStatus {
    pub output_name: String,
    /// A client on this output holds a committed `Async` tearing hint.
    pub client_asked_to_tear: bool,
    /// `VRR_ENABLED` as the toggle actually took on this output, not as the
    /// policy asked for it this frame: a `use_vrr` the driver refused is
    /// cached so it is not retried every frame, and reporting the request
    /// instead said `true` for the rest of the session. A frame the loop
    /// skipped, or repeated, carries the same programmed value forward.
    pub vrr: bool,
    /// Whether this frame was submitted as an asynchronous (tearing) flip.
    pub tearing: bool,
    /// Stable snake_case blocker name when `tearing` is false.
    pub blocker: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirectScanoutStatus {
    pub enabled: bool,
    pub active: bool,
    pub current_window: Option<u64>,
    pub scanout_count: u64,
    pub bypass_time_ms: u64,
    pub candidate_count: usize,
    pub compositor_reason: String,
    pub kms_outputs: Vec<DirectScanoutOutputStatus>,
}

/// Storage of the output's current compositor framebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanoutBufferPath {
    Local,
    Prime,
    CpuCopy,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PresentationTimingOutputStatus {
    pub output_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanout_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanout_buffer_path: Option<ScanoutBufferPath>,
    /// Synchronization used by a confirmed cross-device primary plane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanout_sync: Option<String>,
    /// DRM fourcc on the primary plane, including any opaque substitution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanout_fourcc: Option<String>,
    /// Explicit DRM framebuffer modifier. Implicit layouts omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanout_modifier: Option<u64>,
    /// Changes on topology replacement, including reuse of a connector name.
    #[serde(default)]
    pub output_generation: u64,
    pub refresh_interval_ms: f64,
    pub last_vblank_monotonic_ms: Option<u64>,
    pub last_vblank_ago_ms: Option<u64>,
    pub frame_pending: bool,
    pub frame_pending_for_ms: Option<u64>,
    pub watchdog_timeout_ms: u64,
    pub frame_callback_roots: usize,
    pub visible_surface_count: usize,
    pub send_frame_callbacks: bool,
    /// Number of newer desktop frames merged into an already-deferred draw.
    #[serde(default)]
    pub coalesced_redraws: u64,
    #[serde(default)]
    pub resumed_redraws: u64,
    #[serde(default)]
    pub redraw_deferred: bool,
    /// Cursor-only assemblies that reused the previous desktop element.
    /// This counts render passes, independently of DRM completion.
    #[serde(default)]
    pub cursor_reuses: u64,
    /// Direct primary replacements queued without redrawing the desktop FBO.
    /// Completion is measured separately in `flips.direct_completed`.
    #[serde(default)]
    pub direct_repaints: u64,
    /// Matching DRM events only. Older backends may have no timing history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flips: Option<FlipTimingStatus>,
}

/// Cumulative counts for this output lifetime and the latest bounded window
/// of monotonic queue-to-page-flip-event intervals.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlipTimingStatus {
    /// Detect a modeset even when the previous resolution and rate were
    /// restored between two samples and the same output remains connected.
    #[serde(default)]
    pub modesets: u64,
    pub queued: u64,
    pub completed: u64,
    pub cancelled: u64,
    pub unmeasured: u64,
    /// Subset of unmeasured frames retired by a completed blocking atomic commit.
    #[serde(default)]
    pub blocking_repaints: u64,
    /// Watchdog deadlines at which a readable DRM fd got one more dispatch.
    #[serde(default)]
    pub watchdog_repolls: u64,
    pub stale_events: u64,
    pub queue_failures: u64,
    pub async_accepted: u64,
    /// Lifetime subsets of `completed`, independent of the quantile ring.
    #[serde(default)]
    pub async_completed: u64,
    #[serde(default)]
    pub direct_completed: u64,
    #[serde(default)]
    pub async_pending: bool,
    pub async_fallbacks: u64,
    pub async_timeouts: u64,
    pub last_async_errno: Option<i32>,
    pub sample_capacity: usize,
    pub synchronous: Option<FlipLatencyStatus>,
    pub asynchronous: Option<FlipLatencyStatus>,
}

/// Nearest-rank quantiles within one submission mode, in microseconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlipLatencyStatus {
    pub samples: usize,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PresentationTimingStatus {
    /// Same kernel monotonic clock as verified KMS presentation events.
    #[serde(default)]
    pub session_started_ns: u64,
    #[serde(default)]
    pub sampled_at_ns: u64,
    #[serde(default)]
    pub mixed_refresh_enabled: bool,
    #[serde(default)]
    pub async_flip_enabled: bool,
    pub any_frame_pending: bool,
    pub outputs: Vec<PresentationTimingOutputStatus>,
}

/// Latest color-delivery policy decision and the last presentation that was
/// actually observed for each output.
///
/// The policy decision is intentionally separate from `last_success`:
/// configuring a profile, installing KMS properties, or even queueing a
/// framebuffer does not prove that the display presented it. The actual route
/// may also become direct scanout on an individual output. Backends update
/// `last_success` only at their presentation-completion boundary (a DRM
/// page-flip/vblank for udev).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColorDeliveryStatus {
    pub schema_version: u32,
    pub observation: String,
    /// Monotonic count of output presentations promoted into `last_success`;
    /// policy evaluation, queue failure, and participation changes do not
    /// increment it.
    pub generation: u64,
    pub last_policy_decision: Option<ColorDeliveryPolicyDecisionStatus>,
    pub outputs: Vec<ColorDeliveryOutputStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColorDeliveryPolicyDecisionStatus {
    pub sequence: u64,
    pub composited_route: String,
    pub blocked: bool,
    pub reason: Option<String>,
    pub scene_linear_active: bool,
    pub linear_tail_safe: bool,
    /// Frame-tail classes observed outside the common linear workspace when
    /// this decision was evaluated. `Some([])` means the inventory ran and
    /// found none; `None` means it was not applicable or an older schema-v1
    /// payload did not record it. The inventory is diagnostic, not proof that
    /// any one class caused the selected route.
    #[serde(default, deserialize_with = "deserialize_linear_tail_blockers")]
    pub linear_tail_blockers: Option<Vec<String>>,
    /// Per-class view of the KMS-assembled external elements behind
    /// `linear_tail_blockers`: cursor, drag icon, session lock, and the top /
    /// overlay layer classes, each with its visibility and importability
    /// basis. `None` means the decision predates or skipped the external
    /// element plan (legacy path or older schema-v1 payload). The list is
    /// diagnostic; the route is still selected from the aggregate bits above.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_external_element_classes"
    )]
    pub external_elements: Option<Vec<ExternalElementClassStatus>>,
}

/// Diagnostic status of one KMS-assembled external element class for one
/// policy decision. All names are stable snake_case tokens; `outputs` lists
/// the participating outputs where the class produces pixels.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalElementClassStatus {
    /// The class and (when blocked) blocker wire name: one of `cursor`,
    /// `drag_icon`, `session_lock_surface`, `top_layer_surface`,
    /// `overlay_layer_surface`.
    pub class: String,
    /// The class produces pixels on at least one participating output.
    pub visible: bool,
    /// Every drawable surface passed the import precheck, so the
    /// common-linear adapter may own the class. `false` while hidden.
    pub importable: bool,
    /// Who assembles the class this frame: `kms_external` (outside the
    /// compositor texture), `common_linear` (internalized into the
    /// compositor's shared linear-sRGB target ahead of the per-output
    /// transform), or `none` (hidden).
    pub assembly: String,
    /// The contributed linear-tail blocker name when the class blocks.
    pub blocker: Option<String>,
    pub outputs: Vec<String>,
    /// Stable token stating the visibility/importability judgment.
    pub basis: String,
}

/// Maximum number of blocker classes accepted from either the typed status
/// schema or its JSON diagnostic representation.
pub const MAX_LINEAR_TAIL_BLOCKERS: usize = 32;
/// Maximum bytes in one stable or future blocker name.
pub const MAX_LINEAR_TAIL_BLOCKER_NAME_BYTES: usize = 64;
/// Maximum number of external element class entries accepted from the typed
/// status schema. The compositor emits one entry per class (currently five);
/// the bound only guards against malformed or future payloads.
pub const MAX_EXTERNAL_ELEMENT_CLASSES: usize = 16;

/// Stable blocker names recognized by the current compositor. Future names
/// that satisfy the grammar remain valid and are counted as unknown.
/// `top_or_overlay_layer_surface` is the legacy aggregate from before the
/// per-layer split; it stays recognized so recorded payloads keep classifying
/// as known, but the compositor now emits only the granular names.
/// `capture_readback` is likewise retained for recorded payloads but no longer
/// emitted: capture derives from the compositor's explicitly encoded
/// independent view and never constrains the route. `compositor_encoded_tail`
/// remains, now emitted only when the common-linear target itself is
/// unavailable; visible encoded-only frame-tail overlays report under their
/// own per-class names (the compositor's tail-domain table). Names of classes
/// since migrated to common-linear-aware (`workspace_transition_overlay`,
/// `tab_bar_overlay`, `particle_overlay`, `edge_glow_overlay`,
/// `postprocess_filter`, `toast_overlay`, `osd_overlay`, `debug_hud_overlay`,
/// `system_ui_overlay`) stay recognized
/// for recorded payloads but are no longer emitted.
pub(crate) const LINEAR_TAIL_BLOCKER_NAMES: [&str; 20] = [
    "compositor_encoded_tail",
    "capture_readback",
    "session_lock_surface",
    "drag_icon",
    "cursor",
    "top_or_overlay_layer_surface",
    "top_layer_surface",
    "overlay_layer_surface",
    "workspace_transition_overlay",
    "tab_bar_overlay",
    "particle_overlay",
    "edge_glow_overlay",
    "postprocess_filter",
    "debug_hud_overlay",
    "annotation_overlay",
    "screenshot_toolbar_overlay",
    "toast_overlay",
    "osd_overlay",
    "system_ui_overlay",
    "recording_region_overlay",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinearTailInventoryObservation {
    Unknown,
    ObservedClear,
    ObservedBlocked,
    Malformed,
}

impl LinearTailInventoryObservation {
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::ObservedClear => "observed_clear",
            Self::ObservedBlocked => "observed_blocked",
            Self::Malformed => "malformed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinearTailInventoryIssue {
    NonArray,
    TooManyBlockers,
    NonStringBlocker,
    InvalidBlockerName,
    DuplicateBlocker,
    MissingSafeFlag,
    SafeFlagMismatch,
}

impl LinearTailInventoryIssue {
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::NonArray => "non_array",
            Self::TooManyBlockers => "too_many_blockers",
            Self::NonStringBlocker => "non_string_blocker",
            Self::InvalidBlockerName => "invalid_blocker_name",
            Self::DuplicateBlocker => "duplicate_blocker",
            Self::MissingSafeFlag => "missing_safe_flag",
            Self::SafeFlagMismatch => "safe_flag_mismatch",
        }
    }
}

/// Content-free classification of one linear-tail inventory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinearTailInventorySummary {
    pub observation: LinearTailInventoryObservation,
    pub issue: Option<LinearTailInventoryIssue>,
    pub blocker_count: usize,
    pub known_blocker_count: usize,
    pub unknown_blocker_count: usize,
}

impl LinearTailInventorySummary {
    #[must_use]
    pub const fn is_consistent(self) -> bool {
        self.issue.is_none()
    }
}

impl ColorDeliveryPolicyDecisionStatus {
    /// Whether an observed inventory agrees with its aggregate safety bit.
    /// `None` remains valid because legacy/inapplicable payloads are unknown;
    /// unknown future blocker names are accepted, while empty names and
    /// duplicates are rejected as malformed diagnostics.
    #[must_use]
    pub fn linear_tail_inventory_consistent(&self) -> bool {
        self.linear_tail_inventory_summary().is_consistent()
    }

    /// Classify unknown, clear, blocked, and malformed inventories while
    /// keeping future valid names forward-compatible.
    #[must_use]
    pub fn linear_tail_inventory_summary(&self) -> LinearTailInventorySummary {
        match self.linear_tail_blockers.as_deref() {
            None => summarize_linear_tail_names(Some(self.linear_tail_safe), None),
            Some(blockers) if blockers.len() > MAX_LINEAR_TAIL_BLOCKERS => {
                malformed_linear_tail_summary(LinearTailInventoryIssue::TooManyBlockers)
            }
            Some(blockers) => summarize_linear_tail_names(
                Some(self.linear_tail_safe),
                Some(blockers.iter().map(String::as_str).collect()),
            ),
        }
    }

    /// The observed blocker list, distinguishing unknown (`None`) from an
    /// observed clear inventory (`Some([])`).
    #[must_use]
    pub fn observed_linear_tail_blockers(&self) -> Option<&[String]> {
        self.linear_tail_blockers.as_deref()
    }
}

pub(crate) fn linear_tail_blocker_name_is_valid(blocker: &str) -> bool {
    !blocker.is_empty()
        && blocker.len() <= MAX_LINEAR_TAIL_BLOCKER_NAME_BYTES
        && blocker
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

#[must_use]
pub fn is_known_linear_tail_blocker_name(blocker: &str) -> bool {
    LINEAR_TAIL_BLOCKER_NAMES.contains(&blocker)
}

fn malformed_linear_tail_summary(issue: LinearTailInventoryIssue) -> LinearTailInventorySummary {
    LinearTailInventorySummary {
        observation: LinearTailInventoryObservation::Malformed,
        issue: Some(issue),
        blocker_count: 0,
        known_blocker_count: 0,
        unknown_blocker_count: 0,
    }
}

fn summarize_linear_tail_names(
    safe: Option<bool>,
    blockers: Option<Vec<&str>>,
) -> LinearTailInventorySummary {
    let Some(blockers) = blockers else {
        return LinearTailInventorySummary {
            observation: LinearTailInventoryObservation::Unknown,
            issue: None,
            blocker_count: 0,
            known_blocker_count: 0,
            unknown_blocker_count: 0,
        };
    };
    if blockers.len() > MAX_LINEAR_TAIL_BLOCKERS {
        return malformed_linear_tail_summary(LinearTailInventoryIssue::TooManyBlockers);
    }
    if blockers
        .iter()
        .any(|blocker| !linear_tail_blocker_name_is_valid(blocker))
    {
        return malformed_linear_tail_summary(LinearTailInventoryIssue::InvalidBlockerName);
    }
    if blockers
        .iter()
        .enumerate()
        .any(|(index, blocker)| blockers[..index].contains(blocker))
    {
        return malformed_linear_tail_summary(LinearTailInventoryIssue::DuplicateBlocker);
    }
    let blocker_count = blockers.len();
    let known_blocker_count = blockers
        .iter()
        .filter(|blocker| is_known_linear_tail_blocker_name(blocker))
        .count();
    let summary = LinearTailInventorySummary {
        observation: if blockers.is_empty() {
            LinearTailInventoryObservation::ObservedClear
        } else {
            LinearTailInventoryObservation::ObservedBlocked
        },
        issue: if safe.is_none() {
            Some(LinearTailInventoryIssue::MissingSafeFlag)
        } else if safe != Some(blockers.is_empty()) {
            Some(LinearTailInventoryIssue::SafeFlagMismatch)
        } else {
            None
        },
        blocker_count,
        known_blocker_count,
        unknown_blocker_count: blocker_count.saturating_sub(known_blocker_count),
    };
    if summary.issue.is_some() {
        LinearTailInventorySummary {
            observation: LinearTailInventoryObservation::Malformed,
            ..summary
        }
    } else {
        summary
    }
}

pub(crate) fn summarize_linear_tail_inventory_value(
    safe: Option<bool>,
    value: Option<&serde_json::Value>,
) -> LinearTailInventorySummary {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return summarize_linear_tail_names(safe, None);
    };
    let Some(blockers) = value.as_array() else {
        return malformed_linear_tail_summary(LinearTailInventoryIssue::NonArray);
    };
    if blockers.len() > MAX_LINEAR_TAIL_BLOCKERS {
        return malformed_linear_tail_summary(LinearTailInventoryIssue::TooManyBlockers);
    }
    let Some(names) = blockers
        .iter()
        .map(serde_json::Value::as_str)
        .collect::<Option<Vec<_>>>()
    else {
        return malformed_linear_tail_summary(LinearTailInventoryIssue::NonStringBlocker);
    };
    summarize_linear_tail_names(safe, Some(names))
}

fn deserialize_linear_tail_blockers<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptionalInventoryVisitor;
    struct InventoryVisitor;
    struct BoundedBlockerName(String);

    impl<'de> Deserialize<'de> for BoundedBlockerName {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct NameVisitor;

            impl serde::de::Visitor<'_> for NameVisitor {
                type Value = BoundedBlockerName;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    write!(
                        formatter,
                        "a blocker name of at most {MAX_LINEAR_TAIL_BLOCKER_NAME_BYTES} bytes"
                    )
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    if value.len() > MAX_LINEAR_TAIL_BLOCKER_NAME_BYTES {
                        return Err(E::custom("linear-tail blocker name exceeds its byte limit"));
                    }
                    Ok(BoundedBlockerName(value.to_owned()))
                }

                fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    if value.len() > MAX_LINEAR_TAIL_BLOCKER_NAME_BYTES {
                        return Err(E::custom("linear-tail blocker name exceeds its byte limit"));
                    }
                    Ok(BoundedBlockerName(value))
                }
            }

            deserializer.deserialize_string(NameVisitor)
        }
    }

    impl<'de> serde::de::Visitor<'de> for OptionalInventoryVisitor {
        type Value = Option<Vec<String>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or a bounded linear-tail blocker array")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_seq(InventoryVisitor).map(Some)
        }
    }

    impl<'de> serde::de::Visitor<'de> for InventoryVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a bounded linear-tail blocker array")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut blockers = Vec::with_capacity(
                sequence
                    .size_hint()
                    .unwrap_or(0)
                    .min(MAX_LINEAR_TAIL_BLOCKERS),
            );
            while blockers.len() < MAX_LINEAR_TAIL_BLOCKERS {
                let Some(blocker) = sequence.next_element::<BoundedBlockerName>()? else {
                    return Ok(blockers);
                };
                blockers.push(blocker.0);
            }
            if sequence.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom(
                    "linear-tail blocker inventory exceeds its entry limit",
                ));
            }
            Ok(blockers)
        }
    }

    deserializer.deserialize_option(OptionalInventoryVisitor)
}

fn deserialize_external_element_classes<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<ExternalElementClassStatus>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptionalClassesVisitor;
    struct ClassesVisitor;

    impl<'de> serde::de::Visitor<'de> for OptionalClassesVisitor {
        type Value = Option<Vec<ExternalElementClassStatus>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or a bounded external element class array")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_seq(ClassesVisitor).map(Some)
        }
    }

    impl<'de> serde::de::Visitor<'de> for ClassesVisitor {
        type Value = Vec<ExternalElementClassStatus>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a bounded external element class array")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut classes = Vec::with_capacity(
                sequence
                    .size_hint()
                    .unwrap_or(0)
                    .min(MAX_EXTERNAL_ELEMENT_CLASSES),
            );
            while classes.len() < MAX_EXTERNAL_ELEMENT_CLASSES {
                let Some(class) = sequence.next_element::<ExternalElementClassStatus>()? else {
                    return Ok(classes);
                };
                classes.push(class);
            }
            if sequence.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom(
                    "external element class list exceeds its entry limit",
                ));
            }
            Ok(classes)
        }
    }

    deserializer.deserialize_option(OptionalClassesVisitor)
}

#[cfg(test)]
mod linear_tail_inventory_tests {
    use super::*;

    fn status(safe: bool, blockers: Option<Vec<&str>>) -> ColorDeliveryPolicyDecisionStatus {
        ColorDeliveryPolicyDecisionStatus {
            sequence: 1,
            composited_route: "global_srgb_fallback".into(),
            blocked: false,
            reason: None,
            scene_linear_active: true,
            linear_tail_safe: safe,
            linear_tail_blockers: blockers
                .map(|blockers| blockers.into_iter().map(ToOwned::to_owned).collect()),
            external_elements: None,
        }
    }

    #[test]
    fn summaries_distinguish_unknown_clear_blocked_and_future_names() {
        let unknown = status(false, None).linear_tail_inventory_summary();
        assert_eq!(unknown.observation, LinearTailInventoryObservation::Unknown);
        assert!(unknown.is_consistent());

        let clear = status(true, Some(Vec::new())).linear_tail_inventory_summary();
        assert_eq!(
            clear.observation,
            LinearTailInventoryObservation::ObservedClear
        );
        assert_eq!(clear.blocker_count, 0);

        let blocked =
            status(false, Some(vec!["cursor", "future_blocker_2"])).linear_tail_inventory_summary();
        assert_eq!(
            blocked.observation,
            LinearTailInventoryObservation::ObservedBlocked
        );
        assert_eq!(blocked.blocker_count, 2);
        assert_eq!(blocked.known_blocker_count, 1);
        assert_eq!(blocked.unknown_blocker_count, 1);
        assert!(blocked.is_consistent());
        assert!(is_known_linear_tail_blocker_name("cursor"));
        assert!(!is_known_linear_tail_blocker_name("future_blocker_2"));
    }

    #[test]
    fn raw_inventory_classification_reports_one_stable_issue() {
        let cases = [
            (
                Some(false),
                serde_json::json!("cursor"),
                LinearTailInventoryIssue::NonArray,
            ),
            (
                Some(false),
                serde_json::json!(["cursor", 1]),
                LinearTailInventoryIssue::NonStringBlocker,
            ),
            (
                Some(false),
                serde_json::json!(["Bad-Name"]),
                LinearTailInventoryIssue::InvalidBlockerName,
            ),
            (
                Some(false),
                serde_json::json!(["cursor", "cursor"]),
                LinearTailInventoryIssue::DuplicateBlocker,
            ),
            (
                None,
                serde_json::json!(["cursor"]),
                LinearTailInventoryIssue::MissingSafeFlag,
            ),
            (
                Some(true),
                serde_json::json!(["cursor"]),
                LinearTailInventoryIssue::SafeFlagMismatch,
            ),
        ];
        for (safe, value, expected) in cases {
            let summary = summarize_linear_tail_inventory_value(safe, Some(&value));
            assert_eq!(
                summary.observation,
                LinearTailInventoryObservation::Malformed
            );
            assert_eq!(summary.issue, Some(expected));
            assert!(!summary.is_consistent());
        }
    }

    #[test]
    fn blocker_entry_limit_applies_to_typed_raw_and_deserialized_schemas() {
        let blockers = vec!["future"; MAX_LINEAR_TAIL_BLOCKERS + 1];
        let typed = status(false, Some(blockers.clone())).linear_tail_inventory_summary();
        assert_eq!(typed.issue, Some(LinearTailInventoryIssue::TooManyBlockers));

        let raw = serde_json::json!(blockers);
        assert_eq!(
            summarize_linear_tail_inventory_value(Some(false), Some(&raw)).issue,
            Some(LinearTailInventoryIssue::TooManyBlockers)
        );

        let encoded = serde_json::json!({
            "sequence": 1,
            "composited_route": "global_srgb_fallback",
            "blocked": false,
            "reason": null,
            "scene_linear_active": true,
            "linear_tail_safe": false,
            "linear_tail_blockers": blockers,
        });
        assert!(serde_json::from_value::<ColorDeliveryPolicyDecisionStatus>(encoded).is_err());

        let huge_name = serde_json::json!({
            "sequence": 1,
            "composited_route": "global_srgb_fallback",
            "blocked": false,
            "reason": null,
            "scene_linear_active": true,
            "linear_tail_safe": false,
            "linear_tail_blockers": ["x".repeat(1024 * 1024)],
        });
        assert!(serde_json::from_value::<ColorDeliveryPolicyDecisionStatus>(huge_name).is_err());
    }

    #[test]
    fn blocker_name_table_stays_unique_and_recognizes_split_layer_names() {
        let mut sorted = LINEAR_TAIL_BLOCKER_NAMES.to_vec();
        sorted.sort_unstable();
        let before = sorted.len();
        sorted.dedup();
        assert_eq!(sorted.len(), before, "blocker name table must not repeat");

        for name in [
            "cursor",
            "drag_icon",
            "session_lock_surface",
            "top_layer_surface",
            "overlay_layer_surface",
        ] {
            assert!(is_known_linear_tail_blocker_name(name), "{name}");
            assert!(linear_tail_blocker_name_is_valid(name), "{name}");
        }
        // The pre-split aggregate stays recognized for recorded payloads even
        // though the compositor no longer emits it.
        assert!(is_known_linear_tail_blocker_name(
            "top_or_overlay_layer_surface"
        ));
    }

    #[test]
    fn external_element_classes_serialize_bounded_and_legacy_absent() {
        let mut decision = status(false, Some(vec!["cursor"]));
        assert_eq!(decision.external_elements, None);
        // Legacy schema-v1 payloads never carried the field; absence and an
        // explicit null both decode as not-applicable.
        let encoded = serde_json::to_value(&decision).unwrap();
        assert!(encoded.get("external_elements").is_none());
        let decoded: ColorDeliveryPolicyDecisionStatus = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.external_elements, None);
        let with_null = serde_json::json!({
            "sequence": 1,
            "composited_route": "global_srgb_fallback",
            "blocked": false,
            "reason": null,
            "scene_linear_active": true,
            "linear_tail_safe": false,
            "linear_tail_blockers": ["cursor"],
            "external_elements": null,
        });
        let decoded: ColorDeliveryPolicyDecisionStatus = serde_json::from_value(with_null).unwrap();
        assert_eq!(decoded.external_elements, None);

        decision.external_elements = Some(vec![ExternalElementClassStatus {
            class: "cursor".into(),
            visible: true,
            importable: true,
            assembly: "kms_external".into(),
            blocker: Some("cursor".into()),
            outputs: vec!["HDMI-A-1".into()],
            basis: "pointer_on_output".into(),
        }]);
        let encoded = serde_json::to_value(&decision).unwrap();
        assert_eq!(encoded["external_elements"][0]["class"], "cursor");
        assert_eq!(encoded["external_elements"][0]["assembly"], "kms_external");
        let decoded: ColorDeliveryPolicyDecisionStatus = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, decision);

        let entry = serde_json::json!({
            "class": "cursor",
            "visible": true,
            "importable": true,
            "assembly": "kms_external",
            "blocker": "cursor",
            "outputs": [],
            "basis": "pointer_on_output",
        });
        let too_many = serde_json::json!({
            "sequence": 1,
            "composited_route": "global_srgb_fallback",
            "blocked": false,
            "reason": null,
            "scene_linear_active": true,
            "linear_tail_safe": false,
            "linear_tail_blockers": ["cursor"],
            "external_elements": vec![entry; MAX_EXTERNAL_ELEMENT_CLASSES + 1],
        });
        assert!(serde_json::from_value::<ColorDeliveryPolicyDecisionStatus>(too_many).is_err());
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColorDeliveryOutputStatus {
    pub output_name: String,
    /// Whether the output currently participates in presentation (not DPMS
    /// off or soft-disabled). Aggregate diagnostics ignore inactive outputs;
    /// the udev backend also invalidates their success record across a
    /// participation epoch so re-enable starts unknown until its first vblank.
    pub participating: bool,
    pub last_success: Option<ColorDeliveryPresentationStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColorDeliveryPresentationStatus {
    pub generation: u64,
    /// Policy decision under which this framebuffer was queued. Consumers can
    /// use the observed sequence set to distinguish a stable cohort from a
    /// multi-output transition; an older sequence may still be the latest
    /// framebuffer physically visible on that output.
    pub policy_sequence: u64,
    pub route: String,
    pub working_space: String,
    pub target_transfer_function: String,
    pub target_primaries: String,
    pub hdr_metadata_active: bool,
    pub colorspace_signal: String,
    pub fallback_reason: Option<String>,
    pub presented_at_monotonic_ms: Option<u64>,
    pub presented_ago_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct ScreenInfo {
    pub width: i32,
    pub height: i32,
}

/// Global output rectangle targeted by a non-locking system-UI surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SystemUiViewport {
    /// Global compositor coordinates. Origins are signed because outputs may
    /// sit left of or above the primary output.
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl SystemUiViewport {
    #[must_use]
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Option<Self> {
        (width > 0 && height > 0).then_some(Self {
            x,
            y,
            width,
            height,
        })
    }

    #[must_use]
    pub fn fullscreen(width: i32, height: i32) -> Self {
        Self {
            x: 0,
            y: 0,
            width: width.max(1),
            height: height.max(1),
        }
    }

    #[must_use]
    pub fn rect(self) -> [f32; 4] {
        [
            self.x as f32,
            self.y as f32,
            self.width as f32,
            self.height as f32,
        ]
    }
}

/// One output covered by a per-monitor lock, in global compositor
/// coordinates.
///
/// The shade is the whole feature the compositor can see: an opaque
/// rectangle drawn above every client, the status bar and the workspace
/// overlays on that output, and drawn before the frame is captured so a
/// screenshot or a screen recording shows the shade rather than what is
/// behind it. Everything else a lock means — where focus may land, what a
/// click does, who may lift it — stays in JWM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonitorShade {
    /// JWM's monitor number, carried for logs and debugging only.
    pub num: i32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl MonitorShade {
    #[must_use]
    pub fn new(num: i32, x: i32, y: i32, width: i32, height: i32) -> Option<Self> {
        (width > 0 && height > 0).then_some(Self {
            num,
            x,
            y,
            width,
            height,
        })
    }

    #[must_use]
    pub fn rect(self) -> [f32; 4] {
        [
            self.x as f32,
            self.y as f32,
            self.width as f32,
            self.height as f32,
        ]
    }

    #[must_use]
    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x)
            && y >= f64::from(self.y)
            && x < f64::from(self.x.saturating_add(self.width))
            && y < f64::from(self.y.saturating_add(self.height))
    }
}

/// The calculator has one copy target. Ranked pickers also show a count,
/// and the launcher and switcher advertise visible-row shortcuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemUiPicker {
    Launcher,
    Calculator,
    Switcher,
    Clipboard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorFormat {
    Hex,
    Rgb,
    Hsl,
}

impl ColorFormat {
    pub(crate) const ALL: [Self; 3] = [Self::Hex, Self::Rgb, Self::Hsl];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Hex => "HEX",
            Self::Rgb => "RGB",
            Self::Hsl => "HSL",
        }
    }
}

/// Left-to-right order is also the order of the F1–F6 shortcuts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipboardSeparator {
    #[default]
    Lines,
    Space,
    Comma,
    Tab,
    Csv,
    Json,
}

impl ClipboardSeparator {
    pub(crate) const ALL: [Self; 6] = [
        Self::Lines,
        Self::Space,
        Self::Comma,
        Self::Tab,
        Self::Csv,
        Self::Json,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Lines => "Lines",
            Self::Space => "Space",
            Self::Comma => "Comma",
            Self::Tab => "Tab",
            Self::Csv => "CSV",
            Self::Json => "JSON",
        }
    }

    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Lines => "\n",
            Self::Space => " ",
            Self::Comma => ", ",
            Self::Tab => "\t",
            Self::Csv | Self::Json => ",",
        }
    }
}

/// Adjacent moves in the user-defined order never wrap at a list boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveDirection {
    Up,
    Down,
}

impl MoveDirection {
    pub(crate) const ALL: [Self; 2] = [Self::Up, Self::Down];

    pub(crate) fn hint(shortcuts: [bool; 2]) -> &'static str {
        match shortcuts {
            [true, true] => "Ctrl+↑/↓ move   ",
            [true, false] => "Ctrl+↑ move   ",
            [false, true] => "Ctrl+↓ move   ",
            _ => "",
        }
    }

    pub(crate) fn neighbor(self, index: usize, len: usize) -> Option<usize> {
        if index >= len {
            return None;
        }
        match self {
            Self::Up => index.checked_sub(1),
            Self::Down => (index + 1 < len).then_some(index + 1),
        }
    }
}

/// Pin file slots, not catalog or result indices. A filtered neighbor
/// need not be adjacent in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinMove {
    pub from: usize,
    pub to: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinControls {
    pub moves: [Option<PinMove>; 2],
    pub shortcuts: [bool; 2],
}

/// The action and entry ID together identify a button across panel repaints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardAction {
    Color(ColorFormat),
    CleanLink,
    Host,
    JoinLines,
    Dedent,
    UniqueLines,
    FormatJson,
    CompactJson,
    CopyMarked(ClipboardSeparator),
    SetSeparator(ClipboardSeparator),
    MoveMarked(u64, MoveDirection),
}

impl ClipboardAction {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Color(f) => f.name(),
            Self::CleanLink => "Clean link",
            Self::Host => "Host",
            Self::JoinLines => "Join lines",
            Self::Dedent => "Dedent",
            Self::UniqueLines => "Unique lines",
            Self::FormatJson => "Format JSON",
            Self::CompactJson => "Compact JSON",
            Self::CopyMarked(_) => "Copy selection",
            Self::SetSeparator(separator) => separator.label(),
            Self::MoveMarked(_, MoveDirection::Up) => "Move up",
            Self::MoveMarked(_, MoveDirection::Down) => "Move down",
        }
    }
}

/// Highlight in the combined output, independent of a filtered history row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipboardOrder {
    pub id: u64,
    pub index: usize,
    pub count: usize,
}

impl ClipboardOrder {
    #[cfg(any(test, feature = "x11-backends", feature = "wayland-backends"))]
    pub(crate) fn action(self, direction: MoveDirection) -> Option<ClipboardAction> {
        direction.neighbor(self.index, self.count)?;
        Some(ClipboardAction::MoveMarked(self.id, direction))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClipboardPreview {
    pub order: Option<ClipboardOrder>,
    pub id: u64,
    pub swatch: Option<[f32; 4]>,
    /// Bounded preview of the result. Never used as clipboard data.
    pub cleaned_link: Option<String>,
    /// Single-copy variants use one slot per F-key. A marked selection uses
    /// the first slot for Enter and all six F-keys for the separator strip.
    pub actions: [Option<(ClipboardAction, String)>; 3],
    /// Additional single-copy actions on F4 and F5.
    pub json: [bool; 2],
    pub shortcuts: [bool; ClipboardSeparator::ALL.len()],
}

impl ClipboardPreview {
    pub(crate) fn action(&self, slot: usize) -> Option<ClipboardAction> {
        match slot {
            3 if self.json[0] => Some(ClipboardAction::FormatJson),
            4 if self.json[1] => Some(ClipboardAction::CompactJson),
            _ => self.actions.get(slot)?.as_ref().map(|(action, _)| *action),
        }
    }

    pub(crate) const SINGLE_SHORTCUTS: [bool; ClipboardSeparator::ALL.len()] =
        [true, true, true, false, false, false];

    #[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
    pub(crate) fn separator(&self) -> Option<ClipboardSeparator> {
        match self.actions[0] {
            Some((ClipboardAction::CopyMarked(separator), _)) => Some(separator),
            _ => None,
        }
    }

    pub(crate) fn color(id: u64, rgba: [f32; 4], literals: [String; 3]) -> Self {
        let mut names = literals.into_iter();
        Self {
            id,
            swatch: Some(rgba),
            order: None,
            cleaned_link: None,
            json: [false; 2],
            actions: ColorFormat::ALL
                .map(|f| names.next().map(|text| (ClipboardAction::Color(f), text))),
            shortcuts: Self::SINGLE_SHORTCUTS,
        }
    }
}

/// Measured sRGB pixels for a single text contrast sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContrastAnswer {
    pub foreground: [u8; 4],
    pub background: [u8; 4],
    pub ratio: f64,
    /// Original composited text color when the copy target is a suggested HEX.
    pub suggested_from: Option<[u8; 4]>,
}

/// Only one illustration can occupy the calculator's single copy target.
#[derive(Clone, Debug, PartialEq)]
pub enum CalculatorVisual {
    Clock(ClockAnswer),
    /// One copy target containing the source and destinations in input order.
    Meeting(std::sync::Arc<[ClockAnswer]>),
    Contrast(ContrastAnswer),
}

/// Destination shown in a launcher clock answer. The timestamp and
/// offset are local to that destination and fixed for the current edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClockAnswer {
    pub city: String,
    pub time: chrono::NaiveDateTime,
    pub offset: chrono::FixedOffset,
    /// Named zones need their transition rules as well as today's offset.
    /// Explicit UTC offsets remain fixed when stepping through a meeting.
    pub time_zone: Option<chrono_tz::Tz>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeetingAction {
    Earlier,
    Reset,
    Later,
}

impl MeetingAction {
    pub(crate) const ALL: [Self; 3] = [Self::Earlier, Self::Reset, Self::Later];
}

/// Bounded content for the current picker selection. Image
/// pixels stay in the compositor's icon cache or window textures.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PickerDetail {
    pub category: &'static str,
    pub title: String,
    pub body: String,
    pub caption: String,
    pub clipboard: Option<Box<ClipboardPreview>>,
}

/// One read-only presentation of an activity. The WM owns its action
/// identity and the list row remains the only input target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityRow {
    pub kind: xbar_core::LiveActivityKind,
    pub tone: xbar_core::LiveActivityTone,
    pub title: String,
    pub detail: String,
    pub action: &'static str,
}

/// One validated MRU slot. An unavailable client keeps its place but has
/// neither a renderable identity nor private window metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwitcherCard {
    pub window: Option<WindowId>,
    pub title: String,
    pub application: String,
    /// Monitor number shown by the list switcher for another display.
    pub other_screen: Option<i32>,
    pub minimized: bool,
    /// One-based position among this application's eligible snapshot rows.
    pub ordinal: usize,
    pub count: usize,
    /// Opaque, page-local identity for cards reachable with the same-app
    /// shortcut. Never infer membership from a shortened display name.
    pub cycle_group: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwitcherCards {
    /// A workspace inspection uses the same window strip with a return path.
    pub workspace: Option<String>,
    pub cards: Vec<SwitcherCard>,
    /// Optional app isolation on top of the ordinary Alt+Tab snapshot.
    pub app_filter: bool,
    pub app_shortcut: bool,
    /// A grouped view has one representative for each matching application.
    pub grouped: bool,
    pub group_shortcut: bool,
    pub isolated_app: Option<String>,
    /// Size of the opening window set when searching, before filtering.
    pub search_total: Option<usize>,
    /// Ctrl+U can clear the query without re-triggering a switcher binding.
    pub clear_shortcut: bool,
    pub application_only: bool,
    pub release: String,
}

/// A placement choice paired with the switcher's live candidate cards.
/// Rectangles use global compositor coordinates. Ratio is left to right.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SnapAssist {
    pub work_area: CompositorRect,
    pub anchor: CompositorRect,
    pub companion: CompositorRect,
    pub ratio: u8,
}

/// Key sequence and its action stay separate, independent of font metrics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutRow {
    pub keys: String,
    pub action: String,
    /// Derived from the original binding, before formatting its label.
    pub scope: ShortcutScope,
}

/// Visual treatment for a visible wallpaper row. Never a path to load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WallpaperRow {
    pub category: WallpaperScope,
    pub current: bool,
    pub scene: Option<&'static str>,
    pub detail: String,
}

/// UTF-8 byte positions on grapheme boundaries in a non-secret search.
/// Equal endpoints represent a caret. Direction matters when extending.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SystemUiQueryCursor {
    pub anchor: usize,
    pub caret: usize,
}

/// Backend-neutral compositor UI drawn above every client. Input and policy
/// live in JWM; backends only present this snapshot as a styled panel:
/// headline, optional search field, list rows (one optionally highlighted),
/// and a footer hint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SystemUiOverlay {
    pub title: String,
    /// Display text for the input field. Passwords arrive already masked.
    pub query: Option<String>,
    /// A writable search field. Suppressed for secrets and confirmation prompts.
    pub query_prompt: Option<&'static str>,
    /// A masked editor with fixed Cancel and Submit actions, separate from search.
    pub password_prompt: Option<PasswordPrompt>,
    /// A live, owned settings preview can be committed independently of its list.
    pub preview_actions: bool,
    /// Keyboard focus in the fixed footer. The result cursor is kept separately.
    pub preview_focus: Option<PreviewAction>,
    pub items: Vec<String>,
    /// Row in `items` the renderer highlights with a selection pill.
    pub selected: Option<usize>,
    pub hint: String,
    /// Where `items` sits in a longer list, when the window manager is only
    /// sending a slice of one. `None` means everything there is to show is on
    /// screen.
    pub scroll: Option<ScrollWindow>,
    pub picker: Option<SystemUiPicker>,
    /// Search scopes stay reachable even when the selected provider has no rows.
    pub search_tabs: Option<SearchTabs>,
    /// Six weeks of day targets and fixed navigation controls.
    pub calendar: Option<CalendarGrid>,
    /// Friendly labels for exactly the visible shortcut lines and scroll guard.
    pub shortcuts: Vec<ShortcutRow>,
    pub wallpaper_rows: Vec<WallpaperRow>,
    pub wallpaper_timeline: Option<WallpaperTimeline>,
    /// The keyboard switcher shares the list's visible indices and actions.
    pub switcher: Option<SwitcherCards>,
    pub snap_assist: Option<SnapAssist>,
    /// Shift+Enter can restore the selected minimized pair.
    pub switcher_can_restore_pair: bool,
    pub picker_detail: Option<PickerDetail>,
    pub pin_controls: Option<PinControls>,
    pub calculator_visual: Option<CalculatorVisual>,
    pub activity_rows: Vec<ActivityRow>,
    pub quiet_bar:
        Option<Box<crate::backend::compositor_common::system_ui_panel::notices::QuietHeader>>,
    pub notice_board:
        Option<Box<crate::backend::compositor_common::system_ui_panel::notices::NoticeBoard>>,
    /// Bindings with priority over numbered rows. Bit zero represents digit 1.
    pub reserved_digits: u16,
    /// Secondary text for the visible results, including any scrolling guard.
    pub row_details: Vec<String>,
    /// This panel can use the optional Control Center material.
    pub control_center: bool,
    /// The Hub field accepts clicks before it takes over letter shortcuts.
    pub hub_search_active: bool,
    /// Whole-card grid with the same visual indices as the linear control list.
    pub hub_grid:
        Option<std::sync::Arc<crate::backend::compositor_common::system_ui_panel::hub::HubGrid>>,
    /// A lock overlay is opaque; other system UI dims the current desktop.
    pub locked: bool,
    /// Whether this lock card is one monitor's unlock prompt rather than the
    /// session lock. Only a session lock owns every output; a per-monitor
    /// prompt is drawn inside `viewport`, over the shade that output already
    /// carries. `locked` still decides the styling, so the card looks the
    /// same either way.
    pub monitor_lock: bool,
    /// Global rectangle of the output this non-locking panel belongs to.
    /// Invalid/default rectangles safely fall back to the compositor's full
    /// virtual screen. Locked overlays always ignore this field and use the
    /// full screen, preserving the lock's security boundary.
    pub viewport: SystemUiViewport,
    /// Effective output scale for unlocked system-UI card panels, or legacy 1×.
    pub content_scale: Option<f32>,
    /// Set by the layout picker, which is drawn as a film strip of layout
    /// thumbnails instead of the list card.
    pub filmstrip: Option<LayoutFilmstrip>,
    /// Set by the tags overview, which is drawn as a grid of per-tag
    /// wireframe cells instead of the list card.
    pub tags_grid: Option<TagsGrid>,
    /// Set by the wallpaper picker: the highlighted candidate's file path,
    /// re-sent on every selection move. The compositor decodes it
    /// asynchronously into a thumbnail drawn beside the list card. Strings
    /// stay strings across this boundary — pixels never cross it. A payload
    /// without the field (any other panel, or none) retires the preview.
    pub side_preview: Option<String>,
    /// Local seconds since midnight for a time-based wallpaper thumbnail.
    pub side_preview_second: Option<u32>,
    /// The launcher, restore picker or window switcher's highlighted window.
    /// Live or retained pixels are drawn without restoring, moving or focusing it.
    pub window_preview: Option<WindowId>,
    /// Continue only this already-intercepted WM swipe while its preview is
    /// drawn. A fresh Begin or another modal never inherits that ownership.
    pub touchpad_swipe_id: Option<u64>,
    /// The search field is selected for replace after a click in it.
    pub query_selected: bool,
    /// Absent for the default position at the end and for masked text.
    pub query_cursor: Option<SystemUiQueryCursor>,
    /// While the pointer is dragging the list scroll track, the thumb sits
    /// at this `0..=1` fraction instead of at the windowed-list position.
    pub scroll_drag_t: Option<f32>,
    /// Native pill toggle switches (Night Light, Do Not Disturb, Caffeine).
    pub switches: Vec<SystemUiSwitch>,
    /// Visual-only brightness rail; pointer mapping stays with the original row.
    pub brightness_rail: Option<SystemUiControlRail>,
    /// Visual-only volume rail, sharing the original row's hit span.
    pub volume_rail: Option<SystemUiControlRail>,
    /// Mini palette swatches rendered on Theme picker rows.
    pub theme_swatches: Vec<SystemUiThemeSwatch>,
    /// Subtle horizontal hairlines extending to the right of section headings.
    pub section_rules: Vec<SystemUiSectionRule>,
    /// A fractional first row plus one guard row for continuous list scrolling.
    /// Appended status/prompt rows stay below this scrolling region.
    pub list_viewport: Option<SystemUiListViewport>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemUiSwitch {
    /// Stable compositor spring slot (`0` = Night Light, `1` = Do Not Disturb, `2` = Caffeine).
    pub slot: u8,
    /// Visible row in `items`.
    pub row: usize,
    /// Authoritative on/off state.
    pub on: bool,
    /// Horizontal `[start, width]` pixel span of the `[ on ]`/`[ off ]` text badge.
    pub span: [f32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemUiThemeSwatch {
    pub row: usize,
    pub label_width: u32,
    pub surface: [f32; 4],
    pub accent: [f32; 4],
    pub ink: [f32; 4],
    pub is_glass: bool,
    pub is_current: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemUiSectionRule {
    pub row: usize,
    pub label_width: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemUiControlRail {
    pub row: usize,
    pub span: [f32; 2],
    pub percent: u8,
    pub pressed: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SystemUiListViewport {
    /// Number of rows from `items` in the scrolling texture region, including a guard.
    pub rows: usize,
    /// Height of that region in whole row units; the guard is clipped to it.
    pub visible_rows: usize,
    /// Part of the first payload row already scrolled above the viewport.
    pub fraction: f32,
}

/// Explicit decisions about an already staged appearance change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewAction {
    Revert,
    Keep,
    Save,
}

impl PreviewAction {
    /// One traversal order for the painted controls and the keyboard.
    pub const ALL: [Self; 3] = [Self::Revert, Self::Keep, Self::Save];

    pub(crate) fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|&button| button == self)
            .expect("all preview actions have a button")
    }

    pub(crate) fn adjacent(self, backward: bool) -> Self {
        let buttons = Self::ALL;
        let at = self.index();
        let offset = if backward { buttons.len() - 1 } else { 1 };
        buttons[(at + offset) % buttons.len()]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasswordPrompt {
    pub placeholder: &'static str,
    pub submit: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptAction {
    Cancel,
    Submit,
}

pub use crate::backend::compositor_common::system_ui_panel::calendar::{
    CalendarAction, CalendarGrid,
};
pub use crate::backend::compositor_common::system_ui_panel::notices::NoticeButton;
pub use crate::backend::compositor_common::system_ui_panel::scopes::{
    AppearanceScope, ClipboardScope, LauncherScope, SearchScope, SearchTabs, ShortcutScope,
    WallpaperScope,
};
pub use crate::backend::compositor_common::system_ui_panel::timeline::{
    TimelineAction, WallpaperTimeline,
};

/// Buttons live outside the scrolling rows. Their identities are stable
/// across scaling and independent of the keyboard selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemUiButton {
    Timeline(u64, TimelineAction),
    CopyClipboard(u64, ClipboardAction),
    SearchScope(SearchScope),
    Calendar(CalendarAction),
    SwitcherApp,
    SwitcherGroup,
    SnapRatio(u8),
    Meeting(MeetingAction),
    MovePin(PinMove),
    Notice(NoticeButton),
    QueryClear,
    Prompt(PromptAction),
    Preview(PreviewAction),
}

impl SystemUiButton {
    /// Only the hour slider can transfer a press to a different endpoint.
    /// The selected wallpaper must still be the same.
    pub(crate) fn release_target(self, end: Option<Self>) -> Option<Self> {
        match (self, end?) {
            (
                Self::Timeline(a, TimelineAction::Hour(_)),
                target @ Self::Timeline(b, TimelineAction::Hour(_)),
            ) if a == b => Some(target),
            (start, target) if start == target => Some(target),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SystemUiButtonState {
    pub hovered: Option<SystemUiButton>,
    pub pressed: Option<SystemUiButton>,
}

impl SystemUiButtonState {
    pub fn interaction(self, button: SystemUiButton) -> xbar_core::components::Interaction {
        use xbar_core::components::Interaction;
        // Press feedback follows the action that a release would commit.
        match (self.hovered, self.pressed) {
            (_, Some(p)) if p.release_target(self.hovered) == Some(button) => Interaction::Press,
            (Some(h), None) if h == button => Interaction::Hover,
            _ => Interaction::Rest,
        }
    }
}

/// What is under the pointer on the compositor-drawn system-UI card.
///
/// The compositor owns the final animated geometry (including the docked
/// card's spring), while JWM owns what activating a row means.  Keeping this
/// tiny semantic boundary lets mouse input land on exactly what was painted
/// without moving any policy into a renderer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum SystemUiHitTarget {
    Timeline(u64, TimelineAction),
    CopyClipboard(u64, ClipboardAction),
    SearchScope(SearchScope),
    Calendar(CalendarAction),
    SwitcherApp,
    SwitcherGroup,
    SnapRatio(u8),
    Meeting(MeetingAction),
    MovePin(PinMove),
    /// No system-UI frame has been painted yet (or this backend has no
    /// compositor hit map). Input should be left untouched.
    #[default]
    Unavailable,
    /// Outside the card, on its modal scrim.
    Outside,
    /// Inside the card, but not on a selectable list row.
    Panel,
    /// The wallpaper side-preview thumbnail — apply the highlighted
    /// candidate (pointer twin of Enter), without picking a list row or
    /// dismissing like a scrim click.
    Preview,
    /// A visible row in [`SystemUiOverlay::items`], with the pointer's x as
    /// an offset into the row's text texture (the card's padding removed,
    /// the rasterizer's margin kept) so a row can tell a press on its slider
    /// bar from one on its label. Consumers that only want the row ignore it.
    Item(usize, f32),
    /// The search field. Not a row and not a dismiss: keep the caret there.
    Query,
    /// The closest visible grapheme boundary in an editable query.
    QueryAt(usize),
    /// Clear the search while retaining the active panel and keyboard focus.
    QueryClear,
    Prompt(PromptAction),
    PreviewAction(PreviewAction),
    Notice(NoticeButton),
    /// The windowed-list scroll track. `t` is `0.0..=1.0` along its height.
    Scrollbar(f32),
}

impl SystemUiHitTarget {
    pub(crate) fn button(self) -> Option<SystemUiButton> {
        match self {
            Self::SwitcherApp => Some(SystemUiButton::SwitcherApp),
            Self::SwitcherGroup => Some(SystemUiButton::SwitcherGroup),
            Self::SnapRatio(ratio) => Some(SystemUiButton::SnapRatio(ratio)),
            Self::Meeting(action) => Some(SystemUiButton::Meeting(action)),
            Self::MovePin(action) => Some(SystemUiButton::MovePin(action)),
            Self::QueryClear => Some(SystemUiButton::QueryClear),
            Self::Prompt(action) => Some(SystemUiButton::Prompt(action)),
            Self::Timeline(id, action) => Some(SystemUiButton::Timeline(id, action)),
            Self::SearchScope(scope) => Some(SystemUiButton::SearchScope(scope)),
            Self::Calendar(action) => Some(SystemUiButton::Calendar(action)),
            Self::Notice(button) => Some(SystemUiButton::Notice(button)),
            Self::CopyClipboard(id, format) => Some(SystemUiButton::CopyClipboard(id, format)),
            Self::PreviewAction(action) => Some(SystemUiButton::Preview(action)),
            _ => None,
        }
    }
}

impl SystemUiOverlay {
    /// Keep width and focus stable while the heading changes. Results
    /// have their own width, independent of the full two-column Hub.
    #[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
    pub(crate) fn panel_identity(&self) -> &str {
        if let Some(grid) = self.calendar {
            // Returning to the month should restore its centred controls,
            // even after a much wider twelve-month overview.
            return if grid.year.is_some() {
                "Calendar year"
            } else {
                "Calendar"
            };
        }
        if matches!(self.calculator_visual, Some(CalculatorVisual::Meeting(_))) {
            return "Meeting planner";
        }
        if self.control_center && self.hub_search_active {
            return if self.query.as_deref().is_some_and(|q| !q.trim().is_empty()) {
                "JWM matching controls"
            } else {
                "Control Center"
            };
        }
        if matches!(
            self.search_tabs.map(|tabs| tabs.active),
            Some(SearchScope::Launcher(_))
        ) {
            "JWM launcher"
        } else {
            &self.title
        }
    }

    #[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
    pub(crate) fn switcher_geometry(
        &self,
        viewport: [f32; 4],
    ) -> Option<crate::backend::compositor_common::switcher_cards::Geometry> {
        let strip = self.switcher.as_ref()?;
        if self.locked
            || self.picker != Some(SystemUiPicker::Switcher)
            || self.touchpad_swipe_id.is_some()
            || self.filmstrip.is_some()
            || self.tags_grid.is_some()
        {
            return None;
        }
        if strip.search_total.is_some()
            && strip.cards.is_empty()
            && self.selected.is_none()
            && self.items.len() == 1
            && self.query.is_some()
            && self.snap_assist.is_none()
        {
            return crate::backend::compositor_common::switcher_cards::empty_search(viewport)
                .map(|layout| layout.with_app_buttons(strip));
        }
        if strip.cards.len() != self.items.len()
            || self.selected.is_none_or(|i| i >= strip.cards.len())
        {
            return None;
        }
        if let Some(assist) = &self.snap_assist {
            crate::backend::compositor_common::switcher_cards::assist_geometry(
                viewport,
                strip.cards.len(),
                assist,
                self.viewport.rect(),
            )
        } else {
            crate::backend::compositor_common::switcher_cards::geometry(viewport, strip.cards.len())
                .map(|layout| layout.with_app_buttons(strip))
        }
    }

    /// Launcher previews belong inside the read-only pane. A compact
    /// launcher must never fall through to the restore picker's side card.
    pub(crate) fn launcher_preview(&self) -> Option<WindowId> {
        (self.picker == Some(SystemUiPicker::Launcher)
            && !self.locked
            && !self.preview_actions
            && self.picker_detail.is_some()
            && self.selected.is_some_and(|row| row < self.items.len()))
        .then_some(self.window_preview)
        .flatten()
    }

    pub(crate) fn notices(
        &self,
    ) -> Option<&crate::backend::compositor_common::system_ui_panel::notices::NoticeBoard> {
        let board = self.notice_board.as_deref()?;
        (!self.locked
            && !self.preview_actions
            && !self.items.is_empty()
            && board.rows.len() == self.items.len())
        .then_some(board)
    }

    pub(crate) fn hub(
        &self,
    ) -> Option<&crate::backend::compositor_common::system_ui_panel::hub::HubGrid> {
        let grid = self.hub_grid.as_deref()?;
        (self.control_center && !self.locked && grid.tiles.len() == self.items.len())
            .then_some(grid)
    }

    /// Key labels depend on the visible extent, not selection or scroll origin.
    #[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
    pub(crate) fn picker_metrics(&self) -> Option<(SystemUiPicker, usize, usize)> {
        let scroll = self.scroll?;
        if self.locked
            || self.preview_actions
            || scroll.total == 0
            || self.picker == Some(SystemUiPicker::Calculator)
        {
            return None;
        }
        Some((
            self.picker?,
            scroll.total,
            scroll.visible.min(self.items.len()).min(9),
        ))
    }

    /// Material eligibility stays separate from lock security and user preference.
    #[cfg(any(test, feature = "x11-backends", feature = "wayland-backends"))]
    pub(crate) fn solid_control_center(&self, enabled: bool) -> bool {
        enabled && self.control_center && !self.locked
    }

    /// Viewport a renderer must use. Keeping the lock override here makes it
    /// impossible for either backend to accidentally weaken the lock screen
    /// by trusting a monitor-local rectangle.
    #[must_use]
    pub fn effective_viewport(&self, screen_width: i32, screen_height: i32) -> [f32; 4] {
        let fullscreen = SystemUiViewport::fullscreen(screen_width, screen_height);
        let session_lock = self.locked && !self.monitor_lock;
        if session_lock || self.viewport.width <= 0 || self.viewport.height <= 0 {
            fullscreen.rect()
        } else {
            self.viewport.rect()
        }
    }
}

#[cfg(test)]
mod blur_status_tests {
    use super::BlurStatus;

    #[test]
    fn a_default_snapshot_claims_no_frost_and_no_captured_backdrop() {
        // A backend that cannot answer must not look like a frosted bar over a
        // live backdrop. Both additions default to false, so an old caller
        // reading only the original fields is unaffected.
        let status = BlurStatus::default();
        assert!(!status.status_bar_frosted);
        assert!(!status.glass_backdrop_valid);
        assert_eq!(status.current_strength, 0);
        assert!(!status.temporal_enabled);
    }
}

#[cfg(test)]
mod system_ui_viewport_tests {
    use super::{SystemUiOverlay, SystemUiViewport};

    #[test]
    fn a_monitor_viewport_preserves_its_signed_global_origin() {
        let overlay = SystemUiOverlay {
            viewport: SystemUiViewport::new(-1920, 180, 1920, 1080).unwrap(),
            ..SystemUiOverlay::default()
        };
        assert_eq!(
            overlay.effective_viewport(3840, 1440),
            [-1920.0, 180.0, 1920.0, 1080.0]
        );
    }

    #[test]
    fn a_lock_and_an_invalid_viewport_both_fall_back_to_the_full_screen() {
        let locked = SystemUiOverlay {
            locked: true,
            viewport: SystemUiViewport::new(-1920, 180, 1920, 1080).unwrap(),
            ..SystemUiOverlay::default()
        };
        assert_eq!(
            locked.effective_viewport(3840, 1440),
            [0.0, 0.0, 3840.0, 1440.0]
        );

        assert_eq!(
            SystemUiOverlay::default().effective_viewport(3840, 1440),
            [0.0, 0.0, 3840.0, 1440.0]
        );
    }

    /// One monitor's unlock prompt is the single lock card that keeps its
    /// viewport: it belongs to the output it is lifting the shade from, and
    /// the rest of the desktop is still being used. An invalid rectangle
    /// still falls back to the whole screen — a lock card is never drawn
    /// nowhere.
    #[test]
    fn a_monitor_unlock_prompt_keeps_its_own_output() {
        let prompt = SystemUiOverlay {
            locked: true,
            monitor_lock: true,
            viewport: SystemUiViewport::new(1920, 0, 1920, 1080).unwrap(),
            ..SystemUiOverlay::default()
        };
        assert_eq!(
            prompt.effective_viewport(3840, 1440),
            [1920.0, 0.0, 1920.0, 1080.0]
        );

        let no_rect = SystemUiOverlay {
            locked: true,
            monitor_lock: true,
            ..SystemUiOverlay::default()
        };
        assert_eq!(
            no_rect.effective_viewport(3840, 1440),
            [0.0, 0.0, 3840.0, 1440.0]
        );
    }
}

#[cfg(test)]
mod monitor_shade_tests {
    use super::MonitorShade;

    #[test]
    fn an_empty_output_has_no_shade() {
        assert!(MonitorShade::new(0, 0, 0, 0, 1080).is_none());
        assert!(MonitorShade::new(0, 0, 0, 1920, 0).is_none());
    }

    /// Half-open on the far edges, so two adjacent outputs never both claim
    /// the pixel column between them — a click there belongs to exactly one.
    #[test]
    fn the_far_edges_belong_to_the_next_output() {
        let shade = MonitorShade::new(1, 1920, 0, 1920, 1080).unwrap();
        assert!(shade.contains(1920.0, 0.0));
        assert!(shade.contains(3839.5, 1079.5));
        assert!(!shade.contains(1919.5, 10.0));
        assert!(!shade.contains(3840.0, 10.0));
        assert!(!shade.contains(2000.0, 1080.0));
    }
}

/// The slice of a longer list that [`SystemUiOverlay::items`] is showing.
///
/// The window manager decides how many rows fit and which ones to send, so
/// without this the compositor cannot tell a complete list from the top of a
/// long one — and the user cannot tell either.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollWindow {
    /// Index of the first row being shown.
    pub first: usize,
    /// How many rows are being shown.
    pub visible: usize,
    /// How many rows there are in total.
    pub total: usize,
}

/// Press and release must identify both the control and its destination.
/// Even when there are only two pages, the arrows are distinct controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutStripButton {
    Compare(usize),
    Previous(usize),
    Next(usize),
}

/// The layout picker's contents: one film cell per layout.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayoutFilmstrip {
    pub cells: Vec<LayoutFilmCell>,
    pub selected: usize,
    /// The original layout and the most recently browsed alternative.
    pub comparison: Option<[usize; 2]>,
    pub button_press: Option<LayoutStripButton>,
    /// Empty workspaces illustrate each layout with sample windows.
    pub examples: bool,
    pub paused: bool,
    /// Fraction of the auto-confirm delay already elapsed, `0.0..=1.0`.
    pub countdown: f32,
}

/// One layout's thumbnail.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayoutFilmCell {
    /// Name from the same catalog as the live preview.
    pub label: &'static str,
    /// Window outlines in `0.0..=1.0` of the cell's exposed frame, back to
    /// front.
    pub windows: Vec<[f32; 4]>,
    /// Whether this layout leaves room for the status bar, drawn as a rule
    /// across the top of the thumbnail.
    pub shows_bar: bool,
}

/// The tags overview's contents: one grid cell per tag of the selected
/// monitor.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TagsGrid {
    pub cells: Vec<TagsGridCell>,
    /// Columns the window manager's keyboard walk uses; the renderer lays the
    /// same grid out, so the two can never disagree on the shape.
    pub cols: u32,
    pub selected: usize,
    /// The currently visible tag's cell upgraded to live content. `None`
    /// keeps every cell a wireframe.
    pub live: Option<LiveTagsCell>,
    /// Additional current-tag previews, one per output. Legacy single-cell callers remain valid.
    pub live_outputs: Vec<LiveTagsCell>,
    /// Visual feedback only. The WM retains the generational client and
    /// monitor identities and revalidates them before moving anything.
    pub drag: Option<TagsGridDrag>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TagsGridDrag {
    pub source: usize,
    /// Index into the source cell's back-to-front window list.
    pub outline: usize,
    /// Absent on press, over a gap, or on returning to the source.
    pub target: Option<usize>,
}

impl TagsGrid {
    /// No cell is lifted when the workspace query has no matches.
    pub(crate) fn highlights(&self, index: usize) -> bool {
        self.selected == index
            && self
                .cells
                .get(index)
                .is_some_and(|cell| cell.summary.matches != Some(0))
    }

    /// The live payload a renderer applies to cell `index`, when the grid
    /// carries one for it: the on-screen tag's cell draws the windows' own
    /// textures instead of wireframes, while every other cell keeps its
    /// outlines — a parked window's texture only holds the stale image from
    /// before it was moved off-screen.
    #[must_use]
    pub fn live_for_cell(&self, index: usize) -> Option<&LiveTagsCell> {
        self.live
            .as_ref()
            .filter(|live| live.cell == index)
            .or_else(|| self.live_outputs.iter().find(|live| live.cell == index))
    }
}

/// The currently visible tag's cell upgraded to live content: which cell,
/// and each window's id + normalized rect (same `0.0..=1.0` cell space as
/// the wireframes, back to front). Precedent for ids crossing this boundary:
/// expose mode.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveTagsCell {
    pub cell: usize,
    pub windows: Vec<(WindowId, [f32; 4])>,
}

#[cfg(test)]
mod tags_grid_tests {
    use super::{LiveTagsCell, TagsGrid, WindowId};

    #[test]
    fn live_for_cell_matches_only_the_live_cell() {
        let grid = TagsGrid {
            live: Some(LiveTagsCell {
                cell: 2,
                windows: vec![(WindowId::from_raw(7), [0.0, 0.0, 1.0, 1.0])],
            }),
            ..TagsGrid::default()
        };
        assert_eq!(grid.live_for_cell(2), grid.live.as_ref());
        assert_eq!(grid.live_for_cell(1), None);
        assert_eq!(grid.live_for_cell(3), None);
    }

    #[test]
    fn a_grid_without_live_content_is_wireframe_everywhere() {
        let grid = TagsGrid::default();
        assert_eq!(grid.live_for_cell(0), None);
    }
}

/// One tag's cell in the overview grid.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TagsGridCell {
    /// Zero-based tag index. The drawn label is `tag_index + 1`, matching the
    /// status bar.
    pub tag_index: usize,
    /// Output number for desktop-wide overview labels; absent for a local grid.
    pub output_number: Option<i32>,
    /// Window outlines in `0.0..=1.0` of the cell's exposed frame, back to
    /// front.
    pub windows: Vec<[f32; 4]>,
    /// Local window count and frontmost outlined application. The summary
    /// never contains document titles or pixels from parked windows.
    pub summary: TagsGridSummary,
    /// The tag holds windows at all, minimized and swallowed ones included —
    /// which `windows` cannot say, because those draw no outline.
    pub occupied: bool,
    /// The tag holds at least one window demanding attention. Follows
    /// `occupied`: minimized windows count, sticky and all-tags windows mark
    /// nothing. Drawn as a dot in the cell's label band.
    pub urgent: bool,
    /// The tag is currently visible on the monitor.
    pub active: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagsGridSummary {
    pub count: usize,
    pub application: Option<std::sync::Arc<str>>,
    /// Number of matching local windows while searching. None outside search.
    pub matches: Option<usize>,
}

impl TagsGridCell {
    pub fn display_label(&self) -> String {
        match self.output_number {
            Some(output) => format!("{} · {}", output + 1, self.tag_index + 1),
            None => (self.tag_index + 1).to_string(),
        }
    }
}

/// What the OSD card depicts. Unlike toasts the OSD is a single
/// replace-in-place card at the bottom center of the primary output.
///
/// Not `Copy`: [`Self::PowerProfile`] and [`Self::AudioDevice`] carry a
/// name so Hub / picker / IPC can raise the card through
/// [`CompositorWorkspaceEffects::compositor_show_osd`] like the other
/// labeled toggles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OsdKind {
    Volume,
    VolumeMuted,
    Brightness,
    /// Track label on media-key presses and track changes; drawn without a
    /// progress bar, on a wider card.
    Media,
    /// Do-not-disturb flipped; the payload is the new state. A labeled card
    /// like `Media`, and deliberately NOT a toast: toasts are DND-gated, the
    /// OSD is not, so it is the only surface that can confirm DND itself.
    DoNotDisturb(bool),
    /// Caffeine (idle inhibit) flipped; the payload is the new state.
    Caffeine(bool),
    /// Night light flipped; the payload is the new state.
    NightLight(bool),
    /// Wi-Fi radio flip requested; the payload is the requested target. The
    /// flip itself runs on a worker and the control-center row confirms from
    /// the re-read — the card is the immediate acknowledgement.
    Wifi(bool),
    /// Bluetooth controller flip requested; the payload is the requested
    /// target, on the same immediate-acknowledgement terms as [`Self::Wifi`].
    Bluetooth(bool),
    /// Microphone mute flipped; the payload is the new muted state. A
    /// labeled card like the other toggle kinds: the mic shows only its
    /// live/cut state, never a level bar.
    MicMute(bool),
    /// Power profile switched; the payload is the active profile name as the
    /// driver reports it (same string the Hub row shows). Labeled card, no
    /// bar; the icon matches the Hub row's `profile_icon` mapping.
    PowerProfile(String),
    /// Default audio device switched; raised only after the re-read confirms
    /// the asked device took. `input` picks the mic glyph; otherwise the
    /// speaker/headphones glyph the Hub Output row already uses. The label is
    /// the device description (truncated like Media).
    AudioDevice {
        input: bool,
        name: String,
    },
}

/// Display state for the overview. A query with no results keeps the
/// overview open, so it can be edited without disturbing client focus.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExposeSearch {
    pub query: String,
    pub editing: bool,
    pub matches: usize,
    /// Current search population, limited to the application when scoped.
    pub total: usize,
    /// Single-line application name while showing just its windows.
    pub application: Option<String>,
    /// Ctrl+Tab is available when no user binding or chord owns it.
    pub application_shortcut: bool,
    /// One-based position and number of alternatives to the fixed window.
    pub comparison: Option<(usize, usize)>,
    pub compare_shortcut: bool,
}

/// One keyboard navigation step in Expose / Mission Control, in the grid the
/// compositor laid out. Left/Right walk the row, Up/Down walk the column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExposeNavDirection {
    Left,
    Right,
    Up,
    Down,
}

/// One action button a notification sender offered. The type lives here
/// because both the toast card and the notification center draw it; the
/// center re-exports it from `jwm::features::notifications`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationAction {
    /// What goes back out over `ActionInvoked`; meaningful only to the sender.
    pub key: String,
    /// What the button draws.
    pub label: String,
}

/// One transient notification card the compositor stacks in the top-right
/// corner. Pushed fire-and-forget; the compositor owns display and expiry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToastNotification {
    pub title: String,
    /// Sending application, drawn as a dim attribution line above the title.
    /// Empty means the sender is unknown: the card draws no line then and
    /// keeps its pre-attribution geometry.
    pub app: String,
    /// Optional multi-line body under the title.
    pub body: String,
    /// 0 = low (dim accent), 1 = normal, 2 = critical (danger accent).
    pub urgency: u8,
    /// Display time in milliseconds; 0 selects the default.
    pub timeout_ms: u32,
    /// Action buttons drawn as a chip row at the bottom of the card. The
    /// toast stack caps and cleans the list before anyone sees it.
    pub actions: Vec<NotificationAction>,
    /// Notification-center record this toast mirrors; a button click reports
    /// it so the WM can invoke the action against the record. Zero marks a
    /// standalone toast with no record — its buttons only dismiss the card.
    pub notification_id: u32,
}

/// Outcome of a left-click hit-test against the toast stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToastClick {
    /// No card under the point; the click belongs to whatever is below.
    Miss,
    /// A card was hit and dismissed; the WM swallows the click.
    Dismissed,
    /// An action button was hit. The card is dismissed either way; the WM
    /// additionally invokes the action against the notification-center
    /// record and swallows the click.
    Action {
        /// Record the action belongs to (`ToastNotification::notification_id`).
        notification_id: u32,
        /// The action's sender-defined key, ready for `ActionInvoked`.
        action_key: String,
    },
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Capabilities {
    pub can_warp_pointer: bool,
    pub supports_client_list: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetWmState {
    Fullscreen,
    MaximizedVert,
    MaximizedHorz,
    Hidden,
    Above,
    Below,
    DemandsAttention,
    Sticky,
    SkipTaskbar,
    SkipPager,
}

/// Client requests read before the WM normalizes any property on map.
/// Native X11 transports obtain the entire set in one bounded round trip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InitialNetWmState {
    pub hidden: bool,
    pub above: bool,
    pub below: bool,
    pub sticky: bool,
    pub maximize: MaximizeAxes,
    pub demands_attention: bool,
    pub skip_taskbar: bool,
    pub skip_pager: bool,
}

impl InitialNetWmState {
    pub(crate) fn read(
        mut has: impl FnMut(NetWmState) -> Result<bool, BackendError>,
    ) -> Result<Self, BackendError> {
        Ok(Self {
            hidden: has(NetWmState::Hidden)?,
            above: has(NetWmState::Above)?,
            below: has(NetWmState::Below)?,
            sticky: has(NetWmState::Sticky)?,
            // Optional hints must never prevent adoption.
            maximize: MaximizeAxes::new(
                has(NetWmState::MaximizedVert).unwrap_or(false),
                has(NetWmState::MaximizedHorz).unwrap_or(false),
            ),
            demands_attention: has(NetWmState::DemandsAttention).unwrap_or(false),
            skip_taskbar: has(NetWmState::SkipTaskbar).unwrap_or(false),
            skip_pager: has(NetWmState::SkipPager).unwrap_or(false),
        })
    }
}

/// EWMH maximize axes that a request names or a window holds.
///
/// xdg-shell and wlr-foreign-toplevel express paired requests. XWayland
/// and native X11 clients can request either EWMH axis independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MaximizeAxes {
    pub vert: bool,
    pub horz: bool,
}

impl MaximizeAxes {
    pub const NONE: Self = Self {
        vert: false,
        horz: false,
    };
    pub const VERT: Self = Self {
        vert: true,
        horz: false,
    };
    pub const HORZ: Self = Self {
        vert: false,
        horz: true,
    };
    pub const BOTH: Self = Self {
        vert: true,
        horz: true,
    };

    pub const fn new(vert: bool, horz: bool) -> Self {
        Self { vert, horz }
    }

    pub const fn any(self) -> bool {
        self.vert || self.horz
    }

    pub const fn both(self) -> bool {
        self.vert && self.horz
    }

    pub const fn union(self, other: Self) -> Self {
        Self {
            vert: self.vert || other.vert,
            horz: self.horz || other.horz,
        }
    }

    pub const fn without(self, other: Self) -> Self {
        Self {
            vert: self.vert && !other.vert,
            horz: self.horz && !other.horz,
        }
    }

    /// True when `self` sets an axis that `current` does not.
    pub const fn gains_over(self, current: Self) -> bool {
        (self.vert && !current.vert) || (self.horz && !current.horz)
    }

    /// `Some(VERT)` for `MaximizedVert`, `Some(HORZ)` for `MaximizedHorz`, `None` otherwise.
    pub const fn from_net_wm_state(state: NetWmState) -> Option<Self> {
        match state {
            NetWmState::MaximizedVert => Some(Self::VERT),
            NetWmState::MaximizedHorz => Some(Self::HORZ),
            _ => None,
        }
    }

    /// Replace the axis a per-atom state names; any other state returns `self`.
    pub const fn with_net_wm_state(self, state: NetWmState, on: bool) -> Self {
        match state {
            NetWmState::MaximizedVert => Self {
                vert: on,
                horz: self.horz,
            },
            NetWmState::MaximizedHorz => Self {
                vert: self.vert,
                horz: on,
            },
            _ => self,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeEdge {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// A backend-owned interactive window operation.
///
/// X11 transports use this while tracking an active pointer grab. Keeping the
/// type in the platform contract prevents transports from depending on JWM
/// policy modules.
#[derive(Debug, Clone, Copy)]
pub enum InteractionAction {
    Move,
    Resize(ResizeEdge),
    /// Grab the pointer and report motion/release without touching any
    /// window. The WM uses this to watch a drag until it crosses the
    /// drag threshold (or, for tiled reorder drags, for their whole life).
    Track,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetWmAction {
    Add,
    Remove,
    Toggle,
}

/// EWMH source indication carried in `_NET_WM_STATE` ClientMessage `data[3]`.
///
/// Spec values: `0` unspecified (older clients), `1` application, `2` pager.
/// Unknown values collapse to [`Unspecified`](Self::Unspecified). Protocols
/// without a source field (xdg-shell, XWayland, wlr-foreign-toplevel) emit
/// [`Unspecified`](Self::Unspecified).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EwmhSourceIndication {
    #[default]
    Unspecified,
    Application,
    Pager,
}

impl EwmhSourceIndication {
    pub fn from_raw(value: u32) -> Self {
        match value {
            1 => Self::Application,
            2 => Self::Pager,
            _ => Self::Unspecified,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackMode {
    Above,
    Below,
    TopIf,
    BottomIf,
    Opposite,
}

#[derive(Debug, Clone, Default)]
pub struct WindowChanges {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub border_width: Option<u32>,
    pub sibling: Option<WindowId>,
    pub stack_mode: Option<StackMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowType {
    Normal,
    Desktop,
    Dock,
    Toolbar,
    Menu,
    Utility,
    Splash,
    Dialog,
    DropdownMenu,
    PopupMenu,
    Tooltip,
    Notification,
    Combo,
    Dnd,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyKind {
    Title,
    Class,
    TransientFor,
    SizeHints,
    Urgency,
    WindowType,
    Protocols,
    Strut,
    MotifHints,
    GtkFrameExtents,
    BypassCompositor,
    /// JWM-private root marker held by an out-of-process remote capture host.
    RemoteCapture,
    OpaqueRegion,
    NetWmIcon,
    UserTime,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyMode {
    Normal,
    Grab,
    Ungrab,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseResult {
    Graceful,
    Forced,
}

#[derive(Debug, Clone)]
pub struct WindowAttributes {
    pub override_redirect: bool,
    pub map_state_viewable: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Geometry {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub border: u32,
}

/// Backend-native identity that remains meaningful across one exec handoff.
///
/// [`WindowId`] is deliberately local to one backend instance and may be
/// allocated in discovery order.  Persisting `WindowId::raw()` across exec can
/// therefore bind state to a different client when a fresh backend scans the
/// same windows in another order.  X11's server-owned XID survives reconnecting
/// the window manager and is the only identity currently supported here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WindowHandoffIdentity {
    X11(u32),
}

/// ICCCM `WM_STATE` values shared by policy and the concrete X11 decoders.
///
/// Keeping these at the backend contract boundary prevents the policy layer
/// from importing an X11 implementation module merely to verify a protocol
/// number. Non-X11 property implementations accept the values as no-ops.
pub const ICCCM_WITHDRAWN_STATE: u8 = 0;
pub const ICCCM_NORMAL_STATE: u8 = 1;
pub const ICCCM_ICONIC_STATE: u8 = 3;

/// Largest persisted Dock insertion order accepted from an X11 client
/// property.  The upper half of `u64` remains allocator headroom, preventing
/// a forged snapshot from driving the process-local counter straight into a
/// wraparound.
pub const MAX_MINIMIZED_RESTORE_ORDER: u64 = i64::MAX as u64;

/// A semantic client rectangle persisted while an X11 window is minimized.
///
/// Unlike [`Geometry`], this contains no live X11 border value: it describes
/// JWM's client-area restore target, whose dimensions must be positive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MinimizedRestoreRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl MinimizedRestoreRect {
    /// Coordinate band of a restore rectangle: `ConfigureWindow` carries x/y
    /// as INT16, so nothing outside this could be put on screen.
    pub const MIN_COORDINATE: i32 = i16::MIN as i32;
    /// Upper end of [`Self::MIN_COORDINATE`]'s band.
    pub const MAX_COORDINATE: i32 = i16::MAX as i32;
    /// Widest or tallest restore rectangle the X server could ever configure:
    /// `ConfigureWindow` width/height are CARD16.
    pub const MAX_DIMENSION: i32 = u16::MAX as i32;

    /// Whether this is a rectangle X11 can actually be asked for.
    ///
    /// Both sides of the minimize/restore round trip need this same answer,
    /// and they used to spell it out separately: the producer in
    /// `jwm::window_state` decided what to persist, the transport's codec in
    /// `backend::x11::wm::minimized_restore` decided what to encode and what
    /// to accept back, and a comment in the first pointed at the second. A
    /// producer that is one bound more generous than the codec does not write
    /// a slightly wrong property — the encode fails and the whole minimize
    /// fails with it — so the rule lives here, on the value both layers
    /// already share, and neither can drift from the other.
    ///
    /// The property lives on the client's own window, so any client may write
    /// it, and the decoded `visible_rect` is copied straight into
    /// `client.geometry`, where every consumer does plain `i32` arithmetic on
    /// it (`x + w`, `w + 2 * border`). A forged `w = i32::MAX` is therefore
    /// not "a very large window" but a malformed property.
    #[must_use]
    pub fn is_configurable(self) -> bool {
        let coordinates = Self::MIN_COORDINATE..=Self::MAX_COORDINATE;
        coordinates.contains(&self.x)
            && coordinates.contains(&self.y)
            && (1..=Self::MAX_DIMENSION).contains(&self.w)
            && (1..=Self::MAX_DIMENSION).contains(&self.h)
    }
}

/// JWM-owned state needed to adopt a minimized X11 client across an exec
/// restart without deriving restore coordinates from its off-screen parking
/// position.
///
/// The X11 transport has a versioned wire encoding for this semantic value;
/// non-X11 backends may leave the corresponding [`PropertyOps`] hooks as
/// no-ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MinimizedRestoreState {
    pub tags: u32,
    pub monitor_num: i32,
    pub visible_rect: MinimizedRestoreRect,
    pub is_floating: bool,
    pub is_drag_floating: bool,
    pub floating_rect: Option<MinimizedRestoreRect>,
    pub is_pip: bool,
    /// Sticky state to reinstate when the active PiP mode exits.
    /// Meaningful only while `is_pip` is true.
    pub pip_restore_sticky: bool,
    /// Floating state to reinstate when leaving the active fullscreen/PiP
    /// mode. Fullscreen and PiP are mutually exclusive, so this single slot
    /// always belongs to exactly one active mode.
    pub old_state: bool,
    /// Pre-fullscreen geometry, when JWM has a meaningful fullscreen restore
    /// target. This deliberately does not expose the overloaded live
    /// `ClientGeometry::old_*` fields as a persistence contract.
    pub fullscreen_restore_rect: Option<MinimizedRestoreRect>,
    /// Stable Dock insertion order. A minimized snapshot always carries a
    /// non-zero value.
    pub minimized_order: u64,
}

/// Pre-maximize restore rectangle carried across a seamless X11 exec for a
/// visible maximized window. Minimized clients already embed the same rect in
/// [`MinimizedRestoreState::floating_rect`]; this property covers the live
/// case where `_NET_WM_STATE` maximize atoms survive but the restore slot
/// would otherwise be lost.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaximizeRestoreState {
    pub restore_rect: MinimizedRestoreRect,
    /// The window was promoted out of the tiling layout (`togglemaximize`).
    /// Manage-time adoption treats this as a user promote so a seamless X11
    /// restart under a tiling layout re-admits the maximize instead of
    /// clearing the atoms.
    pub promoted: bool,
}

/// Hand-float rectangle carried across a seamless X11 exec for a visible
/// user-floated window (`togglefloating`). Persisted only while the window is
/// floating, not drag-floating, not fullscreen/PiP, and not maximized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FloatingRestoreState {
    pub floating_rect: MinimizedRestoreRect,
}

/// A single output's requested configuration, produced by the
/// wlr-output-management protocol and applied by the backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputConfigChange {
    pub name: String,
    pub enabled: bool,
    /// Requested mode as `(width, height, refresh_mhz)`; `None` keeps the current mode.
    pub mode: Option<(i32, i32, i32)>,
    pub position: Option<(i32, i32)>,
    /// wl_output transform numeric value (0..=7); `None` keeps the current transform.
    pub transform: Option<i32>,
    pub scale: Option<f64>,
    pub adaptive_sync: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutputManagementFailure {
    pub output_name: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drm_property: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_value: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutputManagementOutputSnapshot {
    pub name: String,
    pub stable_key: String,
    pub enabled: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f32,
    pub refresh_rate: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutputManagementTransactionStatus {
    pub id: u64,
    pub requested_at_unix_ms: u64,
    pub success: bool,
    pub changes: Vec<OutputConfigChange>,
    pub outputs_before: Vec<OutputManagementOutputSnapshot>,
    pub outputs_after: Vec<OutputManagementOutputSnapshot>,
    pub failed_outputs: Vec<OutputManagementFailure>,
    pub rollback_attempted: bool,
    pub rollback_succeeded: bool,
    pub rollback_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutputManagementRejectedConfig {
    pub attempted_at_unix_ms: u64,
    pub serial: u32,
    pub action: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drm_property: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_value: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutputManagementStatus {
    pub pending_ack_count: usize,
    pub soft_disabled_outputs: Vec<String>,
    pub last_transaction: Option<OutputManagementTransactionStatus>,
    pub last_rejected: Option<OutputManagementRejectedConfig>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CaptureProtocolStatus {
    pub enabled: bool,
    pub pending_frames: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CaptureStatus {
    pub screencopy: CaptureProtocolStatus,
    pub image_copy_capture: CaptureProtocolStatus,
    pub image_copy_output_pending_frames: usize,
    pub image_copy_toplevel_pending_frames: usize,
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
    pub dmabuf_advertised: bool,
    pub dmabuf_format_count: usize,
    pub cursor_capture_supported: bool,
    pub sensitive_content_masking: bool,
    pub policy: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct XWaylandStatus {
    pub available: bool,
    pub wm_ready: bool,
    pub display: Option<String>,
    pub mapped_window_count: usize,
    pub associated_surface_count: usize,
    pub pending_association_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProtocolBindStatus {
    pub protocol: String,
    pub bind_count: u64,
    pub last_bound_unix_ms: Option<u64>,
}

// --- 事件定义 ---

/// Why JWM deliberately unmapped an X11 client that remains managed.
///
/// This is intentionally a reason rather than a boolean: each lifecycle owns
/// different compositor resources. Future true-Iconic minimization can retain
/// a named pixmap without being confused with swallowing's silent discard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ManagedUnmapReason {
    /// A terminal is hidden while its graphical child replaces it. The live
    /// compositor texture is released immediately, without close effects.
    SwallowDiscard,
    /// A minimized X11 client entered true ICCCM IconicState after the
    /// compositor retained its visual. The compositor and desired-state
    /// replay continue to own that visual while the client stays managed.
    /// `generation` fences rapid restore/re-minimize cycles: an acknowledgement
    /// for an older `UnmapWindow` cannot commit the newer incarnation.
    IconifyRetain { generation: u64 },
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    // === 硬件与输出 ===
    OutputAdded(OutputInfo),
    OutputRemoved(OutputId),
    OutputChanged(OutputInfo),
    /// Apply a client-requested output configuration (wlr-output-management).
    OutputConfigure {
        changes: Vec<OutputConfigChange>,
    },
    ScreenLayoutChanged,
    ChildProcessExited,
    ConfigChanged,

    // === 窗口生命周期 ===
    WindowCreated(WindowId),
    WindowDestroyed(WindowId),
    WindowMapped(WindowId),
    WindowUnmapped {
        window: WindowId,
        /// True only for the core X11 `UnmapGravity` transition caused by a
        /// parent configure. It is not a client withdrawal.
        from_configure: bool,
    },
    /// First normalized `UnmapNotify` for an `UnmapWindow` request issued by
    /// JWM. The client remains managed; duplicate root/client deliveries are
    /// consumed inside the X11 transport before this event is produced.
    WindowManagerUnmapped {
        window: WindowId,
        reason: ManagedUnmapReason,
    },
    WindowConfigured {
        window: WindowId,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        border_width: u32,
    },

    /// Precision scroll retains axes, source, device and physical boundaries.
    PointerScroll {
        target: HitTarget,
        state: u16,
        root_x: f64,
        root_y: f64,
        scroll: crate::backend::scroll::PointerScroll,
    },
    ButtonPress {
        target: HitTarget,
        state: u16,
        detail: u8,
        time: u32,
        root_x: f64,
        root_y: f64,
    },
    ButtonRelease {
        target: HitTarget,
        /// The released X11-style button number; a secondary release must not
        /// finish an ongoing left-button wallpaper gesture.
        detail: u8,
        time: u32,
        root_x: f64,
        root_y: f64,
    },
    /// Internal X11 fence: all pointer events queued before this requested
    /// watchdog token have been dispatched, including reply-prefetched events.
    PointerEventsDrained {
        token: u64,
    },
    MotionNotify {
        target: HitTarget,
        root_x: f64,
        root_y: f64,
        time: u32,
    },
    KeyPress {
        keycode: u8,
        state: u16,
        time: u32,
        /// An autorepeated press, not a new physical shortcut gesture.
        /// Modal text/navigation may repeat; bindings use their own policy.
        repeat: bool,
    },
    KeyRelease {
        keycode: u8,
        /// Native Wayland reports modifiers after the key event. Core X11's
        /// mask is from before the release and is not usable for this.
        state_after: Option<u16>,
        time: u32,
    },

    // === 焦点与状态 ===
    EnterNotify {
        window: WindowId,
        subwindow: Option<WindowId>,
        mode: NotifyMode,
        root_x: f64,
        root_y: f64,
    },
    LeaveNotify {
        window: WindowId,
        mode: NotifyMode,
    },
    FocusIn {
        window: WindowId,
    },
    FocusOut {
        window: WindowId,
    },

    // === 客户端请求 (Policy) ===
    ConfigureRequest {
        window: WindowId,
        changes: WindowChanges,
        mask_bits: u16,
    },
    WindowStateRequest {
        window: WindowId,
        action: NetWmAction,
        state: NetWmState,
    },
    /// An xdg or taskbar fullscreen request naming a live wl_output. Policy
    /// rechecks the destination before moving a window between monitors.
    FullscreenOnOutput {
        window: WindowId,
        output_name: String,
    },
    /// A client, pager or taskbar asked to change maximize state. `axes` names
    /// the axes the request covers and is never `NONE`. Both X11 transports
    /// turn one `_NET_WM_STATE` message naming both MAXIMIZED atoms into ONE
    /// event and carry EWMH source indication in `source`; xdg-shell and
    /// XWayland always send `BOTH` with `Add`/`Remove` and
    /// [`EwmhSourceIndication::Unspecified`]; wlr-foreign-toplevel sends
    /// `BOTH` with [`EwmhSourceIndication::Pager`] (taskbar = user). Protocol
    /// callbacks never pre-confirm: shared policy publishes accepted state
    /// via `PropertyOps::set_maximized_state`.
    WindowMaximizeRequest {
        window: WindowId,
        action: NetWmAction,
        axes: MaximizeAxes,
        source: EwmhSourceIndication,
    },
    PropertyChanged {
        window: WindowId,
        kind: PropertyKind,
    },
    WmKeyboardShortcut {
        keysym: KeySym,
        mods: Mods,
    },
    Expose {
        window: WindowId,
    },
    ActiveWindowMessage {
        window: WindowId,
    },
    /// A pager/taskbar requested graceful close of a window (_NET_CLOSE_WINDOW).
    CloseWindowRequest {
        window: WindowId,
    },
    PingResponse {
        window: WindowId,
    },
    ShapeChanged {
        window: WindowId,
        shaped: bool,
    },
    ClientMessage {
        window: WindowId,
        type_: u32,
        data: [u32; 5],
        format: u8,
    },
    MoveResizeRequest {
        window: WindowId,
        direction: u32,
        button: u32,
    },
    MappingNotify,
    DamageNotify {
        drawable: WindowId,
    },

    // === Native touchpad gesture events ===
    /// A device-owned sequence; policy fixes its target at Begin and commits
    /// only on End. Update is also used for compositor-only workspace previews.
    GestureSwipe(crate::backend::gesture_swipe::SwipeInput),
    /// A configured 3+ finger swipe gesture has completed and was intercepted
    /// by the compositor (not forwarded to clients).
    GestureSwipeAction {
        fingers: u32,
        /// One of: "left", "right", "up", "down".
        direction: &'static str,
        /// Policy at Begin, so queued actions cannot invoke a rebound command.
        config_signature: String,
    },
    /// Uncovered-desktop touchpad pinch zoom routed to interactive 3D wallpapers.
    CelestialPinch {
        root_x: f64,
        root_y: f64,
        scale_delta: f64,
    },

    // === Workspace protocol events ===
    /// Switch a monitor's view to `tag_mask`. `monitor` is the policy monitor
    /// index the request names (ext-workspace: its group's monitor), or `None`
    /// when it names none (the X11 `_NET_CURRENT_DESKTOP` root request, which
    /// EWMH ties to the selected monitor).
    WorkspaceActivate {
        monitor: Option<usize>,
        tag_mask: u32,
    },

    // === Output power (DPMS) ===
    OutputPowerSet {
        output_name: String,
        on: bool,
    },

    // === Gamma LUT (night light) ===
    GammaSet {
        output_name: String,
        gamma_size: u32,
        ramp: Vec<u16>,
    },

    // === Foreign toplevel management (taskbar window control) ===
    ForeignToplevelActivate(WindowId),
    ForeignToplevelClose(WindowId),
    ForeignToplevelSetMinimized(WindowId, bool),
    ForeignToplevelSetFullscreen(WindowId, bool),

    // === Present extension events ===
    PresentComplete {
        window: WindowId,
        serial: u32,
        msc: u64,
        ust: u64,
    },
    PresentIdle {
        window: WindowId,
        serial: u32,
        pixmap: u32,
    },
}

/// Per-canvas runtime snapshot reported by `get_celestial_status`.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct CelestialCanvasStatus {
    pub connector: String,
    pub scene: String,
    pub group: String,
    pub visible: bool,
    pub focused_body: Option<String>,
    pub zoom: f32,
    pub fov_degrees: f32,
}

/// Live compositor telemetry for the 3D celestial wallpaper engine.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct CelestialStatusSnapshot {
    pub configured: bool,
    pub touring: bool,
    pub cache_precision: String,
    pub shader_cache_hits: u64,
    pub shader_cache_misses: u64,
    pub shader_cache_writes: u64,
    pub solar_ephemeris_unix: Option<f64>,
    pub solar_moons_enabled: bool,
    pub canvases: Vec<CelestialCanvasStatus>,
}

/// Result of raising each managed member of `ordered` from bottom to top.
/// Parked clients and other outputs retain their relative order. Both the
/// Wayland input stack and the X11 pager list follow this operation.
pub(crate) fn restacked_order<T: Copy + Eq + std::hash::Hash>(
    current: &[T],
    ordered: &[T],
) -> Option<Vec<T>> {
    if ordered.is_empty() || current.ends_with(ordered) {
        return None;
    }
    let mut remaining: std::collections::HashSet<_> = current.iter().copied().collect();
    let mut promoted = Vec::with_capacity(ordered.len().min(remaining.len()));
    for &item in ordered.iter().rev() {
        if remaining.remove(&item) {
            promoted.push(item);
        }
    }
    let next: Vec<_> = current
        .iter()
        .copied()
        .filter(|item| remaining.contains(item))
        .chain(promoted.into_iter().rev())
        .collect();
    (next != current).then_some(next)
}

#[cfg(test)]
#[test]
fn restacking_a_subset_retains_parked_windows_and_ignores_retired_ids() {
    let stack = [1, 2, 3, 4, 5];
    assert_eq!(restacked_order(&stack, &[2, 1]), Some(vec![3, 4, 5, 2, 1]));
    assert_eq!(
        restacked_order(&stack, &[2, 0, 1, 2]),
        Some(vec![3, 4, 5, 1, 2])
    );
    assert_eq!(restacked_order(&stack, &[4, 5]), None);
    assert_eq!(restacked_order(&stack, &[99]), None);
    assert_eq!(restacked_order(&stack, &[]), None);
}

pub trait WindowOps: Send {
    /// Atomically fence retained X11 challenge, lifecycle history, mapped
    /// state and complete expected geometry, then configure under GrabServer.
    /// Never wait for IPC/capture or invoke arbitrary callbacks while grabbed.
    fn configure_remote_resize(
        &self,
        _win: WindowId,
        _challenge: [u8; 32],
        _expected: Geometry,
        _target: Geometry,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported("atomic X11 remote resize"))
    }

    fn set_position(&self, win: WindowId, x: i32, y: i32) -> Result<(), BackendError>;
    fn configure(
        &self,
        win: WindowId,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        border: u32,
    ) -> Result<(), BackendError>;
    /// Apply a sampled layout animation, in the same outer coordinates as
    /// `configure`. A translation can be local to a Wayland compositor and
    /// need not solicit another client buffer at every step.
    fn configure_animation_frame(
        &self,
        win: WindowId,
        frame: Geometry,
    ) -> Result<(), BackendError> {
        self.configure(win, frame.x, frame.y, frame.w, frame.h, frame.border)
    }
    fn set_decoration_style(
        &self,
        win: WindowId,
        border_width: u32,
        border_color: Pixel,
    ) -> Result<(), BackendError>;
    fn raise_window(&self, win: WindowId) -> Result<(), BackendError>;
    fn map_window(&self, win: WindowId) -> Result<(), BackendError>;
    fn unmap_window(&self, win: WindowId) -> Result<(), BackendError>;
    /// Unmap a client while retaining WM ownership of it.
    ///
    /// X11 implementations correlate the returned request sequence with raw
    /// `UnmapNotify`; other backends keep the ordinary unmap fallback.
    fn unmap_managed_window(
        &self,
        win: WindowId,
        _reason: ManagedUnmapReason,
    ) -> Result<(), BackendError> {
        self.unmap_window(win)
    }
    fn close_window(&self, win: WindowId) -> Result<CloseResult, BackendError>;
    fn set_input_focus(&self, win: WindowId) -> Result<(), BackendError>;
    fn set_input_focus_root(&self) -> Result<(), BackendError>;
    fn get_window_attributes(&self, win: WindowId) -> Result<WindowAttributes, BackendError>;
    fn get_geometry(&self, win: WindowId) -> Result<Geometry, BackendError>;
    fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError>;

    fn flush(&self) -> Result<(), BackendError>;

    fn kill_client(&self, win: WindowId) -> Result<(), BackendError>;

    fn apply_window_changes(
        &self,
        win: WindowId,
        changes: WindowChanges,
    ) -> Result<(), BackendError>;

    fn ungrab_all_buttons(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }
    fn grab_button_any_anymod(&self, _win: WindowId, _mask: u32) -> Result<(), BackendError> {
        Ok(())
    }
    fn grab_button(
        &self,
        _win: WindowId,
        _btn: u8,
        _mask: u32,
        _mods: Mods,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn change_event_mask(&self, _win: WindowId, _mask: u32) -> Result<(), BackendError> {
        Ok(())
    }

    /// Stop watching a withdrawing client. Return false only when the
    /// backend knows the window has already gone, so further restoration
    /// requests would address a dead window.
    fn release_client_events(&self, win: WindowId) -> Result<bool, BackendError> {
        self.change_event_mask(win, EventMaskBits::NONE.bits())?;
        Ok(true)
    }

    /// Add event observations without replacing this connection's existing
    /// selection. Unsupported adapters must not pretend an observer exists.
    fn add_event_mask(&self, _win: WindowId, _mask: u32) -> Result<(), BackendError> {
        Err(BackendError::Unsupported("additive event observation"))
    }

    fn get_tree_child(&self, _win: WindowId) -> Result<Vec<WindowId>, BackendError> {
        Ok(vec![])
    }
    /// Send WM_TAKE_FOCUS client message if the window supports it.
    /// Returns true if the message was sent.
    fn send_take_focus(&self, _win: WindowId) -> Result<bool, BackendError> {
        Ok(false)
    }

    /// Whether the window lists WM_TAKE_FOCUS in WM_PROTOCOLS. With an input
    /// hint of false that makes it an ICCCM "globally active" client, which
    /// takes focus through WM_TAKE_FOCUS rather than SetInputFocus.
    fn supports_take_focus(&self, _win: WindowId) -> Result<bool, BackendError> {
        Ok(false)
    }

    /// Restack windows in order (first = bottom, last = top).
    /// Uses sibling stacking for fewer X11 round-trips.
    /// Default implementation falls back to sequential raise_window.
    fn restack_windows(&self, windows: &[WindowId]) -> Result<(), BackendError> {
        for &win in windows {
            self.raise_window(win)?;
        }
        Ok(())
    }

    fn shape_select_input(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    fn get_window_shaped(&self, _win: WindowId) -> bool {
        false
    }
}

pub trait InputOps: Send {
    fn set_cursor(&self, kind: StdCursorKind) -> Result<(), BackendError>;

    fn get_pointer_position(&self) -> Result<(f64, f64), BackendError>;

    /// Return the top-level window directly under the pointer when the backend
    /// can query it independently of the currently grabbed event target.
    ///
    /// X11 active grabs report the grab window as the event target, so modal
    /// capture source selection uses this hook to recover the actual child.
    fn window_under_pointer(&self) -> Result<Option<WindowId>, BackendError> {
        Ok(None)
    }

    fn update_grab_cursor(&self, _cursor: Option<u64>) -> Result<(), BackendError> {
        Ok(())
    }

    fn grab_pointer(&self, mask: u32, cursor: Option<u64>) -> Result<bool, BackendError>;

    fn ungrab_pointer(&self) -> Result<(), BackendError>;

    fn warp_pointer(&self, _x: f64, _y: f64) -> Result<(), BackendError> {
        Ok(())
    }

    fn query_pointer_root(&self) -> Result<(i32, i32, u16, u16), BackendError>;

    /// Request an ordered native event-queue fence after a pointer query.
    /// None means the backend has no deferred input queue to fence.
    fn request_pointer_event_drain(&self) -> Option<u64> {
        None
    }
    fn warp_pointer_to_window(&self, _win: WindowId, _x: i16, _y: i16) -> Result<(), BackendError> {
        Ok(())
    }
    fn allow_events(
        &self,
        _mode: crate::backend::api::AllowMode,
        _time: u32,
    ) -> Result<(), BackendError> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayerSurfaceInfo {
    /// Global logical origin of the negotiated output, even before the
    /// surface has a buffer or a nonempty rectangle.
    pub output_origin: Option<(i32, i32)>,
    /// wlr-layer-shell exclusive zone semantics.
    /// - `0`: respect other reservations without adding one
    /// - `-1`: ignore other reservations without adding one
    /// - `>0`: reserve that many logical pixels at the effective edge
    pub exclusive_zone: i32,
    /// The protocol's explicit or unambiguously anchored edge. A positive
    /// zone without such an edge makes no reservation.
    pub exclusive_edge: Option<xbar_core::placement::BarEdge>,
    pub anchor_top: bool,
    pub anchor_bottom: bool,
    pub anchor_left: bool,
    pub anchor_right: bool,
}

/// Private X11 restart properties. Their contents are untrusted correlation data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartProperty {
    Snapshot,
    ClientGeneration,
}

pub const MAX_RESTART_PROPERTY_BYTES: usize = 64 * 1024;

#[cfg(any(feature = "x11-backends", test))]
impl RestartProperty {
    pub(crate) const fn maximum_bytes(self) -> usize {
        match self {
            Self::Snapshot => MAX_RESTART_PROPERTY_BYTES,
            Self::ClientGeneration => 32,
        }
    }

    pub(crate) fn valid_value(self, value: &[u8]) -> bool {
        match self {
            Self::Snapshot => !value.is_empty() && value.len() <= self.maximum_bytes(),
            Self::ClientGeneration => value.len() == 32 && value.iter().all(u8::is_ascii_hexdigit),
        }
    }

    /// Validate every transport header before accepting a complete STRING/8 value.
    pub(crate) fn valid_reply(
        self,
        string_type_matches: bool,
        format: u8,
        length_words: u32,
        bytes_after: u32,
        value: &[u8],
    ) -> bool {
        string_type_matches
            && format == 8
            && bytes_after == 0
            && length_words as usize == value.len().div_ceil(4)
            && self.valid_value(value)
    }

    /// ChangeProperty has a 24-byte header and four-byte-aligned data. The
    /// bounded payload never needs BIG-REQUESTS; reject rather than split it.
    pub(crate) fn valid_write(self, value: &[u8], maximum_request_bytes: usize) -> bool {
        self.valid_value(value) && 24 + value.len().div_ceil(4) * 4 <= maximum_request_bytes
    }
}

pub trait PropertyOps: Send {
    /// Bounded STRING/8 challenge, verified behind a native lifecycle fence.
    fn remote_resize_challenge(&self, _win: WindowId) -> Result<Option<[u8; 32]>, BackendError> {
        Ok(None)
    }

    /// Missing or malformed X11 properties return None; transport failures remain errors.
    fn get_restart_property(
        &self,
        _win: WindowId,
        _property: RestartProperty,
    ) -> Result<Option<Vec<u8>>, BackendError> {
        Ok(None)
    }

    fn set_restart_property(
        &self,
        _win: WindowId,
        _property: RestartProperty,
        _value: &[u8],
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported("X11 restart properties"))
    }

    fn clear_restart_property(
        &self,
        _win: WindowId,
        _property: RestartProperty,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported("X11 restart properties"))
    }

    fn get_title(&self, win: WindowId) -> String;
    fn get_class(&self, win: WindowId) -> (String, String); // (instance, class)
    fn get_window_types(&self, win: WindowId) -> Vec<WindowType>;

    /// True only when a native client advertises an owned, non-modal dialog.
    fn is_explicit_native_modeless_dialog(&self, _win: WindowId) -> bool {
        false
    }

    fn is_fullscreen(&self, win: WindowId) -> bool;
    fn set_fullscreen_state(&self, win: WindowId, on: bool) -> Result<(), BackendError>;

    fn transient_for(&self, win: WindowId) -> Option<WindowId>;

    // Hints
    fn get_wm_hints(&self, win: WindowId) -> Option<crate::backend::api::WmHints>;
    fn set_urgent_hint(&self, win: WindowId, urgent: bool) -> Result<(), BackendError>;
    fn fetch_normal_hints(
        &self,
        win: WindowId,
    ) -> Result<Option<crate::backend::api::NormalHints>, BackendError>;

    fn set_window_strut_top(
        &self,
        win: WindowId,
        top: u32,
        start_x: u32,
        end_x: u32,
    ) -> Result<(), BackendError>;
    /// Set both EWMH strut properties using all four edges. Native Wayland
    /// backends reserve managed bars through compositor policy; their legacy
    /// no-op top setter remains a valid fallback.
    fn set_window_strut(&self, win: WindowId, partial: &[u32; 12]) -> Result<(), BackendError> {
        if partial[0] == 0 && partial[1] == 0 && partial[3] == 0 {
            self.set_window_strut_top(win, partial[2], partial[8], partial[9])
        } else {
            self.clear_window_strut(win)
        }
    }
    fn set_window_type_dock(&self, win: WindowId) -> Result<(), BackendError>;
    fn clear_window_strut(&self, win: WindowId) -> Result<(), BackendError>;

    fn get_wm_state(&self, win: WindowId) -> Result<i64, BackendError>;
    fn set_wm_state(&self, win: WindowId, state: i64) -> Result<(), BackendError>;

    /// Read JWM's private, versioned minimized-client restart snapshot.
    /// Missing or malformed properties are reported as `Ok(None)` so an
    /// untrusted client property cannot prevent window adoption.
    fn get_minimized_restore_state(
        &self,
        _win: WindowId,
    ) -> Result<Option<MinimizedRestoreState>, BackendError> {
        Ok(None)
    }

    /// Replace JWM's private minimized-client restart snapshot.
    fn set_minimized_restore_state(
        &self,
        _win: WindowId,
        _state: MinimizedRestoreState,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Remove JWM's private minimized-client restart snapshot. This operation
    /// is idempotent when no snapshot exists.
    fn clear_minimized_restore_state(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    /// Read JWM's private maximize-restore restart snapshot for a visible
    /// maximized window. Missing or malformed properties are `Ok(None)`.
    fn get_maximize_restore_state(
        &self,
        _win: WindowId,
    ) -> Result<Option<MaximizeRestoreState>, BackendError> {
        Ok(None)
    }

    /// Replace JWM's private maximize-restore restart snapshot.
    fn set_maximize_restore_state(
        &self,
        _win: WindowId,
        _state: MaximizeRestoreState,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Remove JWM's private maximize-restore restart snapshot. Idempotent.
    fn clear_maximize_restore_state(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    /// Read JWM's private hand-float restart snapshot for a visible
    /// user-floated window. Missing or malformed properties are `Ok(None)`.
    fn get_floating_restore_state(
        &self,
        _win: WindowId,
    ) -> Result<Option<FloatingRestoreState>, BackendError> {
        Ok(None)
    }

    /// Replace JWM's private hand-float restart snapshot.
    fn set_floating_restore_state(
        &self,
        _win: WindowId,
        _state: FloatingRestoreState,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Remove JWM's private hand-float restart snapshot. Idempotent.
    fn clear_floating_restore_state(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    fn set_client_info_props(
        &self,
        win: WindowId,
        tags: u32,
        monitor_num: u32,
    ) -> Result<(), BackendError>;

    fn get_window_strut_partial(&self, _win: WindowId) -> Option<StrutPartial> {
        None
    }

    fn get_layer_surface_info(&self, _win: WindowId) -> Option<LayerSurfaceInfo> {
        None
    }

    /// Get the PID of the process that owns this window
    fn get_window_pid(&self, _win: WindowId) -> Option<u32> {
        None
    }

    // --- Phase 1: EWMH compliance ---

    fn set_net_wm_state_flag(
        &self,
        _win: WindowId,
        _state: NetWmState,
        _on: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Read the pre-map state before publishing any changes. The default
    /// suits the Wayland in-process state and backends with no EWMH hints.
    fn initial_net_wm_state(&self, win: WindowId) -> Result<InitialNetWmState, BackendError> {
        InitialNetWmState::read(|state| self.has_net_wm_state_flag(win, state))
    }

    /// Query one EWMH state atom when the backend exposes `_NET_WM_STATE`.
    /// Non-X11 backends may keep the default because JWM already owns their
    /// live state; this read is primarily an adoption/migration seam.
    fn has_net_wm_state_flag(
        &self,
        _win: WindowId,
        _state: NetWmState,
    ) -> Result<bool, BackendError> {
        Ok(false)
    }

    /// Publish JWM's accepted maximize state for `win` in one step. Policy uses
    /// this (never per-axis `set_net_wm_state_flag`) for maximize.
    /// X11 (x11rb/xcb override): one checked `_NET_WM_STATE` read-modify-write.
    /// Wayland (udev/x11/winit override): xdg stages `xdg_toplevel::State::Maximized`
    /// (set iff `axes.both()`) WITHOUT sending; the caller's following
    /// `WindowOps::configure` delivers state and size in one configure.
    /// XWayland publishes both EWMH flags in one update, preserving each axis.
    /// Default: per-axis writes, axes turning off before axes turning on.
    fn set_maximized_state(&self, win: WindowId, axes: MaximizeAxes) -> Result<(), BackendError> {
        let writes = [
            (NetWmState::MaximizedVert, axes.vert),
            (NetWmState::MaximizedHorz, axes.horz),
        ];
        for turning_on in [false, true] {
            for (state, on) in writes {
                if on == turning_on {
                    self.set_net_wm_state_flag(win, state, on)?;
                }
            }
        }
        Ok(())
    }

    fn set_frame_extents(
        &self,
        _win: WindowId,
        _left: u32,
        _right: u32,
        _top: u32,
        _bottom: u32,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn set_allowed_actions(
        &self,
        _win: WindowId,
        _actions: &[AllowedAction],
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn send_ping(&self, _win: WindowId, _timestamp: u32) -> Result<bool, BackendError> {
        Ok(false)
    }

    fn get_user_time(&self, _win: WindowId) -> Option<u32> {
        None
    }

    fn get_net_wm_icon(&self, _win: WindowId) -> Option<Vec<IconData>> {
        None
    }

    fn get_bypass_compositor(&self, _win: WindowId) -> Option<u32> {
        None
    }

    fn get_opaque_region(&self, _win: WindowId) -> Option<Vec<(i32, i32, u32, u32)>> {
        None
    }

    fn get_motif_hints(&self, _win: WindowId) -> Option<MotifWmHints> {
        None
    }

    fn get_gtk_frame_extents(&self, _win: WindowId) -> Option<[u32; 4]> {
        None
    }

    fn get_sync_counter(&self, _win: WindowId) -> Option<u32> {
        None
    }

    fn send_sync_request(
        &self,
        _win: WindowId,
        _counter: u32,
        _value: u64,
    ) -> Result<(), BackendError> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StrutPartial {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
    pub left_start_y: u32,
    pub left_end_y: u32,
    pub right_start_y: u32,
    pub right_end_y: u32,
    pub top_start_x: u32,
    pub top_end_x: u32,
    pub bottom_start_x: u32,
    pub bottom_end_x: u32,
}

pub struct WmHints {
    pub urgent: bool,
    pub input: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NormalHints {
    pub base_w: i32,
    pub base_h: i32,
    pub inc_w: i32,
    pub inc_h: i32,
    pub max_w: i32,
    pub max_h: i32,
    pub min_w: i32,
    pub min_h: i32,
    pub min_aspect: f32,
    pub max_aspect: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowedAction {
    Move,
    Resize,
    Minimize,
    MaximizeHorz,
    MaximizeVert,
    Fullscreen,
    Close,
    Stick,
    Above,
    Below,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MotifWmHints {
    pub flags: u32,
    pub functions: u32,
    pub decorations: u32,
    pub input_mode: i32,
    pub status: u32,
}

impl MotifWmHints {
    pub fn has_decorations_hint(&self) -> bool {
        self.flags & 0x2 != 0
    }
    pub fn decorations_none(&self) -> bool {
        self.has_decorations_hint() && self.decorations == 0
    }
}

#[derive(Debug, Clone)]
pub struct IconData {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

pub trait OutputOps: Send {
    /// 获取当前所有连接的输出设备
    fn enumerate_outputs(&self) -> Vec<OutputInfo>;

    /// Return outputs and whether every ID came from an authoritative backend
    /// output, not an index, a CRTC substitute, or a synthetic screen.
    /// The provenance must describe this exact batch; default to untrusted.
    fn enumerate_outputs_with_provenance(&self) -> (Vec<OutputInfo>, bool) {
        (self.enumerate_outputs(), false)
    }
    /// 获取主屏幕信息 (兼容旧接口)
    fn screen_info(&self) -> ScreenInfo;

    fn output_at(&self, x: i32, y: i32) -> Option<OutputId>;

    /// Invalidate cached output layout (no-op for backends that don't cache)
    fn invalidate_output_cache(&self) {}

    /// Set hardware gamma ramp for an output (XRandR CRTC gamma)
    fn set_gamma_ramp(
        &self,
        _output: OutputId,
        _red: &[u16],
        _green: &[u16],
        _blue: &[u16],
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Get current gamma ramp for an output
    fn get_gamma_ramp(&self, _output: OutputId) -> Option<(Vec<u16>, Vec<u16>, Vec<u16>)> {
        None
    }
}

pub trait KeyOps: Send {
    // 注册全局快捷键
    fn grab_keys(&self, root: WindowId, bindings: &[(Mods, KeySym)]) -> Result<(), BackendError>;
    fn clear_key_grabs(&self, root: WindowId) -> Result<(), BackendError>;

    /// Replace the complete shortcut set. X11 overrides this to retain
    /// unchanged native grabs while mappings and new bindings are resolved.
    fn replace_key_grabs(
        &self,
        root: WindowId,
        bindings: &[(Mods, KeySym)],
    ) -> Result<(), BackendError> {
        self.clear_key_grabs(root)?;
        self.grab_keys(root, bindings)
    }

    /// Grab the entire keyboard so all key events are delivered to the WM.
    /// Used for modal states like overview mode.
    fn grab_keyboard(&self, _root: WindowId) -> Result<(), BackendError> {
        Ok(())
    }
    /// True when dropping the grab before key-up would deliver an unmatched
    /// release to the focused application. Wayland tracks held keys per seat.
    fn modal_key_release_needs_grab(&self) -> bool {
        false
    }
    /// X11's classic autorepeat emits a release while a key is still
    /// physically down. Only query this for a pending modal decision.
    fn modal_key_still_down(&self, _keycode: u8) -> bool {
        false
    }
    /// Release the keyboard grab.
    fn ungrab_keyboard(&self) -> Result<(), BackendError> {
        Ok(())
    }

    // 辅助转换
    fn clean_mods(&self, raw_state: u16) -> Mods;
    fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError>;
    /// Second level of the same layout as the base keysym, when available.
    /// Search text consults this after binding dispatch for Shift and Num Lock.
    fn second_level_keysym(&self, _keycode: u8) -> Option<KeySym> {
        None
    }
    /// Effective text symbol for another layout or a consumed level selector.
    /// None uses the base lookup. Some(NoSymbol) explicitly produces no text.
    fn mapped_text_keysym(&mut self, _keycode: u8, _state: u16) -> Option<KeySym> {
        None
    }
    fn clear_cache(&mut self);
}

pub trait EwmhFacade: Send {
    fn set_active_window(&self, win: WindowId) -> Result<(), BackendError>;
    fn clear_active_window(&self) -> Result<(), BackendError>;
    fn set_client_list(&self, list: &[WindowId]) -> Result<(), BackendError>;
    fn set_client_list_stacking(&self, list: &[WindowId]) -> Result<(), BackendError>;
    fn setup_supporting_wm_check(&self, wm_name: &str) -> Result<WindowId, BackendError>;
    fn declare_supported(&self, features: &[EwmhFeature]) -> Result<(), BackendError>;
    fn reset_root_properties(&self) -> Result<(), BackendError>;
    fn set_desktop_info(
        &self,
        current: u32,
        total: u32,
        names: &[&str],
    ) -> Result<(), BackendError>;
    fn set_workarea(&self, _areas: &[(i32, i32, u32, u32)]) -> Result<(), BackendError> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EwmhFeature {
    ActiveWindow,
    Supported,
    WmName,
    WmState,
    SupportingWmCheck,
    WmStateFullscreen,
    WmStateMaximizedVert,
    WmStateMaximizedHorz,
    WmStateHidden,
    WmStateAbove,
    WmStateBelow,
    WmStateDemandsAttention,
    WmStateSticky,
    WmStateSkipTaskbar,
    WmStateSkipPager,
    ClientList,
    ClientListStacking,
    ClientInfo,
    WmWindowType,
    WmWindowTypeDialog,
    CurrentDesktop,
    NumberOfDesktops,
    DesktopNames,
    DesktopViewport,
    WmMoveResize,
    FrameExtents,
    WmAllowedActions,
    Workarea,
    CloseWindow,
    RestackWindow,
    WmPing,
    WmUserTime,
    WmIcon,
    WmBypassCompositor,
    WmOpaqueRegion,
}

pub trait ColorAllocator: Send {
    fn set_scheme(&mut self, t: SchemeType, s: ColorScheme);
    fn allocate_schemes_pixels(&mut self) -> Result<(), BackendError>;
    fn get_border_pixel_of(&mut self, t: SchemeType) -> Result<Pixel, BackendError>;
    fn free_all_theme_pixels(&mut self) -> Result<(), BackendError>;
}

pub trait CursorProvider: Send {
    fn preload_common(&mut self) -> Result<(), BackendError>;
    fn get(&mut self, kind: StdCursorKind) -> Result<CursorHandle, BackendError>;
    fn apply(&mut self, window_id: WindowId, kind: StdCursorKind) -> Result<(), BackendError>;
    fn cleanup(&mut self) -> Result<(), BackendError>;

    /// Re-read the cursor theme/size from the live `[appearance]` config and
    /// rebuild any cached cursors. Returns `true` when the theme or size
    /// actually changed, so the caller can re-apply the pointer to the root
    /// window. Backends without themed cursors keep the no-op default.
    fn reload_theme(&mut self) -> Result<bool, BackendError> {
        Ok(false)
    }
}

/// Benchmark capability exposed by compositor-backed platforms.
///
/// Keeping this separate lets orchestration and IPC depend on a focused port
/// and allows non-compositing backends to use the no-op defaults.
pub trait CompositorBenchmark: Send {
    /// Start collecting `frames` samples after `warmup` frames.
    fn compositor_benchmark_start(&mut self, _frames: u32, _warmup: u32) -> bool {
        false
    }

    fn compositor_benchmark_stop(&mut self) -> Option<String> {
        None
    }

    fn compositor_benchmark_report(&self) -> Option<String> {
        None
    }

    fn compositor_benchmark_is_complete(&self) -> bool {
        false
    }

    fn compositor_benchmark_set_auto_exit(&mut self, _enabled: bool) {}
}

/// Read-only operational information exposed by a backend.
///
/// This focused interface starts with performance telemetry. Protocol and
/// output status snapshots can migrate here incrementally without growing the
/// control surface of `Backend` further.
pub trait BackendDiagnostics: Send {
    fn compositor_fps(&self) -> f32 {
        0.0
    }

    fn compositor_get_metrics(&self) -> Option<CompositorMetrics> {
        None
    }

    /// Renderer and output used by this compositor's benchmark. Available
    /// even if a requested workload cannot start.
    fn compositor_benchmark_system(
        &self,
    ) -> Option<crate::backend::compositor_common::benchmark::SystemInfo> {
        None
    }

    fn compositor_tearing_hint_count(&self) -> usize {
        0
    }

    /// Per-output presentation verdicts from the last rendered frame. Empty
    /// on backends with no KMS presentation policy of their own.
    fn compositor_presentation_statuses(&self) -> Vec<PresentationOutputStatus> {
        Vec::new()
    }

    /// Per output: the name of the first reason HDR signalling may not be
    /// asserted right now, or `None` where an assertion is currently legal.
    ///
    /// Empty on backends with no HDR signalling gate of their own — which is
    /// not the same as "no refusals", and callers must not read it as an
    /// availability claim.
    fn compositor_hdr_enable_refusals(&self) -> Vec<(String, Option<String>)> {
        Vec::new()
    }

    /// Whether an HDR enable command would be accepted on at least one
    /// output right now.
    ///
    /// Not the same as "no output is refusing": a refusal the request latch
    /// carries across — a toast on screen, this frame's delivery route — does
    /// not make the command fail, and reporting it as unavailable would hide
    /// the feature on exactly the hardware that supports it. Answered by the
    /// backend so the command and the report apply one rule.
    fn compositor_hdr_enable_available(&self) -> bool {
        false
    }

    fn compositor_session_lock_surface_count(&self) -> usize {
        0
    }

    fn compositor_session_locked(&self) -> bool {
        false
    }

    fn compositor_color_managed_surfaces(&self) -> Vec<ColorManagedSurfaceInfo> {
        Vec::new()
    }

    /// Whether the compositor is currently rendering through its
    /// scene-linear intermediate, after allocation/fallback handling.
    fn compositor_scene_linear_active(&self) -> bool {
        false
    }

    fn compositor_blur_status(&self) -> Option<BlurStatus> {
        None
    }

    fn compositor_direct_scanout_status(&self) -> Option<DirectScanoutStatus> {
        None
    }

    fn compositor_presentation_timing_status(&self) -> Option<PresentationTimingStatus> {
        None
    }

    fn compositor_color_delivery_status(&self) -> Option<ColorDeliveryStatus> {
        None
    }

    fn compositor_output_management_status(&self) -> Option<OutputManagementStatus> {
        None
    }

    fn compositor_capture_status(&self) -> Option<CaptureStatus> {
        None
    }

    fn compositor_xwayland_status(&self) -> Option<XWaylandStatus> {
        None
    }

    fn compositor_protocol_bind_counts(&self) -> Vec<ProtocolBindStatus> {
        Vec::new()
    }
}

/// Runtime controls for compositor-wide visual state.
pub trait CompositorControl: Send {
    /// Keep capture confirmation keys modal while the pointer is released to
    /// a scrolling page. X11 already owns a separate native keyboard grab.
    fn compositor_set_scroll_capture_active(&mut self, _active: bool) {}

    /// Requeue current wallpaper and preview images after an explicit refresh.
    /// Preserve visible textures while asynchronous replacement loads run.
    fn compositor_refresh_wallpapers(&mut self) {}

    /// A local-time change leaves ordinary wallpapers and pinned previews alone.
    fn compositor_refresh_dynamic_wallpapers(&mut self) {
        self.compositor_refresh_wallpapers();
    }

    /// Start a temporary scene override at the pointer, or discard it.
    fn compositor_celestial_tour(&mut self, _x: f64, _y: f64, _active: bool) -> bool {
        false
    }

    fn compositor_celestial_touring(&self) -> bool {
        false
    }

    fn compositor_celestial_step(&mut self, _x: f64, _y: f64, _forward: bool) -> bool {
        false
    }

    /// Begin a gesture on a rendered, powered Earth/Moon or its sky panorama.
    /// The compositor captures the displayed target; the WM owns the grab and
    /// routes ordered pointer events without re-targeting during the gesture.
    fn compositor_astronomy_begin_drag(&mut self, _root_x: f64, _root_y: f64) -> bool {
        false
    }

    /// Undo a just-started capture when the WM could not acquire the pointer;
    /// this must preserve the prior pose/clock instead of committing a drag.
    fn compositor_astronomy_abort_drag(&mut self) {}

    /// Rotate the captured globe or sky from an ordered pointer event. False means
    /// the compositor invalidated the gesture and the WM should retire its grab.
    fn compositor_astronomy_drag_motion(&mut self, _root_x: f64, _root_y: f64) -> bool {
        false
    }

    /// Read-only watchdog check; polling must never advance to a future pointer
    /// position ahead of already queued button/motion events.
    fn compositor_astronomy_drag_active(&self) -> bool {
        false
    }

    /// Retain the current globe pose, retire the gesture, and resume its clock.
    /// Cancellation must neither activate a target nor launch a glide.
    fn compositor_astronomy_end_drag(&mut self, _end: AstronomyDragEnd) {}

    /// Zoom the Earth/Moon under the event point, or change the sky field of
    /// view when the event hits empty panorama. Positive wheel steps zoom in.
    fn compositor_astronomy_zoom(&mut self, _root_x: f64, _root_y: f64, _steps: f64) -> bool {
        false
    }

    /// Centre a session-only destination when the chosen Galaxy scene is ready.
    fn compositor_astronomy_locate(&mut self, _connector: Option<&str>, _choice: &str) {}

    /// Restore the celestial view under the pointer without changing other outputs.
    fn compositor_astronomy_reset(&mut self, _root_x: f64, _root_y: f64) -> bool {
        false
    }

    /// True only while the selected solar wallpaper is rendered and powered.
    fn compositor_solar_system_interactive(&self) -> bool {
        false
    }

    /// Capture the displayed solar body or panorama at this press point.
    fn compositor_solar_system_begin_drag(&mut self, _root_x: f64, _root_y: f64) -> bool {
        false
    }

    /// Undo only the just-started solar capture after a refused native grab.
    fn compositor_solar_system_abort_drag(&mut self) {}

    /// Advance a solar body/panorama capture from ordered pointer coordinates.
    fn compositor_solar_system_drag_motion(&mut self, _root_x: f64, _root_y: f64) -> bool {
        false
    }

    /// Read-only validity check for the solar capture's native queue watchdog.
    fn compositor_solar_system_drag_active(&self) -> bool {
        false
    }

    /// End the solar capture. Only an actual left release within the click
    /// slop may activate the originally pressed planet; cancellation is false.
    fn compositor_solar_system_end_drag(&mut self, _activate_click: bool) {}

    /// Zoom the selected solar view or empty sky at an ordered wheel event.
    fn compositor_solar_system_zoom(&mut self, _root_x: f64, _root_y: f64, _steps: f64) -> bool {
        false
    }

    /// Return from a planet close-up after an unbound background right click.
    /// The event point must still belong to a rendered solar canvas.
    fn compositor_solar_system_leave_closeup(&mut self, _root_x: f64, _root_y: f64) -> bool {
        false
    }

    /// Orbit in radians and zoom in wheel steps (positive moves inward).
    fn compositor_solar_system_camera_delta(
        &mut self,
        _azimuth: f32,
        _elevation: f32,
        _zoom_steps: f32,
    ) -> bool {
        false
    }

    /// Snapshot of active 3D celestial wallpaper state and GPU cache telemetry.
    fn compositor_celestial_status(&self) -> Option<CelestialStatusSnapshot> {
        None
    }

    fn compositor_set_color_temperature(&mut self, _temperature: f32) {}
    fn compositor_set_saturation(&mut self, _saturation: f32) {}
    fn compositor_set_brightness(&mut self, _brightness: f32) {}
    fn compositor_set_contrast(&mut self, _contrast: f32) {}
    fn compositor_set_invert_colors(&mut self, _invert: bool) {}
    fn compositor_set_grayscale(&mut self, _grayscale: bool) {}
    fn compositor_set_debug_hud(&mut self, _enabled: bool) {}
    fn compositor_set_debug_hud_extended(&mut self, _enabled: bool) {}

    fn compositor_toggle_waterlily_effect(&mut self) -> Option<bool> {
        None
    }

    /// Ask the connected WaterLily worker to switch its simulation case
    /// (`next` cycles). Returns None when the backend has no compositor and
    /// Some(delivered) otherwise.
    fn compositor_set_waterlily_case(&mut self, _case: &str) -> Option<bool> {
        None
    }

    /// Ask the connected WaterLily worker to switch its render palette
    /// (`next` cycles, `auto` restores the per-case default). Returns None
    /// when the backend has no compositor and Some(delivered) otherwise.
    fn compositor_set_waterlily_palette(&mut self, _palette: &str) -> Option<bool> {
        None
    }

    /// Snapshot the WaterLily layer state. Returns None when the backend has
    /// no compositor.
    fn compositor_waterlily_status(&self) -> Option<WaterlilyStatus> {
        None
    }

    fn compositor_set_transition_mode(&mut self, _mode: &str) {}
    fn compositor_apply_config(&mut self) {}
}

/// Presentation state of the WM-owned standalone audio worker. Recording
/// is shown only after initialization; finalizing does not imply a saved file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioRecordingIndicator {
    #[default]
    Hidden,
    Recording {
        elapsed_secs: u64,
    },
    Finalizing,
}

#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev", test))]
impl AudioRecordingIndicator {
    pub(crate) fn is_visible(self) -> bool {
        !matches!(self, Self::Hidden)
    }

    pub(crate) fn is_recording(self) -> bool {
        matches!(self, Self::Recording { .. })
    }
}

/// What a recording in progress is actually achieving, as opposed to what it
/// was asked for.
///
/// A recorder that quietly runs at a third of the requested rate, or that is
/// dropping frames because the encoder cannot keep up, looks exactly like a
/// healthy one until the file is played back. These are the numbers that tell
/// the difference, so they are reported while the recording is still running.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RecordingStats {
    /// The size actually being encoded, which differs from the captured region
    /// when `behavior.recording_max_height` scales it down.
    pub output_size: (u32, u32),
    /// Frames read back off the GPU since the recording started.
    pub captured: u64,
    /// Frames the encoder had no room for and the compositor discarded rather
    /// than block on. Any non-zero value means the encoder is behind.
    pub dropped: u64,
    /// Wall-clock seconds since the recording started.
    pub elapsed_secs: f64,
}

impl RecordingStats {
    /// Frames actually captured per second of wall clock. Well below the
    /// configured rate means the capture path, not the encoder, is the limit —
    /// including the deliberate case of a screen that simply is not changing.
    pub fn effective_fps(&self) -> f64 {
        if self.elapsed_secs <= 0.0 {
            return 0.0;
        }
        self.captured as f64 / self.elapsed_secs
    }
}

#[cfg(test)]
mod recording_stats_tests {
    use super::RecordingStats;

    #[test]
    fn the_effective_rate_is_what_was_captured_not_what_was_asked_for() {
        // A recording configured for 30 fps that only managed 11.
        let stats = RecordingStats {
            output_size: (1920, 1080),
            captured: 220,
            dropped: 0,
            elapsed_secs: 20.0,
        };
        assert!((stats.effective_fps() - 11.0).abs() < 1e-9);
    }

    #[test]
    fn a_recording_that_has_not_run_yet_reports_no_rate() {
        // Guards the division: stats are readable the instant recording starts.
        let stats = RecordingStats::default();
        assert_eq!(stats.effective_fps(), 0.0);
        assert_eq!(
            RecordingStats {
                output_size: (1920, 1080),
                captured: 5,
                dropped: 0,
                elapsed_secs: 0.0,
            }
            .effective_fps(),
            0.0
        );
    }
}

/// Capture, thumbnail, recording and media-timing operations.
pub trait CompositorMedia: Send {
    fn take_screenshot_to_file(&mut self, _path: &std::path::Path) -> Result<bool, BackendError> {
        Ok(false)
    }

    fn take_screenshot_region_to_file(
        &mut self,
        _path: &std::path::Path,
        _x: i32,
        _y: i32,
        _width: u32,
        _height: u32,
    ) -> Result<bool, BackendError> {
        Ok(false)
    }

    /// Queue an in-memory screenshot without creating a file. The result
    /// sink selects encoded clipboard data or pixels for annotated export.
    fn take_screenshot_to_memory(
        &mut self,
        _target: crate::backend::compositor_common::screenshot::ScreenshotMemorySender,
    ) -> Result<bool, BackendError> {
        Ok(false)
    }

    /// Queue an in-memory region using the same coordinates as file capture.
    fn take_screenshot_region_to_memory(
        &mut self,
        _target: crate::backend::compositor_common::screenshot::ScreenshotMemorySender,
        _x: i32,
        _y: i32,
        _width: u32,
        _height: u32,
    ) -> Result<bool, BackendError> {
        Ok(false)
    }

    fn compositor_capture_thumbnail(
        &self,
        _window: WindowId,
        _max_size: u32,
    ) -> Option<(Vec<u8>, u32, u32)> {
        None
    }

    fn compositor_request_live_thumbnail(
        &mut self,
        _window: u32,
        _max_size: u32,
    ) -> Option<(Vec<u8>, u32, u32)> {
        None
    }

    fn compositor_start_recording(&mut self, _path: &str) {}
    fn compositor_start_recording_region(&mut self, path: &str, region: (i32, i32, u32, u32)) {
        self.compositor_set_recording_region(region);
        self.compositor_start_recording(path);
    }
    /// Submit a start request, returning a known synchronous rejection when
    /// supported. `Ok` means only submitted: deferred initialization, frame
    /// capture and encoder finalization can still fail. The default preserves
    /// legacy backends that cannot report a synchronous result.
    fn compositor_request_recording_region(
        &mut self,
        path: &str,
        region: (i32, i32, u32, u32),
    ) -> Result<(), BackendError> {
        self.compositor_start_recording_region(path, region);
        Ok(())
    }

    /// Optional request-owned completion for deferred initialization. Backends
    /// without this extension retain synchronous rejection handling and return
    /// no receipt; neither form of submission proves encoded frames or a saved file.
    fn compositor_request_recording_region_tracked(
        &mut self,
        path: &str,
        region: (i32, i32, u32, u32),
    ) -> Result<Option<crate::backend::recording_admission::RecordingStartReceipt>, BackendError>
    {
        self.compositor_request_recording_region(path, region)?;
        Ok(None)
    }

    /// Snapshot-aware extension. Legacy implementations retain their old
    /// behavior; built-in recording backends explicitly consume these options.
    fn compositor_request_recording_region_with_audio_tracked(
        &mut self,
        path: &str,
        region: (i32, i32, u32, u32),
        _audio: &crate::backend::recording_admission::RecordingAudioOptions,
    ) -> Result<Option<crate::backend::recording_admission::RecordingStartReceipt>, BackendError>
    {
        self.compositor_request_recording_region_tracked(path, region)
    }

    fn compositor_set_recording_region(&mut self, _region: (i32, i32, u32, u32)) {}
    fn compositor_set_recording_region_overlay(&mut self, _region: Option<(i32, i32, u32, u32)>) {}
    /// Whether the recording crop cue shows resize handles. Soft hover-probe
    /// keeps this off so the pick does not look editable until it is armed.
    fn compositor_set_recording_region_interactive(&mut self, _interactive: bool) {}
    /// Dim-outside / clear-hole veil used by interactive screenshot and
    /// recording selection. Tiling snap preview stays on the lighter fill
    /// style when this is off.
    fn compositor_set_capture_selection_active(&mut self, _active: bool) {}
    /// Persistent bottom-center hint while capture selection is armed.
    /// `None` clears the chip (cancel / editor commit / recording start).
    fn compositor_set_capture_hint(&mut self, _hint: Option<String>) {}
    fn compositor_stop_recording(&mut self) {}
    /// Built-in stopped-writer receipts can prove process exit independently
    /// of file success. Legacy backends retain their prior admission behavior.
    fn compositor_tracks_recording_encoder_exit(&self) -> bool {
        false
    }

    /// Stop without waiting. An optional observation belongs to the exact
    /// stopped writer; its successful exit is not a saved-file receipt.
    /// Legacy backends still stop, but cannot confirm a writer outcome.
    fn compositor_stop_recording_tracked(
        &mut self,
    ) -> Option<crate::backend::recording_completion::RecordingStopReceipt> {
        self.compositor_stop_recording();
        None
    }

    /// An explicit failure of the current encoder only. A missing pipeline,
    /// unavailable statistics, or an older stopped writer is not a failure.
    /// This read must be nonblocking; stop takes ownership of cleanup separately.
    fn compositor_recording_failed(&self) -> bool {
        false
    }

    /// How the recording in progress is actually going, or `None` when none is.
    fn compositor_recording_stats(&self) -> Option<RecordingStats> {
        None
    }

    /// Standalone-audio-recording cue: show (`true`) or hide (`false`) the
    /// persistent MIC chip. The REC chip derives from the compositor's own
    /// capture pipeline, but the microphone recorder lives WM-side, so the
    /// WM pushes the state here — set only once the recorder actually
    /// started, cleared on stop whether or not finalizing the file
    /// succeeded. The no-op default (the `compositor_push_toast` precedent)
    /// keeps test mocks and the panel-less nested backends unchanged.
    fn compositor_set_mic_indicator(&mut self, _active: bool) {}

    /// Rich standalone-audio status supplied by the WM after worker
    /// initialization or finalization checks. Legacy live-MIC calls remain
    /// separate; backends without this UI extension keep their old behavior.
    fn compositor_set_audio_recording_indicator(&mut self, _status: AudioRecordingIndicator) {}

    fn compositor_notify_audio_timing(
        &mut self,
        _window: WindowId,
        _fps: f32,
        _buffer_latency_ms: u32,
    ) {
    }
}

#[cfg(test)]
mod recording_request_api_tests {
    use super::CompositorMedia;

    #[test]
    fn legacy_recording_submission_remains_compatible_without_claiming_active() {
        #[derive(Default)]
        struct Legacy {
            paths: Vec<String>,
            regions: Vec<(i32, i32, u32, u32)>,
        }
        impl CompositorMedia for Legacy {
            fn compositor_start_recording(&mut self, path: &str) {
                self.paths.push(path.into());
            }
            fn compositor_set_recording_region(&mut self, region: (i32, i32, u32, u32)) {
                self.regions.push(region);
            }
        }
        let mut legacy = Legacy::default();
        let region = (10, 20, 640, 480);
        legacy
            .compositor_request_recording_region("not-opened.mp4", region)
            .unwrap();
        assert_eq!(legacy.paths, ["not-opened.mp4"]);
        assert_eq!(legacy.regions, [region]);
        assert!(legacy.compositor_recording_stats().is_none());
    }
    #[test]
    fn tracked_extension_preserves_synchronous_acceptance_and_rejection() {
        struct SyncBackend {
            reject: bool,
            calls: usize,
        }
        impl CompositorMedia for SyncBackend {
            fn compositor_request_recording_region(
                &mut self,
                _path: &str,
                _region: (i32, i32, u32, u32),
            ) -> Result<(), super::BackendError> {
                self.calls += 1;
                if self.reject {
                    Err(super::BackendError::Message("known rejection".into()))
                } else {
                    Ok(())
                }
            }
        }
        let mut backend = SyncBackend {
            reject: false,
            calls: 0,
        };
        assert!(
            backend
                .compositor_request_recording_region_tracked("not-opened.mp4", (0, 0, 640, 480),)
                .unwrap()
                .is_none()
        );
        backend.reject = true;
        assert!(
            backend
                .compositor_request_recording_region_tracked("not-opened.mp4", (0, 0, 640, 480),)
                .is_err()
        );
        assert_eq!(backend.calls, 2);
    }
    #[test]
    fn audio_snapshot_extension_retains_legacy_tracked_receipt_and_error() {
        struct Legacy {
            reject: bool,
            calls: usize,
        }
        impl CompositorMedia for Legacy {
            fn compositor_request_recording_region_tracked(
                &mut self,
                _: &str,
                _: (i32, i32, u32, u32),
            ) -> Result<
                Option<crate::backend::recording_admission::RecordingStartReceipt>,
                super::BackendError,
            > {
                self.calls += 1;
                if self.reject {
                    return Err(super::BackendError::Message("legacy refusal".into()));
                }
                let (reporter, receipt) =
                    crate::backend::recording_admission::recording_start_channel();
                reporter.complete(true);
                Ok(Some(receipt))
            }
        }
        let mut backend = Legacy {
            reject: false,
            calls: 0,
        };
        let audio = crate::backend::recording_admission::RecordingAudioOptions {
            enabled: true,
            device: "not-opened".into(),
            bitrate: "96k".into(),
        };
        let mut receipt = backend
            .compositor_request_recording_region_with_audio_tracked(
                "not-opened.mp4",
                (0, 0, 640, 480),
                &audio,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            receipt.poll(),
            Some(crate::backend::recording_admission::RecordingStartOutcome::Accepted)
        );
        backend.reject = true;
        assert!(
            backend
                .compositor_request_recording_region_with_audio_tracked(
                    "not-opened.mp4",
                    (0, 0, 640, 480),
                    &audio
                )
                .is_err()
        );
        assert_eq!(backend.calls, 2);
    }

    #[test]
    fn legacy_stop_is_submitted_without_inventing_a_writer_receipt() {
        struct Legacy {
            stops: usize,
        }
        impl CompositorMedia for Legacy {
            fn compositor_stop_recording(&mut self) {
                self.stops += 1;
            }
        }
        let mut legacy = Legacy { stops: 0 };
        assert!(legacy.compositor_stop_recording_tracked().is_none());
        assert_eq!(legacy.stops, 1);
    }
}

#[cfg(test)]
mod mic_indicator_api_tests {
    use super::CompositorMedia;

    /// The MIC chip's trait method ships with a no-op default (the
    /// `compositor_push_toast` precedent), so the many test mocks and the
    /// nested backends — which have no shell panels and therefore no chip —
    /// compile and run without an arm.
    #[test]
    fn the_mic_indicator_defaults_to_a_no_op() {
        struct Stub;
        impl CompositorMedia for Stub {}
        let mut stub = Stub;
        stub.compositor_set_mic_indicator(true);
        stub.compositor_set_mic_indicator(false);
        stub.compositor_set_audio_recording_indicator(super::AudioRecordingIndicator::Recording {
            elapsed_secs: 7,
        });
        stub.compositor_set_audio_recording_indicator(super::AudioRecordingIndicator::Finalizing);
        stub.compositor_set_audio_recording_indicator(super::AudioRecordingIndicator::Hidden);
    }
}

/// Workspace transition and interactive preview effects.
pub trait CompositorWorkspaceEffects: Send {
    fn compositor_set_system_ui(&mut self, _overlay: Option<SystemUiOverlay>) {}

    /// Opt in only on hosts with no switcher surface. A temporarily
    /// disabled compositor or a failed grab must not change focus.
    fn switcher_uses_direct_focus(&self) -> bool {
        false
    }

    fn compositor_control_center_scale(&self, _viewport: SystemUiViewport) -> Option<f32> {
        None
    }

    /// Queued scroll packets must belong to the current modal owner.
    fn compositor_scroll_epoch(&self) -> u64 {
        0
    }

    /// Revoke the current sequence even when the next panel uses the same mode.
    fn compositor_cancel_scroll(&mut self) {}

    /// Show a quiet hover cue on an interactive visible row. `None` clears it;
    /// the keyboard selection remains independently visible.
    fn compositor_set_system_ui_hover(&mut self, _row: Option<usize>) {}

    /// Refresh only the button material, retaining the panel's font textures.
    fn compositor_set_system_ui_buttons(&mut self, _state: SystemUiButtonState) {}

    /// True only if the last painted frame has the complete preview footer.
    fn compositor_system_ui_has_preview_buttons(&self) -> bool {
        false
    }

    /// Hit-test the last system-UI frame at global screen coordinates.
    fn compositor_system_ui_hit_test(&self, _x: f64, _y: f64) -> SystemUiHitTarget {
        SystemUiHitTarget::Unavailable
    }

    /// Scroll-track fraction for `y` on the last system-UI frame, clamped to
    /// `0..=1` even when the pointer has left the track. `None` when the
    /// painted card has no overflowing list.
    fn compositor_system_ui_scroll_t(&self, _y: f64) -> Option<f32> {
        None
    }

    /// Actual line height from the last painted system-UI frame.
    fn compositor_system_ui_row_height(&self) -> Option<f64> {
        None
    }

    fn compositor_push_toast(&mut self, _toast: ToastNotification) {}

    /// Show (or refresh in place) the volume/brightness OSD card.
    fn compositor_show_osd(&mut self, _kind: OsdKind, _percent: u8) {}
    /// Show the media OSD card with a track label instead of a value bar.
    fn compositor_show_media_osd(&mut self, _label: &str) {}
    /// Whether this backend can visibly display the microphone/session status.
    fn compositor_supports_eva_overlay(&self) -> bool {
        false
    }
    /// Whether this exact work area can show the Eva card now. This check
    /// must include the overall overlay capability. Production backends also
    /// reject dark, disabled, detached or clipped outputs.
    fn compositor_eva_viewport_visible(&self, _viewport: [f32; 4]) -> bool {
        self.compositor_supports_eva_overlay()
    }

    /// One immutable, pre-rasterized body; no IPC or shaping on render paths.
    fn compositor_set_companion_node(
        &mut self,
        _node: Option<
            std::sync::Arc<crate::backend::compositor_common::companion_scene::RasterNode>,
        >,
    ) {
    }

    /// Publish JWM-owned Eva status. This overlay never owns application focus.
    fn compositor_set_eva_overlay(&mut self, _snapshot: serde_json::Value) {}
    /// Left-click hit-test against the toast cards drawn last frame. A card
    /// hit dismisses the card; a button hit additionally reports the action
    /// so the WM can invoke it. Anything but `ToastClick::Miss` is swallowed.
    fn compositor_click_toast(&mut self, _x: f32, _y: f32) -> ToastClick {
        ToastClick::Miss
    }
    fn compositor_notify_tag_switch(
        &mut self,
        _duration: std::time::Duration,
        _direction: i32,
        _exclude_top: u32,
        _monitor_rect: (i32, i32, u32, u32),
    ) {
    }

    /// Capture the source workspace without changing window/tag ownership.
    fn compositor_begin_workspace_swipe(&mut self, _monitor_rect: (i32, i32, u32, u32)) -> bool {
        false
    }
    fn compositor_update_workspace_swipe(&mut self, _progress: f32, _direction: i32) {}
    /// Animate to the destination (commit) or back to the captured source.
    fn compositor_end_workspace_swipe(&mut self, _commit: bool, _animate: bool) {}
    fn compositor_workspace_swipe_active(&self) -> bool {
        false
    }

    fn compositor_set_magnifier(&mut self, _enabled: bool) {}
    fn compositor_set_snap_preview(&mut self, _preview: Option<(f32, f32, f32, f32)>) {}
    /// Only edge snapping has an associated work area. A generic drag
    /// outline or a capture selection must never show placement cues.
    fn compositor_set_snap_hint(&mut self, _hint: Option<SnapHint>) {}
    fn compositor_set_pair_divider(&mut self, _divider: Option<PairDivider>) {}
    fn compositor_set_pair_palette(&mut self, _palette: Option<PairPalette>) {}
    fn compositor_pair_divider(&self) -> Option<PairDivider> {
        None
    }
    /// Backends without extra layout cues can still show the drop target.
    fn compositor_set_layout_preview(&mut self, preview: LayoutPreview) {
        if matches!(preview.kind, LayoutPreviewKind::Insert { .. }) {
            let r = preview.target;
            self.compositor_set_snap_preview(Some((r.x, r.y, r.width, r.height)));
        }
    }
    /// The next submitted position has already been interpolated by the WM
    /// or is driven directly by the pointer. Do not add another trajectory.
    fn compositor_reset_window_reflow(&mut self, _window: WindowId) {}
    fn compositor_clear_snap_preview_immediate(&mut self) {}
    /// Enable or disable freezing the current compositor scene while an
    /// interactive screenshot is being selected or edited. Backends without
    /// a texture overlay keep a live scene.
    fn compositor_set_screenshot_freeze(&mut self, _active: bool) {}

    fn compositor_set_overview_mode(
        &mut self,
        _active: bool,
        _windows: &[(WindowId, f32, f32, f32, f32, bool, String)],
    ) {
    }

    fn compositor_set_overview_monitor(&mut self, _x: i32, _y: i32, _width: u32, _height: u32) {}
    /// Stable policy monitor keys, separate from dense configuration slots.
    fn compositor_set_monitor_identities(&mut self, _identities: &[u64]) {}

    fn compositor_set_monitors(&mut self, _monitors: &[(u32, i32, i32, u32, u32, u32)]) {}

    /// Replace the set of outputs covered by a per-monitor lock shade. An
    /// empty slice takes every shade down. Backends without a compositor
    /// draw nothing, which is why JWM refuses to lock a monitor unless one
    /// is running.
    fn compositor_set_monitor_shades(&mut self, _shades: &[MonitorShade]) {}
    fn compositor_set_overview_selection(&mut self, _window: WindowId) {}

    /// Signed faces crossed by this event and remaining displacement from
    /// the new selection, positive toward the next window. None releases
    /// the prism. Grid renderers follow selection alone.
    fn compositor_set_overview_drag(&mut self, _drag: Option<(isize, f32)>) {}

    /// Enable or disable expose mode. Each window carries its sanitized
    /// title so the compositor can label the thumbnail; an empty title
    /// draws no label.
    fn compositor_set_expose_mode(
        &mut self,
        _active: bool,
        _windows: Vec<(WindowId, i32, i32, u32, u32, String)>,
    ) {
    }

    /// Set the search field and result count before publishing its grid.
    fn compositor_set_expose_search(&mut self, _search: Option<ExposeSearch>) {}

    /// Publish the shared workspace geometry before the matching grid.
    fn compositor_set_expose_shelf(
        &mut self,
        _shelf: Option<std::sync::Arc<crate::backend::compositor_common::expose::shelf::Shelf>>,
    ) {
    }

    /// Pointer and keyboard movement reuse every texture from the grid.
    fn compositor_set_expose_transfer(
        &mut self,
        _cue: Option<crate::backend::compositor_common::expose::TransferCue>,
    ) {
    }

    /// Framebuffer dimensions used to lay out a new Expose grid. Backends
    /// whose grid matches the root window can use the default.
    fn compositor_expose_size(&self) -> Option<(u32, u32)> {
        None
    }

    /// Hit-test only. The window manager decides when to commit and exit.
    fn compositor_expose_click(&mut self, _x: f32, _y: f32) -> Option<WindowId> {
        None
    }

    /// Move the expose highlight one grid step in `dir`; called on arrow keys.
    fn compositor_expose_move(&mut self, _dir: ExposeNavDirection) {}
    /// The window currently highlighted in expose, if any.
    fn compositor_expose_selected(&mut self) -> Option<WindowId> {
        None
    }
    /// Highlight a specific expose entry; `None` clears the highlight.
    fn compositor_expose_select(&mut self, _win: Option<WindowId>) {}
}

/// Per-window compositor visual state.
pub trait CompositorWindowEffects: Send {
    fn compositor_set_frame_extents(
        &mut self,
        _window: WindowId,
        _left: u32,
        _right: u32,
        _top: u32,
        _bottom: u32,
    ) {
    }

    fn compositor_set_window_shaped(&mut self, _window: WindowId, _shaped: bool) {}

    /// Test the cached visual contour, independently of the input region.
    /// Capture already tested the outer rectangle. Coordinates here are
    /// relative to the content origin and may be negative on a WM border.
    fn compositor_window_covers_point(&self, _window: WindowId, _x: i32, _y: i32) -> bool {
        true
    }

    fn compositor_set_window_urgent(&mut self, _window: WindowId, _urgent: bool) {}
    fn compositor_set_window_pip(&mut self, _window: WindowId, _pip: bool) {}
    fn compositor_force_full_redraw(&mut self) {}
    fn compositor_set_mouse_position(&mut self, _x: f32, _y: f32) {}
    fn compositor_deactivate_edge_glow(&mut self) {}
    fn compositor_unsuppress_edge_glow(&mut self) {}
    fn compositor_notify_window_move_start(&mut self, _window: WindowId) {}
    fn compositor_notify_window_move_delta(&mut self, _window: WindowId, _dx: f32, _dy: f32) {}
    fn compositor_notify_window_move_end(&mut self, _window: WindowId) {}
    /// Request true X11 ICCCM iconification after the compositor has admitted
    /// a restart-recoverable retained snapshot. Backends without this
    /// lifecycle keep the existing semantic minimize behavior.
    fn compositor_request_window_iconify(&mut self, _window: WindowId) -> Result<(), BackendError> {
        Ok(())
    }
    /// Cancel a pending or physical true-Iconic transition. X11 maps and then
    /// confirms a sent/acknowledged client is viewable before dropping
    /// coordinator ownership; the pinned snapshot remains until live
    /// compositor import succeeds.
    fn compositor_cancel_window_iconify(&mut self, _window: WindowId) -> Result<(), BackendError> {
        Ok(())
    }
    fn compositor_set_window_minimized(&mut self, _window: WindowId, _minimized: bool) {}
    /// Forget every compositor-owned resource and replay record for a window
    /// that remains hidden in JWM but is no longer eligible for the Dock.
    ///
    /// This is resource retirement, not a restore request: implementations
    /// must not play a reverse Genie transition or make the client visible.
    /// Resource-free window metadata may be retained so a later eligibility
    /// re-entry preserves PiP/class/rule state.
    fn compositor_forget_minimized_window_visual(&mut self, _window: WindowId) {}
    /// Reconcile a window that is already hidden in WM state with the
    /// compositor's minimized lifecycle without replaying the minimize
    /// animation. Implementations may defer the static texture import until a
    /// valid Dock geometry makes the window addressable.
    fn compositor_ensure_minimized_window_visual(&mut self, _window: WindowId) {}
    /// Set or withdraw one window's Dock slot in global physical pixels.
    fn compositor_set_window_dock_geometry(
        &mut self,
        _window: WindowId,
        _target: Option<CompositorRect>,
    ) {
    }
    /// The managed bottom Dock's non-interactive running-window thumbnails.
    fn compositor_set_dock_group(&mut self, _group: Option<DockGroupPreview>) {}

    /// Show, move, replace, or hide the compositor-owned minimized preview.
    /// `None` for either value hides it; repeated identical updates are cheap.
    fn compositor_set_minimized_window_preview(
        &mut self,
        _window: Option<WindowId>,
        _anchor: Option<CompositorRect>,
    ) {
    }
    /// The WM owns the monitor ID to bar-edge mapping, including hotplug
    /// renumbering. Supply that placement directly rather than infer it from
    /// compositor output enumeration indices or a corner anchor.
    fn compositor_set_minimized_preview_edge(&mut self, _edge: xbar_core::placement::BarEdge) {}
    fn compositor_set_dock_position(&mut self, _x: f32, _y: f32) {}
    fn compositor_set_peek_mode(&mut self, _active: bool) {}
    /// Hand the compositor the tab bars to paint. Each group carries the strip
    /// the window manager reserved for it, so the compositor never has to
    /// derive the position from a window's geometry — and never has to know
    /// which windows the cells stand for, since the window manager owns the
    /// hit test.
    fn compositor_set_window_groups(
        &mut self,
        _groups: Vec<crate::backend::compositor_common::window_tabs::TabGroup>,
    ) {
    }
    /// Zoom one window so it fits the screen, or reset with `None`. The
    /// window crosses this boundary as a [`WindowId`]; each backend
    /// translates it to its native id before touching the compositor.
    fn compositor_zoom_to_fit(&mut self, _window: Option<WindowId>) {}
}

/// Accessibility color correction and interactive screen annotations.
pub trait CompositorAnnotation: Send {
    fn compositor_set_colorblind_mode(&mut self, _mode: &str) {}
    fn compositor_set_annotation_mode(&mut self, _active: bool) {}
    fn compositor_set_annotation_color(&mut self, _rgba: [f32; 4]) {}
    fn compositor_set_annotation_line_width(&mut self, _width: f32) {}
    fn compositor_annotation_add_point(&mut self, _x: f32, _y: f32) {}
    fn compositor_annotation_begin_stroke(&mut self) {}

    /// Add a filled (optionally rounded) rectangle to the overlay.
    ///
    /// Strokes cannot express a redaction bar or a counter bubble without
    /// degenerating into hundreds of hatch segments rebuilt on every motion
    /// event, so those travel as shapes and are drawn with the same rounded
    /// rect program the compositor uses for the rest of its own UI. Cleared
    /// with the strokes by `compositor_set_annotation_mode(false)`.
    fn compositor_annotation_add_quad(
        &mut self,
        _quad: crate::backend::compositor_common::annotation_overlay::AnnotationQuad,
    ) {
    }

    /// Add a run of text to the overlay, rasterised by the compositor in the
    /// configured UI font — the same one the baked PNG uses, so what the
    /// selection shows is what the file gets.
    fn compositor_annotation_add_text(
        &mut self,
        _label: crate::backend::compositor_common::annotation_overlay::AnnotationLabel,
    ) {
    }

    /// Publish (or withdraw, with `None`) the screenshot editor's toolbar.
    ///
    /// The window manager owns the model and the hit test; the compositor only
    /// paints what it is handed, exactly as it does for window tab bars. No
    /// window id and no tool identity crosses this boundary — just rectangles,
    /// icons and flags.
    fn compositor_set_screenshot_toolbar(
        &mut self,
        _toolbar: Option<crate::backend::compositor_common::screenshot_toolbar::ScreenshotToolbar>,
    ) {
    }
}

/// Output hardware capabilities and runtime display controls.
pub trait DisplayControl: Send {
    /// Position active outputs through the host display's own transport.
    fn supports_output_layout(&self) -> bool {
        false
    }
    fn apply_output_layout(
        &mut self,
        _layout: &[OutputPlacement],
    ) -> Result<OutputLayoutRefresh, BackendError> {
        Err(BackendError::Unsupported(
            "display layout is unavailable on this backend",
        ))
    }

    fn query_vrr_capabilities(&self, _output: OutputId) -> Option<VrrCapabilities> {
        None
    }
    fn query_kms_color_pipeline_caps(&self, _output: OutputId) -> Option<KmsColorPipelineCaps> {
        None
    }
    fn set_vrr_enabled(&mut self, output: OutputId, enabled: bool) -> Result<(), BackendError> {
        self.set_vrr_mode(output, VrrMode::from_override(Some(enabled)))
    }
    /// Acknowledges the requested policy. The actual setting is observable
    /// separately through `query_vrr_capabilities` after presentation.
    fn set_vrr_mode(&mut self, _output: OutputId, _mode: VrrMode) -> Result<(), BackendError> {
        Err(BackendError::Unsupported(
            "per-output VRR control requires the Wayland KMS backend",
        ))
    }
    fn set_hdr_metadata(&mut self, _output: OutputId, _enabled: bool) -> Result<(), BackendError> {
        Err(BackendError::Unsupported(
            "HDR metadata push not implemented",
        ))
    }
}

/// Lightweight compositor scheduling and state queries.
pub trait RenderScheduler: Send {
    fn request_render(&mut self) {}
    /// Ordinary pointer motion which left WM policy unchanged. A backend
    /// drawing a separate cursor may reuse its scene if it is still clean.
    /// Never clear an outstanding scene redraw in response to this hint.
    fn request_pointer_motion_render(&mut self) {
        self.request_render();
    }
    fn has_compositor(&self) -> bool {
        false
    }
    /// Nested hosts can draw shell panels without offering the desktop
    /// compositor's independent capture, monitor or window effects.
    fn has_system_ui_renderer(&self) -> bool {
        self.has_compositor()
    }
    /// Hosts may support the live window grid independently of desktop
    /// effects such as the rotating workspace prism.
    fn has_expose_renderer(&self) -> bool {
        self.has_compositor()
    }
    /// Can display the window overview and its policy-selected window.
    /// Windowed Wayland hosts reuse their live preview grid.
    fn has_overview_renderer(&self) -> bool {
        self.has_compositor()
    }
    fn has_snap_preview_renderer(&self) -> bool {
        self.has_compositor()
    }
    fn compositor_needs_render(&self) -> bool {
        false
    }
    /// How long an otherwise idle event loop may sleep before the compositor
    /// itself needs a frame. Screen recording is the case that matters: it must
    /// composite at the recording rate even on a completely static desktop, and
    /// without a deadline the loop would either block until some client happens
    /// to send an event or spin at 1 ms for the whole recording. X11 also joins
    /// toast / OSD envelope boundaries here (Wayland carries those on
    /// `next_wakeup`). `None` means the compositor has no self-imposed deadline.
    fn compositor_frame_deadline(&self) -> Option<std::time::Duration> {
        None
    }
    fn compositor_overlay_window(&self) -> Option<WindowId> {
        None
    }

    /// Install a root-sized RGBA8 wallpaper on the native X11 root. Used when
    /// the compositor is off so gaps show the configured picture instead of a
    /// solid black root. Wayland compositors ignore this; they draw wallpaper
    /// themselves.
    fn install_root_wallpaper(
        &mut self,
        _width: u32,
        _height: u32,
        _rgba: &[u8],
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Re-apply a previously installed native root pixmap after compositor
    /// teardown. No-op when none has been installed this session.
    fn restore_native_root_background(&mut self) {}

    /// True when this backend can put a wallpaper on the native root. Dummy
    /// and Wayland backends stay false so tests and nested sessions do not
    /// decode `behavior.wallpaper` on every config apply.
    fn native_root_wallpaper_supported(&self) -> bool {
        false
    }
}

pub trait EventHandler {
    fn handle_event(
        &mut self,
        backend: &mut dyn Backend,
        event: BackendEvent,
    ) -> Result<(), BackendError>;

    fn update(&mut self, backend: &mut dyn Backend) -> Result<(), BackendError>;

    fn should_exit(&self) -> bool;

    /// Returns true when the handler has active work or a deadline that is due
    /// and needs the event loop to tick now.
    fn needs_tick(&self) -> bool {
        false
    }

    /// Returns the maximum duration an event loop may sleep before calling
    /// [`EventHandler::update`] again. Event loops with their own periodic
    /// timers may ignore this; loops that otherwise block indefinitely should
    /// include it in their dispatch timeout. `Duration::ZERO` means the update
    /// is due now.
    fn next_wakeup(&self) -> Option<std::time::Duration> {
        None
    }

    /// Duplicate a stable level-triggered descriptor that becomes readable
    /// when external I/O requires [`EventHandler::update`]. The event loop owns
    /// the returned fd; the handler must clear the underlying readiness while
    /// updating. Backends without fd integration may ignore this hook and keep
    /// their normal maintenance fallback.
    fn duplicate_update_readiness_fd(&self) -> Option<std::os::fd::OwnedFd> {
        None
    }

    /// IPC-only readiness while the seat is paused. The aggregate update fd
    /// also contains worker completions that must wait for presentation.
    fn duplicate_ipc_readiness_fd(&self) -> Option<std::os::fd::OwnedFd> {
        None
    }

    /// Answer snapshot requests without ticking policy or accessing devices.
    /// Handlers providing the descriptor above must drain its readiness here.
    fn poll_inactive_ipc(&mut self) {}

    /// Notifier attached to every handler-owned worker queue that is polled
    /// from [`EventHandler::update`]. X11 backends also attach it to their
    /// clipboard watcher. Returning `Some` promises that its fd is aggregated
    /// into [`EventHandler::duplicate_update_readiness_fd`].
    fn async_update_notifier(
        &self,
    ) -> Option<crate::backend::update_notifier::AsyncUpdateNotifier> {
        None
    }

    /// Whether completion signalling is still usable. An unexpected eventfd
    /// write failure revokes the readiness promise so X11 immediately returns
    /// to its conservative idle polling policy.
    fn async_update_readiness_healthy(&self) -> bool {
        false
    }

    /// Immediately render the compositor if it has pending damage.
    /// Called from the event loop right after processing X events to
    /// minimise visual latency for rapidly-updating overlay windows
    /// (e.g. flameshot screenshot selection).  The default is a no-op.
    fn render_compositor_immediate(&mut self, _backend: &mut dyn Backend) {}
}

pub trait Backend:
    CompositorBenchmark
    + BackendDiagnostics
    + CompositorControl
    + CompositorMedia
    + CompositorWorkspaceEffects
    + CompositorWindowEffects
    + CompositorAnnotation
    + DisplayControl
    + RenderScheduler
{
    /// Optional native hit region for the divider. Only hosts with a
    /// separate input window need to materialize this rectangle.
    fn set_pair_input_region(&mut self, _rect: Option<[f32; 4]>) {}

    /// Session overrides owned by this backend; never libc process globals.
    fn child_environment(&self) -> crate::child_environment::ChildEnvironment {
        crate::child_environment::ChildEnvironment::default()
    }

    fn capabilities(&self) -> Capabilities;
    fn root_window(&self) -> Option<WindowId>;
    fn as_any(&self) -> &dyn Any;
    fn check_existing_wm(&self) -> Result<(), BackendError>;

    #[cfg(feature = "backend-wayland-udev")]
    fn native_wayland_owner_supported(&self) -> bool {
        false
    }

    #[cfg(feature = "backend-wayland-udev")]
    fn native_wayland_owner_tick(
        &mut self,
        _location: &dyn Fn(&dyn Backend, WindowId) -> Option<companion_protocol::OwnerLocation>,
    ) {
    }

    /// Service private native recovery commands on the compositor thread.
    /// Only the authenticated x11rb observer implements a real enrollment.
    fn native_x11_loss_tick(
        &mut self,
        _managed: &[WindowId],
        _location: &dyn Fn(&dyn Backend, WindowId) -> Option<companion_protocol::OwnerLocation>,
    ) {
        use crate::backend::compositor_common::companion_desktop;
        for command in companion_desktop::native_loss_commands() {
            match command {
                companion_desktop::NativeLossCommand::Enroll(offer) => {
                    companion_desktop::complete_native_enrollment(offer.challenge, None);
                }
                companion_desktop::NativeLossCommand::Locate(query) => {
                    companion_desktop::complete_previous_owner_location(query, None);
                }
                _ => {}
            }
        }
    }

    /// Export a backend-native identity for a managed window.
    ///
    /// The default is deliberately unavailable: a backend-local raw
    /// [`WindowId`] must never masquerade as a cross-exec identity.
    fn window_handoff_identity(&self, _window: WindowId) -> Option<WindowHandoffIdentity> {
        None
    }

    /// Resolve a handoff identity only if the fresh backend has already
    /// discovered and interned that native window.
    ///
    /// Implementations must not create/intern a mapping from untrusted handoff
    /// data. The caller performs a second managed-client and PID check after
    /// this lookup.
    fn resolve_window_handoff_identity(
        &self,
        _identity: WindowHandoffIdentity,
    ) -> Option<WindowId> {
        None
    }

    /// Put `text` on the clipboard, returning whether the backend could.
    /// X11 must own the CLIPBOARD selection to do it; Wayland sets its data
    /// device selection. Backends without clipboard support say so.
    fn set_clipboard_text(&mut self, _text: &str) -> bool {
        false
    }

    /// Submit one native offer and return a distinct nonblocking ownership
    /// receipt. A queued worker wake is pending, never proof of ownership.
    fn offer_clipboard_with_receipt(
        &mut self,
        _offer: crate::backend::clipboard_offer::CapturedClipboard,
    ) -> Option<crate::backend::clipboard_offer::ClipboardReceipt> {
        None
    }

    /// Offer PNG bytes as the clipboard selection on the main loop.
    ///
    /// Wayland backends advertise `image/png` through the data device.
    /// X11 backends leave this as `false` and serve images through
    /// [`clipboard_image_sender`] instead (selection ownership lives on a
    /// dedicated worker thread).
    ///
    /// Takes a borrowed slice so callers can fall through to `wl-copy` without
    /// cloning a multi-megabyte capture up front.
    fn set_clipboard_png(&mut self, _png: &[u8]) -> bool {
        false
    }

    /// Return a thread-safe route to the backend's native image clipboard.
    ///
    /// Screenshot PNG encoding completes asynchronously, so the producer
    /// cannot borrow the backend when the bytes become ready. X11 backends
    /// route this to their dedicated selection-owner thread; unsupported
    /// backends return `None` and the screenshot feature may use a native
    /// platform helper instead.
    fn clipboard_image_sender(
        &self,
    ) -> Option<crate::backend::clipboard_offer::ClipboardImageSender> {
        None
    }

    /// Text copied by other applications since the last call, oldest first.
    /// The backend has already dropped offers marked as secrets. Payloads may
    /// be text or PNG under the history caps.
    fn drain_clipboard(&mut self) -> Vec<crate::backend::clipboard_offer::CapturedClipboard> {
        Vec::new()
    }

    /// Milliseconds since the last keyboard or pointer input anywhere in the
    /// session, if this backend can tell.
    ///
    /// The window manager only sees the events it grabbed, so it cannot count
    /// this itself: a session spent typing into one window looks idle from up
    /// here. `None` means the backend has no idle clock, and the idle policy
    /// stays out of the way rather than guessing.
    fn idle_millis(&mut self) -> Option<u64> {
        None
    }

    /// Whether a client asked to be left awake — a video player holding an
    /// idle inhibitor. Backends without the protocol never inhibit.
    fn idle_inhibited_by_client(&self) -> bool {
        false
    }

    /// Switch off the display server's own blanking timer, because this
    /// session now has an idle policy of its own.
    ///
    /// On X11 the two do not merely overlap, they fight: when the server's
    /// blanker fires it resets the idle clock this policy reads, so a lock
    /// timeout longer than the server's blanking timeout would never arrive.
    /// Returns whether anything was changed.
    fn suppress_server_screensaver(&mut self) -> bool {
        false
    }

    // Ops Getters
    fn window_ops(&self) -> &dyn WindowOps;
    fn input_ops(&self) -> &dyn InputOps;
    fn property_ops(&self) -> &dyn PropertyOps;
    fn output_ops(&self) -> &dyn OutputOps;
    fn key_ops(&self) -> &dyn KeyOps;
    fn key_ops_mut(&mut self) -> &mut dyn KeyOps;
    fn cursor_provider(&mut self) -> &mut dyn CursorProvider;
    fn color_allocator(&mut self) -> &mut dyn ColorAllocator;

    fn register_wm(&mut self, _name: &str) -> Result<(), BackendError> {
        Ok(())
    }

    // 通用清理接口
    fn cleanup(&mut self) -> Result<(), BackendError> {
        Ok(())
    }

    fn on_focused_client_changed(&mut self, _win: Option<WindowId>) -> Result<(), BackendError> {
        Ok(())
    }
    fn on_client_list_changed(
        &mut self,
        _clients: &[WindowId],
        _stack: &[WindowId],
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Publish a restack without changing client membership or mapping order.
    fn on_client_stacking_changed(&mut self, _stack: &[WindowId]) -> Result<(), BackendError> {
        Ok(())
    }

    fn on_desktop_changed(
        &mut self,
        _current: u32,
        _total: u32,
        _names: &[&str],
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn set_workarea(&mut self, _areas: &[(i32, i32, u32, u32)]) -> Result<(), BackendError> {
        Ok(())
    }

    fn begin_move(&mut self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    fn begin_resize(&mut self, _win: WindowId, _edge: ResizeEdge) -> Result<(), BackendError> {
        Ok(())
    }

    /// Start a track-only interactive drag: grab the pointer and feed
    /// `handle_motion`/`handle_button_release` without moving any window.
    /// `intent` is the operation the drag will become once it crosses the
    /// drag threshold, and picks the cursor shown meanwhile. Returns `false`
    /// when the backend cannot track (no grab support, or the grab failed) —
    /// the caller must then abandon the drag.
    fn begin_track(
        &mut self,
        _win: WindowId,
        _intent: InteractionAction,
    ) -> Result<bool, BackendError> {
        Ok(false)
    }

    /// A tracking grab just became a move or resize. Backends that sample
    /// the pointer again during that transition can recover the original press
    /// and apply the threshold-crossing event immediately, even on a flick.
    fn apply_drag_start_motion(
        &mut self,
        _win: WindowId,
        _press: (f64, f64),
        _current: (f64, f64),
        _time: u32,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn handle_motion(&mut self, _x: f64, _y: f64, _time: u32) -> Result<bool, BackendError> {
        Ok(false)
    }

    fn handle_button_release(&mut self, _time: u32) -> Result<bool, BackendError> {
        Ok(false)
    }

    /// Return the current geometry of the window being dragged/resized, if any.
    /// Used to keep JWM's client.geometry in sync during interactive move/resize.
    fn interaction_geometry(&self) -> Option<(WindowId, i32, i32, u32, u32)> {
        None
    }

    /// Which interactive operation the backend is currently tracking, if any.
    /// `None` also covers backends that track drags without reporting them.
    fn interaction_action(&self) -> Option<InteractionAction> {
        None
    }

    fn run(&mut self, handler: &mut dyn EventHandler) -> Result<(), BackendError>;

    /// Optional nested-only terminal dismissal visual. Geometry is a visual
    /// content rectangle, never an input placement. `None` retires the copy.
    /// Return true only when the backend owns this separate visual channel.
    fn set_terminal_exit_visual(&mut self, _visual: Option<(WindowId, Geometry)>) -> bool {
        false
    }

    /// Restrict a composited terminal slide to its owning output. This is a
    /// rendering clip in root pixels, not a window resize or input boundary.
    fn compositor_set_terminal_slide_clip(
        &mut self,
        _clip: Option<(WindowId, crate::core::types::Rect)>,
    ) {
    }

    /// Submit the first nested terminal dismissal frame synchronously, after
    /// input focus and native geometry have been released. Not a per-tick hook.
    fn present_terminal_exit_visual(&mut self) -> Result<(), BackendError> {
        Ok(())
    }

    fn compositor_render_frame(
        &mut self,
        _scene: &[(u64, i32, i32, u32, u32)],
        _focused_window: Option<u64>,
    ) -> Result<bool, BackendError> {
        Ok(false)
    }

    fn set_compositor_enabled(&mut self, _enabled: bool) -> Result<bool, BackendError> {
        Ok(false)
    }
    fn has_partial_damage(&self) -> bool {
        false
    }
    fn set_partial_damage(&mut self, _enabled: bool) -> Result<bool, BackendError> {
        Ok(false)
    }
}

// 兼容性定义
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowMode {
    AsyncPointer,
    ReplayPointer,
    SyncPointer,
    AsyncKeyboard,
    SyncKeyboard,
    ReplayKeyboard,
    AsyncBoth,
    SyncBoth,
}

#[cfg(test)]
mod restart_property_tests {
    use super::{MAX_RESTART_PROPERTY_BYTES, RestartProperty};

    #[test]
    fn restart_reply_rejects_missing_wrong_type_format_and_partial_values() {
        let property = RestartProperty::Snapshot;
        assert!(property.valid_reply(true, 8, 1, 0, b"{}"));
        assert!(!property.valid_reply(false, 0, 0, 0, b""));
        assert!(!property.valid_reply(false, 8, 1, 0, b"{}"));
        assert!(!property.valid_reply(true, 16, 1, 0, b"{}"));
        assert!(!property.valid_reply(true, 32, 1, 0, b"{}"));
        assert!(!property.valid_reply(true, 8, 0, 0, b"{}"));
        assert!(!property.valid_reply(true, 8, 2, 0, b"{}"));
        assert!(!property.valid_reply(true, 8, 1, 1, b"{}"));
        assert!(!property.valid_reply(true, 8, 0, 0, b""));
    }

    #[test]
    fn restart_property_checks_exact_bounds_and_request_padding() {
        let property = RestartProperty::Snapshot;
        let maximum = vec![b'x'; MAX_RESTART_PROPERTY_BYTES];
        assert!(property.valid_reply(true, 8, 16384, 0, &maximum));
        assert!(property.valid_write(&maximum, MAX_RESTART_PROPERTY_BYTES + 24));
        assert!(!property.valid_write(&maximum, MAX_RESTART_PROPERTY_BYTES + 23));
        assert!(!property.valid_write(&vec![b'x'; MAX_RESTART_PROPERTY_BYTES + 1], usize::MAX));
        assert!(!property.valid_write(b"x", 27));
        assert!(property.valid_write(b"x", 28));
        assert!(!property.valid_write(b"", usize::MAX));
    }

    #[test]
    fn restart_generation_requires_exact_ascii_hex() {
        let property = RestartProperty::ClientGeneration;
        assert_eq!(property.maximum_bytes(), 32);
        assert!(property.valid_reply(true, 8, 8, 0, b"0123456789abcdef0123456789ABCDEF"));
        assert!(!property.valid_value(b"0123456789abcdef0123456789abcde"));
        assert!(!property.valid_value(b"0123456789abcdef0123456789abcdef0"));
        assert!(!property.valid_value(b"0123456789abcdef0123456789abcdeg"));
        assert!(!property.valid_value(&[0xff; 32]));
        assert!(property.valid_write(b"0123456789abcdef0123456789ABCDEF", 56));
        assert!(!property.valid_write(b"0123456789abcdef0123456789ABCDEF", 55));
    }
}

#[cfg(test)]
mod control_center_material_tests {
    use super::SystemUiOverlay;

    #[test]
    fn opaque_material_requires_both_preference_and_unlocked_control_center() {
        let mut overlay = SystemUiOverlay::default();
        assert!(!overlay.solid_control_center(true));
        overlay.control_center = true;
        assert!(!overlay.solid_control_center(false));
        assert!(overlay.solid_control_center(true));
        overlay.locked = true;
        assert!(!overlay.solid_control_center(true));
    }
}
