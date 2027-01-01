//! Read the X11 desktop through the Composite overlay or a staged root snapshot.
//!
//! This is intentionally kept in the out-of-process LAN MVP.  A slow encoder
//! or peer can therefore never stall JWM's display event loop.  Both the
//! x11rb and xcb JWM backends share one X server, so one small X11 client covers
//! both transports. Root downscaling snapshots children into a pixmap before
//! XRender; the root Window itself is never used as a Picture.

#[cfg(feature = "remote-h264")]
use super::adaptive_video::Resolution;
use super::messages::FrameLimits;
use super::{RemoteError, RemoteResult};
use image::{RgbImage, RgbaImage, imageops::FilterType};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::borrow::Cow;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::cookie::Cookie;
use x11rb::errors::{ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::image::{BitsPerPixel, Image as XImage, ImageOrder, PixelLayout, ScanlinePad};
use x11rb::protocol::render::{CreatePictureAux, PictOp, Pictformat, Picture, Repeat, Transform};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateGCAux, CreateWindowAux,
    EventMask, Format, Gcontext, ImageFormat, Pixmap, PropMode, QueryPointerReply, Screen,
    SubwindowMode, VisualClass, Visualid, Visualtype, Window, WindowClass,
};
use x11rb::protocol::{Event, composite, damage, randr, render, shm, xfixes};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::x11_utils::TryParseFd;

#[path = "x11_capture_regions.rs"]
mod regions;
#[path = "x11_capture_snapshot.rs"]
mod snapshot;

const COMPOSITE_CLIENT_VERSION: (u32, u32) = (0, 4);
const COMPOSITE_OVERLAY_VERSION: (u32, u32) = (0, 3);
const SNAPSHOT_VERIFICATION_LIMIT: Duration = Duration::from_secs(1);
const XFIXES_CLIENT_VERSION: (u32, u32) = (5, 0);
const RANDR_CLIENT_VERSION: (u32, u32) = (1, 6);
const RENDER_CLIENT_VERSION: (u32, u32) = (0, 11);
const RENDER_TRANSFORM_VERSION: (u32, u32) = (0, 10);
const DAMAGE_CLIENT_VERSION: (u32, u32) = (1, 1);
const SHM_FD_VERSION: (u16, u16) = (1, 2);
const REMOTE_CAPTURE_OWNER: &[u8] = b"_JWM_REMOTE_CAPTURE_OWNER";
const OVERLAY_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Backoff before retrying XRender scaling after a rejected request.
///
/// Losing the scaler is a ~100x host-CPU cliff: every later frame reads back
/// the full-resolution drawable and resizes it on the CPU instead of reading
/// back the already-downscaled target. A single transient rejection must not
/// buy that for the rest of the session.
const RENDER_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];
/// Consecutive rejections after which XRender is genuinely retired.
const RENDER_MAX_FAILURES: u32 = 4;
/// Unattributable unknown events tolerated before distrusting every cache.
///
/// x11rb reports any event it cannot parse as `Unknown`. Most are from
/// extensions this connection never selected and therefore cannot have cost us
/// a notification we depend on, so one of them must not retire the whole
/// event-driven capture path.
const UNKNOWN_EVENT_TOLERANCE: u32 = 8;

bitflags::bitflags! {
    /// Compact snapshot of every path the capture loop is currently taking.
    ///
    /// Four separate facilities can degrade themselves at runtime, each of
    /// them a large and permanent cost, and each previously announced only by
    /// one `eprintln` that had long since scrolled away. Folding the live
    /// state into the periodic telemetry line is what makes those cliffs
    /// noticeable in the field instead of being mistaken for slow hardware.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct CaptureMode: u32 {
        /// Capturing the Composite overlay rather than the bare root.
        const OVERLAY = 1 << 0;
        /// Capturing only an explicitly authorized application pixmap.
        const WINDOW = 1 << 7;
        /// Native Wayland single-surface SHM capture (never an X drawable).
        const WAYLAND = 1 << 8;
        /// A locally selected native desktop output or composite.
        const DESKTOP_OUTPUT = 1 << 10;
        /// A native DMA-BUF export for hardware encoding.
        const GPU_EXPORT = 1 << 9;
        /// GLES is resizing RGB and writing the encoder's NV12 planes.
        const GPU_GLES = 1 << 11;
        /// Downscaling in the X server instead of on the CPU.
        const XRENDER = 1 << 1;
        /// Reading back through MIT-SHM rather than core `GetImage`.
        const SHM = 1 << 2;
        /// XDamage or Wayland output change events gate redundant readbacks.
        const DAMAGE = 1 << 3;
        /// The cursor shape follows XFixes or native desktop notifications.
        const CURSOR_EVENTS = 1 << 4;
        /// Root geometry follows notifications rather than polling.
        const GEOMETRY_EVENTS = 1 << 5;
        /// Compositor ownership follows notifications rather than polling.
        const COMPOSITOR_EVENTS = 1 << 6;
    }
}

impl CaptureMode {
    /// Render as `source/scale/readback/damage/cursor`, naming the degraded
    /// path explicitly so a bad session reads differently from a good one.
    #[must_use]
    pub fn describe(self) -> String {
        let mut parts = Vec::with_capacity(5);
        parts.push(if self.contains(Self::DESKTOP_OUTPUT) {
            "wayland-desktop"
        } else if self.contains(Self::WAYLAND) {
            "wayland-surface"
        } else if self.contains(Self::WINDOW) {
            "window-pixmap"
        } else if self.contains(Self::OVERLAY) {
            "overlay"
        } else {
            "root"
        });
        parts.push(if self.contains(Self::GPU_EXPORT | Self::GPU_GLES) {
            "gles-resize"
        } else if self.contains(Self::GPU_EXPORT) {
            "vaapi-resize"
        } else if self.contains(Self::XRENDER) {
            "xrender"
        } else {
            "cpu-resize"
        });
        parts.push(if self.contains(Self::GPU_EXPORT) {
            if self.contains(Self::WAYLAND) {
                "wayland-dmabuf"
            } else {
                "dri3-dmabuf"
            }
        } else if self.contains(Self::SHM) {
            "shm"
        } else {
            "core-getimage"
        });
        parts.push(if self.contains(Self::DAMAGE) {
            "damage"
        } else {
            "no-damage"
        });
        parts.push(if self.contains(Self::DESKTOP_OUTPUT) {
            if self.contains(Self::CURSOR_EVENTS) {
                "cursor-events"
            } else {
                "embedded-cursor"
            }
        } else if self.intersects(Self::WINDOW | Self::WAYLAND) {
            "no-cursor"
        } else if self.contains(Self::CURSOR_EVENTS) {
            "cursor-events"
        } else {
            "cursor-poll"
        });
        if !self.contains(Self::GEOMETRY_EVENTS) {
            parts.push("geometry-poll");
        }
        if !self.intersects(Self::COMPOSITOR_EVENTS | Self::WAYLAND) {
            parts.push("compositor-poll");
        }
        parts.join("/")
    }
}

/// Wait for `fd` to become readable, returning false on timeout.
pub(crate) fn wait_readable(fd: BorrowedFd<'_>, timeout: Duration) -> RemoteResult<bool> {
    let mut fds = [PollFd::new(
        fd,
        PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP,
    )];
    let timeout = PollTimeout::try_from(super::pacing::capture_poll_timeout_millis(timeout))
        .unwrap_or(PollTimeout::MAX);
    loop {
        return match poll(&mut fds, timeout) {
            Ok(0) => Ok(false),
            Ok(_) => Ok(true),
            // A signal is not an answer; keep waiting rather than reporting a
            // spurious wake that would cost a redundant readback.
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => Err(io::Error::from(error).into()),
        };
    }
}

/// Which cache an extension's notifications keep fresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventFacility {
    Damage,
    /// XFixes drives both the cursor shape and the compositor selection.
    Cursor,
    Geometry,
}

/// Maps an unparsed event code back to the extension that owns it.
///
/// Extension event codes are assigned contiguously from each extension's
/// `first_event`, so the owner is the extension with the greatest
/// `first_event` not above the code.
#[derive(Debug, Default)]
struct EventAttribution {
    bases: Vec<(u8, EventFacility)>,
    unattributed: u32,
}

impl EventAttribution {
    fn new(conn: &RustConnection) -> Self {
        let mut bases = Vec::new();
        for (name, facility) in [
            (damage::X11_EXTENSION_NAME, EventFacility::Damage),
            (xfixes::X11_EXTENSION_NAME, EventFacility::Cursor),
            (randr::X11_EXTENSION_NAME, EventFacility::Geometry),
        ] {
            if let Ok(Some(info)) = conn.extension_information(name) {
                bases.push((info.first_event, facility));
            }
        }
        bases.sort_unstable_by_key(|(first_event, _)| std::cmp::Reverse(*first_event));
        Self {
            bases,
            unattributed: 0,
        }
    }

    fn owner(&self, response_type: u8) -> Option<EventFacility> {
        // Core events occupy 2..=34; anything below the lowest extension base
        // belongs to no extension we depend on.
        self.bases
            .iter()
            .find(|(first_event, _)| response_type >= *first_event)
            .map(|(_, facility)| *facility)
    }
}
pub(crate) const DAMAGE_FORCE_REFRESH: Duration = Duration::from_secs(2);
const ROOT_STAGING_MAX_BYTES: usize = 64 * 1024 * 1024;

pub use super::scaling::{ScalingPolicy, nvidia_driver};

/// Which desktop supplies the remote image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureSource {
    /// Prefer the compositor overlay and fall back to the root drawable when
    /// Composite is unavailable.
    #[default]
    Auto,
    /// Explicitly selected JWM Wayland outputs. Never open an X drawable.
    WaylandDesktop,
    /// Capture the Composite overlay.  This includes JWM's effects and system
    /// UI, but requires the Composite extension.
    Overlay,
    /// Capture the root drawable.  This is a compatibility fallback for X
    /// servers whose overlay cannot be read back.
    Root,
}

/// Parse `WxH+X+Y`, the geometry spelling X11 tools already use.
impl std::str::FromStr for CaptureRegion {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let malformed = || format!("region must look like WxH+X+Y, got {value:?}");
        let (size, offsets) = value.split_once('+').ok_or_else(malformed)?;
        let (width, height) = size.split_once(['x', 'X']).ok_or_else(malformed)?;
        let (x, y) = offsets.split_once('+').ok_or_else(malformed)?;
        let width: u16 = width.parse().map_err(|_| malformed())?;
        let height: u16 = height.parse().map_err(|_| malformed())?;
        let x: i16 = x.parse().map_err(|_| malformed())?;
        let y: i16 = y.parse().map_err(|_| malformed())?;
        if width == 0 || height == 0 {
            return Err(format!("region has an empty dimension: {value:?}"));
        }
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }
}

impl std::str::FromStr for CaptureSource {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "overlay" | "compositor" => Ok(Self::Overlay),
            "root" => Ok(Self::Root),
            _ => Err(format!(
                "unknown capture source {value:?}; expected auto, overlay, or root"
            )),
        }
    }
}

/// One top-to-bottom RGB frame plus the unscaled root coordinate space.
#[derive(Debug)]
pub struct CapturedFrame {
    /// Coordinate-space identity captured before readback begins.
    pub geometry_epoch: u64,
    pub image: RgbImage,
    pub source_width: u16,
    pub source_height: u16,
}

/// Result of one scheduled capture attempt.
#[derive(Debug)]
pub enum CaptureOutcome {
    /// A fresh drawable readback, ready for the host mailbox.
    Frame(CapturedFrame),
    /// No usable fresh frame is available for this capture attempt.
    NoChange,
    /// Only a retained native proof was serviced; no readback was started.
    /// Unlike NoChange this must not consume a new capture-start rate slot.
    RetainedProofBlocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureFailureKind {
    Render,
    Readback,
    Fatal,
}

struct CaptureFailure {
    kind: CaptureFailureKind,
    error: RemoteError,
}

enum CaptureDrawableOutcome {
    Frame(CapturedDrawable),
    RootGeometryChanged,
    InconsistentReadback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootSnapshotRaceAction {
    Retry,
    CpuFallback,
}

fn root_snapshot_race_action(
    retry_available: bool,
    source_changed: bool,
) -> RootSnapshotRaceAction {
    if retry_available || source_changed {
        RootSnapshotRaceAction::Retry
    } else {
        RootSnapshotRaceAction::CpuFallback
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReconciledCapture {
    drawable: Window,
    width: u16,
    height: u16,
    root_dimensions: (u16, u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlaySyncAction {
    None,
    Release,
    Acquire,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverlaySyncDecision {
    publish_inhibitor: bool,
    action: OverlaySyncAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DamageObject {
    id: damage::Damage,
    drawable: Window,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DamageMode {
    Disabled,
    Ready,
    Active(DamageObject),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DamageSyncAction {
    None,
    Attach(Window),
    Detach,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DamageSubtractQueueAction {
    Fatal,
}

fn damage_subtract_queue_action(_error: &ConnectionError) -> DamageSubtractQueueAction {
    // Failure to queue a request means the connection itself is unusable; X11
    // request rejections arrive later as Event::Error and take the fallback.
    DamageSubtractQueueAction::Fatal
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AsyncX11ErrorAction {
    DisableDamage,
    Fatal,
}

fn async_x11_error_action(extension_name: Option<&str>) -> AsyncX11ErrorAction {
    if extension_name == Some(damage::X11_EXTENSION_NAME) {
        AsyncX11ErrorAction::DisableDamage
    } else {
        AsyncX11ErrorAction::Fatal
    }
}

fn damage_sync_action(mode: DamageMode, target: Option<Window>) -> DamageSyncAction {
    match (mode, target) {
        (DamageMode::Disabled, _) | (DamageMode::Ready, None) => DamageSyncAction::None,
        (DamageMode::Ready, Some(drawable)) => DamageSyncAction::Attach(drawable),
        (DamageMode::Active(_), None) => DamageSyncAction::Detach,
        (DamageMode::Active(active), Some(drawable)) if active.drawable == drawable => {
            DamageSyncAction::None
        }
        (DamageMode::Active(_), Some(drawable)) => DamageSyncAction::Attach(drawable),
    }
}

fn damage_requested(source: CaptureSource) -> bool {
    source != CaptureSource::Root
}

fn supports_damage_version(major: u32, minor: u32) -> bool {
    (major, minor) >= (1, 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorSnapshot {
    Disabled,
    Position(Option<(i32, i32)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DamageGateDecision {
    Capture,
    ForcedRefresh,
    NoChange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DamageGatePrecheck {
    Capture,
    ForcedRefresh,
    ProbeCursor,
}

#[derive(Clone, Copy, Debug)]
struct DamageGateState {
    dirty: bool,
    last_capture: Option<Instant>,
    last_geometry: Option<(u16, u16)>,
    last_cursor: Option<CursorSnapshot>,
}

impl DamageGateState {
    fn new() -> Self {
        Self {
            dirty: true,
            last_capture: None,
            last_geometry: None,
            last_cursor: None,
        }
    }

    fn invalidate(&mut self) {
        self.dirty = true;
    }

    fn precheck(
        &self,
        now: Instant,
        geometry: (u16, u16),
        cursor_shape_dirty: bool,
    ) -> DamageGatePrecheck {
        if self.dirty
            || self.last_capture.is_none()
            || self.last_geometry != Some(geometry)
            || self.last_cursor.is_none()
            || cursor_shape_dirty
        {
            DamageGatePrecheck::Capture
        } else if self
            .last_capture
            .is_some_and(|captured| now.saturating_duration_since(captured) >= DAMAGE_FORCE_REFRESH)
        {
            DamageGatePrecheck::ForcedRefresh
        } else {
            DamageGatePrecheck::ProbeCursor
        }
    }

    fn decide_cursor(&self, cursor: CursorSnapshot) -> DamageGateDecision {
        if self.last_cursor == Some(cursor) {
            DamageGateDecision::NoChange
        } else {
            DamageGateDecision::Capture
        }
    }

    fn decide_with_cursor_probe<E>(
        &self,
        now: Instant,
        geometry: (u16, u16),
        cursor_shape_dirty: bool,
        probe: impl FnOnce() -> Result<Option<CursorSnapshot>, E>,
    ) -> Result<DamageGateDecision, E> {
        match self.precheck(now, geometry, cursor_shape_dirty) {
            DamageGatePrecheck::Capture => Ok(DamageGateDecision::Capture),
            DamageGatePrecheck::ForcedRefresh => Ok(DamageGateDecision::ForcedRefresh),
            DamageGatePrecheck::ProbeCursor => Ok(probe()?
                .map_or(DamageGateDecision::Capture, |cursor| {
                    self.decide_cursor(cursor)
                })),
        }
    }

    #[cfg(test)]
    fn decide(
        &self,
        now: Instant,
        geometry: (u16, u16),
        cursor: CursorSnapshot,
        cursor_shape_dirty: bool,
    ) -> DamageGateDecision {
        self.decide_with_cursor_probe(now, geometry, cursor_shape_dirty, || {
            Ok::<_, std::convert::Infallible>(Some(cursor))
        })
        .expect("an infallible cursor probe cannot fail")
    }

    fn subtract_queued(&mut self) {
        self.dirty = false;
    }

    fn capture_failed(&mut self) {
        self.dirty = true;
    }

    fn capture_succeeded(&mut self, now: Instant, geometry: (u16, u16), cursor: CursorSnapshot) {
        // Do not clear dirty here: a DamageNotify drained while readback was
        // in flight must force the following scheduled capture.
        self.last_capture = Some(now);
        self.last_geometry = Some(geometry);
        self.last_cursor = Some(cursor);
    }
}

struct DamageTracker {
    mode: DamageMode,
    gate: DamageGateState,
}

/// A viewport resize changes the desired pixels even on a static desktop.
/// Keep the bounds and gate update together so the next capture cannot skip
/// the resize until the periodic forced refresh. Repeated bounds stay idle.
fn update_encoded_bounds(
    current_width: &mut u16,
    current_height: &mut u16,
    max_width: u16,
    max_height: u16,
    gate: &mut DamageGateState,
) -> bool {
    if (*current_width, *current_height) == (max_width, max_height) {
        return false;
    }
    *current_width = max_width;
    *current_height = max_height;
    gate.invalidate();
    true
}

/// Like a viewport resize, changing decode limits invalidates static frames.
fn update_frame_limits(
    current: &mut FrameLimits,
    limits: FrameLimits,
    gate: &mut DamageGateState,
) -> bool {
    if *current == limits {
        return false;
    }
    *current = limits;
    gate.invalidate();
    true
}

impl DamageTracker {
    fn connect(conn: &RustConnection) -> RemoteResult<Self> {
        let available = match conn.extension_information(damage::X11_EXTENSION_NAME) {
            Ok(available) => available,
            Err(ConnectionError::UnsupportedExtension) => None,
            Err(error) => return Err(error.into()),
        };
        if available.is_none() {
            eprintln!("remote: XDamage unavailable; capturing the overlay every scheduled tick");
            return Ok(Self::disabled());
        }

        let version = match damage::query_version(
            conn,
            DAMAGE_CLIENT_VERSION.0,
            DAMAGE_CLIENT_VERSION.1,
        ) {
            Ok(cookie) => match cookie.reply() {
                Ok(version) => version,
                Err(ReplyError::X11Error(error)) => {
                    eprintln!(
                        "remote: XDamage negotiation failed ({error:?}); capturing the overlay every scheduled tick"
                    );
                    return Ok(Self::disabled());
                }
                Err(ReplyError::ConnectionError(ConnectionError::UnsupportedExtension)) => {
                    eprintln!(
                        "remote: XDamage became unavailable; capturing the overlay every scheduled tick"
                    );
                    return Ok(Self::disabled());
                }
                Err(ReplyError::ConnectionError(error)) => return Err(error.into()),
            },
            Err(ConnectionError::UnsupportedExtension) => {
                eprintln!(
                    "remote: XDamage became unavailable; capturing the overlay every scheduled tick"
                );
                return Ok(Self::disabled());
            }
            Err(error) => return Err(error.into()),
        };
        if !supports_damage_version(version.major_version, version.minor_version) {
            eprintln!(
                "remote: XDamage {}.{} is too old; capturing the overlay every scheduled tick",
                version.major_version, version.minor_version
            );
            return Ok(Self::disabled());
        }
        Ok(Self {
            mode: DamageMode::Ready,
            gate: DamageGateState::new(),
        })
    }

    fn disabled() -> Self {
        Self {
            mode: DamageMode::Disabled,
            gate: DamageGateState::new(),
        }
    }

    fn active(&self) -> Option<DamageObject> {
        match self.mode {
            DamageMode::Active(active) => Some(active),
            DamageMode::Disabled | DamageMode::Ready => None,
        }
    }

    fn is_active(&self) -> bool {
        self.active().is_some()
    }

    fn invalidate(&mut self) {
        self.gate.invalidate();
    }

    fn notification_matches(&self, event: &damage::NotifyEvent) -> bool {
        self.active()
            .is_some_and(|active| event.damage == active.id && event.drawable == active.drawable)
    }

    fn observe_notification(&mut self, event: &damage::NotifyEvent) -> bool {
        if self.notification_matches(event) {
            self.gate.invalidate();
            return true;
        }
        false
    }

    fn decide_with_cursor_probe<E>(
        &self,
        now: Instant,
        geometry: (u16, u16),
        cursor_shape_dirty: bool,
        probe: impl FnOnce() -> Result<Option<CursorSnapshot>, E>,
    ) -> Result<DamageGateDecision, E> {
        self.gate
            .decide_with_cursor_probe(now, geometry, cursor_shape_dirty, probe)
    }

    fn sync_target(&mut self, conn: &RustConnection, target: Option<Window>) -> RemoteResult<()> {
        match damage_sync_action(self.mode, target) {
            DamageSyncAction::None => Ok(()),
            DamageSyncAction::Detach => self.detach_checked(conn),
            DamageSyncAction::Attach(drawable) => self.attach_checked(conn, drawable),
        }
    }

    fn attach_checked(&mut self, conn: &RustConnection, drawable: Window) -> RemoteResult<()> {
        let id = match conn.generate_id() {
            Ok(id) => id,
            Err(ReplyOrIdError::ConnectionError(ConnectionError::UnsupportedExtension))
            | Err(ReplyOrIdError::IdsExhausted) => {
                self.disable_recoverable(conn, "could not allocate an XDamage resource")?;
                return Ok(());
            }
            Err(ReplyOrIdError::X11Error(error)) => {
                let message = format!("XDamage resource allocation failed: {error:?}");
                self.disable_recoverable(conn, &message)?;
                return Ok(());
            }
            Err(ReplyOrIdError::ConnectionError(error)) => return Err(error.into()),
        };
        let create = match damage::create(conn, id, drawable, damage::ReportLevel::NON_EMPTY) {
            Ok(create) => create,
            Err(ConnectionError::UnsupportedExtension) => {
                self.disable_recoverable(conn, "XDamage became unavailable while attaching")?;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        match create.check() {
            Ok(()) => {}
            Err(ReplyError::X11Error(error)) => {
                let message = format!("XDamage attach request failed: {error:?}");
                self.disable_recoverable(conn, &message)?;
                return Ok(());
            }
            Err(ReplyError::ConnectionError(ConnectionError::UnsupportedExtension)) => {
                self.disable_recoverable(conn, "XDamage became unavailable while attaching")?;
                return Ok(());
            }
            Err(ReplyError::ConnectionError(error)) => return Err(error.into()),
        }

        let previous = std::mem::replace(
            &mut self.mode,
            DamageMode::Active(DamageObject { id, drawable }),
        );
        self.gate = DamageGateState::new();
        if let DamageMode::Active(previous) = previous {
            match destroy_damage_checked(conn, previous.id) {
                Ok(()) => {}
                Err(DamageDestroyError::Recoverable(message)) => {
                    self.disable_recoverable(conn, &message)?;
                }
                Err(DamageDestroyError::Fatal(error)) => return Err(error),
            }
        }
        Ok(())
    }

    fn detach_checked(&mut self, conn: &RustConnection) -> RemoteResult<()> {
        let previous = std::mem::replace(&mut self.mode, DamageMode::Ready);
        self.gate = DamageGateState::new();
        let DamageMode::Active(previous) = previous else {
            return Ok(());
        };
        match destroy_damage_checked(conn, previous.id) {
            Ok(()) => Ok(()),
            Err(DamageDestroyError::Recoverable(message)) => {
                self.mode = DamageMode::Disabled;
                eprintln!(
                    "remote: XDamage stopped ({message}); capturing the overlay every scheduled tick"
                );
                Ok(())
            }
            Err(DamageDestroyError::Fatal(error)) => Err(error),
        }
    }

    fn prepare_capture(
        &mut self,
        conn: &RustConnection,
        parts: Option<xfixes::Region>,
    ) -> RemoteResult<()> {
        let Some(active) = self.active() else {
            return Ok(());
        };
        let subtract =
            match damage::subtract(conn, active.id, x11rb::NONE, parts.unwrap_or(x11rb::NONE)) {
                Ok(subtract) => subtract,
                Err(error) => match damage_subtract_queue_action(&error) {
                    DamageSubtractQueueAction::Fatal => return Err(error.into()),
                },
            };
        // Ordinary cookie drop keeps request errors in the connection's event
        // stream; never call ignore_error here. The later synchronous image
        // reply is an ordering barrier, and finish_cursor drains any Damage
        // rejection before this frame can be published.
        drop(subtract);
        self.gate.subtract_queued();
        Ok(())
    }

    fn capture_failed(&mut self) {
        if self.is_active() {
            self.gate.capture_failed();
        }
    }

    fn capture_succeeded(&mut self, now: Instant, geometry: (u16, u16), cursor: CursorSnapshot) {
        if self.is_active() {
            self.gate.capture_succeeded(now, geometry, cursor);
        }
    }

    fn disable_recoverable(&mut self, conn: &RustConnection, reason: &str) -> RemoteResult<()> {
        if self.mode == DamageMode::Disabled {
            return Ok(());
        }
        let active = self.take_active_for_cleanup();
        self.gate = DamageGateState::new();
        if let Some(active) = active {
            match destroy_damage_checked(conn, active.id) {
                Ok(()) | Err(DamageDestroyError::Recoverable(_)) => {}
                Err(DamageDestroyError::Fatal(error)) => return Err(error),
            }
        }
        eprintln!("remote: XDamage stopped ({reason}); capturing the overlay every scheduled tick");
        Ok(())
    }

    fn release_best_effort(&mut self, conn: &RustConnection) {
        if let Some(active) = self.take_active_for_cleanup() {
            destroy_damage_best_effort(conn, active.id);
        }
    }

    fn take_active_for_cleanup(&mut self) -> Option<DamageObject> {
        match std::mem::replace(&mut self.mode, DamageMode::Disabled) {
            DamageMode::Active(active) => Some(active),
            DamageMode::Disabled | DamageMode::Ready => None,
        }
    }
}

enum DamageDestroyError {
    Recoverable(String),
    Fatal(RemoteError),
}

fn destroy_damage_checked(
    conn: &RustConnection,
    damage_id: damage::Damage,
) -> Result<(), DamageDestroyError> {
    let destroy = match damage::destroy(conn, damage_id) {
        Ok(destroy) => destroy,
        Err(ConnectionError::UnsupportedExtension) => {
            return Err(DamageDestroyError::Recoverable(
                "XDamage became unavailable while detaching".into(),
            ));
        }
        Err(error) => return Err(DamageDestroyError::Fatal(error.into())),
    };
    match destroy.check() {
        Ok(()) => Ok(()),
        Err(ReplyError::X11Error(error)) => Err(DamageDestroyError::Recoverable(format!(
            "XDamage detach request failed: {error:?}"
        ))),
        Err(ReplyError::ConnectionError(ConnectionError::UnsupportedExtension)) => Err(
            DamageDestroyError::Recoverable("XDamage became unavailable while detaching".into()),
        ),
        Err(ReplyError::ConnectionError(error)) => Err(DamageDestroyError::Fatal(error.into())),
    }
}

fn destroy_damage_best_effort(conn: &RustConnection, damage_id: damage::Damage) {
    if let Ok(cookie) = damage::destroy(conn, damage_id) {
        let _ = cookie.check();
    }
}

struct CapturedDrawable {
    frame: CapturedFrame,
    cursor: CursorSnapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorFailureKind {
    Recoverable,
    Fatal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorProbeFailureAction {
    DisableAndCapture,
    Fatal,
}

fn cursor_probe_failure_action(kind: CursorFailureKind) -> CursorProbeFailureAction {
    match kind {
        CursorFailureKind::Recoverable => CursorProbeFailureAction::DisableAndCapture,
        CursorFailureKind::Fatal => CursorProbeFailureAction::Fatal,
    }
}

struct CursorFailure {
    kind: CursorFailureKind,
    error: RemoteError,
}

impl CursorFailure {
    fn extension_connection(error: ConnectionError) -> Self {
        let kind = if matches!(error, ConnectionError::UnsupportedExtension) {
            CursorFailureKind::Recoverable
        } else {
            CursorFailureKind::Fatal
        };
        Self {
            kind,
            error: error.into(),
        }
    }

    fn core_connection(error: ConnectionError) -> Self {
        Self {
            kind: CursorFailureKind::Fatal,
            error: error.into(),
        }
    }

    fn core_reply(error: ReplyError) -> Self {
        match error {
            ReplyError::X11Error(error) => Self {
                kind: CursorFailureKind::Recoverable,
                error: io::Error::other(format!("X11 cursor request failed: {error:?}")).into(),
            },
            ReplyError::ConnectionError(error) => Self::core_connection(error),
        }
    }

    fn extension_reply(error: ReplyError) -> Self {
        match error {
            ReplyError::X11Error(error) => Self {
                kind: CursorFailureKind::Recoverable,
                error: io::Error::other(format!("X11 cursor request failed: {error:?}")).into(),
            },
            ReplyError::ConnectionError(error) => Self::extension_connection(error),
        }
    }

    fn data(error: RemoteError) -> Self {
        Self {
            kind: CursorFailureKind::Recoverable,
            error,
        }
    }
}

impl CaptureFailure {
    fn render(error: RemoteError) -> Self {
        Self {
            kind: CaptureFailureKind::Render,
            error,
        }
    }

    fn readback(error: RemoteError) -> Self {
        Self {
            kind: CaptureFailureKind::Readback,
            error,
        }
    }

    fn fatal(error: RemoteError) -> Self {
        Self {
            kind: CaptureFailureKind::Fatal,
            error,
        }
    }
}

fn overlay_sync_decision(
    requested_source: CaptureSource,
    composite_ready: bool,
    owner: Window,
    overlay_acquired: bool,
    transitioned: bool,
    retry_due: bool,
) -> OverlaySyncDecision {
    let action = if requested_source == CaptureSource::Root || !composite_ready {
        OverlaySyncAction::None
    } else if owner == x11rb::NONE {
        OverlaySyncAction::Release
    } else if !overlay_acquired && (transitioned || retry_due) {
        OverlaySyncAction::Acquire
    } else {
        OverlaySyncAction::None
    };
    OverlaySyncDecision {
        publish_inhibitor: transitioned,
        action,
    }
}

/// An authoritative pointer sample, independent of video and input injection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorSample {
    pub geometry_epoch: u64,
    pub source_width: u16,
    pub source_height: u16,
    pub shape_id: u64,
    pub shape: Option<super::cursor::CursorShape>,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

/// The area and geometry of an already captured video frame. The cursor
/// connection verifies it before and after querying pointer/sprite data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CursorCaptureScope {
    root: Window,
    root_size: (u16, u16),
    area: CaptureArea,
    region: Option<CaptureRegion>,
    pub(super) geometry_epoch: u64,
}

pub(super) struct X11CursorSampler {
    conn: RustConnection,
    root: Window,
    cursor: CursorCapture,
    scope: Option<(u64, CursorCaptureScope)>,
    admitted_shape: bool,
    last: Option<CursorSample>,
}

impl X11CursorSampler {
    pub(super) fn open(display: Option<&str>) -> RemoteResult<Self> {
        let (conn, screen) = open_display(display)?;
        let root = conn.setup().roots[screen].root;
        if conn.setup().roots.len() != 1 {
            return Err(invalid_data("independent cursor requires one X11 root").into());
        }
        query_xfixes(&conn)?;
        let cursor = CursorCapture::new(select_cursor_events(&conn, root));
        select_geometry_events(&conn, root);
        Ok(Self {
            conn,
            root,
            cursor,
            scope: None,
            admitted_shape: false,
            last: None,
        })
    }

    pub(super) fn connection_fd(&self) -> BorrowedFd<'_> {
        self.conn.stream().as_fd()
    }

    fn drain_events(&mut self) -> RemoteResult<bool> {
        let mut geometry_changed = false;
        for _ in 0..64 {
            let Some(event) = self.conn.poll_for_event()? else {
                return Ok(geometry_changed);
            };
            match event {
                Event::XfixesCursorNotify(event) if event.window == self.root => {
                    self.cursor.observe_serial(event.cursor_serial);
                }
                Event::ConfigureNotify(event) if event.window == self.root => {
                    geometry_changed = true;
                }
                Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                    geometry_changed = true;
                }
                _ => {}
            }
        }
        // Finish draining on the next tick before using a cached sprite.
        Ok(true)
    }

    fn matches_scope(&self, scope: &CursorCaptureScope) -> RemoteResult<bool> {
        if scope.root != self.root {
            return Ok(false);
        }
        let geometry = self.conn.get_geometry(self.root)?.reply()?;
        if (geometry.width, geometry.height) != scope.root_size {
            return Ok(false);
        }
        // A source may disappear or be temporarily moved. Suppress the
        // cursor until video has revalidated the exact authorized rectangle.
        Ok(resolve_capture_area(
            &self.conn,
            self.root,
            &scope.area,
            geometry.width,
            geometry.height,
        )
        .is_ok_and(|region| region == scope.region))
    }

    pub(super) fn poll(
        &mut self,
        source_epoch: u64,
        scope: &CursorCaptureScope,
    ) -> RemoteResult<Option<CursorSample>> {
        if self
            .scope
            .as_ref()
            .is_none_or(|(epoch, previous)| *epoch != source_epoch || previous != scope)
        {
            self.scope = Some((source_epoch, scope.clone()));
            self.admitted_shape = false;
            self.last = None;
            self.cursor.dirty = true;
        }
        if self.drain_events()? {
            self.admitted_shape = false;
            self.cursor.dirty = true;
        }
        let (width, height) = scoped_dimensions(scope.region, scope.root_size);
        if !self.matches_scope(scope)? {
            self.admitted_shape = false;
            self.cursor.dirty = true;
            let (hidden, _) =
                scoped_cursor_plane_sample(None, None, scope.geometry_epoch, width, height);
            return Ok(Self::publish(&mut self.last, hidden, None));
        }
        if !self.admitted_shape {
            self.cursor.dirty = true;
        }
        self.cursor.sampled_shape_position = None;
        let pending = prepare_cursor_for_frame(&self.conn, self.root, &mut self.cursor)
            .map_err(|failure| failure.error)?;
        let pointer = resolve_cursor_for_frame(&self.conn, self.root, &mut self.cursor, pending)
            .map_err(|failure| failure.error)?;
        let fresh_position = self.cursor.sampled_shape_position.take();
        // Drain cursor notifications already ordered before the last geometry
        // reply before deciding whether the cached sprite is still current.
        let geometry_current = self.matches_scope(scope)? & !self.drain_events()?;
        let position = cursor_plane_snapshot_position(pointer, fresh_position, geometry_current);
        let position = translate_cursor(position, scope.region.map_or((0, 0), |r| (r.x, r.y)));
        if fresh_position.is_some() || !geometry_current || self.cursor.dirty {
            self.admitted_shape =
                geometry_current && !self.cursor.dirty && cursor_in_source(position, width, height);
        }
        let sprite = self.cursor.shape.as_ref().filter(|shape| {
            self.admitted_shape
                && shape.width > 0
                && shape.height > 0
                && shape.width <= super::cursor::MAX_CURSOR_DIMENSION
                && shape.height <= super::cursor::MAX_CURSOR_DIMENSION
                && shape.xhot < shape.width
                && shape.yhot < shape.height
        });
        let (sample, sprite) =
            scoped_cursor_plane_sample(position, sprite, scope.geometry_epoch, width, height);
        Ok(Self::publish(&mut self.last, sample, sprite))
    }

    fn publish(
        last: &mut Option<CursorSample>,
        mut sample: CursorSample,
        sprite: Option<&CursorShape>,
    ) -> Option<CursorSample> {
        if last.as_ref() == Some(&sample) {
            return None;
        }
        *last = Some(sample.clone());
        sample.shape = Some(export_cursor_plane_shape(sprite));
        Some(sample)
    }
}

/// Stage timings sum work since the last drain, with no observation for a
/// stage that did not run. Only the desktop capture path collects these.
#[derive(Default)]
pub(super) struct X11CaptureMetrics {
    pub(super) monitor_geometry: Option<Duration>,
    pub(super) core_readback: Option<Duration>,
    pub(super) shm_readback: Option<Duration>,
    pub(super) pixel_conversion: Option<Duration>,
    pub(super) cpu_resize: Option<Duration>,
    pub(super) damage_notifications: u64,
    pub(super) forced_refreshes: u64,
    pub(super) regional_readback: RegionReadbackMetrics,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub(super) struct RegionReadbackMetrics {
    pub(super) partial_frames: u64,
    pub(super) full_frames: u64,
    pub(super) full_after_rejected_parts: u64,
    pub(super) empty_updates: u64,
    pub(super) requests: u64,
    pub(super) pixels: u64,
}

impl RegionReadbackMetrics {
    pub(super) fn merge(&mut self, other: Self) {
        self.partial_frames = self.partial_frames.saturating_add(other.partial_frames);
        self.full_frames = self.full_frames.saturating_add(other.full_frames);
        self.full_after_rejected_parts = self
            .full_after_rejected_parts
            .saturating_add(other.full_after_rejected_parts);
        self.empty_updates = self.empty_updates.saturating_add(other.empty_updates);
        self.requests = self.requests.saturating_add(other.requests);
        self.pixels = self.pixels.saturating_add(other.pixels);
    }
}

fn measure_stage<T>(stage: Option<&mut Option<Duration>>, measure: impl FnOnce() -> T) -> T {
    let Some(stage) = stage else {
        return measure();
    };
    let started = Instant::now();
    let result = measure();
    *stage = Some(stage.unwrap_or_default().saturating_add(started.elapsed()));
    result
}

pub struct X11Capture {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    drawable: Window,
    overlay_acquired: bool,
    next_overlay_retry: Option<Instant>,
    compositor: CompositorTracker,
    composite_ready: bool,
    damage: DamageTracker,
    damage_regions: Option<regions::Regions>,
    cursor: CursorCapture,
    cursor_plane: bool,
    cursor_overlay: bool,
    last_cursor_sample: Option<CursorSample>,
    cursor_shape_epoch: Option<u64>,
    layout_epoch: u64,
    root_geometry: RootGeometryCache,
    inhibitor_atom: Atom,
    inhibitor_window: Window,
    requested_source: CaptureSource,
    max_width: u16,
    /// Optional encoded-height bound; zero leaves height unbounded.
    max_height: u16,
    /// Negotiated decoded-frame ceilings, independent of viewport updates.
    frame_limits: FrameLimits,
    #[cfg(feature = "remote-h264")]
    adaptive_resolution: Resolution,
    /// What the operator asked to share.
    area: CaptureArea,
    /// The resolved rectangle, or `None` for the whole root.
    region: Option<CaptureRegion>,
    render_scaler: Option<RenderScaler>,
    /// When XRender scaling may be attempted again after a rejected request.
    render_suspended_until: Option<Instant>,
    render_failures: u32,
    /// Whether XRender may scale at all; see [`ScalingPolicy`].
    gpu_scaling: bool,
    event_attribution: EventAttribution,
    readback: snapshot::DesktopReadback,
    snapshot_disagreement_since: Option<Instant>,
    cpu_scaler: super::downscale::CpuScaler,
    rgb_buffers: CaptureImageRecycler,
    capture_metrics: Option<X11CaptureMetrics>,
}

impl X11Capture {
    #[cfg(feature = "remote-h264")]
    pub(super) fn probe_gpu_capture(
        &self,
        path: &std::path::Path,
        fps: u16,
    ) -> RemoteResult<std::path::PathBuf> {
        if !matches!(
            self.requested_source,
            CaptureSource::Root | CaptureSource::Overlay
        ) || !self.cursor_plane
        {
            return Err("GPU capture requires explicit X11 root or overlay capture and a separate cursor plane".into());
        }
        let node = super::gpu_present::select_device(&self.conn, self.root, path)?;
        super::gpu_host_video::probe(&self.conn, self.root, &node, fps)?;
        Ok(node)
    }

    #[cfg(feature = "remote-h264")]
    pub(super) fn frame_gpu(&mut self) -> RemoteResult<Option<super::gpu_host_video::Frame>> {
        self.drain_dynamic_events()?;
        if self.sync_overlay_source()? {
            self.damage.invalidate();
        }
        self.refresh_capture_region()?;
        let root = self.root_geometry.dimensions(&self.conn, self.root)?;
        let source = scoped_dimensions(self.region, root);
        let origin = self.origin();
        let drawable = self.drawable;
        let geometry_epoch = self.geometry_epoch();
        let encoded = self.base_encoded_dimensions(source);
        // NV12 chroma sampling uses an even crop. Round towards the interior
        // so the requested viewport and negotiated decoded limits still hold.
        let encoded = (encoded.0 & !1, encoded.1 & !1);
        super::h264_wire::h264_padded_dimensions(encoded.0, encoded.1)?;
        let pixels =
            super::gpu_host_video::copy_x11(&self.conn, self.root, drawable, origin, source)?;
        self.drain_dynamic_events()?;
        self.root_geometry
            .refresh_authoritative(&self.conn, self.root)?;
        self.refresh_capture_region()?;
        if self.sync_overlay_source()?
            || self.drawable != drawable
            || self.geometry_epoch() != geometry_epoch
            || self.origin() != origin
        {
            self.damage.invalidate();
            return Ok(None);
        }
        Ok(Some(super::gpu_host_video::Frame {
            pixels,
            geometry_epoch,
            source,
            encoded,
        }))
    }

    #[cfg(feature = "remote-h264")]
    pub(super) fn prepare_cpu_fallback(&mut self) {
        self.damage.invalidate();
    }

    pub fn connect(
        display: Option<&str>,
        requested_source: CaptureSource,
        max_width: u16,
        area: CaptureArea,
        scaling: ScalingPolicy,
    ) -> RemoteResult<Self> {
        if requested_source == CaptureSource::WaylandDesktop {
            return Err("Wayland desktop capture cannot use an X11 connection".into());
        }
        Self::connect_with_driver_probe(
            display,
            requested_source,
            max_width,
            area,
            scaling,
            nvidia_driver,
        )
    }

    // The probe seam lets owned-X tests exercise the NVIDIA policy without
    // claiming that software Xvfb reproduces proprietary driver behaviour.
    fn connect_with_driver_probe(
        display: Option<&str>,
        requested_source: CaptureSource,
        max_width: u16,
        area: CaptureArea,
        scaling: ScalingPolicy,
        driver_probe: fn(&RustConnection) -> bool,
    ) -> RemoteResult<Self> {
        let (conn, screen_num) = open_display(display)?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| invalid_data("X11 selected an unavailable screen"))?;
        let root = screen.root;
        // MIT-SHM requires QueryVersion to complete before any other request
        // from the extension. Segment allocation remains lazy until the first
        // frame establishes the exact native image size.
        let nvidia = scaling == ScalingPolicy::Auto && driver_probe(&conn);
        let gpu_scaling = scaling.allows_gpu(nvidia);
        let shm_readback = if scaling.requires_core_readback() {
            eprintln!(
                "jwm-remote: compatibility readback: core GetImage + CPU scaling (MIT-SHM and XRender disabled)"
            );
            ShmReadback::Disabled
        } else {
            ShmReadback::connect(&conn, screen.root_depth)
        };

        let xfixes_ready = match query_xfixes(&conn) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("remote: XFixes cursor capture unavailable: {error}");
                false
            }
        };
        let cursor = if xfixes_ready {
            CursorCapture::new(select_cursor_events(&conn, root))
        } else {
            CursorCapture::disabled()
        };
        let geometry_event_driven = select_geometry_events(&conn, root);
        // Subscribe before taking the authoritative baseline. Any resize that
        // races this reply remains queued and invalidates it before capture.
        let geometry = conn.get_geometry(root)?.reply()?;
        let root_geometry =
            RootGeometryCache::new(geometry.width, geometry.height, geometry_event_driven);
        let composite_ready = if requested_source == CaptureSource::Root {
            false
        } else {
            match query_composite_overlay(&conn) {
                Ok(()) => true,
                Err(error) if requested_source == CaptureSource::Auto => {
                    eprintln!(
                        "remote: X Composite overlay unavailable ({error}); using root capture"
                    );
                    false
                }
                Err(error) => return Err(error),
            }
        };
        // Every source tracks the compositor-manager epoch. A newly started
        // compositor does not receive an old capture-inhibitor PropertyNotify,
        // so even Root capture must republish it after an owner transition.
        let selection = compositor_selection(&conn, screen_num)?;
        let event_driven = xfixes_ready && select_compositor_events(&conn, root, selection);
        // Selection notifications were enabled first, so a concurrent owner
        // transition is queued and reconciled before the first frame.
        let compositor_owner = conn.get_selection_owner(selection)?.reply()?.owner;
        let compositor = CompositorTracker::new(selection, compositor_owner, event_driven);
        let (drawable, overlay_acquired, next_overlay_retry) = match requested_source {
            CaptureSource::WaylandDesktop => {
                return Err("Wayland desktop requires the native capture backend".into());
            }
            CaptureSource::Root => (root, false, None),
            CaptureSource::Auto if !composite_ready || compositor_owner == x11rb::NONE => {
                if composite_ready && compositor_owner == x11rb::NONE {
                    eprintln!("remote: no X11 compositor owner found; using root capture");
                }
                (root, false, None)
            }
            CaptureSource::Overlay if compositor_owner == x11rb::NONE => {
                return Err(invalid_data("no X11 compositor owns this screen").into());
            }
            CaptureSource::Auto => match acquire_overlay(&conn, root) {
                Ok(overlay) => (overlay, true, None),
                Err(error) => {
                    eprintln!(
                        "remote: compositor overlay unavailable ({error}); using root capture and retrying"
                    );
                    (root, false, Some(Instant::now() + OVERLAY_RETRY_DELAY))
                }
            },
            CaptureSource::Overlay => (acquire_overlay(&conn, root)?, true, None),
        };
        let (inhibitor_atom, inhibitor_window) = match install_capture_inhibitor(&conn, root) {
            Ok(inhibitor) => inhibitor,
            Err(error) => {
                if overlay_acquired {
                    let _ = composite::release_overlay_window(&conn, root);
                    let _ = conn.flush();
                }
                return Err(error);
            }
        };
        let snapshot = nvidia && scaling == ScalingPolicy::Auto;
        if snapshot {
            eprintln!(
                "jwm-remote: NVIDIA driver: verifying private X11 pixmap readback against core GetImage with CPU scaling"
            );
        }
        let readback = snapshot::DesktopReadback::new(shm_readback, snapshot);
        let render_scaler = if max_width == 0 || !gpu_scaling {
            None
        } else {
            match RenderScaler::connect(&conn, screen_num, screen) {
                Ok(scaler) => Some(scaler),
                Err(error) => {
                    eprintln!(
                        "jwm-remote: XRender downscaling unavailable ({error}); using CPU fallback"
                    );
                    None
                }
            }
        };
        let damage = if !damage_requested(requested_source) {
            // Root capture cannot use drawable Damage reliably and must not
            // make an unused optional extension part of session setup.
            DamageTracker::disabled()
        } else {
            DamageTracker::connect(&conn)?
        };

        let event_attribution = EventAttribution::new(&conn);
        let mut capture = Self {
            conn,
            screen_num,
            root,
            drawable,
            overlay_acquired,
            next_overlay_retry,
            compositor,
            composite_ready,
            damage,
            damage_regions: None,
            cursor,
            cursor_plane: false,
            cursor_overlay: true,
            last_cursor_sample: None,
            cursor_shape_epoch: None,
            layout_epoch: 1,
            root_geometry,
            inhibitor_atom,
            inhibitor_window,
            requested_source,
            max_width,
            max_height: 0,
            frame_limits: FrameLimits::default(),
            #[cfg(feature = "remote-h264")]
            adaptive_resolution: Resolution::Full,
            area,
            region: None,
            render_scaler,
            render_suspended_until: None,
            render_failures: 0,
            gpu_scaling,
            event_attribution,
            readback,
            snapshot_disagreement_since: None,
            cpu_scaler: super::downscale::CpuScaler::default(),
            rgb_buffers: CaptureImageRecycler::default(),
            capture_metrics: None,
        };
        // Fail fast on an unusable area: a typo in --monitor should be an
        // error at startup, not a black rectangle discovered later.
        capture.refresh_region()?;
        // Drain notifications queued between subscription and the baselines.
        // No pixels are captured until all three caches have been reconciled.
        capture.drain_dynamic_events()?;
        capture.sync_overlay_source()?;
        let damage_target = capture.damage_target();
        capture.damage.sync_target(&capture.conn, damage_target)?;
        Ok(capture)
    }

    pub(super) fn enable_capture_metrics(&mut self) {
        self.capture_metrics.get_or_insert_default();
    }

    pub(super) fn take_capture_metrics(&mut self) -> Option<X11CaptureMetrics> {
        self.capture_metrics.as_mut().map(std::mem::take)
    }

    pub(super) fn enable_region_readback(&mut self) {
        if !self.cursor_plane {
            eprintln!("jwm-remote: regional readback requires the independent cursor plane");
            return;
        }
        match regions::Regions::open(&self.conn) {
            Ok(regions) => self.damage_regions = Some(regions),
            Err(error) => eprintln!("jwm-remote: full X11 readback selected: {error}"),
        }
    }

    /// Enable only after the peer negotiates the independent cursor capability.
    /// Without XFixes or on a multi-root X server, keep composited video.
    pub fn enable_cursor_plane(&mut self) -> bool {
        if !cursor_plane_supported(
            self.conn.setup().roots.len(),
            self.cursor.mode != CursorMode::Disabled,
        ) {
            return false;
        }
        if !self.cursor_plane {
            self.cursor_plane = true;
            self.last_cursor_sample = None;
            self.damage.invalidate();
        }
        true
    }

    #[must_use]
    pub fn cursor_plane_enabled(&self) -> bool {
        self.cursor_plane
    }

    // This only affects composition into the captured pixels. Neither the
    // X server's cursor nor any negotiated cursor plane changes.
    pub(super) fn set_cursor_overlay(&mut self, visible: bool) {
        if self.cursor_overlay != visible {
            self.cursor_overlay = visible;
            self.damage.invalidate();
        }
    }

    fn embeds_cursor(&self) -> bool {
        self.cursor_overlay && !self.cursor_plane
    }

    pub(super) fn cursor_capture_scope(&self) -> CursorCaptureScope {
        CursorCaptureScope {
            root: self.root,
            root_size: (self.root_geometry.width, self.root_geometry.height),
            area: self.area.clone(),
            region: self.region,
            geometry_epoch: self.geometry_epoch(),
        }
    }

    #[must_use]
    pub fn geometry_epoch(&self) -> u64 {
        self.layout_epoch.saturating_add(self.root_geometry.epoch())
    }

    /// Poll on every host tick, before video pacing/backpressure decisions.
    /// Position is queried even for read-only peers and host-local pointer motion.
    pub fn poll_cursor_plane(&mut self) -> RemoteResult<Option<CursorSample>> {
        if !self.cursor_plane {
            return Ok(None);
        }
        self.drain_dynamic_events()?;
        self.refresh_region()?;
        let dimensions = self.root_geometry.dimensions(&self.conn, self.root)?;
        let (source_width, source_height) = scoped_dimensions(self.region, dimensions);
        let geometry_epoch = self.geometry_epoch();
        if self.cursor_shape_epoch != Some(geometry_epoch) {
            // Never admit a cached shape from a private region on a later
            // pointer-only query, even if a serial notification cleared dirty.
            self.cursor.dirty = true;
        }
        self.cursor.sampled_shape_position = None;
        let pending = prepare_cursor_for_frame(&self.conn, self.root, &mut self.cursor)
            .map_err(|failure| failure.error)?;
        let pointer = resolve_cursor_for_frame(&self.conn, self.root, &mut self.cursor, pending)
            .map_err(|failure| failure.error)?;
        let fresh_shape_position = self.cursor.sampled_shape_position.take();
        self.drain_dynamic_events()?;
        let geometry_current = geometry_epoch == self.geometry_epoch();
        let position =
            cursor_plane_snapshot_position(pointer, fresh_shape_position, geometry_current);
        let position = translate_cursor(position, self.origin());
        if fresh_shape_position.is_some() || !geometry_current {
            self.cursor_shape_epoch = (geometry_current
                && !self.cursor.dirty
                && cursor_in_source(position, source_width, source_height))
            .then_some(geometry_epoch);
        }
        let sprite = self.cursor.shape.as_ref().filter(|shape| {
            self.cursor_shape_epoch == Some(geometry_epoch)
                && !self.cursor.dirty
                && shape.width > 0
                && shape.height > 0
                && shape.width <= super::cursor::MAX_CURSOR_DIMENSION
                && shape.height <= super::cursor::MAX_CURSOR_DIMENSION
                && shape.xhot < shape.width
                && shape.yhot < shape.height
        });
        let (mut sample, sprite) = scoped_cursor_plane_sample(
            position,
            sprite,
            geometry_epoch,
            source_width,
            source_height,
        );
        if self.last_cursor_sample.as_ref() == Some(&sample) {
            return Ok(None);
        }
        self.last_cursor_sample = Some(sample.clone());
        // Every emitted sample is self-contained: a latest-only mailbox may
        // replace an intermediate shape update before the sender consumes it.
        sample.shape = Some(export_cursor_plane_shape(sprite));
        Ok(Some(sample))
    }

    /// A bounded return path for buffers released by the sender thread.
    pub(crate) fn image_recycler(&self) -> CaptureImageRecycler {
        self.rgb_buffers.clone()
    }

    /// Capture and optionally downscale a frame.
    ///
    /// `GetImage` is synchronous, but this process is deliberately separate
    /// from JWM.  The compositor event loop is never made to wait for JPEG or
    /// network I/O. The synchronous server readback can still contend with
    /// the compositor on very large roots, which is why the MVP exposes a
    /// conservative frame-rate default.
    pub fn frame(&mut self) -> RemoteResult<CaptureOutcome> {
        self.drain_dynamic_events()?;
        if self.sync_overlay_source()? {
            self.damage.invalidate();
        }
        let (root_width, root_height) = self.root_geometry.dimensions(&self.conn, self.root)?;
        validate_root_geometry(root_width, root_height)?;
        // Resolve the original selection even when the old rectangle still
        // fits: a monitor can move or disappear without resizing the root.
        // Changed scoped geometry requires reconnecting because input and
        // already queued frames still use the original coordinate space.
        self.refresh_capture_region()?;
        let mut root_dimensions = (root_width, root_height);
        let (mut source_width, mut source_height) = scoped_dimensions(self.region, root_dimensions);
        validate_root_geometry(source_width, source_height)?;
        let mut source_geometry_epoch = self.root_geometry.epoch();

        if self.damage.is_active() {
            let embedded = self.embeds_cursor();
            let decision = match self.damage.decide_with_cursor_probe(
                Instant::now(),
                (source_width, source_height),
                embedded && self.cursor.needs_shape(),
                || {
                    if !embedded {
                        Ok(Some(CursorSnapshot::Disabled))
                    } else {
                        self.cursor.gate_snapshot(&self.conn, self.root)
                    }
                },
            ) {
                Ok(decision) => decision,
                Err(failure) => match cursor_probe_failure_action(failure.kind) {
                    CursorProbeFailureAction::DisableAndCapture => {
                        eprintln!("remote: cursor capture stopped: {}", failure.error);
                        self.cursor.disable();
                        self.damage.invalidate();
                        DamageGateDecision::Capture
                    }
                    CursorProbeFailureAction::Fatal => return Err(failure.error),
                },
            };
            match decision {
                DamageGateDecision::NoChange => return Ok(CaptureOutcome::NoChange),
                DamageGateDecision::ForcedRefresh => {
                    if let Some(metrics) = &mut self.capture_metrics {
                        metrics.forced_refreshes = metrics.forced_refreshes.saturating_add(1);
                    }
                }
                DamageGateDecision::Capture => {}
            }
        }

        let mut drawable = self.drawable;
        let mut allow_render = true;
        let mut dynamic_retry_available = true;
        let mut root_staging_retry_available = true;
        loop {
            let regional_scope = self.regional_scope(drawable, (source_width, source_height));
            if let Some(regions) = &mut self.damage_regions
                && regional_scope.is_none()
            {
                regions.invalidate();
            }
            let parts = regional_scope.and_then(|scope| {
                self.damage_regions
                    .as_ref()?
                    .parts_for(scope, Instant::now())
            });
            // Subtract only after this tick has committed to a fresh readback.
            // A concurrent notify is drained by finish_cursor and re-dirties
            // the gate before the successful baseline is committed.
            self.damage.prepare_capture(&self.conn, parts)?;
            if let Some(scope) = regional_scope.filter(|_| parts.is_some()) {
                if let Some(frame) = self.capture_regional_update(scope)? {
                    return Ok(frame);
                }
                // A partial baseline cannot be reused after a failed or
                // concurrent region read. Start a fresh full capture.
                if let Some(regions) = &mut self.damage_regions {
                    regions.invalidate();
                }
                if let Some(metrics) = &mut self.capture_metrics {
                    metrics.regional_readback.full_after_rejected_parts += 1;
                }
                self.damage.prepare_capture(&self.conn, None)?;
            }
            match self.capture_drawable(
                drawable,
                source_width,
                source_height,
                source_geometry_epoch,
                root_dimensions,
                allow_render,
            ) {
                Ok(CaptureDrawableOutcome::Frame(captured)) => {
                    // Do not publish a frame if scoped metadata changed while
                    // readback was in flight. No pixel inspection is needed.
                    self.refresh_capture_region()?;
                    if let Some(scope) = regional_scope
                        && scope.geometry_epoch == self.geometry_epoch()
                        && let Some(regions) = &mut self.damage_regions
                    {
                        if let Some(metrics) = &mut self.capture_metrics {
                            metrics.regional_readback.full_frames += 1;
                            metrics.regional_readback.requests += 1;
                            metrics.regional_readback.pixels += scope.bytes() / 3;
                        }
                        if let Err(error) =
                            regions.remember(scope, &captured.frame.image, Instant::now())
                        {
                            eprintln!(
                                "jwm-remote: regional baseline unavailable, using full readback: {error}"
                            );
                            self.damage_regions.take().unwrap().release(&self.conn);
                        }
                    }
                    self.damage.capture_succeeded(
                        Instant::now(),
                        (source_width, source_height),
                        captured.cursor,
                    );
                    self.snapshot_disagreement_since = None;
                    return Ok(CaptureOutcome::Frame(captured.frame));
                }
                Ok(CaptureDrawableOutcome::InconsistentReadback) => {
                    self.snapshot_disagreement_since
                        .get_or_insert_with(Instant::now);
                    // Damage was already subtracted, so an existing regional
                    // baseline cannot be patched safely on the next attempt.
                    if let Some(regions) = &mut self.damage_regions {
                        regions.invalidate();
                    }
                    self.damage.capture_failed();
                    return Ok(CaptureOutcome::NoChange);
                }
                Ok(CaptureDrawableOutcome::RootGeometryChanged) => {
                    self.damage.capture_failed();
                    let attempted_drawable = drawable;
                    self.sync_overlay_source_with_force(true)?;
                    let (width, height) = self
                        .root_geometry
                        .refresh_authoritative(&self.conn, self.root)?;
                    validate_root_geometry(width, height)?;
                    self.refresh_capture_region()?;
                    drawable = self.drawable;
                    root_dimensions = (width, height);
                    (source_width, source_height) = scoped_dimensions(self.region, root_dimensions);
                    source_geometry_epoch = self.root_geometry.epoch();
                    match root_snapshot_race_action(
                        root_staging_retry_available,
                        drawable != attempted_drawable,
                    ) {
                        RootSnapshotRaceAction::Retry => {
                            root_staging_retry_available = false;
                            continue;
                        }
                        RootSnapshotRaceAction::CpuFallback => {
                            // Repeated resize/topology churn must remain
                            // bounded. A direct readback is slower but gives
                            // this tick a final compatibility path without
                            // discarding the scaler for later stable frames.
                            allow_render = false;
                        }
                    }
                }
                Err(failure) if failure.kind == CaptureFailureKind::Fatal => {
                    self.damage.capture_failed();
                    return Err(failure.error);
                }
                Err(failure) => {
                    self.damage.capture_failed();
                    if dynamic_retry_available {
                        if let Some(reconciled) = self.reconcile_after_capture_failure(
                            drawable,
                            source_width,
                            source_height,
                            source_geometry_epoch,
                        )? {
                            dynamic_retry_available = false;
                            drawable = reconciled.drawable;
                            source_width = reconciled.width;
                            source_height = reconciled.height;
                            root_dimensions = reconciled.root_dimensions;
                            source_geometry_epoch = self.root_geometry.epoch();
                            validate_root_geometry(source_width, source_height)?;
                            continue;
                        }
                    }

                    match failure.kind {
                        CaptureFailureKind::Render => {
                            self.suspend_render_scaler(&failure.error);
                            allow_render = false;
                        }
                        CaptureFailureKind::Readback
                            if self.overlay_acquired
                                && self.requested_source == CaptureSource::Auto =>
                        {
                            eprintln!(
                                "remote: compositor overlay readback failed ({}); using root capture and retrying",
                                failure.error
                            );
                            self.release_overlay_runtime()?;
                            // Arm the retry exactly as the acquire-failure arm
                            // does. Without it, re-acquisition needs a
                            // compositor-owner transition that never comes
                            // while the same compositor keeps running, so one
                            // transient BadDrawable during a RandR resize
                            // downgraded the session to ungated root capture
                            // for life -- and because the damage target is
                            // derived from the overlay, it killed the damage
                            // gate with it.
                            self.next_overlay_retry = Some(Instant::now() + OVERLAY_RETRY_DELAY);
                            drawable = self.root;
                            allow_render = false;
                        }
                        CaptureFailureKind::Readback => return Err(failure.error),
                        CaptureFailureKind::Fatal => unreachable!(),
                    }
                }
            }
        }
    }

    fn regional_scope(&self, drawable: Window, dimensions: (u16, u16)) -> Option<regions::Scope> {
        if self.damage_regions.is_none()
            || !self.cursor_plane
            || self.encoded_dimensions(dimensions) != dimensions
        {
            return None;
        }
        let active = self
            .damage
            .active()
            .filter(|active| active.drawable == drawable)?;
        Some(regions::Scope {
            drawable,
            damage: active.id,
            origin: self.origin(),
            dimensions,
            geometry_epoch: self.geometry_epoch(),
        })
    }

    fn capture_regional_update(
        &mut self,
        scope: regions::Scope,
    ) -> RemoteResult<Option<CaptureOutcome>> {
        let planned = self
            .damage_regions
            .as_ref()
            .unwrap()
            .rectangles(&self.conn, scope);
        let rectangles = match planned {
            Ok(Some(rectangles)) => rectangles,
            Ok(None) => return Ok(None),
            Err(error) => {
                self.drain_dynamic_events()?;
                eprintln!("jwm-remote: regional damage query failed, using full readback: {error}");
                self.damage_regions.take().unwrap().release(&self.conn);
                return Ok(None);
            }
        };
        for &rect in &rectangles {
            if let Some(metrics) = &mut self.capture_metrics {
                metrics.regional_readback.requests += 1;
                metrics.regional_readback.pixels += u64::from(rect.width) * u64::from(rect.height);
            }
            let patch = self.readback.capture(
                &self.conn,
                self.screen_num,
                scope.drawable,
                (rect.x, rect.y),
                (rect.width, rect.height),
                true,
                &mut self.rgb_buffers,
                self.capture_metrics.as_mut(),
            );
            let Ok(Some(patch)) = patch else {
                return Ok(None);
            };
            self.damage_regions
                .as_mut()
                .unwrap()
                .patch(scope, rect, &patch);
            self.rgb_buffers.recycle_image(patch);
        }
        self.drain_dynamic_events()?;
        self.refresh_capture_region()?;
        if self.regional_scope(scope.drawable, scope.dimensions) != Some(scope)
            || self.compositor.dirty
        {
            self.damage_regions.as_mut().unwrap().invalidate();
            self.damage.invalidate();
            return Ok(Some(CaptureOutcome::NoChange));
        }
        if self.damage.gate.dirty {
            return Ok(None);
        }
        self.damage
            .capture_succeeded(Instant::now(), scope.dimensions, CursorSnapshot::Disabled);
        if rectangles.is_empty() {
            if let Some(metrics) = &mut self.capture_metrics {
                metrics.regional_readback.empty_updates += 1;
            }
            return Ok(Some(CaptureOutcome::NoChange));
        }
        let image = self
            .damage_regions
            .as_mut()
            .unwrap()
            .snapshot(&mut self.rgb_buffers)?;
        if let Some(metrics) = &mut self.capture_metrics {
            metrics.regional_readback.partial_frames += 1;
        }
        Ok(Some(CaptureOutcome::Frame(CapturedFrame {
            geometry_epoch: scope.geometry_epoch,
            image,
            source_width: scope.dimensions.0,
            source_height: scope.dimensions.1,
        })))
    }

    fn capture_drawable(
        &mut self,
        drawable: Window,
        source_width: u16,
        source_height: u16,
        source_geometry_epoch: u64,
        root_dimensions: (u16, u16),
        allow_render: bool,
    ) -> Result<CaptureDrawableOutcome, CaptureFailure> {
        let origin = self.origin();
        let geometry_epoch = self.geometry_epoch();
        // Resolve every ceiling before either GPU target creation or CPU
        // output allocation. Retries after source geometry changes come through
        // here again, rather than reusing a size computed for an earlier root.
        let (output_width, output_height) = self.encoded_dimensions((source_width, source_height));
        let render_source = render_capture_source(self.root, drawable);
        let render_allowed_for_source = self
            .render_scaler
            .as_ref()
            .is_some_and(|scaler| scaler.can_capture(render_source, source_width, source_height));
        if (output_width != source_width || output_height != source_height)
            && self.render_scaler.is_some()
            && allow_render
            && render_allowed_for_source
            && !self.render_suspended(Instant::now())
        {
            let pending_cursor = if !self.embeds_cursor() {
                PendingCursor::Disabled
            } else {
                prepare_cursor_for_frame(&self.conn, self.root, &mut self.cursor)?
            };
            let render_result = self
                .render_scaler
                .as_mut()
                .expect("Render scaler presence checked above")
                .capture(
                    &self.conn,
                    &mut self.readback.shm,
                    &mut self.rgb_buffers,
                    render_source,
                    origin,
                    source_width,
                    source_height,
                    output_width,
                    output_height,
                    self.capture_metrics.as_mut(),
                );
            let render_result = render_result.map_err(|error| match error {
                RenderCaptureError::Request(error) => CaptureFailure::render(error),
                RenderCaptureError::Readback(error) => CaptureFailure::readback(error),
            });
            match render_result {
                Ok(mut image) => {
                    self.render_failures = 0;
                    self.render_suspended_until = None;
                    let position = resolve_cursor_for_frame(
                        &self.conn,
                        self.root,
                        &mut self.cursor,
                        pending_cursor,
                    )?;
                    let root_position = position;
                    let position = translate_cursor(position, origin);
                    self.finish_cursor(position, &mut image, source_width, source_height)
                        .map_err(CaptureFailure::fatal)?;
                    if render_source == RenderCaptureSource::RootSnapshot
                        && !self
                            .root_geometry
                            .root_snapshot_is_current(
                                &self.conn,
                                self.root,
                                source_geometry_epoch,
                                root_dimensions,
                            )
                            .map_err(CaptureFailure::fatal)?
                    {
                        self.rgb_buffers.recycle_image(image);
                        return Ok(CaptureDrawableOutcome::RootGeometryChanged);
                    }
                    return Ok(CaptureDrawableOutcome::Frame(CapturedDrawable {
                        cursor: if !self.embeds_cursor() {
                            CursorSnapshot::Disabled
                        } else {
                            captured_cursor_snapshot(&self.cursor, root_position)
                        },
                        frame: CapturedFrame {
                            geometry_epoch,
                            image,
                            source_width,
                            source_height,
                        },
                    }));
                }
                Err(failure) => {
                    pending_cursor.discard();
                    return Err(failure);
                }
            }
        }

        let pending_cursor = if !self.embeds_cursor() {
            PendingCursor::Disabled
        } else {
            prepare_cursor_for_frame(&self.conn, self.root, &mut self.cursor)?
        };
        // Sustained motion can put a different valid scene in each readback.
        // Allow one direct frame after the wait, then rearm verification.
        let verify_snapshot = allow_render
            && self
                .snapshot_disagreement_since
                .is_none_or(|since| since.elapsed() < SNAPSHOT_VERIFICATION_LIMIT);
        let image_result = self.readback.capture(
            &self.conn,
            self.screen_num,
            drawable,
            origin,
            (source_width, source_height),
            verify_snapshot,
            &mut self.rgb_buffers,
            self.capture_metrics.as_mut(),
        );
        let mut image = match image_result {
            Ok(Some(image)) => image,
            Ok(None) => {
                pending_cursor.discard();
                self.drain_dynamic_events().map_err(CaptureFailure::fatal)?;
                return Ok(CaptureDrawableOutcome::InconsistentReadback);
            }
            Err(error) => {
                pending_cursor.discard();
                return Err(CaptureFailure::readback(error));
            }
        };
        let position =
            resolve_cursor_for_frame(&self.conn, self.root, &mut self.cursor, pending_cursor)?;
        let root_position = position;
        let position = translate_cursor(position, origin);
        self.finish_cursor(position, &mut image, source_width, source_height)
            .map_err(CaptureFailure::fatal)?;
        // CopyArea can clip on a concurrent root resize. Apply the same
        // post-copy epoch check as the XRender root snapshot before publishing.
        if verify_snapshot
            && self.readback.uses_snapshot()
            && !self
                .root_geometry
                .root_snapshot_is_current(
                    &self.conn,
                    self.root,
                    source_geometry_epoch,
                    root_dimensions,
                )
                .map_err(CaptureFailure::fatal)?
        {
            self.rgb_buffers.recycle_image(image);
            return Ok(CaptureDrawableOutcome::RootGeometryChanged);
        }
        let image = if output_width == source_width && output_height == source_height {
            image
        } else if output_width <= source_width && output_height <= source_height {
            let storage = self
                .rgb_buffers
                .take(output_width, output_height)
                .map_err(CaptureFailure::fatal)?;
            let scaled = measure_stage(
                self.capture_metrics.as_mut().map(|m| &mut m.cpu_resize),
                || {
                    self.cpu_scaler.scale_into(
                        &image,
                        u32::from(output_width),
                        u32::from(output_height),
                        storage,
                    )
                },
            );
            self.rgb_buffers.recycle_image(image);
            scaled
        } else {
            measure_stage(
                self.capture_metrics.as_mut().map(|m| &mut m.cpu_resize),
                || {
                    image::imageops::resize(
                        &image,
                        u32::from(output_width),
                        u32::from(output_height),
                        FilterType::Triangle,
                    )
                },
            )
        };

        Ok(CaptureDrawableOutcome::Frame(CapturedDrawable {
            cursor: if !self.embeds_cursor() {
                CursorSnapshot::Disabled
            } else {
                captured_cursor_snapshot(&self.cursor, root_position)
            },
            frame: CapturedFrame {
                geometry_epoch,
                image,
                source_width,
                source_height,
            },
        }))
    }

    fn finish_cursor(
        &mut self,
        position: Option<(i32, i32)>,
        image: &mut RgbImage,
        source_width: u16,
        source_height: u16,
    ) -> RemoteResult<()> {
        // A cursor can change while the synchronous frame readback is in
        // flight. Consume the notification before using the cached sprite; a
        // serial mismatch suppresses this frame and refreshes on the next one.
        self.drain_dynamic_events()?;
        if self.embeds_cursor()
            && let Some((x, y)) = position
        {
            self.cursor
                .composite_at(image, x, y, source_width, source_height);
        }
        Ok(())
    }

    fn screen(&self) -> RemoteResult<&Screen> {
        self.conn
            .setup()
            .roots
            .get(self.screen_num)
            .ok_or_else(|| invalid_data("X11 screen disappeared").into())
    }

    fn sync_overlay_source(&mut self) -> RemoteResult<bool> {
        self.sync_overlay_source_with_force(false)
    }

    fn sync_overlay_source_with_force(&mut self, force: bool) -> RemoteResult<bool> {
        let transitioned = self.compositor.refresh(&self.conn, force)?;
        let owner = self.compositor.owner();
        let retry_due = self
            .next_overlay_retry
            .is_some_and(|deadline| Instant::now() >= deadline);
        if !transitioned && !retry_due {
            return Ok(false);
        }
        let decision = overlay_sync_decision(
            self.requested_source,
            self.composite_ready,
            owner,
            self.overlay_acquired,
            transitioned,
            retry_due,
        );
        if decision.publish_inhibitor {
            self.publish_capture_inhibitor()?;
        }
        // The Composite overlay is a screen-level server resource. A direct
        // non-NONE owner handoff does not invalidate an already-held overlay.
        let was_overlay_acquired = self.overlay_acquired;
        match decision.action {
            OverlaySyncAction::None => {}
            OverlaySyncAction::Release => {
                self.next_overlay_retry = None;
                self.release_overlay_runtime()?;
                if self.requested_source == CaptureSource::Overlay {
                    return Err(invalid_data("X11 compositor stopped during remote capture").into());
                }
            }
            OverlaySyncAction::Acquire => match acquire_overlay(&self.conn, self.root) {
                Ok(overlay) => {
                    self.drawable = overlay;
                    self.overlay_acquired = true;
                    self.next_overlay_retry = None;
                    self.damage.sync_target(&self.conn, Some(overlay))?;
                }
                Err(error) if self.requested_source == CaptureSource::Auto => {
                    eprintln!(
                        "remote: compositor overlay unavailable ({error}); using root capture and retrying"
                    );
                    self.drawable = self.root;
                    self.next_overlay_retry = Some(Instant::now() + OVERLAY_RETRY_DELAY);
                }
                Err(error) => return Err(error),
            },
        }
        Ok(transitioned || self.overlay_acquired != was_overlay_acquired)
    }

    fn reconcile_after_capture_failure(
        &mut self,
        attempted_drawable: Window,
        attempted_width: u16,
        attempted_height: u16,
        attempted_geometry_epoch: u64,
    ) -> RemoteResult<Option<ReconciledCapture>> {
        self.drain_dynamic_events()?;
        let source_transition = self.sync_overlay_source_with_force(true)?;
        let (width, height) = self
            .root_geometry
            .refresh_authoritative(&self.conn, self.root)?;
        self.refresh_capture_region()?;
        let root_dimensions = (width, height);
        let (width, height) = scoped_dimensions(self.region, root_dimensions);
        let changed = source_transition
            || self.drawable != attempted_drawable
            || width != attempted_width
            || height != attempted_height
            || self.root_geometry.epoch() != attempted_geometry_epoch;
        Ok(changed.then_some(ReconciledCapture {
            drawable: self.drawable,
            width,
            height,
            root_dimensions,
        }))
    }

    /// Consume every queued notification, reporting whether any arrived.
    fn drain_dynamic_events(&mut self) -> RemoteResult<bool> {
        let mut observed = false;
        while let Some(event) = self.conn.poll_for_event()? {
            observed = true;
            match event {
                Event::ConfigureNotify(event)
                    if event.event == self.root && event.window == self.root =>
                {
                    self.root_geometry.invalidate();
                    // A rotation/topology epoch may retain the same WxH.
                    self.damage.invalidate();
                }
                Event::RandrScreenChangeNotify(event) if event.root == self.root => {
                    // RandR reports the unrotated screen size in this event.
                    // Treat it only as an invalidator and query root geometry.
                    self.root_geometry.invalidate();
                    self.damage.invalidate();
                }
                Event::XfixesCursorNotify(event) if event.window == self.root => {
                    self.cursor.observe_serial(event.cursor_serial);
                }
                Event::XfixesSelectionNotify(event) if event.window == self.root => {
                    if event.selection == self.compositor.selection() {
                        self.compositor.invalidate();
                    }
                }
                Event::DamageNotify(event) => {
                    if self.damage.observe_notification(&event)
                        && let Some(metrics) = &mut self.capture_metrics
                    {
                        metrics.damage_notifications =
                            metrics.damage_notifications.saturating_add(1);
                    }
                }
                Event::Error(error) => {
                    match async_x11_error_action(error.extension_name.as_deref()) {
                        AsyncX11ErrorAction::DisableDamage => {
                            let message = format!("asynchronous XDamage request failed: {error:?}");
                            self.damage.disable_recoverable(&self.conn, &message)?;
                        }
                        AsyncX11ErrorAction::Fatal => {
                            return Err(io::Error::other(format!(
                                "asynchronous X11 error while capturing: {error:?}"
                            ))
                            .into());
                        }
                    }
                }
                Event::Unknown(_) => {
                    // Demote only the facility whose extension owns the code.
                    // Retiring all four on one unparsed event took steady state
                    // from one blocking round trip per frame to about five, and
                    // none of them had a path back.
                    match self.event_attribution.owner(event.response_type()) {
                        Some(EventFacility::Damage) => {
                            self.damage.disable_recoverable(
                                &self.conn,
                                "an unrecognized XDamage event made damage tracking unreliable",
                            )?;
                        }
                        Some(EventFacility::Cursor) => {
                            let cursor = self.cursor.fall_back_to_polling();
                            let compositor = self.compositor.fall_back_to_polling();
                            if cursor || compositor {
                                eprintln!(
                                    "remote: unrecognized XFixes event; polling the cursor and compositor owner"
                                );
                            }
                        }
                        Some(EventFacility::Geometry) => {
                            if self.root_geometry.fall_back_to_polling() {
                                eprintln!(
                                    "remote: unrecognized RandR event; polling the root geometry"
                                );
                            }
                        }
                        None => self.distrust_unattributed_event()?,
                    }
                }
                _ => {}
            }
        }
        Ok(observed)
    }

    fn damage_target(&self) -> Option<Window> {
        self.overlay_acquired.then_some(self.drawable)
    }

    fn release_overlay_runtime(&mut self) -> RemoteResult<()> {
        // Stop Damage notifications while the overlay drawable is still
        // owned. Composite ReleaseOverlayWindow always comes afterwards.
        self.damage.sync_target(&self.conn, None)?;
        if let Some(scaler) = self.render_scaler.as_mut() {
            scaler.release_source(&self.conn);
        }
        if self.overlay_acquired {
            let _ = composite::release_overlay_window(&self.conn, self.root);
            let _ = self.conn.flush();
            self.overlay_acquired = false;
        }
        self.drawable = self.root;
        Ok(())
    }

    fn release_overlay_cleanup(&mut self) {
        self.damage.release_best_effort(&self.conn);
        if let Some(scaler) = self.render_scaler.as_mut() {
            scaler.release_source(&self.conn);
        }
        if self.overlay_acquired {
            let _ = composite::release_overlay_window(&self.conn, self.root);
            let _ = self.conn.flush();
            self.overlay_acquired = false;
        }
        self.drawable = self.root;
    }

    /// An unknown event from no extension we depend on cannot have cost us a
    /// notification, so tolerate a run of them before distrusting everything.
    fn distrust_unattributed_event(&mut self) -> RemoteResult<()> {
        self.event_attribution.unattributed = self.event_attribution.unattributed.saturating_add(1);
        if self.event_attribution.unattributed < UNKNOWN_EVENT_TOLERANCE {
            return Ok(());
        }
        self.event_attribution.unattributed = 0;
        self.damage.disable_recoverable(
            &self.conn,
            "repeated unrecognized extension events made damage tracking unreliable",
        )?;
        let geometry = self.root_geometry.fall_back_to_polling();
        let cursor = self.cursor.fall_back_to_polling();
        let compositor = self.compositor.fall_back_to_polling();
        if geometry || cursor || compositor {
            eprintln!(
                "remote: repeated unrecognized X11 events disabled event-driven capture caches"
            );
        }
        Ok(())
    }

    pub(super) fn base_encoded_dimensions(&self, source: (u16, u16)) -> (u16, u16) {
        frame_dimensions(
            source.0,
            source.1,
            self.max_width,
            self.max_height,
            self.frame_limits,
        )
    }

    fn encoded_dimensions(&self, source: (u16, u16)) -> (u16, u16) {
        let dimensions = self.base_encoded_dimensions(source);
        #[cfg(feature = "remote-h264")]
        let dimensions = self.adaptive_resolution.dimensions(dimensions);
        dimensions
    }

    #[cfg(feature = "remote-h264")]
    pub(super) fn set_adaptive_resolution(&mut self, resolution: Resolution) {
        if self.adaptive_resolution != resolution {
            self.adaptive_resolution = resolution;
            self.layout_epoch = self.layout_epoch.saturating_add(1);
            self.damage.invalidate();
            self.ensure_render_scaler();
        }
    }

    /// Narrow the encoded size for the rest of the session.
    ///
    /// The operator's `--max-width` stays the ceiling: a peer can ask for
    /// fewer pixels than the host was configured to send, never more. Sending
    /// a viewer more pixels than its window can show costs bandwidth, encode
    /// time and readback for detail that is thrown away on arrival.
    ///
    /// Returns whether the effective bounds changed.
    pub fn set_encoded_bounds(&mut self, max_width: u16, max_height: u16) -> bool {
        if !update_encoded_bounds(
            &mut self.max_width,
            &mut self.max_height,
            max_width,
            max_height,
            &mut self.damage.gate,
        ) {
            return false;
        }
        #[cfg(feature = "remote-h264")]
        {
            self.adaptive_resolution = Resolution::Full;
        }
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        self.ensure_render_scaler();
        true
    }

    /// Set validated peer decode limits without changing its viewport.
    /// A later viewport update cannot relax these session ceilings.
    pub fn set_frame_limits(&mut self, limits: FrameLimits) -> bool {
        if !update_frame_limits(&mut self.frame_limits, limits, &mut self.damage.gate) {
            return false;
        }
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        self.ensure_render_scaler();
        true
    }

    fn ensure_render_scaler(&mut self) {
        // Native-width and height-only sessions also need a scaler when a
        // negotiated dimension or pixel budget requires downscaling.
        if self.gpu_scaling && self.render_scaler.is_none() && self.render_failures == 0 {
            match self.screen() {
                Ok(screen) => {
                    let screen = screen.clone();
                    match RenderScaler::connect(&self.conn, self.screen_num, &screen) {
                        Ok(scaler) => self.render_scaler = Some(scaler),
                        Err(error) => eprintln!(
                            "jwm-remote: XRender downscaling unavailable ({error}); using CPU fallback"
                        ),
                    }
                }
                Err(error) => eprintln!(
                    "jwm-remote: cannot inspect the screen for XRender downscaling ({error}); using CPU fallback"
                ),
            }
        }
    }

    /// Install an explicitly host-authorized source after input/publication
    /// have been fenced. Resolution is transactional and never falls back to
    /// root capture. Ordinary topology refreshes still fail closed.
    pub(crate) fn switch_area(&mut self, area: CaptureArea) -> RemoteResult<()> {
        let (width, height) = self.root_geometry.dimensions(&self.conn, self.root)?;
        let region = resolve_capture_area(&self.conn, self.root, &area, width, height)?;
        let epoch = self
            .layout_epoch
            .checked_add(1)
            .ok_or_else(|| invalid_data("capture geometry epoch exhausted"))?;
        self.area = area;
        self.region = region;
        self.layout_epoch = epoch;
        #[cfg(feature = "remote-h264")]
        {
            self.adaptive_resolution = Resolution::Full;
        }
        self.last_cursor_sample = None;
        self.cursor_shape_epoch = None;
        self.damage.invalidate();
        Ok(())
    }

    /// Re-resolve the shared area against the current root geometry.
    fn refresh_region(&mut self) -> RemoteResult<()> {
        let (root_width, root_height) = self.root_geometry.dimensions(&self.conn, self.root)?;
        let region =
            resolve_capture_area(&self.conn, self.root, &self.area, root_width, root_height)?;
        validate_scope_transition(self.region, region)?;
        if self.region != region {
            self.layout_epoch = self.layout_epoch.saturating_add(1);
            self.damage.invalidate();
        }
        self.region = region;
        Ok(())
    }

    /// Time authoritative named-monitor validation on the frame path only.
    /// The independent cursor plane can also refresh the region on its own
    /// cadence, outside the capture stage of a scheduled frame.
    fn refresh_capture_region(&mut self) -> RemoteResult<()> {
        let started = (self.capture_metrics.is_some()
            && matches!(self.area, CaptureArea::Monitor(_)))
        .then(Instant::now);
        let result = self.refresh_region();
        if let (Some(started), Some(metrics)) = (started, &mut self.capture_metrics) {
            let accumulated = metrics.monitor_geometry.unwrap_or_default();
            metrics.monitor_geometry = Some(accumulated.saturating_add(started.elapsed()));
        }
        result
    }

    /// Origin of the shared area in root coordinates.
    ///
    /// Injected pointer coordinates arrive in shared-area space, so the host
    /// adds this before handing them to XTEST.
    #[must_use]
    pub fn origin(&self) -> (i16, i16) {
        self.region.map_or((0, 0), |region| (region.x, region.y))
    }

    /// Where injected pointer input may land: the shared area's origin and,
    /// when only part of the root is shared, its size.
    #[must_use]
    pub fn input_area(&self) -> super::x11_input::InputArea {
        super::x11_input::InputArea {
            origin: self.origin(),
            size: self.region.map(|region| (region.width, region.height)),
        }
    }

    /// Resolve monitor positions against the same X11 root as the capture.
    /// A scoped capture must never disclose its neighbours.
    pub(super) fn monitor_layout(&self) -> RemoteResult<(u16, u16, Vec<ActiveMonitor>)> {
        if !matches!(self.area, CaptureArea::Root) || self.region.is_some() {
            return Err(invalid_data("monitor layout needs a whole-desktop share").into());
        }
        let geometry = self.conn.get_geometry(self.root)?.reply()?;
        Ok((
            geometry.width,
            geometry.height,
            list_active_monitors(&self.conn, self.root)?,
        ))
    }

    /// Borrow the capture connection's file descriptor.
    #[must_use]
    pub fn connection_fd(&self) -> BorrowedFd<'_> {
        self.conn.stream().as_fd()
    }

    /// Block until the X server reports something, or `timeout` elapses.
    ///
    /// Returns whether anything arrived. The capture loop previously slept
    /// blindly to its next scheduled tick and never watched this descriptor,
    /// so at twelve frames a second a keystroke waited a mean of forty-two
    /// milliseconds for a grid point that had nothing to do with it.
    ///
    /// x11rb buffers events it reads while waiting for a reply, and a
    /// synchronous capture does exactly that, so the internal queue is drained
    /// first: an event already in hand must not be made to wait on a socket
    /// that has nothing left to deliver.
    pub fn wait_for_activity(&mut self, timeout: Duration) -> RemoteResult<bool> {
        if self.drain_dynamic_events()? {
            return Ok(true);
        }
        if !wait_readable(self.connection_fd(), timeout)? {
            return Ok(false);
        }
        self.drain_dynamic_events()?;
        Ok(true)
    }

    /// Report every path the capture loop is currently taking.
    #[must_use]
    pub fn mode(&self) -> CaptureMode {
        let mut mode = CaptureMode::empty();
        mode.set(CaptureMode::OVERLAY, self.overlay_acquired);
        mode.set(
            CaptureMode::XRENDER,
            self.render_scaler.is_some() && !self.render_suspended(Instant::now()),
        );
        mode.set(CaptureMode::SHM, self.readback.shm.is_enabled());
        mode.set(CaptureMode::DAMAGE, self.damage.active().is_some());
        mode.set(
            CaptureMode::CURSOR_EVENTS,
            self.cursor.mode == CursorMode::EventDriven,
        );
        mode.set(
            CaptureMode::GEOMETRY_EVENTS,
            self.root_geometry.event_driven,
        );
        mode.set(CaptureMode::COMPOSITOR_EVENTS, self.compositor.event_driven);
        mode
    }

    fn render_suspended(&self, now: Instant) -> bool {
        self.render_suspended_until
            .is_some_and(|deadline| now < deadline)
    }

    /// Step XRender back after a rejected request, retiring it only if the
    /// rejections keep coming.
    fn suspend_render_scaler(&mut self, error: &RemoteError) {
        self.render_failures = self.render_failures.saturating_add(1);
        if self.render_failures >= RENDER_MAX_FAILURES {
            eprintln!(
                "jwm-remote: XRender downscaling failed {} times ({error}); retiring it and using the CPU fallback",
                self.render_failures
            );
            self.render_suspended_until = None;
            self.release_render_scaler();
            return;
        }
        let delay = RENDER_RETRY_DELAYS
            [(self.render_failures as usize - 1).min(RENDER_RETRY_DELAYS.len() - 1)];
        eprintln!(
            "jwm-remote: XRender downscaling failed ({error}); using CPU fallback and retrying in {:.0}s",
            delay.as_secs_f64()
        );
        self.render_suspended_until = Some(Instant::now() + delay);
    }

    fn release_render_scaler(&mut self) {
        if let Some(mut scaler) = self.render_scaler.take() {
            scaler.release(&self.conn);
            let _ = self.conn.flush();
        }
    }

    fn publish_capture_inhibitor(&self) -> RemoteResult<()> {
        self.conn
            .change_property32(
                PropMode::REPLACE,
                self.root,
                self.inhibitor_atom,
                AtomEnum::WINDOW,
                &[self.inhibitor_window],
            )?
            .check()?;
        self.conn.flush()?;
        Ok(())
    }
}

fn prepare_cursor_for_frame<'a>(
    conn: &'a RustConnection,
    root: Window,
    cursor: &mut CursorCapture,
) -> Result<PendingCursor<'a>, CaptureFailure> {
    match cursor.prepare(conn, root) {
        Ok(pending) => Ok(pending),
        Err(failure) if failure.kind == CursorFailureKind::Recoverable => {
            eprintln!("remote: cursor capture stopped: {}", failure.error);
            cursor.disable();
            Ok(PendingCursor::Disabled)
        }
        Err(failure) => Err(CaptureFailure::fatal(failure.error)),
    }
}

fn resolve_cursor_for_frame(
    conn: &RustConnection,
    root: Window,
    cursor: &mut CursorCapture,
    pending: PendingCursor<'_>,
) -> Result<Option<(i32, i32)>, CaptureFailure> {
    match cursor.resolve(conn, root, pending) {
        Ok(position) => Ok(position),
        Err(failure) if failure.kind == CursorFailureKind::Recoverable => {
            eprintln!("remote: cursor capture stopped: {}", failure.error);
            cursor.disable();
            Ok(None)
        }
        Err(failure) => Err(CaptureFailure::fatal(failure.error)),
    }
}

fn captured_cursor_snapshot(
    cursor: &CursorCapture,
    position: Option<(i32, i32)>,
) -> CursorSnapshot {
    if cursor.mode == CursorMode::Disabled {
        CursorSnapshot::Disabled
    } else {
        CursorSnapshot::Position(position)
    }
}

struct CompositorTracker {
    selection: Atom,
    owner: Window,
    event_driven: bool,
    dirty: bool,
    saw_transition: bool,
}

impl CompositorTracker {
    fn new(selection: Atom, owner: Window, event_driven: bool) -> Self {
        Self {
            selection,
            owner,
            event_driven,
            dirty: false,
            saw_transition: false,
        }
    }

    fn selection(&self) -> Atom {
        self.selection
    }

    fn owner(&self) -> Window {
        self.owner
    }

    fn invalidate(&mut self) {
        self.dirty = true;
        self.saw_transition = true;
    }

    fn fall_back_to_polling(&mut self) -> bool {
        if !self.event_driven {
            return false;
        }
        self.event_driven = false;
        self.dirty = true;
        true
    }

    fn refresh(&mut self, conn: &RustConnection, force: bool) -> RemoteResult<bool> {
        if self.event_driven && !self.dirty && !force {
            return Ok(false);
        }
        let owner = conn.get_selection_owner(self.selection)?.reply()?.owner;
        let changed = owner != self.owner;
        let saw_transition = self.saw_transition;
        self.owner = owner;
        self.dirty = false;
        self.saw_transition = false;
        Ok(changed || saw_transition)
    }
}

struct RootGeometryCache {
    width: u16,
    height: u16,
    event_driven: bool,
    dirty: bool,
    epoch: u64,
}

impl RootGeometryCache {
    fn new(width: u16, height: u16, event_driven: bool) -> Self {
        Self {
            width,
            height,
            event_driven,
            dirty: false,
            epoch: 0,
        }
    }

    fn invalidate(&mut self) {
        self.dirty = true;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn fall_back_to_polling(&mut self) -> bool {
        if !self.event_driven {
            return false;
        }
        self.event_driven = false;
        self.invalidate();
        true
    }

    fn epoch(&self) -> u64 {
        self.epoch
    }

    fn event_snapshot_is_current(&self, captured_epoch: u64) -> bool {
        !self.dirty && self.epoch == captured_epoch
    }

    fn needs_post_capture_query(&self) -> bool {
        !self.event_driven
    }

    fn dimensions(&mut self, conn: &RustConnection, root: Window) -> RemoteResult<(u16, u16)> {
        if !self.event_driven || self.dirty {
            return self.refresh_authoritative(conn, root);
        }
        Ok((self.width, self.height))
    }

    fn refresh_authoritative(
        &mut self,
        conn: &RustConnection,
        root: Window,
    ) -> RemoteResult<(u16, u16)> {
        let geometry = conn.get_geometry(root)?.reply()?;
        if (geometry.width, geometry.height) != (self.width, self.height) {
            self.epoch = self.epoch.wrapping_add(1);
        }
        self.width = geometry.width;
        self.height = geometry.height;
        self.dirty = false;
        Ok((self.width, self.height))
    }

    fn root_snapshot_is_current(
        &mut self,
        conn: &RustConnection,
        root: Window,
        captured_epoch: u64,
        captured_dimensions: (u16, u16),
    ) -> RemoteResult<bool> {
        if !self.needs_post_capture_query() {
            return Ok(self.event_snapshot_is_current(captured_epoch));
        }

        // Polling is the conservative fallback when neither core nor RandR
        // notifications can be trusted. Query after the synchronous small
        // readback so a resize during CopyArea cannot publish stale edges.
        let dimensions = self.refresh_authoritative(conn, root)?;
        Ok(self.epoch == captured_epoch && dimensions == captured_dimensions)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorMode {
    Disabled,
    Polling,
    EventDriven,
}

struct CursorCapture {
    mode: CursorMode,
    dirty: bool,
    pending_serial: Option<u32>,
    shape: Option<CursorShape>,
    sampled_shape_position: Option<(i32, i32)>,
}

impl CursorCapture {
    fn disabled() -> Self {
        Self {
            mode: CursorMode::Disabled,
            dirty: false,
            pending_serial: None,
            shape: None,
            sampled_shape_position: None,
        }
    }

    fn new(event_driven: bool) -> Self {
        Self {
            mode: if event_driven {
                CursorMode::EventDriven
            } else {
                CursorMode::Polling
            },
            dirty: true,
            pending_serial: None,
            shape: None,
            sampled_shape_position: None,
        }
    }

    fn disable(&mut self) {
        self.mode = CursorMode::Disabled;
        self.dirty = false;
        self.pending_serial = None;
        self.shape = None;
        self.sampled_shape_position = None;
    }

    fn fall_back_to_polling(&mut self) -> bool {
        if self.mode != CursorMode::EventDriven {
            return false;
        }
        self.mode = CursorMode::Polling;
        self.dirty = true;
        self.pending_serial = None;
        true
    }

    fn observe_serial(&mut self, serial: u32) {
        if self.mode != CursorMode::EventDriven {
            return;
        }
        self.pending_serial = Some(serial);
        self.dirty = self
            .shape
            .as_ref()
            .is_none_or(|shape| shape.serial != serial);
    }

    fn needs_shape(&self) -> bool {
        match self.mode {
            CursorMode::Disabled => false,
            CursorMode::Polling => true,
            CursorMode::EventDriven => self.dirty || self.shape.is_none(),
        }
    }

    fn gate_snapshot(
        &self,
        conn: &RustConnection,
        root: Window,
    ) -> Result<Option<CursorSnapshot>, CursorFailure> {
        match self.mode {
            CursorMode::Disabled => Ok(Some(CursorSnapshot::Disabled)),
            // Polling mode needs a post-readback shape and position query on
            // every frame, so it deliberately keeps the legacy per-tick path.
            CursorMode::Polling => Ok(None),
            CursorMode::EventDriven => {
                let pointer = conn
                    .query_pointer(root)
                    .map_err(CursorFailure::core_connection)?
                    .reply()
                    .map_err(CursorFailure::core_reply)?;
                Ok(Some(CursorSnapshot::Position(pointer_position(
                    root, &pointer,
                ))))
            }
        }
    }

    fn update_shape(&mut self, reply: &xfixes::GetCursorImageReply) -> RemoteResult<()> {
        self.sampled_shape_position = Some((i32::from(reply.x), i32::from(reply.y)));
        let pending_serial = self.pending_serial.take();
        let replace = self
            .shape
            .as_ref()
            .is_none_or(|shape| !shape.matches(reply));
        if replace {
            self.shape = Some(CursorShape::from_reply(reply)?);
        }
        self.dirty = self.mode == CursorMode::EventDriven
            && pending_serial.is_some_and(|serial| serial != reply.cursor_serial);
        Ok(())
    }

    fn prepare<'a>(
        &self,
        conn: &'a RustConnection,
        root: Window,
    ) -> Result<PendingCursor<'a>, CursorFailure> {
        match self.mode {
            CursorMode::Disabled => Ok(PendingCursor::Disabled),
            // Without cursor notifications, fetch both position and pixels
            // after readback to preserve the reliable legacy snapshot path.
            CursorMode::Polling => Ok(PendingCursor::Polling),
            CursorMode::EventDriven => {
                let pointer = conn
                    .query_pointer(root)
                    .map_err(CursorFailure::core_connection)?;
                let shape = if self.needs_shape() {
                    match xfixes::get_cursor_image(conn) {
                        Ok(shape) => Some(shape),
                        Err(error) => {
                            pointer.discard_reply_and_errors();
                            return Err(CursorFailure::extension_connection(error));
                        }
                    }
                } else {
                    None
                };
                Ok(PendingCursor::EventDriven { pointer, shape })
            }
        }
    }

    fn resolve(
        &mut self,
        conn: &RustConnection,
        root: Window,
        pending: PendingCursor<'_>,
    ) -> Result<Option<(i32, i32)>, CursorFailure> {
        let pointer = match pending {
            PendingCursor::Disabled => return Ok(None),
            PendingCursor::Polling => {
                let pointer = conn
                    .query_pointer(root)
                    .map_err(CursorFailure::core_connection)?;
                let shape = match xfixes::get_cursor_image(conn) {
                    Ok(shape) => shape,
                    Err(error) => {
                        pointer.discard_reply_and_errors();
                        return Err(CursorFailure::extension_connection(error));
                    }
                };
                let pointer = match pointer.reply() {
                    Ok(pointer) => pointer,
                    Err(error) => {
                        shape.discard_reply_and_errors();
                        return Err(CursorFailure::core_reply(error));
                    }
                };
                let shape = shape.reply().map_err(CursorFailure::extension_reply)?;
                self.update_shape(&shape).map_err(CursorFailure::data)?;
                pointer
            }
            PendingCursor::EventDriven { pointer, shape } => {
                let pointer = match pointer.reply() {
                    Ok(pointer) => pointer,
                    Err(error) => {
                        if let Some(shape) = shape {
                            shape.discard_reply_and_errors();
                        }
                        return Err(CursorFailure::core_reply(error));
                    }
                };
                if let Some(shape) = shape {
                    let shape = shape.reply().map_err(CursorFailure::extension_reply)?;
                    self.update_shape(&shape).map_err(CursorFailure::data)?;
                }
                pointer
            }
        };
        Ok(pointer_position(root, &pointer))
    }

    fn composite_at(
        &mut self,
        image: &mut RgbImage,
        pointer_x: i32,
        pointer_y: i32,
        source_width: u16,
        source_height: u16,
    ) {
        if self.dirty {
            return;
        }
        if let Some(shape) = self.shape.as_mut() {
            shape.composite(image, pointer_x, pointer_y, source_width, source_height);
        }
    }
}

/// XFixes cursor images carry coordinates but no root identity. On multi-root
/// servers an earlier QueryPointer same-screen check can race a screen switch.
/// Single-root RandR multi-monitor layouts do not have that ambiguity.
fn cursor_plane_supported(root_count: usize, xfixes_available: bool) -> bool {
    root_count == 1 && xfixes_available
}

/// Fresh pixels and coordinates must come from the same XFixes reply. The
/// earlier QueryPointer reply is only a same-screen guard for fresh shapes;
/// it may otherwise locate already-admitted cached shapes.
fn cursor_plane_snapshot_position(
    pointer: Option<(i32, i32)>,
    fresh_shape_position: Option<(i32, i32)>,
    geometry_current: bool,
) -> Option<(i32, i32)> {
    if !geometry_current || pointer.is_none() {
        return None;
    }
    fresh_shape_position.or(pointer)
}

/// Filter at the sharing boundary before exporting any cursor data. A cursor
/// over a private window must not reveal its sprite, serial or root position.
fn scoped_cursor_plane_sample(
    position: Option<(i32, i32)>,
    sprite: Option<&CursorShape>,
    geometry_epoch: u64,
    source_width: u16,
    source_height: u16,
) -> (CursorSample, Option<&CursorShape>) {
    let visible = sprite.is_some() && cursor_in_source(position, source_width, source_height);
    let sprite = sprite.filter(|_| visible);
    let (x, y) = if visible {
        position.unwrap_or((0, 0))
    } else {
        (0, 0)
    };
    (
        CursorSample {
            geometry_epoch,
            source_width,
            source_height,
            shape_id: cursor_plane_shape_id(sprite),
            shape: None,
            x,
            y,
            visible,
        },
        sprite,
    )
}

// XFixes serial zero is valid, but the wire reserves zero for no identity.
// The sentinel cannot collide with a widened 32-bit XFixes serial plus one.
fn cursor_plane_shape_id(shape: Option<&CursorShape>) -> u64 {
    shape.map_or(u64::MAX, |shape| u64::from(shape.serial) + 1)
}

fn export_cursor_plane_shape(shape: Option<&CursorShape>) -> super::cursor::CursorShape {
    let id = cursor_plane_shape_id(shape);
    match shape {
        Some(shape) => super::cursor::CursorShape {
            id,
            width: shape.width,
            height: shape.height,
            hotspot_x: shape.xhot,
            hotspot_y: shape.yhot,
            rgba: shape.image.as_raw().clone(),
        },
        None => super::cursor::CursorShape::hidden(),
    }
}

fn cursor_in_source(position: Option<(i32, i32)>, width: u16, height: u16) -> bool {
    position.is_some_and(|(x, y)| x >= 0 && y >= 0 && x < i32::from(width) && y < i32::from(height))
}

fn pointer_position(root: Window, pointer: &QueryPointerReply) -> Option<(i32, i32)> {
    (pointer.same_screen && pointer.root == root)
        .then_some((i32::from(pointer.root_x), i32::from(pointer.root_y)))
}

enum PendingCursor<'a> {
    Disabled,
    Polling,
    EventDriven {
        pointer: Cookie<'a, RustConnection, QueryPointerReply>,
        shape: Option<Cookie<'a, RustConnection, xfixes::GetCursorImageReply>>,
    },
}

impl PendingCursor<'_> {
    fn discard(self) {
        if let Self::EventDriven { pointer, shape } = self {
            pointer.discard_reply_and_errors();
            if let Some(shape) = shape {
                shape.discard_reply_and_errors();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorScaleKey {
    source_width: u16,
    source_height: u16,
    output_width: u32,
    output_height: u32,
}

struct ScaledCursorShape {
    key: CursorScaleKey,
    image: RgbaImage,
}

struct CursorShape {
    serial: u32,
    width: u16,
    height: u16,
    xhot: u16,
    yhot: u16,
    image: RgbaImage,
    scaled: Option<ScaledCursorShape>,
}

impl CursorShape {
    fn matches(&self, reply: &xfixes::GetCursorImageReply) -> bool {
        self.serial == reply.cursor_serial
            && self.width == reply.width
            && self.height == reply.height
            && self.xhot == reply.xhot
            && self.yhot == reply.yhot
    }

    fn from_reply(reply: &xfixes::GetCursorImageReply) -> RemoteResult<Self> {
        let pixels = usize::from(reply.width)
            .checked_mul(usize::from(reply.height))
            .ok_or_else(|| invalid_data("XFixes cursor dimensions overflow"))?;
        if reply.cursor_image.len() != pixels {
            return Err(invalid_data("XFixes cursor image has an invalid length").into());
        }
        let bytes = pixels
            .checked_mul(4)
            .ok_or_else(|| invalid_data("XFixes cursor buffer size overflow"))?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(bytes)
            .map_err(|_| invalid_data("could not allocate the XFixes cursor buffer"))?;
        for argb in reply.cursor_image.iter().copied() {
            rgba.extend_from_slice(&[
                ((argb >> 16) & 0xff) as u8,
                ((argb >> 8) & 0xff) as u8,
                (argb & 0xff) as u8,
                ((argb >> 24) & 0xff) as u8,
            ]);
        }
        let image = RgbaImage::from_raw(u32::from(reply.width), u32::from(reply.height), rgba)
            .ok_or_else(|| invalid_data("XFixes cursor image dimensions are invalid"))?;
        Ok(Self {
            serial: reply.cursor_serial,
            width: reply.width,
            height: reply.height,
            xhot: reply.xhot,
            yhot: reply.yhot,
            image,
            scaled: None,
        })
    }

    fn composite(
        &mut self,
        output: &mut RgbImage,
        pointer_x: i32,
        pointer_y: i32,
        source_width: u16,
        source_height: u16,
    ) {
        if self.width == 0 || self.height == 0 || source_width == 0 || source_height == 0 {
            return;
        }
        if output.width() == u32::from(source_width) && output.height() == u32::from(source_height)
        {
            blend_premultiplied_cursor(
                output,
                &self.image,
                pointer_x - i32::from(self.xhot),
                pointer_y - i32::from(self.yhot),
            );
            return;
        }

        let key = CursorScaleKey {
            source_width,
            source_height,
            output_width: output.width(),
            output_height: output.height(),
        };
        if self.scaled.as_ref().is_none_or(|scaled| scaled.key != key) {
            self.scaled = Some(ScaledCursorShape {
                key,
                image: image::imageops::resize(
                    &self.image,
                    scale_length(self.width, output.width(), source_width),
                    scale_length(self.height, output.height(), source_height),
                    FilterType::Triangle,
                ),
            });
        }
        let Some(scaled) = self.scaled.as_ref() else {
            return;
        };
        blend_premultiplied_cursor(
            output,
            &scaled.image,
            scale_coordinate(
                pointer_x - i32::from(self.xhot),
                output.width(),
                source_width,
            ),
            scale_coordinate(
                pointer_y - i32::from(self.yhot),
                output.height(),
                source_height,
            ),
        );
    }
}

fn blend_premultiplied_cursor(output: &mut RgbImage, cursor: &RgbaImage, left: i32, top: i32) {
    for (cursor_x, cursor_y, source) in cursor.enumerate_pixels() {
        let x = left + cursor_x as i32;
        let y = top + cursor_y as i32;
        if x < 0 || y < 0 || x >= output.width() as i32 || y >= output.height() as i32 {
            continue;
        }
        let alpha = u32::from(source[3]);
        if alpha == 0 {
            continue;
        }
        let inverse = 255 - alpha;
        let pixel = output.get_pixel_mut(x as u32, y as u32);
        for channel in 0..3 {
            pixel[channel] = (u32::from(source[channel])
                + (u32::from(pixel[channel]) * inverse + 127) / 255)
                .min(255) as u8;
        }
    }
}

#[derive(Clone, Copy)]
enum ReadbackLayout {
    /// Windows report their visual in GetImage/ShmGetImage. Keep validating
    /// it instead of assuming that every capture drawable uses the root masks.
    ReplyVisual {
        screen_num: usize,
        expected_depth: u8,
    },
    /// Pixmap GetImage replies have visual NONE. XRender's target pixmap was
    /// explicitly created with the root format, so its layout is already known.
    Known {
        expected_depth: u8,
        layout: PixelLayout,
        standard_bgrx_visual: bool,
    },
}

impl ReadbackLayout {
    fn expected_depth(self) -> u8 {
        match self {
            Self::ReplyVisual { expected_depth, .. } | Self::Known { expected_depth, .. } => {
                expected_depth
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    // Counts attempted protocol requests on this capture thread, not mode labels.
    static READBACK_REQUESTS: std::cell::Cell<(u64, u64, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
}

enum ShmReadback {
    Disabled,
    Enabled(EnabledShmReadback),
}

impl ShmReadback {
    fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled(_))
    }

    fn connect(conn: &RustConnection, depth: u8) -> Self {
        match Self::try_connect(conn, depth) {
            Ok(Some(readback)) => Self::Enabled(readback),
            Ok(None) => Self::Disabled,
            Err(error) => {
                eprintln!(
                    "jwm-remote: MIT-SHM FD readback unavailable ({error}); using core GetImage"
                );
                Self::Disabled
            }
        }
    }

    fn try_connect(conn: &RustConnection, depth: u8) -> RemoteResult<Option<EnabledShmReadback>> {
        if conn
            .extension_information(shm::X11_EXTENSION_NAME)?
            .is_none()
        {
            eprintln!("jwm-remote: MIT-SHM unavailable; using core GetImage");
            return Ok(None);
        }

        // The protocol requires this reply before any other MIT-SHM request.
        let version = shm::query_version(conn)?.reply()?;
        let negotiated = (version.major_version, version.minor_version);
        if !supports_shm_fd_version(version.major_version, version.minor_version) {
            eprintln!(
                "jwm-remote: MIT-SHM {}.{} lacks 1.2 FD segments; using core GetImage",
                version.major_version, version.minor_version
            );
            return Ok(None);
        }
        let format = conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|format| format.depth == depth)
            .copied()
            .ok_or_else(|| invalid_data(format!("X11 has no pixmap format for depth {depth}")))?;
        // Validate the native format before announcing SHM as available.
        shm_buffer_size(1, 1, format)?;
        Ok(Some(EnabledShmReadback {
            format,
            version: negotiated,
            segment: None,
            reported_active: false,
        }))
    }

    fn capture_rgb(
        &mut self,
        conn: &RustConnection,
        drawable: u32,
        origin: (i16, i16),
        size: (u16, u16),
        layout: ReadbackLayout,
        buffers: &mut CaptureImageRecycler,
        mut metrics: Option<&mut X11CaptureMetrics>,
    ) -> RemoteResult<RgbImage> {
        let shm_result = match self {
            Self::Disabled => None,
            Self::Enabled(readback) => Some(readback.capture_rgb(
                conn,
                drawable,
                origin,
                size,
                layout,
                buffers,
                metrics.as_deref_mut(),
            )),
        };
        match resolve_readback(shm_result, || {
            core_capture_rgb(conn, drawable, origin, size, layout, buffers, metrics)
        }) {
            ReadbackOutcome::Image(image) => Ok(image),
            ReadbackOutcome::CoreFallback { image, shm_error } => {
                self.disable(conn);
                eprintln!(
                    "jwm-remote: MIT-SHM FD readback stopped ({shm_error}); using core GetImage"
                );
                Ok(image)
            }
            ReadbackOutcome::Error(error) => Err(error),
        }
    }

    fn disable(&mut self, conn: &RustConnection) {
        if let Self::Enabled(mut readback) = std::mem::replace(self, Self::Disabled) {
            readback.release(conn);
        }
    }

    fn release(&mut self, conn: &RustConnection) {
        self.disable(conn);
    }
}

struct EnabledShmReadback {
    format: Format,
    version: (u16, u16),
    segment: Option<ShmSegment>,
    reported_active: bool,
}

impl EnabledShmReadback {
    fn capture_rgb(
        &mut self,
        conn: &RustConnection,
        drawable: u32,
        origin: (i16, i16),
        size: (u16, u16),
        layout: ReadbackLayout,
        buffers: &mut CaptureImageRecycler,
        metrics: Option<&mut X11CaptureMetrics>,
    ) -> RemoteResult<RgbImage> {
        let (width, height) = size;
        let expected_size = shm_buffer_size(width, height, self.format)?;
        self.ensure_capacity(conn, expected_size)?;
        let (readback, conversion) = match metrics {
            Some(metrics) => (
                Some(&mut metrics.shm_readback),
                Some(&mut metrics.pixel_conversion),
            ),
            None => (None, None),
        };
        let (image, capacity) = {
            let segment = self
                .segment
                .as_ref()
                .ok_or_else(|| invalid_data("MIT-SHM segment was not created"))?;
            #[cfg(test)]
            READBACK_REQUESTS.with(|c| {
                let (core, shm, alloc) = c.get();
                c.set((core, shm + 1, alloc));
            });
            let reply = measure_stage(readback, || -> RemoteResult<_> {
                Ok(shm::get_image(
                    conn,
                    drawable,
                    origin.0,
                    origin.1,
                    width,
                    height,
                    u32::MAX,
                    u8::from(ImageFormat::Z_PIXMAP),
                    segment.id,
                    0,
                )?
                .reply()?)
            })?;
            let image = measure_stage(conversion, || {
                let image_size = validate_shm_reply(
                    self.format.depth,
                    expected_size,
                    segment.mapping.len(),
                    reply.depth,
                    reply.size,
                )?;
                let ximage = XImage::new(
                    width,
                    height,
                    self.format.scanline_pad.try_into()?,
                    reply.depth,
                    self.format.bits_per_pixel.try_into()?,
                    conn.setup().image_byte_order.try_into()?,
                    Cow::Borrowed(segment.mapping.bytes(image_size)?),
                )?;
                decode_readback_image(conn, &ximage, width, height, reply.visual, layout, buffers)
            })?;
            (image, segment.mapping.len())
        };
        if !self.reported_active {
            eprintln!(
                "jwm-remote: MIT-SHM {}.{} FD readback active ({capacity} bytes)",
                self.version.0, self.version.1
            );
            self.reported_active = true;
        }
        Ok(image)
    }

    fn ensure_capacity(&mut self, conn: &RustConnection, required: usize) -> RemoteResult<()> {
        let current_capacity = self.segment.as_ref().map(|segment| segment.mapping.len());
        if !shm_needs_growth(current_capacity, required) {
            return Ok(());
        }

        // Build the replacement completely before releasing the old segment.
        // A failed RandR growth therefore leaves the previous resource valid.
        let replacement = ShmSegment::create(conn, required)?;
        let old = self.segment.replace(replacement);
        if let Some(old) = old {
            old.release(conn);
        }
        Ok(())
    }

    fn release(&mut self, conn: &RustConnection) {
        if let Some(segment) = self.segment.take() {
            segment.release(conn);
        }
    }
}

struct ShmSegment {
    id: shm::Seg,
    mapping: MappedRegion,
    // Keeping the owned descriptor makes close ordering explicit. It is
    // closed after the mapping is unmapped when this struct is dropped.
    _file: File,
}

impl ShmSegment {
    fn create(conn: &RustConnection, capacity: usize) -> RemoteResult<Self> {
        let size = u32::try_from(capacity)
            .map_err(|_| invalid_data("MIT-SHM image buffer exceeds the protocol size limit"))?;
        if size == 0 {
            return Err(invalid_data("MIT-SHM image buffer is empty").into());
        }
        let id = conn.generate_id()?;
        // `false` is required: the server writes captured pixels into the segment.
        #[cfg(test)]
        READBACK_REQUESTS.with(|c| {
            let (core, shm, alloc) = c.get();
            c.set((core, shm, alloc + 1));
        });
        let cookie = shm::create_segment(conn, id, size, false)?;
        // Split waiting from parsing. An X11/raw transport error does not prove
        // that the server created the resource, so do not detach an uncreated
        // XID. Once a success reply exists, any malformed/missing FD path must
        // detach because the server-side segment is already live.
        let (buffer, mut fds) = cookie.raw_reply()?;
        let reply = match shm::CreateSegmentReply::try_parse_fd(buffer.as_ref(), &mut fds) {
            Ok((reply, _)) => reply,
            Err(error) => {
                detach_shm_segment(conn, id);
                return Err(error.into());
            }
        };
        let result = (|| -> RemoteResult<Self> {
            if reply.nfd != 1 {
                return Err(invalid_data(format!(
                    "MIT-SHM CreateSegment returned {} file descriptors",
                    reply.nfd
                ))
                .into());
            }
            let file = File::from(reply.shm_fd);
            let file_size = file.metadata()?.len();
            if file_size < u64::from(size) {
                return Err(invalid_data(format!(
                    "MIT-SHM segment is shorter than requested: {file_size} < {size}"
                ))
                .into());
            }
            let mapping = MappedRegion::new(&file, capacity)?;
            Ok(Self {
                id,
                mapping,
                _file: file,
            })
        })();
        match result {
            Ok(segment) => Ok(segment),
            Err(error) => {
                // A parsed success reply makes this XID a live server resource.
                detach_shm_segment(conn, id);
                Err(error)
            }
        }
    }

    fn release(self, conn: &RustConnection) {
        // ShmGetImage is synchronous, so no server write is outstanding here.
        // Check Detach before dropping the local mapping and descriptor.
        detach_shm_segment(conn, self.id);
        drop(self);
    }
}

fn detach_shm_segment(conn: &RustConnection, segment: shm::Seg) {
    if let Ok(cookie) = shm::detach(conn, segment) {
        let _ = cookie.check();
    }
}

struct MappedRegion {
    address: NonNull<u8>,
    length: usize,
}

impl MappedRegion {
    fn new(file: &File, length: usize) -> io::Result<Self> {
        if length == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot mmap an empty MIT-SHM segment",
            ));
        }
        // SAFETY: `file` is a live CreateSegment descriptor, `length` was
        // checked against fstat, and the mapping is owned until munmap in Drop.
        // The client only reads; CreateSegment(false) gives the server write access.
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(address) = NonNull::new(mapped.cast::<u8>()) else {
            // SAFETY: mmap succeeded and returned this exact address/length.
            unsafe {
                libc::munmap(mapped, length);
            }
            return Err(io::Error::other("MIT-SHM mmap returned a null address"));
        };
        Ok(Self { address, length })
    }

    fn len(&self) -> usize {
        self.length
    }

    fn bytes(&self, length: usize) -> io::Result<&[u8]> {
        if length > self.length {
            return Err(invalid_data(format!(
                "MIT-SHM reply exceeds its mapping: {length} > {}",
                self.length
            )));
        }
        // SAFETY: the mapping is valid for `self.length`, the preceding
        // ShmGetImage reply guarantees the server finished writing, and the
        // returned borrow cannot outlive `self` or overlap the next capture.
        Ok(unsafe { std::slice::from_raw_parts(self.address.as_ptr(), length) })
    }
}

impl Drop for MappedRegion {
    fn drop(&mut self) {
        // SAFETY: this exact address/length pair came from the successful mmap
        // in `new` and is unmapped exactly once here.
        unsafe {
            libc::munmap(self.address.as_ptr().cast(), self.length);
        }
    }
}

enum ReadbackOutcome<T, E> {
    Image(T),
    CoreFallback { image: T, shm_error: E },
    Error(E),
}

fn resolve_readback<T, E>(
    shm_result: Option<Result<T, E>>,
    core: impl FnOnce() -> Result<T, E>,
) -> ReadbackOutcome<T, E> {
    match shm_result {
        None => match core() {
            Ok(image) => ReadbackOutcome::Image(image),
            Err(error) => ReadbackOutcome::Error(error),
        },
        Some(Ok(image)) => ReadbackOutcome::Image(image),
        Some(Err(shm_error)) => match core() {
            Ok(image) => ReadbackOutcome::CoreFallback { image, shm_error },
            // When both paths reject the same drawable, preserve the core
            // error and let the existing overlay/Render lifecycle handle it.
            // Do not globally disable SHM for a transient BadDrawable.
            Err(error) => ReadbackOutcome::Error(error),
        },
    }
}

fn supports_shm_fd_version(major: u16, minor: u16) -> bool {
    (major, minor) >= SHM_FD_VERSION
}

fn shm_needs_growth(current_capacity: Option<usize>, required: usize) -> bool {
    current_capacity.is_none_or(|capacity| capacity < required)
}

fn core_capture_rgb(
    conn: &RustConnection,
    drawable: u32,
    origin: (i16, i16),
    size: (u16, u16),
    layout: ReadbackLayout,
    buffers: &mut CaptureImageRecycler,
    metrics: Option<&mut X11CaptureMetrics>,
) -> RemoteResult<RgbImage> {
    #[cfg(test)]
    READBACK_REQUESTS.with(|c| {
        let (core, shm, alloc) = c.get();
        c.set((core + 1, shm, alloc));
    });
    let (width, height) = size;
    let (readback, conversion) = match metrics {
        Some(metrics) => (
            Some(&mut metrics.core_readback),
            Some(&mut metrics.pixel_conversion),
        ),
        None => (None, None),
    };
    let reply = measure_stage(readback, || -> RemoteResult<_> {
        Ok(conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                origin.0,
                origin.1,
                width,
                height,
                u32::MAX,
            )?
            .reply()?)
    })?;
    measure_stage(conversion, || {
        let visual = reply.visual;
        let image = XImage::get_from_reply(conn.setup(), width, height, reply)?;
        decode_readback_image(conn, &image, width, height, visual, layout, buffers)
    })
}

fn decode_readback_image(
    conn: &RustConnection,
    image: &XImage<'_>,
    width: u16,
    height: u16,
    visual_id: Visualid,
    layout: ReadbackLayout,
    buffers: &mut CaptureImageRecycler,
) -> RemoteResult<RgbImage> {
    if image.depth() != layout.expected_depth() {
        return Err(invalid_data(format!(
            "X11 capture depth changed from {} to {}",
            layout.expected_depth(),
            image.depth()
        ))
        .into());
    }
    let (pixel_layout, standard_bgrx_visual) = match layout {
        ReadbackLayout::ReplyVisual { screen_num, .. } => {
            let screen = conn
                .setup()
                .roots
                .get(screen_num)
                .ok_or_else(|| invalid_data("X11 selected an unavailable screen"))?;
            let visual = find_visual(screen, visual_id)
                .ok_or_else(|| invalid_data("X11 capture visual is not described by the screen"))?;
            if visual.class != VisualClass::TRUE_COLOR {
                return Err(invalid_data("remote capture requires an X11 TrueColor visual").into());
            }
            (
                PixelLayout::from_visual_type(visual)?,
                is_standard_bgrx_visual(visual),
            )
        }
        ReadbackLayout::Known {
            layout,
            standard_bgrx_visual,
            ..
        } => (layout, standard_bgrx_visual),
    };
    decode_ximage_reusing(
        image,
        width,
        height,
        pixel_layout,
        standard_bgrx_visual,
        buffers,
    )
}

fn shm_buffer_size(width: u16, height: u16, format: Format) -> RemoteResult<usize> {
    if width == 0 || height == 0 {
        return Err(invalid_data("MIT-SHM image dimensions must be nonzero").into());
    }
    let bits_per_pixel = usize::from(
        BitsPerPixel::try_from(format.bits_per_pixel)
            .map_err(|_| invalid_data("X11 reported invalid native bits-per-pixel"))?,
    );
    let scanline_pad = usize::from(
        ScanlinePad::try_from(format.scanline_pad)
            .map_err(|_| invalid_data("X11 reported invalid native scanline padding"))?,
    );
    let row_bits = usize::from(width)
        .checked_mul(bits_per_pixel)
        .ok_or_else(|| invalid_data("MIT-SHM scanline size overflow"))?;
    let padded_units = row_bits
        .checked_add(scanline_pad - 1)
        .ok_or_else(|| invalid_data("MIT-SHM scanline padding overflow"))?
        / scanline_pad;
    let padded_bits = padded_units
        .checked_mul(scanline_pad)
        .ok_or_else(|| invalid_data("MIT-SHM padded scanline size overflow"))?;
    let stride = padded_bits / 8;
    let size = stride
        .checked_mul(usize::from(height))
        .ok_or_else(|| invalid_data("MIT-SHM image size overflow"))?;
    u32::try_from(size)
        .map_err(|_| invalid_data("MIT-SHM image exceeds the protocol size limit"))?;
    Ok(size)
}

fn validate_shm_reply(
    expected_depth: u8,
    expected_size: usize,
    mapped_size: usize,
    reply_depth: u8,
    reply_size: u32,
) -> RemoteResult<usize> {
    if reply_depth != expected_depth {
        return Err(invalid_data(format!(
            "MIT-SHM capture depth changed from {expected_depth} to {reply_depth}"
        ))
        .into());
    }
    let reply_size = usize::try_from(reply_size)
        .map_err(|_| invalid_data("MIT-SHM reply size exceeds this platform"))?;
    if reply_size != expected_size {
        return Err(invalid_data(format!(
            "MIT-SHM returned {reply_size} bytes; expected {expected_size}"
        ))
        .into());
    }
    if reply_size > mapped_size {
        return Err(invalid_data(format!(
            "MIT-SHM reply exceeds its mapping: {reply_size} > {mapped_size}"
        ))
        .into());
    }
    Ok(reply_size)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenderCaptureSource {
    Overlay(Window),
    RootSnapshot,
}

fn render_capture_source(root: Window, drawable: Window) -> RenderCaptureSource {
    if drawable == root {
        RenderCaptureSource::RootSnapshot
    } else {
        RenderCaptureSource::Overlay(drawable)
    }
}

fn root_staging_bytes(width: u16, height: u16, format: Format) -> Option<usize> {
    shm_buffer_size(width, height, format)
        .ok()
        .filter(|size| *size <= ROOT_STAGING_MAX_BYTES)
}

/// Which stage of a scaled capture failed.
///
/// The distinction is not cosmetic. A failed X request means the scaler itself
/// is unusable, but a failed *readback* is the same transient condition the
/// unscaled path reports as `Readback`, and treating it as a scaler fault used
/// to retire XRender permanently on the first occurrence.
#[derive(Debug)]
enum RenderCaptureError {
    /// Setup, transform, CopyArea or Composite was rejected.
    Request(RemoteError),
    /// The small target readback failed.
    Readback(RemoteError),
}

impl<E> From<E> for RenderCaptureError
where
    E: Into<RemoteError>,
{
    fn from(error: E) -> Self {
        // Everything reached with `?` inside a scaled capture is setup or a
        // queued request; the readback is classified explicitly at its site.
        Self::Request(error.into())
    }
}

fn resolve_render_readback<T>(
    image: RemoteResult<T>,
    copy: RemoteResult<()>,
    composite: RemoteResult<()>,
) -> Result<T, RenderCaptureError> {
    // Request errors are checked first: a rejected CopyArea or Composite means
    // the readback saw a stale or absent target, so its own error is a
    // consequence rather than the cause.
    copy.map_err(RenderCaptureError::Request)?;
    composite.map_err(RenderCaptureError::Request)?;
    image.map_err(RenderCaptureError::Readback)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootStagingReplacement {
    PreserveOld,
    ReleaseOld,
}

fn root_staging_replacement(old_bytes: Option<usize>, new_bytes: usize) -> RootStagingReplacement {
    if old_bytes.is_some_and(|old| old.saturating_add(new_bytes) > ROOT_STAGING_MAX_BYTES) {
        RootStagingReplacement::ReleaseOld
    } else {
        RootStagingReplacement::PreserveOld
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenderSourceBacking {
    Overlay {
        drawable: Window,
    },
    RootSnapshot {
        pixmap: Pixmap,
        gc: Gcontext,
        width: u16,
        height: u16,
        bytes: usize,
    },
}

struct RenderSource {
    backing: RenderSourceBacking,
    picture: Picture,
    transform: Option<((i16, i16), u16, u16, u16, u16)>,
}

struct RenderTarget {
    pixmap: Pixmap,
    picture: Picture,
    width: u16,
    height: u16,
}

struct RenderScaler {
    visual_formats: Vec<(Visualid, Pictformat)>,
    root: Window,
    root_depth: u8,
    root_format: Pictformat,
    root_pixmap_format: Format,
    root_layout: PixelLayout,
    root_standard_bgrx_visual: bool,
    source: Option<RenderSource>,
    target: Option<RenderTarget>,
    reported_dimensions: Option<((i16, i16), u16, u16, u16, u16)>,
}

impl RenderScaler {
    fn connect(conn: &RustConnection, screen_num: usize, screen: &Screen) -> RemoteResult<Self> {
        let version =
            render::query_version(conn, RENDER_CLIENT_VERSION.0, RENDER_CLIENT_VERSION.1)?
                .reply()?;
        if (version.major_version, version.minor_version) < RENDER_TRANSFORM_VERSION {
            return Err(invalid_data(format!(
                "XRender {}.{} is too old; server-side scaling requires {}.{}",
                version.major_version,
                version.minor_version,
                RENDER_TRANSFORM_VERSION.0,
                RENDER_TRANSFORM_VERSION.1
            ))
            .into());
        }

        let formats = render::query_pict_formats(conn)?.reply()?;
        let render_screen = formats
            .screens
            .get(screen_num)
            .ok_or_else(|| invalid_data("XRender did not describe the selected X11 screen"))?;
        let visual_formats: Vec<_> = render_screen
            .depths
            .iter()
            .flat_map(|depth| depth.visuals.iter())
            .map(|visual| (visual.visual, visual.format))
            .collect();
        let root_format = visual_formats
            .iter()
            .find_map(|(visual, format)| (*visual == screen.root_visual).then_some(*format))
            .ok_or_else(|| invalid_data("XRender has no format for the root visual"))?;
        let root_visual = find_visual(screen, screen.root_visual)
            .ok_or_else(|| invalid_data("X11 root visual is not described by the screen"))?;
        if root_visual.class != VisualClass::TRUE_COLOR {
            return Err(
                invalid_data("remote capture requires an X11 TrueColor root visual").into(),
            );
        }
        let root_pixmap_format = conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|format| format.depth == screen.root_depth)
            .copied()
            .ok_or_else(|| {
                invalid_data(format!(
                    "X11 has no pixmap format for root depth {}",
                    screen.root_depth
                ))
            })?;
        shm_buffer_size(1, 1, root_pixmap_format)?;

        Ok(Self {
            visual_formats,
            root: screen.root,
            root_depth: screen.root_depth,
            root_format,
            root_pixmap_format,
            root_layout: PixelLayout::from_visual_type(root_visual)?,
            root_standard_bgrx_visual: is_standard_bgrx_visual(root_visual),
            source: None,
            target: None,
            reported_dimensions: None,
        })
    }

    fn can_capture(
        &self,
        source: RenderCaptureSource,
        source_width: u16,
        source_height: u16,
    ) -> bool {
        match source {
            RenderCaptureSource::Overlay(_) => true,
            RenderCaptureSource::RootSnapshot => {
                root_staging_bytes(source_width, source_height, self.root_pixmap_format).is_some()
            }
        }
    }

    fn capture(
        &mut self,
        conn: &RustConnection,
        readback: &mut ShmReadback,
        buffers: &mut CaptureImageRecycler,
        capture_source: RenderCaptureSource,
        origin: (i16, i16),
        source_width: u16,
        source_height: u16,
        output_width: u16,
        output_height: u16,
        metrics: Option<&mut X11CaptureMetrics>,
    ) -> Result<RgbImage, RenderCaptureError> {
        self.ensure_target(conn, output_width, output_height)?;
        self.ensure_source(conn, capture_source, source_width, source_height)?;
        // A root snapshot copies the shared area into the staging pixmap, so
        // its own origin is already zero; only the overlay Picture, which
        // wraps the whole root, needs the offset folded into the transform.
        let transform_origin = match capture_source {
            RenderCaptureSource::RootSnapshot => (0, 0),
            RenderCaptureSource::Overlay(_) => origin,
        };
        let dimensions = (
            transform_origin,
            source_width,
            source_height,
            output_width,
            output_height,
        );
        let source = self
            .source
            .as_mut()
            .ok_or_else(|| invalid_data("XRender source picture was not created"))?;
        if source.transform != Some(dimensions) {
            render::set_picture_transform(
                conn,
                source.picture,
                scale_transform(
                    transform_origin,
                    source_width,
                    source_height,
                    output_width,
                    output_height,
                )?,
            )?
            .check()?;
            source.transform = Some(dimensions);
        }
        let copy_source = match source.backing {
            RenderSourceBacking::Overlay { .. } => None,
            RenderSourceBacking::RootSnapshot { pixmap, gc, .. } => Some((pixmap, gc)),
        };
        let source_picture = source.picture;
        let target = self
            .target
            .as_ref()
            .ok_or_else(|| invalid_data("XRender target picture was not created"))?;
        let copy = match copy_source {
            Some((pixmap, gc)) => Some(conn.copy_area(
                self.root,
                pixmap,
                gc,
                origin.0,
                origin.1,
                0,
                0,
                source_width,
                source_height,
            )?),
            None => None,
        };
        let composite = match render::composite(
            conn,
            PictOp::SRC,
            source_picture,
            x11rb::NONE,
            target.picture,
            0,
            0,
            0,
            0,
            0,
            0,
            output_width,
            output_height,
        ) {
            Ok(cookie) => cookie,
            Err(error) => {
                if let Some(cookie) = copy {
                    let _ = cookie.check();
                }
                return Err(RenderCaptureError::Request(error.into()));
            }
        };
        let image = readback.capture_rgb(
            conn,
            target.pixmap,
            (0, 0),
            (output_width, output_height),
            ReadbackLayout::Known {
                expected_depth: self.root_depth,
                layout: self.root_layout,
                standard_bgrx_visual: self.root_standard_bgrx_visual,
            },
            buffers,
            metrics,
        );
        // The small ShmGetImage/core GetImage reply is an ordering barrier for
        // both queued requests. Consume both VoidCookies afterwards: precise
        // CopyArea/Render errors are retained without a steady-state RTT, and
        // a stale target is never published if either request was rejected.
        let copy_result: RemoteResult<()> = copy
            .map(|cookie| cookie.check().map_err(Into::into))
            .unwrap_or(Ok(()));
        let composite_result = composite.check().map_err(Into::into);
        let image = resolve_render_readback(image, copy_result, composite_result)?;
        if self.reported_dimensions != Some(dimensions) {
            let area = if origin == (0, 0) {
                String::new()
            } else {
                format!(" from +{}+{}", origin.0, origin.1)
            };
            eprintln!(
                "jwm-remote: XRender downscale {source_width}x{source_height}{area} -> {output_width}x{output_height}"
            );
            self.reported_dimensions = Some(dimensions);
        }
        Ok(image)
    }

    fn ensure_source(
        &mut self,
        conn: &RustConnection,
        source: RenderCaptureSource,
        width: u16,
        height: u16,
    ) -> RemoteResult<()> {
        match source {
            RenderCaptureSource::Overlay(drawable) => self.ensure_overlay_source(conn, drawable),
            RenderCaptureSource::RootSnapshot => self.ensure_root_snapshot(conn, width, height),
        }
    }

    fn ensure_overlay_source(
        &mut self,
        conn: &RustConnection,
        drawable: Window,
    ) -> RemoteResult<()> {
        if drawable == self.root {
            return Err(invalid_data(
                "the X11 root window must be copied into a staging pixmap before XRender",
            )
            .into());
        }
        if self.source.as_ref().is_some_and(|source| {
            matches!(
                source.backing,
                RenderSourceBacking::Overlay {
                    drawable: current
                } if current == drawable
            )
        }) {
            return Ok(());
        }
        let visual = conn.get_window_attributes(drawable)?.reply()?.visual;
        let format = self
            .visual_formats
            .iter()
            .find_map(|(candidate, format)| (*candidate == visual).then_some(*format))
            .ok_or_else(|| invalid_data("XRender has no format for the capture visual"))?;
        let picture = conn.generate_id()?;
        let create = render::create_picture(
            conn,
            picture,
            drawable,
            format,
            &CreatePictureAux::new().repeat(Repeat::PAD),
        )?
        .check();
        if let Err(error) = create {
            return Err(error.into());
        }
        let filter = match render::set_picture_filter(conn, picture, b"bilinear", &[]) {
            Ok(cookie) => cookie,
            Err(error) => {
                free_picture_checked(conn, picture);
                return Err(error.into());
            }
        };
        if let Err(error) = filter.check() {
            free_picture_checked(conn, picture);
            return Err(error.into());
        }

        let old = self.source.replace(RenderSource {
            backing: RenderSourceBacking::Overlay { drawable },
            picture,
            transform: None,
        });
        if let Some(old) = old {
            release_render_source(conn, old);
        }
        Ok(())
    }

    fn ensure_root_snapshot(
        &mut self,
        conn: &RustConnection,
        width: u16,
        height: u16,
    ) -> RemoteResult<()> {
        if self.source.as_ref().is_some_and(|source| {
            matches!(
                source.backing,
                RenderSourceBacking::RootSnapshot {
                    width: current_width,
                    height: current_height,
                    ..
                } if (current_width, current_height) == (width, height)
            )
        }) {
            return Ok(());
        }
        let bytes = root_staging_bytes(width, height, self.root_pixmap_format)
            .ok_or_else(|| invalid_data("XRender root staging pixmap exceeds the 64 MiB limit"))?;

        // Preserve the old usable source transactionally whenever doing so
        // stays inside the hard staging budget. A resize whose two pixmaps
        // would exceed 64 MiB first releases the obsolete snapshot; failure
        // then cleanly takes the existing same-frame CPU fallback.
        let old_root_bytes = self
            .source
            .as_ref()
            .and_then(|source| match source.backing {
                RenderSourceBacking::RootSnapshot { bytes, .. } => Some(bytes),
                RenderSourceBacking::Overlay { .. } => None,
            });
        if root_staging_replacement(old_root_bytes, bytes) == RootStagingReplacement::ReleaseOld
            && let Some(old) = self.source.take()
        {
            release_render_source(conn, old);
        }

        let picture = conn.generate_id()?;
        let (pixmap, gc) =
            snapshot::create_copy_pixmap(conn, self.root, self.root_depth, (width, height))?;
        let create_picture = match render::create_picture(
            conn,
            picture,
            pixmap,
            self.root_format,
            &CreatePictureAux::new().repeat(Repeat::PAD),
        ) {
            Ok(cookie) => cookie,
            Err(error) => {
                free_gc_and_pixmap_checked(conn, gc, pixmap);
                return Err(error.into());
            }
        };
        if let Err(error) = create_picture.check() {
            free_gc_and_pixmap_checked(conn, gc, pixmap);
            return Err(error.into());
        }
        let filter = match render::set_picture_filter(conn, picture, b"bilinear", &[]) {
            Ok(cookie) => cookie,
            Err(error) => {
                release_root_snapshot_ids(conn, picture, gc, pixmap);
                return Err(error.into());
            }
        };
        if let Err(error) = filter.check() {
            release_root_snapshot_ids(conn, picture, gc, pixmap);
            return Err(error.into());
        }

        let old = self.source.replace(RenderSource {
            backing: RenderSourceBacking::RootSnapshot {
                pixmap,
                gc,
                width,
                height,
                bytes,
            },
            picture,
            transform: None,
        });
        if let Some(old) = old {
            release_render_source(conn, old);
        }
        Ok(())
    }

    fn ensure_target(
        &mut self,
        conn: &RustConnection,
        width: u16,
        height: u16,
    ) -> RemoteResult<()> {
        if self
            .target
            .as_ref()
            .is_some_and(|target| target.width == width && target.height == height)
        {
            return Ok(());
        }

        let pixmap = conn.generate_id()?;
        let picture = conn.generate_id()?;
        conn.create_pixmap(self.root_depth, pixmap, self.root, width, height)?
            .check()?;
        let create = match render::create_picture(
            conn,
            picture,
            pixmap,
            self.root_format,
            &CreatePictureAux::new(),
        ) {
            Ok(cookie) => cookie.check(),
            Err(error) => {
                free_pixmap_checked(conn, pixmap);
                return Err(error.into());
            }
        };
        if let Err(error) = create {
            free_pixmap_checked(conn, pixmap);
            return Err(error.into());
        }

        let old = self.target.replace(RenderTarget {
            pixmap,
            picture,
            width,
            height,
        });
        if let Some(old) = old {
            release_render_target(conn, old);
        }
        Ok(())
    }

    fn release_source(&mut self, conn: &RustConnection) {
        if let Some(source) = self.source.take() {
            release_render_source(conn, source);
        }
    }

    fn release(&mut self, conn: &RustConnection) {
        self.release_source(conn);
        if let Some(target) = self.target.take() {
            release_render_target(conn, target);
        }
    }
}

fn release_render_source(conn: &RustConnection, source: RenderSource) {
    match source.backing {
        RenderSourceBacking::Overlay { .. } => free_picture_checked(conn, source.picture),
        RenderSourceBacking::RootSnapshot { pixmap, gc, .. } => {
            release_root_snapshot_ids(conn, source.picture, gc, pixmap);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootSnapshotResource {
    Picture(Picture),
    Gc(Gcontext),
    Pixmap(Pixmap),
}

fn root_snapshot_release_plan(
    picture: Option<Picture>,
    gc: Option<Gcontext>,
    pixmap: Option<Pixmap>,
) -> [Option<RootSnapshotResource>; 3] {
    [
        picture.map(RootSnapshotResource::Picture),
        gc.map(RootSnapshotResource::Gc),
        pixmap.map(RootSnapshotResource::Pixmap),
    ]
}

fn release_root_snapshot_resources(
    conn: &RustConnection,
    resources: [Option<RootSnapshotResource>; 3],
) {
    let cookies = resources.map(|resource| {
        resource.and_then(|resource| match resource {
            RootSnapshotResource::Picture(picture) => render::free_picture(conn, picture).ok(),
            RootSnapshotResource::Gc(gc) => conn.free_gc(gc).ok(),
            RootSnapshotResource::Pixmap(pixmap) => conn.free_pixmap(pixmap).ok(),
        })
    });
    for cookie in cookies.into_iter().flatten() {
        let _ = cookie.check();
    }
}

fn release_root_snapshot_ids(
    conn: &RustConnection,
    picture: Picture,
    gc: Gcontext,
    pixmap: Pixmap,
) {
    // Queue the reverse-order destruction first. Checking the earliest cookie
    // then uses the later queued requests as part of the same synchronization,
    // and every cookie is consumed before the next event drain.
    release_root_snapshot_resources(
        conn,
        root_snapshot_release_plan(Some(picture), Some(gc), Some(pixmap)),
    );
}

fn release_render_target(conn: &RustConnection, target: RenderTarget) {
    let picture_cookie = render::free_picture(conn, target.picture).ok();
    let pixmap_cookie = conn.free_pixmap(target.pixmap).ok();
    if let Some(cookie) = picture_cookie {
        let _ = cookie.check();
    }
    if let Some(cookie) = pixmap_cookie {
        let _ = cookie.check();
    }
}

fn free_picture_checked(conn: &RustConnection, picture: Picture) {
    if let Ok(cookie) = render::free_picture(conn, picture) {
        let _ = cookie.check();
    }
}

fn free_pixmap_checked(conn: &RustConnection, pixmap: Pixmap) {
    if let Ok(cookie) = conn.free_pixmap(pixmap) {
        let _ = cookie.check();
    }
}

fn free_gc_and_pixmap_checked(conn: &RustConnection, gc: Gcontext, pixmap: Pixmap) {
    release_root_snapshot_resources(
        conn,
        root_snapshot_release_plan(None, Some(gc), Some(pixmap)),
    );
}

fn scale_transform(
    origin: (i16, i16),
    source_width: u16,
    source_height: u16,
    output_width: u16,
    output_height: u16,
) -> RemoteResult<Transform> {
    fn fixed_offset(value: i16) -> RemoteResult<i32> {
        i32::from(value)
            .checked_shl(16)
            .ok_or_else(|| invalid_data("XRender source origin exceeds 16.16 range").into())
    }

    fn fixed_ratio(source: u16, output: u16) -> RemoteResult<i32> {
        if output == 0 {
            return Err(invalid_data("XRender output dimension is zero").into());
        }
        let denominator = i64::from(output);
        let fixed = ((i64::from(source) << 16) + denominator / 2) / denominator;
        i32::try_from(fixed)
            .map_err(|_| invalid_data("XRender scale transform exceeds 16.16 range").into())
    }

    // The matrix maps destination coordinates back into the source, so the
    // shared area's origin is simply the translation column.
    Ok(Transform {
        matrix11: fixed_ratio(source_width, output_width)?,
        matrix12: 0,
        matrix13: fixed_offset(origin.0)?,
        matrix21: 0,
        matrix22: fixed_ratio(source_height, output_height)?,
        matrix23: fixed_offset(origin.1)?,
        matrix31: 0,
        matrix32: 0,
        matrix33: 1 << 16,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadbackDecoder {
    Bgrx32,
    Generic,
}

fn is_standard_bgrx_visual(visual: Visualtype) -> bool {
    // The masks define packed pixel channels. bits_per_rgb_value describes intensity precision.
    visual.class == VisualClass::TRUE_COLOR
        && visual.red_mask == 0x00ff_0000
        && visual.green_mask == 0x0000_ff00
        && visual.blue_mask == 0x0000_00ff
}

fn select_readback_decoder(ximage: &XImage<'_>, standard_bgrx_visual: bool) -> ReadbackDecoder {
    if standard_bgrx_visual
        && ximage.depth() == 24
        && ximage.bits_per_pixel() == BitsPerPixel::B32
        && ximage.scanline_pad() == ScanlinePad::Pad32
        && ximage.byte_order() == ImageOrder::LsbFirst
    {
        ReadbackDecoder::Bgrx32
    } else {
        ReadbackDecoder::Generic
    }
}

/// Two spare allocations suffice for full-resolution readback plus scaled
/// output. Images in flight are never aliased by this pool; recycling consumes
/// ownership, and old geometry cannot grow the pool without bound.
#[derive(Clone, Default)]
pub(crate) struct CaptureImageRecycler {
    spare: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl CaptureImageRecycler {
    pub(super) fn take(&mut self, width: u16, height: u16) -> RemoteResult<Vec<u8>> {
        let bytes = usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|pixels| pixels.checked_mul(3))
            .ok_or_else(|| invalid_data("X11 capture buffer size overflow"))?;
        // Hold the lock only while moving a Vec, never while allocating or
        // decoding pixels. A poisoned recycler merely loses the optimization.
        let mut buffer = if let Ok(mut spare) = self.spare.lock() {
            match spare.iter().position(|buffer| buffer.len() == bytes) {
                Some(index) => spare.swap_remove(index),
                None => spare.pop().unwrap_or_default(),
            }
        } else {
            Vec::new()
        };
        if bytes > buffer.len() {
            buffer
                .try_reserve_exact(bytes - buffer.len())
                .map_err(|_| invalid_data("could not allocate the X11 capture buffer"))?;
        }
        buffer.resize(bytes, 0);
        Ok(buffer)
    }

    #[cfg(test)]
    pub(crate) fn cached_images(&self) -> usize {
        self.spare.lock().unwrap().len()
    }

    /// Only exclusively owned, no-longer-read images may be returned.
    pub(crate) fn recycle_image(&self, image: RgbImage) {
        let mut bytes = image.into_raw();
        if let Ok(mut spare) = self.spare.lock()
            && spare.len() < 2
        {
            spare.push(std::mem::take(&mut bytes));
        }
        // Excess storage is freed outside the mutex.
    }
}

#[cfg(test)]
fn decode_ximage(
    ximage: &XImage<'_>,
    width: u16,
    height: u16,
    layout: PixelLayout,
    standard_bgrx_visual: bool,
) -> RemoteResult<RgbImage> {
    decode_ximage_reusing(
        ximage,
        width,
        height,
        layout,
        standard_bgrx_visual,
        &mut CaptureImageRecycler::default(),
    )
}

#[cfg(test)]
fn decode_bgrx32_rows(
    source: &[u8],
    width: u16,
    height: u16,
    stride: usize,
) -> RemoteResult<RgbImage> {
    decode_bgrx32_rows_reusing(
        source,
        width,
        height,
        stride,
        &mut CaptureImageRecycler::default(),
    )
}

#[cfg(test)]
fn decode_ximage_generic(
    ximage: &XImage<'_>,
    width: u16,
    height: u16,
    layout: PixelLayout,
) -> RemoteResult<RgbImage> {
    decode_ximage_generic_reusing(
        ximage,
        width,
        height,
        layout,
        &mut CaptureImageRecycler::default(),
    )
}

pub(crate) fn decode_ximage_reusing(
    ximage: &XImage<'_>,
    width: u16,
    height: u16,
    layout: PixelLayout,
    standard_bgrx_visual: bool,
    buffers: &mut CaptureImageRecycler,
) -> RemoteResult<RgbImage> {
    if width == 0 || height == 0 {
        return Err(invalid_data("X11 capture dimensions must be nonzero").into());
    }
    if (ximage.width(), ximage.height()) != (width, height) {
        return Err(invalid_data(format!(
            "X11 capture image geometry changed from {width}x{height} to {}x{}",
            ximage.width(),
            ximage.height()
        ))
        .into());
    }
    if select_readback_decoder(ximage, standard_bgrx_visual) == ReadbackDecoder::Bgrx32 {
        let stride = native_scanline_stride(width, ximage.bits_per_pixel(), ximage.scanline_pad())?;
        return decode_bgrx32_rows_reusing(ximage.data(), width, height, stride, buffers);
    }
    decode_ximage_generic_reusing(ximage, width, height, layout, buffers)
}

fn native_scanline_stride(
    width: u16,
    bits_per_pixel: BitsPerPixel,
    scanline_pad: ScanlinePad,
) -> RemoteResult<usize> {
    let bits_per_pixel = usize::from(bits_per_pixel);
    let scanline_pad = usize::from(scanline_pad);
    let row_bits = usize::from(width)
        .checked_mul(bits_per_pixel)
        .ok_or_else(|| invalid_data("X11 capture scanline size overflow"))?;
    let padded_units = row_bits
        .checked_add(scanline_pad - 1)
        .ok_or_else(|| invalid_data("X11 capture scanline padding overflow"))?
        / scanline_pad;
    let padded_bits = padded_units
        .checked_mul(scanline_pad)
        .ok_or_else(|| invalid_data("X11 capture padded scanline size overflow"))?;
    Ok(padded_bits / 8)
}

pub(super) fn decode_bgrx32_rows_reusing(
    source: &[u8],
    width: u16,
    height: u16,
    stride: usize,
    buffers: &mut CaptureImageRecycler,
) -> RemoteResult<RgbImage> {
    if width == 0 || height == 0 {
        return Err(invalid_data("X11 capture dimensions must be nonzero").into());
    }
    let source_row_bytes = usize::from(width)
        .checked_mul(4)
        .ok_or_else(|| invalid_data("X11 BGRX scanline size overflow"))?;
    if stride < source_row_bytes {
        return Err(invalid_data(format!(
            "X11 BGRX stride is too short: {stride} < {source_row_bytes}"
        ))
        .into());
    }
    let source_bytes = stride
        .checked_mul(usize::from(height))
        .ok_or_else(|| invalid_data("X11 BGRX image size overflow"))?;
    if source.len() < source_bytes {
        return Err(invalid_data(format!(
            "X11 BGRX image is truncated: {} < {source_bytes}",
            source.len()
        ))
        .into());
    }
    let rgb_row_bytes = usize::from(width)
        .checked_mul(3)
        .ok_or_else(|| invalid_data("X11 RGB scanline size overflow"))?;
    let mut rgb = buffers.take(width, height)?;

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if std::arch::is_x86_feature_detected!("ssse3") {
        // SAFETY: the runtime check provides SSSE3. Both full image bounds and
        // row strides were validated above, and the routine stores exactly RGB.
        unsafe { convert_bgrx32_ssse3(source, &mut rgb, source_row_bytes, stride, rgb_row_bytes) };
    } else {
        convert_bgrx32_scalar(source, &mut rgb, source_row_bytes, stride, rgb_row_bytes);
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    convert_bgrx32_scalar(source, &mut rgb, source_row_bytes, stride, rgb_row_bytes);

    RgbImage::from_raw(u32::from(width), u32::from(height), rgb)
        .ok_or_else(|| invalid_data("X11 capture returned an invalid pixel buffer").into())
}

fn convert_bgrx32_scalar(
    source: &[u8],
    rgb: &mut [u8],
    source_row_bytes: usize,
    stride: usize,
    rgb_row_bytes: usize,
) {
    for (row, rgb_row) in rgb.chunks_exact_mut(rgb_row_bytes).enumerate() {
        let source_start = row * stride;
        let source_row = &source[source_start..source_start + source_row_bytes];
        for (pixel, output) in source_row.chunks_exact(4).zip(rgb_row.chunks_exact_mut(3)) {
            output.copy_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "ssse3")]
unsafe fn convert_bgrx32_ssse3(
    source: &[u8],
    rgb: &mut [u8],
    source_row_bytes: usize,
    stride: usize,
    rgb_row_bytes: usize,
) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let shuffle = _mm_setr_epi8(2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1);
    for (row, rgb_row) in rgb.chunks_exact_mut(rgb_row_bytes).enumerate() {
        let source_start = row * stride;
        let source_row = &source[source_start..source_start + source_row_bytes];
        let mut pixels = source_row.chunks_exact(16);
        let mut output = rgb_row.chunks_exact_mut(12);
        for (pixels, output) in pixels.by_ref().zip(output.by_ref()) {
            // SAFETY: each source chunk contains 16 readable bytes. The two
            // unaligned stores cover 8 + 4 bytes, exactly the destination chunk.
            unsafe {
                let packed = _mm_shuffle_epi8(_mm_loadu_si128(pixels.as_ptr().cast()), shuffle);
                _mm_storel_epi64(output.as_mut_ptr().cast(), packed);
                ptr::write_unaligned(
                    output.as_mut_ptr().add(8).cast::<i32>(),
                    _mm_cvtsi128_si32(_mm_srli_si128::<8>(packed)),
                );
            }
        }
        for (pixel, output) in pixels
            .remainder()
            .chunks_exact(4)
            .zip(output.into_remainder().chunks_exact_mut(3))
        {
            output.copy_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
    }
}

fn decode_ximage_generic_reusing(
    ximage: &XImage<'_>,
    width: u16,
    height: u16,
    layout: PixelLayout,
    buffers: &mut CaptureImageRecycler,
) -> RemoteResult<RgbImage> {
    let mut rgb = buffers.take(width, height)?;
    rgb.clear();
    for y in 0..height {
        for x in 0..width {
            let (red, green, blue) = layout.decode(ximage.get_pixel(x, y));
            rgb.extend_from_slice(&[(red >> 8) as u8, (green >> 8) as u8, (blue >> 8) as u8]);
        }
    }
    RgbImage::from_raw(u32::from(width), u32::from(height), rgb)
        .ok_or_else(|| invalid_data("X11 capture returned an invalid pixel buffer").into())
}

fn acquire_overlay(conn: &RustConnection, root: Window) -> RemoteResult<Window> {
    Ok(composite::get_overlay_window(conn, root)?
        .reply()?
        .overlay_win)
}

fn compositor_selection(conn: &RustConnection, screen_num: usize) -> RemoteResult<Atom> {
    let selection = format!("_NET_WM_CM_S{screen_num}");
    Ok(conn.intern_atom(false, selection.as_bytes())?.reply()?.atom)
}

fn query_composite_overlay(conn: &RustConnection) -> RemoteResult<()> {
    let version =
        composite::query_version(conn, COMPOSITE_CLIENT_VERSION.0, COMPOSITE_CLIENT_VERSION.1)?
            .reply()?;
    if (version.major_version, version.minor_version) < COMPOSITE_OVERLAY_VERSION {
        return Err(invalid_data(format!(
            "X Composite {}.{} is too old; overlay capture requires {}.{}",
            version.major_version,
            version.minor_version,
            COMPOSITE_OVERLAY_VERSION.0,
            COMPOSITE_OVERLAY_VERSION.1
        ))
        .into());
    }
    Ok(())
}

fn query_xfixes(conn: &RustConnection) -> RemoteResult<()> {
    let version =
        xfixes::query_version(conn, XFIXES_CLIENT_VERSION.0, XFIXES_CLIENT_VERSION.1)?.reply()?;
    if !supports_xfixes_capture(version.major_version, version.minor_version) {
        return Err(invalid_data(format!(
            "XFixes {}.{} is too old; cursor and selection notifications require 1.0",
            version.major_version, version.minor_version
        ))
        .into());
    }
    Ok(())
}

fn supports_xfixes_capture(major: u32, minor: u32) -> bool {
    (major, minor) >= (1, 0)
}

fn select_cursor_events(conn: &RustConnection, root: Window) -> bool {
    let result: RemoteResult<()> = (|| {
        xfixes::select_cursor_input(conn, root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)?
            .check()?;
        Ok(())
    })();
    match result {
        Ok(()) => true,
        Err(error) => {
            eprintln!(
                "remote: XFixes cursor notifications unavailable ({error}); polling cursor images"
            );
            false
        }
    }
}

fn select_compositor_events(conn: &RustConnection, root: Window, selection: Atom) -> bool {
    let mask = xfixes::SelectionEventMask::SET_SELECTION_OWNER
        | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
        | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE;
    let result: RemoteResult<()> = (|| {
        xfixes::select_selection_input(conn, root, selection, mask)?.check()?;
        Ok(())
    })();
    match result {
        Ok(()) => true,
        Err(error) => {
            eprintln!(
                "remote: XFixes compositor-owner notifications unavailable ({error}); polling the owner"
            );
            false
        }
    }
}

fn select_geometry_events(conn: &RustConnection, root: Window) -> bool {
    let core_result: RemoteResult<()> = (|| {
        let attributes = conn.get_window_attributes(root)?.reply()?;
        let mask = attributes.your_event_mask | EventMask::STRUCTURE_NOTIFY;
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(mask))?
            .check()?;
        Ok(())
    })();

    let randr_result: RemoteResult<bool> = (|| {
        if conn
            .extension_information(randr::X11_EXTENSION_NAME)?
            .is_none()
        {
            return Ok(false);
        }
        // RandR requires QueryVersion before every other extension request.
        let version =
            randr::query_version(conn, RANDR_CLIENT_VERSION.0, RANDR_CLIENT_VERSION.1)?.reply()?;
        if version.major_version < 1 {
            return Err(invalid_data(format!(
                "RandR {}.{} lacks screen-change notifications",
                version.major_version, version.minor_version
            ))
            .into());
        }
        randr::select_input(conn, root, randr::NotifyMask::SCREEN_CHANGE)?.check()?;
        Ok(true)
    })();

    let core_ready = core_result.is_ok();
    let randr_ready = matches!(randr_result, Ok(true));
    if !core_ready && !randr_ready {
        let core_error = core_result
            .err()
            .map_or_else(|| "unavailable".to_owned(), |error| error.to_string());
        let randr_error = match randr_result {
            Ok(false) => "extension unavailable".to_owned(),
            Ok(true) => unreachable!(),
            Err(error) => error.to_string(),
        };
        eprintln!(
            "remote: root geometry notifications unavailable (core: {core_error}; RandR: {randr_error}); polling geometry"
        );
    }
    core_ready || randr_ready
}

fn install_capture_inhibitor(conn: &RustConnection, root: Window) -> RemoteResult<(Atom, Window)> {
    let atom = conn.intern_atom(false, REMOTE_CAPTURE_OWNER)?.reply()?.atom;
    let owner = conn.generate_id()?;
    conn.grab_server()?.check()?;
    let mut created = false;
    let result = (|| -> RemoteResult<()> {
        let existing = conn
            .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)?
            .reply()?
            .value32()
            .and_then(|mut values| values.next())
            .filter(|owner| *owner != x11rb::NONE);
        if let Some(existing) = existing {
            let live = match conn.get_window_attributes(existing) {
                Ok(cookie) => cookie.reply().is_ok(),
                Err(error) => return Err(error.into()),
            };
            if live {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "another jwm-remote host already captures this X11 screen",
                )
                .into());
            }
        }
        conn.create_window(
            0,
            owner,
            root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        created = true;
        conn.change_property32(PropMode::REPLACE, root, atom, AtomEnum::WINDOW, &[owner])?
            .check()?;
        conn.flush()?;
        Ok(())
    })();
    let ungrab_result: RemoteResult<()> = (|| {
        conn.ungrab_server()?.check()?;
        conn.flush()?;
        Ok(())
    })();
    if let Err(error) = result {
        if created {
            let _ = conn.destroy_window(owner);
        }
        let _ = conn.flush();
        return Err(error);
    }
    if let Err(error) = ungrab_result {
        let _ = conn.destroy_window(owner);
        let _ = conn.flush();
        return Err(error);
    }
    Ok((atom, owner))
}

fn release_capture_inhibitor(conn: &RustConnection, root: Window, atom: Atom, owner: Window) {
    if let Ok(cookie) = conn.get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        && let Ok(reply) = cookie.reply()
        && reply.value32().and_then(|mut values| values.next()) == Some(owner)
        && let Ok(cookie) = conn.delete_property(root, atom)
    {
        let _ = cookie.check();
    }
    if let Ok(cookie) = conn.destroy_window(owner) {
        let _ = cookie.check();
    }
    let _ = conn.sync();
}

/// Exclude JWM desktop capture while a separate terminal invitation is on
/// screen. Reserve the existing X11 owner without collecting any pixels.
pub struct CaptureReservation {
    conn: RustConnection,
    root: Window,
    atom: Atom,
    owner: Window,
}

impl CaptureReservation {
    pub fn acquire() -> RemoteResult<Self> {
        let (conn, screen) = open_display(None)?;
        let root = conn.setup().roots[screen].root;
        let (atom, owner) = install_capture_inhibitor(&conn, root)?;
        Ok(Self {
            conn,
            root,
            atom,
            owner,
        })
    }
}

impl Drop for CaptureReservation {
    fn drop(&mut self) {
        release_capture_inhibitor(&self.conn, self.root, self.atom, self.owner);
    }
}

fn scale_length(value: u16, output: u32, source: u16) -> u32 {
    ((u64::from(value) * u64::from(output) + u64::from(source) / 2) / u64::from(source)).max(1)
        as u32
}

fn scale_coordinate(value: i32, output: u32, source: u16) -> i32 {
    let numerator = i64::from(value) * i64::from(output);
    let half = i64::from(source) / 2;
    let rounded = if numerator >= 0 {
        (numerator + half) / i64::from(source)
    } else {
        (numerator - half) / i64::from(source)
    };
    rounded.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        if let Some(regions) = self.damage_regions.take() {
            regions.release(&self.conn);
        }
        self.release_overlay_cleanup();
        self.release_render_scaler();
        self.readback.release(&self.conn);
        release_capture_inhibitor(
            &self.conn,
            self.root,
            self.inhibitor_atom,
            self.inhibitor_window,
        );
    }
}

fn find_visual(screen: &Screen, visual_id: u32) -> Option<Visualtype> {
    screen
        .allowed_depths
        .iter()
        .flat_map(|depth| depth.visuals.iter())
        .find(|visual| visual.visual_id == visual_id)
        .copied()
}

#[must_use]
/// A sub-rectangle of the X root to share.
///
/// The X root spans every monitor, so on a dual 1920x1080 desk it is
/// 3840x1080 and an explicit `--max-width 1280` delivers each monitor at
/// 640x360. Sharing one monitor is what makes that legible again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureRegion {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

/// What the operator asked to share.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CaptureArea {
    /// The whole root, spanning every monitor.
    #[default]
    Root,
    /// One RandR monitor, re-resolved by name whenever the layout changes.
    Monitor(String),
    /// A fixed rectangle in root coordinates.
    Region(CaptureRegion),
    /// A host-authorized instance, captured only by WindowCapture.
    Window(u32),
}

/// Resolve what the operator asked to share into a rectangle.
///
/// Monitors are looked up by name on every call rather than remembered as a
/// rectangle, so unplugging or rearranging displays moves the shared area with
/// them instead of leaving it pointing at whatever is now in those pixels.
pub(super) fn resolve_capture_area(
    conn: &RustConnection,
    root: Window,
    area: &CaptureArea,
    root_width: u16,
    root_height: u16,
) -> RemoteResult<Option<CaptureRegion>> {
    let region = match area {
        CaptureArea::Window(_) => {
            return Err(
                invalid_data("window grants require the isolated window capture backend").into(),
            );
        }
        CaptureArea::Root => return Ok(None),
        CaptureArea::Region(region) => *region,
        CaptureArea::Monitor(name) => {
            let monitors = randr::get_monitors(conn, root, true)?.reply()?;
            let mut available = Vec::new();
            let mut found = None;
            for monitor in monitors.monitors {
                let label = conn.get_atom_name(monitor.name)?.reply()?;
                let label = String::from_utf8_lossy(&label.name).into_owned();
                if label.eq_ignore_ascii_case(name) {
                    found = Some(CaptureRegion {
                        x: monitor.x,
                        y: monitor.y,
                        width: monitor.width,
                        height: monitor.height,
                    });
                }
                available.push(label);
            }
            found.ok_or_else(|| {
                invalid_data(format!(
                    "no RandR monitor named {name:?}; this display has: {}",
                    available.join(", ")
                ))
            })?
        }
    };
    clip_region_to_root(region, root_width, root_height)
        .ok_or_else(|| {
            invalid_data(format!(
                "the requested capture area lies outside the {root_width}x{root_height} root"
            ))
            .into()
        })
        .map(Some)
}

/// Keep cropped capture dimensions distinct from the root used to validate
/// topology/readback races. Recovery must never substitute the whole root.
fn scoped_dimensions(region: Option<CaptureRegion>, root: (u16, u16)) -> (u16, u16) {
    region.map_or(root, |region| (region.width, region.height))
}

/// Existing frame/input coordinates cannot safely be reinterpreted in place.
/// Startup has no previous region; subsequent scoped changes fail closed.
fn validate_scope_transition(
    previous: Option<CaptureRegion>,
    next: Option<CaptureRegion>,
) -> RemoteResult<()> {
    if previous.is_some() && previous != next {
        return Err(invalid_data(
            "selected capture area changed; reconnect to verify the shared area and input mapping",
        )
        .into());
    }
    Ok(())
}

/// Move a root-absolute cursor position into shared-area coordinates.
///
/// A cursor outside the shared area lands at a negative or out-of-range
/// coordinate, which the compositing step already clips away.
fn translate_cursor(position: Option<(i32, i32)>, origin: (i16, i16)) -> Option<(i32, i32)> {
    position.map(|(x, y)| (x - i32::from(origin.0), y - i32::from(origin.1)))
}

/// Open `display` (or `$DISPLAY`), naming the display in any error.
///
/// x11rb reports a missing server as a bare `Connection refused`, which in a
/// host log reads like a network failure rather than a display problem.
pub(crate) fn open_display(display: Option<&str>) -> RemoteResult<(RustConnection, usize)> {
    xbar_core::x11_connection::connect(display).map_err(|error| {
        let name = display
            .map(str::to_owned)
            .or_else(|| std::env::var("DISPLAY").ok())
            .unwrap_or_default();
        io::Error::other(format!("cannot open X11 display {name:?}: {error}")).into()
    })
}

/// A snapshot for the host's local sharing controls. Never accept names or
/// coordinates from the network to construct grants.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ActiveMonitor {
    pub name: String,
    pub origin: (i16, i16),
    pub size: (u16, u16),
    pub primary: bool,
}

pub fn active_monitors(display: Option<&str>) -> RemoteResult<Vec<ActiveMonitor>> {
    let (conn, screen) = open_display(display)?;
    let root = conn.setup().roots[screen].root;
    list_active_monitors(&conn, root)
}

fn list_active_monitors(conn: &RustConnection, root: Window) -> RemoteResult<Vec<ActiveMonitor>> {
    let mut result = Vec::new();
    for monitor in randr::get_monitors(conn, root, true)?.reply()?.monitors {
        if monitor.width == 0 || monitor.height == 0 {
            continue;
        }
        let name = String::from_utf8(conn.get_atom_name(monitor.name)?.reply()?.name)?;
        if name.is_empty()
            || name.len() > super::source_wire::MAX_SOURCE_LABEL_LEN
            || name.chars().any(char::is_control)
            || result
                .iter()
                .any(|other: &ActiveMonitor| other.name.eq_ignore_ascii_case(&name))
        {
            return Err(invalid_data("invalid or ambiguous RandR monitor name").into());
        }
        result.push(ActiveMonitor {
            name,
            origin: (monitor.x, monitor.y),
            size: (monitor.width, monitor.height),
            primary: monitor.primary,
        });
    }
    result.sort_by_key(|monitor| !monitor.primary);
    if result.is_empty() {
        return Err(invalid_data("no active RandR monitors to share").into());
    }
    Ok(result)
}

/// Check the display and the requested area, before the host starts listening.
///
/// Capture is per-session, so without this a typo in `--monitor` -- or a
/// display the helper cannot open at all -- would print a healthy
/// "listening on ..." and only fail when somebody finally connected.
pub fn validate_capture_area(display: Option<&str>, area: &CaptureArea) -> RemoteResult<()> {
    let (conn, screen_num) = open_display(display)?;
    let root = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| invalid_data("X11 selected an unavailable screen"))?
        .root;
    let geometry = conn.get_geometry(root)?.reply()?;
    match resolve_capture_area(&conn, root, area, geometry.width, geometry.height)? {
        Some(region) => eprintln!(
            "jwm-remote: sharing {}x{} at +{}+{} of the {}x{} root",
            region.width, region.height, region.x, region.y, geometry.width, geometry.height
        ),
        None => eprintln!(
            "jwm-remote: sharing the whole {}x{} root",
            geometry.width, geometry.height
        ),
    }
    Ok(())
}

/// Clip `region` to a root of `root_width x root_height`.
///
/// Returns `None` when nothing of the region remains on screen, which is what
/// a monitor being unplugged looks like.
pub(super) fn clip_region_to_root(
    region: CaptureRegion,
    root_width: u16,
    root_height: u16,
) -> Option<CaptureRegion> {
    let left = i32::from(region.x).max(0);
    let top = i32::from(region.y).max(0);
    let right = (i32::from(region.x) + i32::from(region.width)).min(i32::from(root_width));
    let bottom = (i32::from(region.y) + i32::from(region.height)).min(i32::from(root_height));
    if right <= left || bottom <= top {
        return None;
    }
    Some(CaptureRegion {
        x: i16::try_from(left).ok()?,
        y: i16::try_from(top).ok()?,
        width: u16::try_from(right - left).ok()?,
        height: u16::try_from(bottom - top).ok()?,
    })
}

/// Fit `width x height` inside both bounds, preserving aspect and never
/// upscaling. A zero bound is unbounded.
///
/// Clamping width alone made one `--max-width` mean very different amounts of
/// work depending on how the monitors are arranged: a 3440x1440 side-by-side
/// root becomes 1280x535, while a 2560x2880 stacked root becomes 1280x1440 --
/// 2.7 times the pixels for the same flag. A portrait root is barely clamped
/// at all.
pub fn scaled_dimensions(width: u16, height: u16, max_width: u16, max_height: u16) -> (u16, u16) {
    if width == 0 || height == 0 {
        return (width, height);
    }
    let width_fits = max_width == 0 || width <= max_width;
    let height_fits = max_height == 0 || height <= max_height;
    if width_fits && height_fits {
        return (width, height);
    }
    // Whichever bound demands the smaller scale factor is the one that binds.
    // Comparing the two ratios by cross-multiplication keeps this exact.
    let bind_to_width = match (max_width == 0, max_height == 0) {
        (false, true) => true,
        (true, false) => false,
        (false, false) => {
            u32::from(max_width) * u32::from(height) <= u32::from(max_height) * u32::from(width)
        }
        // Both unbounded cannot reach here: it would have fitted above.
        (true, true) => return (width, height),
    };
    if bind_to_width {
        let scaled_height = (u32::from(height) * u32::from(max_width) / u32::from(width))
            .clamp(1, u32::from(u16::MAX)) as u16;
        (max_width, scaled_height)
    } else {
        let scaled_width = (u32::from(width) * u32::from(max_height) / u32::from(height))
            .clamp(1, u32::from(u16::MAX)) as u16;
        (scaled_width, max_height)
    }
}

/// Apply viewport and decode ceilings together. If the pixel budget binds,
/// search the original aspect ratio's longer axis with integer arithmetic.
/// This avoids floating-point rounding above the cap and double-rounding the
/// aspect ratio after an initial dimension clamp.
pub(crate) fn frame_dimensions(
    width: u16,
    height: u16,
    viewport_width: u16,
    viewport_height: u16,
    limits: FrameLimits,
) -> (u16, u16) {
    let max_width = if viewport_width == 0 {
        limits.max_width
    } else {
        viewport_width.min(limits.max_width)
    };
    let max_height = if viewport_height == 0 {
        limits.max_height
    } else {
        viewport_height.min(limits.max_height)
    };
    let bounded = scaled_dimensions(width, height, max_width, max_height);
    if u64::from(bounded.0) * u64::from(bounded.1) <= limits.max_pixels {
        return bounded;
    }
    let landscape = width >= height;
    let (long, short) = if landscape {
        (width, height)
    } else {
        (height, width)
    };
    let mut low = 1_u32;
    let mut high = u32::from(if landscape { bounded.0 } else { bounded.1 });
    let candidate = |axis: u32| {
        let other = (u32::from(short) * axis / u32::from(long)).max(1);
        (axis, other)
    };
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let (a, b) = candidate(mid);
        if u64::from(a) * u64::from(b) <= limits.max_pixels {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let (a, b) = candidate(low);
    if landscape {
        (a as u16, b as u16)
    } else {
        (b as u16, a as u16)
    }
}

fn validate_root_geometry(width: u16, height: u16) -> RemoteResult<()> {
    if width == 0 || height == 0 {
        return Err(invalid_data("X11 root has an empty geometry").into());
    }
    super::frame::validate_dimensions(width, height)
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn independent_cursor_requires_exactly_one_x_root() {
        assert!(
            super::cursor_plane_supported(1, true),
            "single-root multi-monitor is supported"
        );
        for roots in [0, 2, 3, usize::MAX] {
            assert!(!super::cursor_plane_supported(roots, true));
        }
        assert!(!super::cursor_plane_supported(1, false));
    }

    use super::*;
    use std::cell::Cell;

    #[cfg(any(
        feature = "backend-x11rb",
        feature = "backend-xcb",
        feature = "wayland-backends"
    ))]
    #[test]
    fn owned_x_direct_readback_policy_survives_viewport_limits_and_source_switch() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (scene, screen) = open_display(Some(x11.name())).unwrap();
        let root = scene.setup().roots[screen].root;
        let gc = scene.generate_id().unwrap();
        scene
            .create_gc(gc, root, &CreateGCAux::new().foreground(0x3768ac_u32))
            .unwrap()
            .check()
            .unwrap();
        scene
            .poly_fill_rectangle(
                root,
                gc,
                &[x11rb::protocol::xproto::Rectangle {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 48,
                }],
            )
            .unwrap()
            .check()
            .unwrap();
        for (policy, probe) in [
            (
                ScalingPolicy::Cpu,
                (|_: &RustConnection| false) as fn(&RustConnection) -> bool,
            ),
            (
                ScalingPolicy::Auto,
                (|_: &RustConnection| true) as fn(&RustConnection) -> bool,
            ),
        ] {
            let core = policy == ScalingPolicy::Cpu;
            for initial_width in [0, 32] {
                READBACK_REQUESTS.with(|c| c.set((0, 0, 0)));
                let region = CaptureRegion {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 48,
                };
                let mut capture = X11Capture::connect_with_driver_probe(
                    Some(x11.name()),
                    CaptureSource::Root,
                    initial_width,
                    CaptureArea::Region(region),
                    policy,
                    probe,
                )
                .unwrap();
                capture.cursor.disable();
                assert!(capture.take_capture_metrics().is_none());
                capture.enable_capture_metrics();
                for step in 0..4 {
                    match step {
                        1 => {
                            assert!(capture.set_encoded_bounds(24, 24));
                        }
                        2 => {
                            assert!(capture.set_frame_limits(FrameLimits {
                                max_width: 16,
                                max_height: 16,
                                max_pixels: 256
                            }));
                        }
                        3 => {
                            capture
                                .switch_area(CaptureArea::Region(CaptureRegion { x: 80, ..region }))
                                .unwrap();
                        }
                        _ => {}
                    }
                    assert!(!capture.gpu_scaling);
                    assert!(capture.render_scaler.is_none());
                    assert_ne!(capture.readback.shm.is_enabled(), core);
                    assert_ne!(capture.readback.uses_snapshot(), core);
                    let before = READBACK_REQUESTS.with(Cell::get);
                    let CaptureOutcome::Frame(frame) = capture.frame().unwrap() else {
                        panic!("fresh frame required");
                    };
                    assert_eq!((frame.source_width, frame.source_height), (64, 48));
                    let expected = if step == 3 {
                        [0, 0, 0]
                    } else {
                        [0x37, 0x68, 0xac]
                    };
                    assert!(frame.image.pixels().all(|pixel| pixel.0 == expected));
                    let metrics = capture.take_capture_metrics().unwrap();
                    assert!(metrics.monitor_geometry.is_none());
                    assert!(metrics.core_readback.is_some());
                    assert_ne!(metrics.shm_readback.is_some(), core);
                    assert!(metrics.pixel_conversion.is_some());
                    assert_eq!(
                        metrics.cpu_resize.is_some(),
                        frame.image.dimensions() != (64, 48)
                    );
                    let drained = capture.take_capture_metrics().unwrap();
                    assert!(drained.core_readback.is_none() && drained.shm_readback.is_none());
                    let after = READBACK_REQUESTS.with(Cell::get);
                    if core {
                        assert!(after.0 > before.0, "must issue core GetImage");
                        assert_eq!(
                            (after.1, after.2),
                            (0, 0),
                            "no SHM image or segment requests"
                        );
                    } else {
                        assert!(
                            after.0 > before.0,
                            "NVIDIA Auto verifies with core GetImage"
                        );
                        assert!(after.1 > before.1 && after.2 > 0);
                    }
                }
                if !core {
                    // Continuous disagreement must make progress, then resume
                    // verification instead of disabling it for the session.
                    capture.snapshot_disagreement_since =
                        Some(Instant::now() - SNAPSHOT_VERIFICATION_LIMIT);
                    let before = READBACK_REQUESTS.with(Cell::get);
                    assert!(matches!(capture.frame().unwrap(), CaptureOutcome::Frame(_)));
                    let after = READBACK_REQUESTS.with(Cell::get);
                    assert!(after.0 > before.0);
                    assert_eq!(after.1, before.1);
                    assert!(capture.snapshot_disagreement_since.is_none());
                    assert!(matches!(capture.frame().unwrap(), CaptureOutcome::Frame(_)));
                    let verified = READBACK_REQUESTS.with(Cell::get);
                    assert!(verified.0 > after.0 && verified.1 > after.1);
                }
            }
        }
        // Positive control: software/non-NVIDIA Auto and explicit GPU keep
        // their native-width SHM path. This fixture requires SHM 1.2 support.
        for (policy, probe) in [
            (
                ScalingPolicy::Auto,
                (|_: &RustConnection| false) as fn(&RustConnection) -> bool,
            ),
            (
                ScalingPolicy::Gpu,
                (|_: &RustConnection| true) as fn(&RustConnection) -> bool,
            ),
        ] {
            READBACK_REQUESTS.with(|c| c.set((0, 0, 0)));
            let mut capture = X11Capture::connect_with_driver_probe(
                Some(x11.name()),
                CaptureSource::Root,
                0,
                CaptureArea::Region(CaptureRegion {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 48,
                }),
                policy,
                probe,
            )
            .unwrap();
            capture.cursor.disable();
            capture.enable_capture_metrics();
            assert!(capture.gpu_scaling);
            assert!(!capture.readback.uses_snapshot());
            assert!(
                capture.readback.shm.is_enabled(),
                "owned Xvfb must offer SHM FD segments"
            );
            assert!(matches!(capture.frame().unwrap(), CaptureOutcome::Frame(_)));
            let metrics = capture.take_capture_metrics().unwrap();
            assert!(metrics.core_readback.is_none());
            assert!(metrics.shm_readback.is_some());
            assert!(metrics.pixel_conversion.is_some());
            assert!(metrics.cpu_resize.is_none());
            let counts = READBACK_REQUESTS.with(Cell::get);
            assert_eq!(counts.0, 0);
            assert!(
                counts.1 > 0 && counts.2 > 0,
                "positive SHM request control: {counts:?}"
            );

            // A smaller viewer on a hybrid desktop must still issue just
            // one SHM read of the XRender target, with no CPU resize.
            assert!(capture.set_encoded_bounds(60, 41));
            let CaptureOutcome::Frame(frame) = capture.frame().unwrap() else {
                panic!("expected a scaled frame after the viewport change");
            };
            assert_eq!(frame.image.dimensions(), (54, 41));
            assert!(frame.image.pixels().all(|p| p.0 == [0x37, 0x68, 0xac]));
            let metrics = capture.take_capture_metrics().unwrap();
            assert!(metrics.core_readback.is_none());
            assert!(metrics.shm_readback.is_some());
            assert!(metrics.pixel_conversion.is_some());
            assert!(metrics.cpu_resize.is_none());
            assert_eq!(
                READBACK_REQUESTS.with(Cell::get),
                (0, counts.1 + 1, counts.2)
            );
        }
    }

    #[test]
    fn auto_scaling_avoids_xrender_only_on_the_nvidia_driver() {
        assert!(ScalingPolicy::Auto.allows_gpu(false));
        assert!(!ScalingPolicy::Auto.allows_gpu(true));
        // An explicit choice wins either way.
        assert!(ScalingPolicy::Gpu.allows_gpu(true));
        assert!(!ScalingPolicy::Cpu.allows_gpu(false));
        assert_eq!("XRender".parse(), Ok(ScalingPolicy::Gpu));
        assert_eq!("cpu".parse(), Ok(ScalingPolicy::Cpu));
        assert!("fast".parse::<ScalingPolicy>().is_err());
    }

    #[test]
    fn an_unreachable_display_is_named_rather_than_reported_as_a_network_error() {
        // No server listens on display 987 by any transport.
        let Err(error) = open_display(Some(":987")) else {
            panic!("display :987 unexpectedly opened");
        };
        let shown = error.to_string();
        assert!(
            shown.starts_with("cannot open X11 display \":987\": "),
            "{shown}"
        );
    }

    /// A stale-socket cleanup can delete `/tmp/.X11-unix/X<n>` while the X
    /// server keeps its abstract listener. libxcb clients carry on; a host
    /// built on bare `x11rb::connect` refused every viewer.
    #[cfg(any(
        feature = "backend-x11rb",
        feature = "backend-xcb",
        feature = "wayland-backends"
    ))]
    #[test]
    fn the_host_still_opens_a_display_whose_socket_file_was_deleted() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let number = x11.name().trim_start_matches(':');
        std::fs::remove_file(format!("/tmp/.X11-unix/X{number}")).unwrap();
        assert!(
            x11rb::connect(Some(x11.name())).is_err(),
            "x11rb alone needs the socket file"
        );
        let (conn, screen) = open_display(Some(x11.name())).unwrap();
        assert!(conn.setup().roots.len() > screen);
        validate_capture_area(Some(x11.name()), &CaptureArea::Root).unwrap();
    }

    /// Run only against a disposable, otherwise idle Xvfb server. This never
    /// falls back to DISPLAY and never paints or reconfigures the root itself.
    #[test]
    #[ignore = "requires a dedicated JWM_TEST_X11_DISPLAY Xvfb server"]
    fn source_switch_captures_only_the_new_region_and_rejects_missing_sources() {
        let display = std::env::var("JWM_TEST_X11_DISPLAY")
            .expect("set JWM_TEST_X11_DISPLAY to an isolated Xvfb server");
        assert!(
            !display.trim().is_empty(),
            "an explicit test display is required"
        );
        assert_ne!(
            std::env::var("DISPLAY").ok().as_deref(),
            Some(display.as_str()),
            "do not run this destructive fixture on the session display"
        );
        // All fixture windows belong to this connection. Dropping it destroys
        // them even if an assertion panics; no root background, cursor position,
        // monitor configuration, or existing client resources are changed.
        let (fixture, screen_num) = open_display(Some(&display)).unwrap();
        let screen = &fixture.setup().roots[screen_num];
        assert!(screen.width_in_pixels >= 168 && screen.height_in_pixels >= 64);
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == screen.root_visual)
            .unwrap();
        assert_eq!(visual.class, VisualClass::TRUE_COLOR);
        let backing = fixture.generate_id().unwrap();
        fixture
            .create_window(
                screen.root_depth,
                backing,
                screen.root,
                0,
                0,
                168,
                64,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &CreateWindowAux::new()
                    .override_redirect(1)
                    .background_pixel(visual.red_mask),
            )
            .unwrap()
            .check()
            .unwrap();
        let first = CaptureRegion {
            x: 8,
            y: 8,
            width: 64,
            height: 48,
        };
        let second = CaptureRegion { x: 88, ..first };
        for (region, pixel) in [(first, screen.white_pixel), (second, screen.black_pixel)] {
            let window = fixture.generate_id().unwrap();
            fixture
                .create_window(
                    screen.root_depth,
                    window,
                    backing,
                    region.x,
                    region.y,
                    region.width,
                    region.height,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    screen.root_visual,
                    &CreateWindowAux::new().background_pixel(pixel),
                )
                .unwrap()
                .check()
                .unwrap();
            fixture.map_window(window).unwrap().check().unwrap();
        }
        fixture.map_window(backing).unwrap().check().unwrap();
        // A checked round trip completes painting before the capture client
        // connects. Both regions then remain static across the switch.
        fixture.get_input_focus().unwrap().reply().unwrap();
        let mut capture = X11Capture::connect(
            Some(&display),
            CaptureSource::Root,
            0,
            CaptureArea::Region(first),
            ScalingPolicy::Cpu,
        )
        .unwrap();
        capture.cursor.disable();
        fn selected_frame(capture: &mut X11Capture, color: [u8; 3]) -> CapturedFrame {
            let CaptureOutcome::Frame(frame) = capture.frame().unwrap() else {
                panic!("an authorized source switch must force a fresh frame");
            };
            assert_eq!((frame.source_width, frame.source_height), (64, 48));
            assert_eq!(frame.image.dimensions(), (64, 48));
            assert!(
                frame.image.pixels().all(|pixel| pixel.0 == color),
                "capture leaked pixels from the old region or red surroundings"
            );
            frame
        }
        let before = selected_frame(&mut capture, [255, 255, 255]);
        let old_epoch = capture.geometry_epoch();
        capture.switch_area(CaptureArea::Region(second)).unwrap();
        assert!(capture.geometry_epoch() > old_epoch);
        assert_eq!(capture.origin(), (second.x, second.y));
        let after = selected_frame(&mut capture, [0, 0, 0]);
        assert!(after.geometry_epoch > before.geometry_epoch);
        assert_eq!(after.geometry_epoch, capture.geometry_epoch());

        let committed_epoch = capture.geometry_epoch();
        for unavailable in [
            CaptureArea::Monitor("__JWM_TEST_MISSING_MONITOR__".to_owned()),
            CaptureArea::Region(CaptureRegion {
                x: -100,
                y: -100,
                ..first
            }),
        ] {
            assert!(capture.switch_area(unavailable).is_err());
            assert_eq!(capture.area, CaptureArea::Region(second));
            assert_eq!(capture.region, Some(second));
            assert_eq!(capture.geometry_epoch(), committed_epoch);
            assert_eq!(capture.origin(), (second.x, second.y));
            // Force readback after rejection to verify the retained selection,
            // rather than allowing NoChange to conceal a root fallback.
            capture.damage.invalidate();
            let retained = selected_frame(&mut capture, [0, 0, 0]);
            assert_eq!(retained.geometry_epoch, committed_epoch);
        }
        drop(capture);
        fixture.destroy_window(backing).unwrap().check().unwrap();
    }

    #[test]
    fn scoped_recovery_keeps_selected_dimensions_separate_from_root() {
        let selected = CaptureRegion {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        for root in [(1920, 1080), (2560, 1440)] {
            assert_eq!(scoped_dimensions(Some(selected), root), (800, 600));
            assert_eq!(scoped_dimensions(None, root), root);
        }
    }

    #[test]
    fn scoped_layout_changes_require_reconnection_even_inside_same_root() {
        let selected = CaptureRegion {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        assert!(validate_scope_transition(None, Some(selected)).is_ok());
        assert!(validate_scope_transition(Some(selected), Some(selected)).is_ok());
        assert!(
            validate_scope_transition(Some(selected), Some(CaptureRegion { x: 800, ..selected }))
                .is_err()
        );
        assert!(
            validate_scope_transition(
                Some(selected),
                Some(CaptureRegion {
                    width: 640,
                    ..selected
                })
            )
            .is_err()
        );
        assert!(validate_scope_transition(Some(selected), None).is_err());
    }

    #[test]
    fn cursor_shape_admission_uses_atomic_reply_position_not_stale_pointer() {
        let stale_inside = Some((10, 20));
        let fresh_outside = Some((110, 20));
        let position = cursor_plane_snapshot_position(stale_inside, fresh_outside, true);
        assert_eq!(position, fresh_outside);
        assert!(!cursor_in_source(position, 100, 80));
        assert_eq!(
            cursor_plane_snapshot_position(stale_inside, None, true),
            stale_inside
        );
        assert_eq!(
            cursor_plane_snapshot_position(stale_inside, Some((15, 25)), false),
            None
        );
        assert_eq!(
            cursor_plane_snapshot_position(None, Some((15, 25)), true),
            None
        );
        let reply = xfixes::GetCursorImageReply {
            x: 110,
            y: 20,
            width: 1,
            height: 1,
            cursor_serial: 42,
            cursor_image: vec![0xffff_0000],
            ..Default::default()
        };
        let mut cursor = CursorCapture::new(true);
        cursor.update_shape(&reply).unwrap();
        assert_eq!(cursor.sampled_shape_position, fresh_outside);
        let (sample, sprite) =
            scoped_cursor_plane_sample(position, cursor.shape.as_ref(), 7, 100, 80);
        assert!(!sample.visible);
        assert_eq!((sample.x, sample.y), (0, 0));
        assert_eq!(sample.shape_id, u64::MAX);
        assert!(sprite.is_none());
    }

    #[test]
    fn cursor_outside_shared_region_hides_pixels_identity_and_coordinates() {
        let reply = xfixes::GetCursorImageReply {
            width: 1,
            height: 1,
            cursor_serial: 42,
            cursor_image: vec![0xffff_0000],
            ..Default::default()
        };
        let private_shape = CursorShape::from_reply(&reply).unwrap();
        for position in [
            None,
            Some((-1, 20)),
            Some((100, 20)),
            Some((10, -1)),
            Some((10, 80)),
        ] {
            let (sample, sprite) =
                scoped_cursor_plane_sample(position, Some(&private_shape), 7, 100, 80);
            assert!(!sample.visible);
            assert_eq!((sample.x, sample.y), (0, 0));
            assert_eq!(sample.shape_id, u64::MAX);
            assert!(sprite.is_none());
            let exported = export_cursor_plane_shape(sprite);
            assert_eq!(exported.rgba, vec![0; 4]);
            exported.validate().unwrap();
        }
        let (sample, sprite) =
            scoped_cursor_plane_sample(Some((99, 79)), Some(&private_shape), 7, 100, 80);
        assert!(sample.visible);
        assert_eq!((sample.x, sample.y), (99, 79));
        assert_eq!(sample.shape_id, 43);
        assert!(sprite.is_some());
    }

    #[test]
    fn cursor_plane_hidden_sentinel_and_zero_serial_are_valid_wire_shapes() {
        let hidden = export_cursor_plane_shape(None);
        hidden.validate().unwrap();
        assert_eq!(hidden.id, u64::MAX);
        assert_eq!(hidden.rgba, vec![0; 4]);
        for serial in [0, u32::MAX] {
            let reply = xfixes::GetCursorImageReply {
                width: 1,
                height: 1,
                cursor_serial: serial,
                cursor_image: vec![0xffff_ffff],
                ..Default::default()
            };
            let shape = CursorShape::from_reply(&reply).unwrap();
            let visible = export_cursor_plane_shape(Some(&shape));
            visible.validate().unwrap();
            assert_eq!(visible.id, u64::from(serial) + 1);
            assert_ne!(visible.id, hidden.id);
        }
        let mut cursor = CursorCapture::new(true);
        cursor.disable();
        assert_eq!(export_cursor_plane_shape(cursor.shape.as_ref()), hidden);
    }

    #[test]
    fn cursor_plane_visibility_uses_shared_source_bounds() {
        assert!(cursor_in_source(Some((0, 0)), 100, 80));
        assert!(cursor_in_source(Some((99, 79)), 100, 80));
        for position in [
            None,
            Some((-1, 10)),
            Some((100, 10)),
            Some((10, -1)),
            Some((10, 80)),
        ] {
            assert!(!cursor_in_source(position, 100, 80));
        }
        assert!(cursor_in_source(
            translate_cursor(Some((1930, 20)), (1920, 0)),
            100,
            80
        ));
        assert!(!cursor_in_source(
            translate_cursor(Some((1910, 20)), (1920, 0)),
            100,
            80
        ));
    }

    #[test]
    fn independent_cursor_does_not_invalidate_clean_video_gate() {
        let now = Instant::now();
        let gate = clean_damage_gate(now, (1920, 1080), CursorSnapshot::Disabled);
        // Independent mode supplies neither shape dirtiness nor a pointer
        // snapshot, irrespective of host-local motion or shape changes.
        assert_eq!(
            gate.decide(
                now + Duration::from_millis(10),
                (1920, 1080),
                CursorSnapshot::Disabled,
                false
            ),
            DamageGateDecision::NoChange
        );
        assert_eq!(
            gate.decide(
                now + DAMAGE_FORCE_REFRESH,
                (1920, 1080),
                CursorSnapshot::Disabled,
                false
            ),
            DamageGateDecision::ForcedRefresh
        );
    }

    #[test]
    fn cropped_cursor_uses_local_pixels_but_root_space_for_damage() {
        let root_position = Some((2050, 75));
        assert_eq!(translate_cursor(root_position, (1920, 0)), Some((130, 75)));
        let now = Instant::now();
        let mut gate = DamageGateState::new();
        gate.subtract_queued();
        gate.capture_succeeded(now, (1920, 1080), CursorSnapshot::Position(root_position));
        assert_eq!(
            gate.decide_cursor(CursorSnapshot::Position(root_position)),
            DamageGateDecision::NoChange
        );
    }

    fn standard_bgrx_visual() -> Visualtype {
        Visualtype {
            visual_id: 7,
            class: VisualClass::TRUE_COLOR,
            bits_per_rgb_value: 8,
            colormap_entries: 256,
            red_mask: 0x00ff_0000,
            green_mask: 0x0000_ff00,
            blue_mask: 0x0000_00ff,
        }
    }

    #[test]
    fn downscale_preserves_aspect_ratio_without_upscaling() {
        assert_eq!(scaled_dimensions(1920, 1080, 1280, 0), (1280, 720));
        assert_eq!(scaled_dimensions(2560, 1440, 1920, 0), (1920, 1080));
        assert_eq!(scaled_dimensions(1024, 768, 1280, 0), (1024, 768));
        assert_eq!(scaled_dimensions(1024, 768, 0, 0), (1024, 768));
    }

    #[test]
    fn tiny_aspect_ratios_keep_a_nonzero_height() {
        assert_eq!(scaled_dimensions(u16::MAX, 1, 1, 0), (1, 1));
    }

    #[test]
    fn the_tighter_of_the_two_bounds_is_the_one_that_binds() {
        // Width binds on a wide root.
        assert_eq!(scaled_dimensions(3440, 1440, 1280, 1024), (1280, 535));
        // Height binds on a stacked root, which clamping width alone missed
        // entirely: 1280x1440 is 2.7x the pixels of the wide case.
        assert_eq!(scaled_dimensions(2560, 2880, 1280, 720), (640, 720));
        // A portrait root is barely clamped by width at all.
        assert_eq!(scaled_dimensions(1440, 2560, 1280, 800), (450, 800));
        // Either bound alone still works.
        assert_eq!(scaled_dimensions(1920, 1080, 0, 540), (960, 540));
        // Neither bound may upscale.
        assert_eq!(scaled_dimensions(800, 600, 1920, 1080), (800, 600));
        assert_eq!(scaled_dimensions(800, 600, 0, 0), (800, 600));
    }

    #[test]
    fn bounded_scaling_never_produces_an_empty_or_growing_frame() {
        for (width, height) in [(1_u16, 1_u16), (u16::MAX, 1), (1, u16::MAX), (3440, 1440)] {
            for max_width in [0_u16, 1, 320, 1280, u16::MAX] {
                for max_height in [0_u16, 1, 200, 720, u16::MAX] {
                    let (out_width, out_height) =
                        scaled_dimensions(width, height, max_width, max_height);
                    assert!(
                        out_width > 0 && out_height > 0,
                        "{width}x{height} under {max_width}x{max_height} collapsed"
                    );
                    assert!(
                        out_width <= width && out_height <= height,
                        "{width}x{height} under {max_width}x{max_height} grew to {out_width}x{out_height}"
                    );
                }
            }
        }
    }

    #[test]
    fn frame_budget_preserves_portrait_and_landscape_aspect() {
        let limits = FrameLimits {
            max_width: 1920,
            max_height: 1920,
            max_pixels: 230_400,
        };
        assert_eq!(frame_dimensions(1920, 1080, 0, 0, limits), (640, 360));
        assert_eq!(frame_dimensions(1080, 1920, 0, 0, limits), (360, 640));
        assert_eq!(frame_dimensions(320, 200, 0, 0, limits), (320, 200));
        assert_eq!(frame_dimensions(1920, 1080, 320, 0, limits), (320, 180));
        assert_eq!(frame_dimensions(1080, 1920, 0, 320, limits), (180, 320));
    }

    #[test]
    fn frame_budget_never_overflows_or_exceeds_any_ceiling() {
        for (width, height) in [
            (1, 1),
            (u16::MAX, 1),
            (1, u16::MAX),
            (u16::MAX, u16::MAX),
            (3440, 1440),
            (1440, 3440),
        ] {
            for max_width in [1, 13, 320, 16_384] {
                for max_height in [1, 17, 720, 16_384] {
                    for max_pixels in [1, 2, 17, 511, 230_400, 64 * 1024 * 1024] {
                        let limits = FrameLimits {
                            max_width,
                            max_height,
                            max_pixels,
                        };
                        for (vw, vh) in [(0, 0), (7, 0), (0, 11), (100, 101)] {
                            let (w, h) = frame_dimensions(width, height, vw, vh, limits);
                            assert!(w > 0 && h > 0);
                            assert!(w <= width && h <= height);
                            assert!(w <= max_width && h <= max_height);
                            assert!(vw == 0 || w <= vw);
                            assert!(vh == 0 || h <= vh);
                            assert!(u64::from(w) * u64::from(h) <= max_pixels);
                            // Integer rounding can remove less than one pixel
                            // from the shorter axis (except the 1px floor).
                            if w > 1 && h > 1 {
                                let cross = (i64::from(w) * i64::from(height)
                                    - i64::from(h) * i64::from(width))
                                .abs();
                                assert!(cross <= i64::from(width.max(height)));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn frame_budget_survives_viewport_reset_and_source_rotation() {
        let base = Instant::now();
        let geometry = (1920, 1080);
        let cursor = CursorSnapshot::Disabled;
        let mut gate = clean_damage_gate(base, geometry, cursor);
        let mut limits = FrameLimits::default();
        let negotiated = FrameLimits {
            max_width: 800,
            max_height: 600,
            max_pixels: 120_000,
        };
        assert!(update_frame_limits(&mut limits, negotiated, &mut gate));
        assert!(gate.dirty);
        gate.subtract_queued();
        gate.capture_succeeded(base, geometry, cursor);
        assert!(!update_frame_limits(&mut limits, negotiated, &mut gate));
        assert!(!gate.dirty);
        let (mut vw, mut vh) = (320, 180);
        assert!(update_encoded_bounds(&mut vw, &mut vh, 0, 0, &mut gate));
        assert_eq!(limits, negotiated);
        for (w, h) in [(1920, 1080), (1080, 1920), (16_384, 4096)] {
            let (ow, oh) = frame_dimensions(w, h, vw, vh, limits);
            assert!(ow <= 800 && oh <= 600);
            assert!(u64::from(ow) * u64::from(oh) <= 120_000);
        }
    }

    #[test]
    fn xrender_transform_maps_destination_back_to_source() {
        let transform = scale_transform((0, 0), 1920, 1080, 1280, 720).unwrap();
        assert_eq!(transform.matrix11, 98_304);
        assert_eq!(transform.matrix22, 98_304);
        assert_eq!(transform.matrix33, 65_536);
        assert_eq!(transform.matrix12, 0);
        assert_eq!(transform.matrix21, 0);
    }

    #[test]
    fn root_and_overlay_have_distinct_xrender_source_types() {
        let root = 41;
        assert_eq!(
            render_capture_source(root, root),
            RenderCaptureSource::RootSnapshot
        );
        assert_eq!(
            render_capture_source(root, 42),
            RenderCaptureSource::Overlay(42)
        );
    }

    #[test]
    fn root_staging_native_size_has_a_hard_64_mib_limit() {
        let depth_24_in_32 = Format {
            depth: 24,
            bits_per_pixel: 32,
            scanline_pad: 32,
        };
        assert_eq!(
            root_staging_bytes(4096, 4096, depth_24_in_32),
            Some(ROOT_STAGING_MAX_BYTES)
        );
        assert_eq!(root_staging_bytes(4097, 4096, depth_24_in_32), None);
        assert_eq!(
            root_staging_bytes(u16::MAX, u16::MAX, depth_24_in_32),
            None,
            "protocol overflow is also ineligible instead of allocating"
        );

        let padded_16 = Format {
            depth: 16,
            bits_per_pixel: 16,
            scanline_pad: 32,
        };
        assert_eq!(root_staging_bytes(3, 2, padded_16), Some(16));
    }

    #[test]
    fn root_staging_replacement_never_exceeds_its_total_budget() {
        assert_eq!(
            root_staging_replacement(None, ROOT_STAGING_MAX_BYTES),
            RootStagingReplacement::PreserveOld
        );
        assert_eq!(
            root_staging_replacement(Some(ROOT_STAGING_MAX_BYTES / 2), ROOT_STAGING_MAX_BYTES / 2),
            RootStagingReplacement::PreserveOld
        );
        assert_eq!(
            root_staging_replacement(Some(1), ROOT_STAGING_MAX_BYTES),
            RootStagingReplacement::ReleaseOld
        );
        assert_eq!(
            root_staging_replacement(Some(usize::MAX), 1),
            RootStagingReplacement::ReleaseOld,
            "overflow cannot bypass the cap"
        );
    }

    fn probe_error(message: &str) -> RemoteError {
        io::Error::other(message.to_string()).into()
    }

    fn classify(result: Result<u8, RenderCaptureError>) -> Result<u8, (bool, String)> {
        result.map_err(|error| match error {
            RenderCaptureError::Request(error) => (true, error.to_string()),
            RenderCaptureError::Readback(error) => (false, error.to_string()),
        })
    }

    #[test]
    fn render_request_errors_never_publish_the_small_readback() {
        assert_eq!(
            classify(resolve_render_readback(Ok(7), Ok(()), Ok(()))),
            Ok(7)
        );
        assert_eq!(
            classify(resolve_render_readback(
                Ok(7),
                Err(probe_error("copy")),
                Err(probe_error("composite"))
            )),
            Err((true, "copy".to_string()))
        );
        assert_eq!(
            classify(resolve_render_readback(
                Ok(7),
                Ok(()),
                Err(probe_error("composite"))
            )),
            Err((true, "composite".to_string()))
        );
    }

    #[test]
    fn a_failed_small_readback_is_not_blamed_on_the_scaler() {
        // Retiring XRender on a transient readback error is a ~100x host-CPU
        // cliff for the rest of the session, so the two must stay distinct.
        assert_eq!(
            classify(resolve_render_readback(
                Err(probe_error("readback")),
                Ok(()),
                Ok(())
            )),
            Err((false, "readback".to_string()))
        );
    }

    #[test]
    fn region_geometry_parses_the_x11_spelling() {
        assert_eq!(
            "1280x720+100+50".parse::<CaptureRegion>().unwrap(),
            CaptureRegion {
                x: 100,
                y: 50,
                width: 1280,
                height: 720
            }
        );
        // A second monitor commonly sits at a negative offset.
        assert_eq!(
            "1920x1080+-1920+0".parse::<CaptureRegion>().unwrap().x,
            -1920
        );

        for bad in [
            "1280x720",
            "1280+100+50",
            "x720+100+50",
            "0x720+0+0",
            "1280x0+0+0",
            "",
            "garbage",
        ] {
            assert!(
                bad.parse::<CaptureRegion>().is_err(),
                "{bad:?} must not parse as a region"
            );
        }
    }

    #[test]
    fn a_region_is_clipped_to_the_root_it_lives_on() {
        let root = (1920_u16, 1080_u16);
        let inside = CaptureRegion {
            x: 10,
            y: 20,
            width: 100,
            height: 200,
        };
        assert_eq!(clip_region_to_root(inside, root.0, root.1), Some(inside));

        // A monitor that used to sit to the left of the origin, or one that
        // now overhangs a shrunken root, keeps only the visible part.
        assert_eq!(
            clip_region_to_root(
                CaptureRegion {
                    x: -50,
                    y: -50,
                    width: 200,
                    height: 200
                },
                root.0,
                root.1
            ),
            Some(CaptureRegion {
                x: 0,
                y: 0,
                width: 150,
                height: 150
            })
        );
        assert_eq!(
            clip_region_to_root(
                CaptureRegion {
                    x: 1900,
                    y: 1070,
                    width: 200,
                    height: 200
                },
                root.0,
                root.1
            ),
            Some(CaptureRegion {
                x: 1900,
                y: 1070,
                width: 20,
                height: 10
            })
        );

        // Entirely off-screen is what an unplugged monitor looks like.
        for gone in [
            CaptureRegion {
                x: 1920,
                y: 0,
                width: 100,
                height: 100,
            },
            CaptureRegion {
                x: -100,
                y: 0,
                width: 100,
                height: 100,
            },
        ] {
            assert_eq!(clip_region_to_root(gone, root.0, root.1), None);
        }
    }

    #[test]
    fn the_transform_translates_by_the_shared_areas_origin() {
        // The matrix maps destination coordinates back into the source, so an
        // origin is the translation column in 16.16 fixed point.
        let plain = scale_transform((0, 0), 1920, 1080, 1280, 720).unwrap();
        assert_eq!((plain.matrix13, plain.matrix23), (0, 0));

        let offset = scale_transform((1920, 40), 1920, 1080, 1280, 720).unwrap();
        assert_eq!(offset.matrix13, 1920 << 16);
        assert_eq!(offset.matrix23, 40 << 16);
        // Scaling is unaffected by where the area starts.
        assert_eq!(offset.matrix11, plain.matrix11);
        assert_eq!(offset.matrix22, plain.matrix22);
    }

    #[test]
    fn the_cursor_moves_into_shared_area_coordinates() {
        assert_eq!(
            translate_cursor(Some((2000, 100)), (1920, 0)),
            Some((80, 100))
        );
        // Outside the shared area lands negative, which compositing clips.
        assert_eq!(
            translate_cursor(Some((10, 100)), (1920, 0)),
            Some((-1910, 100))
        );
        assert_eq!(translate_cursor(None, (1920, 0)), None);
    }

    #[test]
    fn capture_mode_names_the_degraded_path_explicitly() {
        let best = CaptureMode::OVERLAY
            | CaptureMode::XRENDER
            | CaptureMode::SHM
            | CaptureMode::DAMAGE
            | CaptureMode::CURSOR_EVENTS
            | CaptureMode::GEOMETRY_EVENTS
            | CaptureMode::COMPOSITOR_EVENTS;
        assert_eq!(best.describe(), "overlay/xrender/shm/damage/cursor-events");

        // A fully degraded session must read differently at a glance, and the
        // polling fallbacks must be named rather than merely absent.
        assert_eq!(
            CaptureMode::empty().describe(),
            "root/cpu-resize/core-getimage/no-damage/cursor-poll/geometry-poll/compositor-poll"
        );

        // The XRender cliff in isolation: everything else still healthy.
        assert_eq!(
            (best - CaptureMode::XRENDER).describe(),
            "overlay/cpu-resize/shm/damage/cursor-events"
        );
    }

    #[test]
    fn unknown_events_are_attributed_to_the_extension_that_owns_them() {
        let attribution = EventAttribution {
            bases: vec![
                (91, EventFacility::Geometry),
                (87, EventFacility::Cursor),
                (85, EventFacility::Damage),
            ],
            unattributed: 0,
        };
        assert_eq!(attribution.owner(85), Some(EventFacility::Damage));
        assert_eq!(attribution.owner(86), Some(EventFacility::Damage));
        assert_eq!(attribution.owner(87), Some(EventFacility::Cursor));
        assert_eq!(attribution.owner(90), Some(EventFacility::Cursor));
        assert_eq!(attribution.owner(91), Some(EventFacility::Geometry));
        assert_eq!(attribution.owner(200), Some(EventFacility::Geometry));
        // Core events, and extensions this connection never selected, cannot
        // have cost us a notification we depend on.
        assert_eq!(attribution.owner(2), None);
        assert_eq!(attribution.owner(84), None);
    }

    #[test]
    fn an_empty_attribution_table_blames_nothing() {
        let attribution = EventAttribution::default();
        for code in [0_u8, 2, 64, 85, 255] {
            assert_eq!(attribution.owner(code), None);
        }
    }

    #[test]
    fn root_snapshot_cleanup_is_reverse_order_and_consumed_once() {
        assert_eq!(
            root_snapshot_release_plan(Some(1), Some(2), Some(3)),
            [
                Some(RootSnapshotResource::Picture(1)),
                Some(RootSnapshotResource::Gc(2)),
                Some(RootSnapshotResource::Pixmap(3)),
            ]
        );
        assert_eq!(
            root_snapshot_release_plan(None, Some(2), Some(3)),
            [
                None,
                Some(RootSnapshotResource::Gc(2)),
                Some(RootSnapshotResource::Pixmap(3)),
            ]
        );
        assert_eq!(
            root_snapshot_release_plan(None, None, Some(3)),
            [None, None, Some(RootSnapshotResource::Pixmap(3))]
        );
        assert_eq!(root_snapshot_release_plan(None, None, None), [None; 3]);
    }

    #[test]
    fn root_geometry_epoch_retries_once_then_uses_cpu() {
        let mut geometry = RootGeometryCache::new(1920, 1080, true);
        let captured_epoch = geometry.epoch();
        assert!(geometry.event_snapshot_is_current(captured_epoch));

        // A same-WxH ConfigureNotify or RandR epoch is still a new desktop
        // topology and must invalidate the staged image.
        geometry.invalidate();
        assert_eq!((geometry.width, geometry.height), (1920, 1080));
        assert!(!geometry.event_snapshot_is_current(captured_epoch));
        assert_eq!(
            root_snapshot_race_action(true, false),
            RootSnapshotRaceAction::Retry
        );
        assert_eq!(
            root_snapshot_race_action(false, false),
            RootSnapshotRaceAction::CpuFallback
        );
        assert_eq!(
            root_snapshot_race_action(false, true),
            RootSnapshotRaceAction::Retry,
            "a root-to-overlay transition gets the newly authoritative source"
        );

        assert!(geometry.fall_back_to_polling());
        assert!(geometry.needs_post_capture_query());
    }

    #[test]
    fn bgrx_readback_selector_requires_the_exact_native_format_and_visual() {
        let image = |depth, bits_per_pixel, scanline_pad, byte_order, bytes: usize| {
            XImage::new(
                1,
                1,
                scanline_pad,
                depth,
                bits_per_pixel,
                byte_order,
                Cow::Owned(vec![0; bytes]),
            )
            .unwrap()
        };
        let native = image(
            24,
            BitsPerPixel::B32,
            ScanlinePad::Pad32,
            ImageOrder::LsbFirst,
            4,
        );
        for bits_per_rgb_value in [8, 11] {
            let visual = Visualtype {
                bits_per_rgb_value,
                ..standard_bgrx_visual()
            };
            assert_eq!(
                select_readback_decoder(&native, is_standard_bgrx_visual(visual)),
                ReadbackDecoder::Bgrx32
            );
        }
        assert_eq!(
            select_readback_decoder(&native, false),
            ReadbackDecoder::Generic
        );

        let mut nonstandard = standard_bgrx_visual();
        nonstandard.red_mask = 0x0000_00ff;
        nonstandard.blue_mask = 0x00ff_0000;
        assert!(!is_standard_bgrx_visual(nonstandard));
        let mut direct_color = standard_bgrx_visual();
        direct_color.class = VisualClass::DIRECT_COLOR;
        assert!(!is_standard_bgrx_visual(direct_color));

        for ineligible in [
            image(
                32,
                BitsPerPixel::B32,
                ScanlinePad::Pad32,
                ImageOrder::LsbFirst,
                4,
            ),
            image(
                24,
                BitsPerPixel::B32,
                ScanlinePad::Pad16,
                ImageOrder::LsbFirst,
                4,
            ),
            image(
                24,
                BitsPerPixel::B32,
                ScanlinePad::Pad32,
                ImageOrder::MsbFirst,
                4,
            ),
            image(
                24,
                BitsPerPixel::B24,
                ScanlinePad::Pad32,
                ImageOrder::LsbFirst,
                4,
            ),
            image(
                16,
                BitsPerPixel::B16,
                ScanlinePad::Pad32,
                ImageOrder::LsbFirst,
                4,
            ),
        ] {
            assert_eq!(
                select_readback_decoder(&ineligible, true),
                ReadbackDecoder::Generic
            );
        }
    }

    #[test]
    fn rgb_readback_reuses_released_storage_without_aliasing_live_frames() {
        let mut buffers = CaptureImageRecycler::default();
        let old_bytes = [1, 2, 3, 0, 4, 5, 6, 0];
        let first = decode_bgrx32_rows_reusing(&old_bytes, 2, 1, 8, &mut buffers).unwrap();
        let first_ptr = first.as_raw().as_ptr();
        let live = decode_bgrx32_rows_reusing(&[9; 8], 2, 1, 8, &mut buffers).unwrap();
        assert_ne!(live.as_raw().as_ptr(), first_ptr);
        buffers.recycle_image(first);
        let next = decode_bgrx32_rows_reusing(&[8; 8], 2, 1, 8, &mut buffers).unwrap();
        assert_eq!(next.as_raw().as_ptr(), first_ptr);
        assert!(next.as_raw().iter().all(|value| *value == 8));
        assert!(live.as_raw().iter().all(|value| *value == 9));
        buffers.recycle_image(next);
        let small = decode_bgrx32_rows_reusing(&[7; 4], 1, 1, 4, &mut buffers).unwrap();
        assert_eq!(small.dimensions(), (1, 1));
        assert_eq!(small.as_raw(), &[7; 3]);
        buffers.recycle_image(small);
        let large = decode_bgrx32_rows_reusing(&[6; 24], 3, 2, 12, &mut buffers).unwrap();
        assert_eq!(large.dimensions(), (3, 2));
        assert_eq!(large.as_raw(), &[6; 18]);
        buffers.recycle_image(large);
        buffers.recycle_image(live);
        buffers.recycle_image(RgbImage::new(9, 9));
        assert_eq!(
            buffers.spare.lock().unwrap().len(),
            2,
            "the spare pool is bounded"
        );
    }

    #[test]
    fn sender_can_return_owned_image_to_capture_thread() {
        let mut buffers = CaptureImageRecycler::default();
        let image = decode_bgrx32_rows_reusing(&[2; 8], 2, 1, 8, &mut buffers).unwrap();
        let address = image.as_raw().as_ptr() as usize;
        let sender = buffers.clone();
        std::thread::spawn(move || sender.recycle_image(image))
            .join()
            .unwrap();
        let next = decode_bgrx32_rows_reusing(&[3; 8], 2, 1, 8, &mut buffers).unwrap();
        assert_eq!(next.as_raw().as_ptr() as usize, address);
        assert_eq!(next.as_raw(), &[3; 6]);
    }

    #[test]
    fn failed_decode_keeps_reusable_storage_for_same_frame_fallback() {
        let mut buffers = CaptureImageRecycler::default();
        buffers.recycle_image(RgbImage::new(2, 1));
        let ptr = buffers.spare.lock().unwrap()[0].as_ptr();
        assert!(decode_bgrx32_rows_reusing(&[0; 7], 2, 1, 8, &mut buffers).is_err());
        assert_eq!(buffers.spare.lock().unwrap()[0].as_ptr(), ptr);
        let image = decode_bgrx32_rows_reusing(&[4; 8], 2, 1, 8, &mut buffers).unwrap();
        assert_eq!(image.as_raw().as_ptr(), ptr);
        assert_eq!(image.as_raw(), &[4; 6]);
    }

    #[test]
    fn bgrx_readback_matches_generic_decoder_for_random_odd_sized_images() {
        let visual = Visualtype {
            bits_per_rgb_value: 11,
            ..standard_bgrx_visual()
        };
        let layout = PixelLayout::from_visual_type(visual).unwrap();
        let mut state = 0x8bad_f00du32;
        for (width, height) in [(1, 1), (3, 5), (17, 4)] {
            let stride = usize::from(width) * 4;
            let mut bytes = vec![0; stride * usize::from(height)];
            for pixel in bytes.chunks_exact_mut(4) {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                pixel.copy_from_slice(&state.to_le_bytes());
                // The unused X byte is deliberately nonzero.
                pixel[3] |= 0x80;
            }
            let image = XImage::new(
                width,
                height,
                ScanlinePad::Pad32,
                24,
                BitsPerPixel::B32,
                ImageOrder::LsbFirst,
                Cow::Owned(bytes),
            )
            .unwrap();
            let fast = decode_ximage(
                &image,
                width,
                height,
                layout,
                is_standard_bgrx_visual(visual),
            )
            .unwrap();
            let generic = decode_ximage_generic(&image, width, height, layout).unwrap();
            assert_eq!(fast, generic, "{width}x{height}");
        }
    }

    #[test]
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    fn bgrx_simd_matches_scalar_at_unaligned_padded_row_boundaries() {
        if !std::arch::is_x86_feature_detected!("ssse3") {
            return;
        }
        for width in 1..=33 {
            let source_row_bytes = width * 4;
            let stride = source_row_bytes + 5;
            let rgb_row_bytes = width * 3;
            let mut source = vec![0; 1 + stride * 3];
            for (index, byte) in source.iter_mut().enumerate() {
                *byte = (index.wrapping_mul(79) ^ (index >> 2)) as u8;
            }
            let mut expected = vec![0; rgb_row_bytes * 3];
            convert_bgrx32_scalar(
                &source[1..],
                &mut expected,
                source_row_bytes,
                stride,
                rgb_row_bytes,
            );
            let mut actual = vec![0xa5; 2 + expected.len()];
            // SAFETY: SSSE3 was checked, and the source/destination contain
            // three complete rows, deliberately starting at unaligned bytes.
            unsafe {
                convert_bgrx32_ssse3(
                    &source[1..],
                    &mut actual[1..1 + expected.len()],
                    source_row_bytes,
                    stride,
                    rgb_row_bytes,
                );
            }
            assert_eq!(&actual[1..1 + expected.len()], expected, "width {width}");
            assert_eq!((actual[0], actual[actual.len() - 1]), (0xa5, 0xa5));
        }
    }

    #[test]
    fn bgrx_rows_ignore_explicit_scanline_padding() {
        let mut bytes = vec![0xee; 32];
        bytes[0..12].copy_from_slice(&[3, 2, 1, 0xa1, 6, 5, 4, 0xa2, 9, 8, 7, 0xa3]);
        bytes[16..28].copy_from_slice(&[12, 11, 10, 0xb1, 15, 14, 13, 0xb2, 18, 17, 16, 0xb3]);
        let image = decode_bgrx32_rows(&bytes, 3, 2, 16).unwrap();
        assert_eq!(
            image.into_raw(),
            vec![
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18
            ]
        );
    }

    #[test]
    fn nonstandard_visual_uses_generic_pixel_layout() {
        let mut visual = standard_bgrx_visual();
        visual.red_mask = 0x0000_00ff;
        visual.blue_mask = 0x00ff_0000;
        let layout = PixelLayout::from_visual_type(visual).unwrap();
        let image = XImage::new(
            1,
            1,
            ScanlinePad::Pad32,
            24,
            BitsPerPixel::B32,
            ImageOrder::LsbFirst,
            Cow::Owned(vec![0x11, 0x22, 0x33, 0x99]),
        )
        .unwrap();
        assert_eq!(
            decode_ximage(&image, 1, 1, layout, is_standard_bgrx_visual(visual))
                .unwrap()
                .into_raw(),
            vec![0x11, 0x22, 0x33]
        );
    }

    #[test]
    fn bgrx_readback_rejects_bad_dimensions_stride_and_lengths() {
        assert!(decode_bgrx32_rows(&[], 0, 1, 0).is_err());
        assert!(decode_bgrx32_rows(&[0; 24], 3, 2, 11).is_err());
        assert!(decode_bgrx32_rows(&[0; 23], 3, 2, 12).is_err());
        assert!(decode_bgrx32_rows(&[0; 16], 1, 2, usize::MAX).is_err());

        let image = XImage::new(
            2,
            1,
            ScanlinePad::Pad32,
            24,
            BitsPerPixel::B32,
            ImageOrder::LsbFirst,
            Cow::Owned(vec![0; 8]),
        )
        .unwrap();
        let layout = PixelLayout::from_visual_type(standard_bgrx_visual()).unwrap();
        assert!(decode_ximage(&image, 1, 1, layout, true).is_err());
    }

    #[test]
    fn capture_source_parser_is_strict_but_accepts_compositor_alias() {
        assert_eq!("auto".parse(), Ok(CaptureSource::Auto));
        assert_eq!("compositor".parse(), Ok(CaptureSource::Overlay));
        assert!("window".parse::<CaptureSource>().is_err());
    }

    fn clean_damage_gate(
        captured_at: Instant,
        geometry: (u16, u16),
        cursor: CursorSnapshot,
    ) -> DamageGateState {
        let mut gate = DamageGateState::new();
        gate.subtract_queued();
        gate.capture_succeeded(captured_at, geometry, cursor);
        assert!(!gate.dirty);
        gate
    }

    #[test]
    fn damage_gate_skips_stable_frames_without_advancing_force_deadline() {
        let base = Instant::now();
        let geometry = (1920, 1080);
        let cursor = CursorSnapshot::Position(Some((20, 30)));
        let mut gate = clean_damage_gate(base, geometry, cursor);

        assert_eq!(
            gate.decide(base + Duration::from_secs(1), geometry, cursor, false),
            DamageGateDecision::NoChange
        );
        assert_eq!(gate.last_capture, Some(base));
        assert_eq!(
            gate.decide(base + DAMAGE_FORCE_REFRESH, geometry, cursor, false),
            DamageGateDecision::ForcedRefresh
        );
        // Merely deciding to capture (or a later mailbox/session failure) does
        // not postpone the forced-refresh deadline.
        assert_eq!(
            gate.decide(base + Duration::from_secs(3), geometry, cursor, false),
            DamageGateDecision::ForcedRefresh
        );
        // Dirty invalidation still accounts for the next read when both
        // normal damage and the deadline require a frame.
        gate.invalidate();
        assert_eq!(
            gate.decide(base + Duration::from_secs(3), geometry, cursor, false),
            DamageGateDecision::Capture
        );

        gate.subtract_queued();
        gate.capture_succeeded(base + Duration::from_secs(3), geometry, cursor);
        assert_eq!(
            gate.decide(base + Duration::from_secs(4), geometry, cursor, false),
            DamageGateDecision::NoChange
        );
    }

    #[test]
    fn encoded_bounds_changes_capture_static_desktops_immediately() {
        let base = Instant::now();
        let geometry = (1920, 1080);
        let cursor = CursorSnapshot::Position(Some((20, 30)));
        let mut width = 640;
        let mut height = 360;
        let mut gate = clean_damage_gate(base, geometry, cursor);

        // Growing, shrinking, a height-only change, and restoring unbounded
        // capture all need new pixels without waiting for desktop damage.
        for (index, (bounds, expected)) in [
            ((1280, 720), (1280, 720)),
            ((640, 360), (640, 360)),
            ((640, 200), (355, 200)),
            ((0, 0), (1920, 1080)),
        ]
        .into_iter()
        .enumerate()
        {
            let now = base + Duration::from_millis((index as u64 + 1) * 100);
            assert_eq!(
                gate.decide(now, geometry, cursor, false),
                DamageGateDecision::NoChange
            );
            assert!(update_encoded_bounds(
                &mut width,
                &mut height,
                bounds.0,
                bounds.1,
                &mut gate,
            ));
            assert_eq!((width, height), bounds);
            assert_eq!(
                scaled_dimensions(geometry.0, geometry.1, width, height),
                expected
            );
            assert_eq!(
                gate.decide(now, geometry, cursor, false),
                DamageGateDecision::Capture
            );
            gate.subtract_queued();
            gate.capture_succeeded(now, geometry, cursor);
        }
    }

    #[test]
    fn repeated_encoded_bounds_preserve_idle_and_pending_damage() {
        let base = Instant::now();
        let geometry = (1920, 1080);
        let cursor = CursorSnapshot::Disabled;
        let mut width = 1280;
        let mut height = 720;
        let mut gate = clean_damage_gate(base, geometry, cursor);

        for dirty in [false, true] {
            if dirty {
                gate.invalidate();
            }
            assert!(!update_encoded_bounds(
                &mut width,
                &mut height,
                1280,
                720,
                &mut gate,
            ));
            assert_eq!((width, height), (1280, 720));
            assert_eq!(gate.dirty, dirty);
            assert_eq!(
                gate.decide(base + Duration::from_millis(100), geometry, cursor, false),
                if dirty {
                    DamageGateDecision::Capture
                } else {
                    DamageGateDecision::NoChange
                }
            );
        }
    }

    #[test]
    fn encoded_bounds_are_retained_when_current_pixels_fit_both_sizes() {
        let base = Instant::now();
        let geometry = (1920, 1080);
        let cursor = CursorSnapshot::Disabled;
        let mut width = 640;
        let mut height = 360;
        let mut gate = clean_damage_gate(base, geometry, cursor);
        assert!(update_encoded_bounds(
            &mut width,
            &mut height,
            640,
            400,
            &mut gate,
        ));
        assert_eq!((width, height), (640, 400));
        assert_eq!(scaled_dimensions(1920, 1080, width, height), (640, 360));
        // A later source rotation must use the new height bound even though
        // the original landscape image fitted both old and new bounds.
        assert_eq!(scaled_dimensions(1080, 1920, width, height), (225, 400));
        assert!(gate.dirty);
    }

    #[test]
    fn dirty_animation_short_circuits_the_gate_probe_and_queries_only_for_capture() {
        let gate = DamageGateState::new();
        let gate_queries = Cell::new(0_u32);
        let decision = gate
            .decide_with_cursor_probe(Instant::now(), (1920, 1080), false, || {
                gate_queries.set(gate_queries.get() + 1);
                Ok::<_, ()>(Some(CursorSnapshot::Position(Some((1, 2)))))
            })
            .unwrap();
        assert_eq!(decision, DamageGateDecision::Capture);
        assert_eq!(
            gate_queries.get(),
            0,
            "Damage already made capture mandatory"
        );

        // capture_drawable performs the one authoritative QueryPointer whose
        // result is actually composited into the frame.
        let capture_queries = Cell::new(0_u32);
        if decision == DamageGateDecision::Capture {
            capture_queries.set(capture_queries.get() + 1);
        }
        assert_eq!(capture_queries.get(), 1);
    }

    #[test]
    fn only_a_clean_gate_probes_pointer_position() {
        let base = Instant::now();
        let geometry = (1280, 720);
        let cursor = CursorSnapshot::Position(Some((10, 20)));
        let gate = clean_damage_gate(base, geometry, cursor);
        let probes = Cell::new(0_u32);
        let stable = gate
            .decide_with_cursor_probe(base + Duration::from_secs(1), geometry, false, || {
                probes.set(probes.get() + 1);
                Ok::<_, ()>(Some(cursor))
            })
            .unwrap();
        assert_eq!(stable, DamageGateDecision::NoChange);
        assert_eq!(probes.get(), 1);

        for (now, candidate_geometry, shape_dirty, expected) in [
            (base, (640, 480), false, DamageGateDecision::Capture),
            (base, geometry, true, DamageGateDecision::Capture),
            (
                base + DAMAGE_FORCE_REFRESH,
                geometry,
                false,
                DamageGateDecision::ForcedRefresh,
            ),
        ] {
            let decision = gate
                .decide_with_cursor_probe(now, candidate_geometry, shape_dirty, || {
                    probes.set(probes.get() + 1);
                    Ok::<_, ()>(Some(cursor))
                })
                .unwrap();
            assert_eq!(decision, expected);
        }
        assert_eq!(probes.get(), 1, "mandatory captures must not probe again");
    }

    #[test]
    fn cursor_probe_is_never_committed_in_place_of_the_captured_position() {
        let base = Instant::now();
        let geometry = (1024, 768);
        let actual_a = CursorSnapshot::Position(Some((10, 10)));
        let probe_b = CursorSnapshot::Position(Some((20, 20)));
        let mut gate = clean_damage_gate(base, geometry, actual_a);

        assert_eq!(
            gate.decide_with_cursor_probe(
                base + Duration::from_millis(1),
                geometry,
                false,
                || Ok::<_, ()>(Some(probe_b)),
            )
            .unwrap(),
            DamageGateDecision::Capture
        );
        gate.subtract_queued();
        // The cursor moved back while capture was beginning; this is the
        // position actually queried and composited by capture_drawable.
        gate.capture_succeeded(base + Duration::from_millis(2), geometry, actual_a);
        assert_eq!(gate.last_cursor, Some(actual_a));
        assert_eq!(
            gate.decide_with_cursor_probe(
                base + Duration::from_millis(3),
                geometry,
                false,
                || Ok::<_, ()>(Some(actual_a)),
            )
            .unwrap(),
            DamageGateDecision::NoChange
        );
    }

    #[test]
    fn cursor_probe_failures_preserve_recoverable_and_fatal_session_policies() {
        assert_eq!(
            cursor_probe_failure_action(CursorFailureKind::Recoverable),
            CursorProbeFailureAction::DisableAndCapture
        );
        assert_eq!(
            cursor_probe_failure_action(CursorFailureKind::Fatal),
            CursorProbeFailureAction::Fatal
        );

        let cursor = CursorCapture::disabled();
        assert!(!cursor.needs_shape());
        assert_eq!(
            captured_cursor_snapshot(&cursor, None),
            CursorSnapshot::Disabled,
            "the recoverable path publishes a full frame with cursor disabled"
        );
    }

    #[test]
    fn xfixes_off_static_desktop_can_still_use_the_damage_gate() {
        let base = Instant::now();
        let geometry = (1920, 1080);
        let cursor = CursorCapture::disabled();
        let gate = clean_damage_gate(base, geometry, CursorSnapshot::Disabled);
        let probes = Cell::new(0_u32);
        let decision = gate
            .decide_with_cursor_probe(
                base + Duration::from_secs(1),
                geometry,
                cursor.needs_shape(),
                || {
                    probes.set(probes.get() + 1);
                    Ok::<_, ()>(Some(CursorSnapshot::Disabled))
                },
            )
            .unwrap();
        assert_eq!(decision, DamageGateDecision::NoChange);
        assert_eq!(probes.get(), 1);
    }

    #[test]
    fn damage_gate_honors_all_visual_invalidators_including_same_size_epochs() {
        let base = Instant::now();
        let geometry = (1280, 720);
        let cursor = CursorSnapshot::Position(Some((4, 5)));
        let gate = clean_damage_gate(base, geometry, cursor);

        assert_eq!(
            gate.decide(base, (720, 1280), cursor, false),
            DamageGateDecision::Capture
        );
        assert_eq!(
            gate.decide(
                base,
                geometry,
                CursorSnapshot::Position(Some((5, 4))),
                false
            ),
            DamageGateDecision::Capture
        );
        assert_eq!(
            gate.decide(base, geometry, cursor, true),
            DamageGateDecision::Capture
        );

        // ConfigureNotify/RandR epochs explicitly invalidate Damage even if
        // the authoritative geometry query returns the same dimensions.
        let mut same_size_epoch = gate;
        same_size_epoch.invalidate();
        assert_eq!(
            same_size_epoch.decide(base, geometry, cursor, false),
            DamageGateDecision::Capture
        );
    }

    #[test]
    fn subtract_races_and_failed_readbacks_leave_damage_dirty() {
        let base = Instant::now();
        let geometry = (800, 600);
        let cursor = CursorSnapshot::Disabled;
        let mut gate = clean_damage_gate(base, geometry, cursor);

        gate.subtract_queued();
        assert!(!gate.dirty);
        gate.invalidate();
        gate.capture_succeeded(base + Duration::from_secs(1), geometry, cursor);
        assert!(
            gate.dirty,
            "a notify drained during readback must survive commit"
        );

        gate.subtract_queued();
        gate.capture_failed();
        assert!(gate.dirty);
        assert_eq!(
            gate.last_capture,
            Some(base + Duration::from_secs(1)),
            "a failed readback must not advance the force-refresh baseline"
        );
    }

    #[test]
    fn successful_frame_commits_the_cursor_it_composited_not_the_gate_probe() {
        let base = Instant::now();
        let geometry = (1024, 768);
        let probe_a = CursorSnapshot::Position(Some((10, 10)));
        let captured_b = CursorSnapshot::Position(Some((20, 20)));
        let mut gate = DamageGateState::new();
        assert_eq!(
            gate.decide(base, geometry, probe_a, false),
            DamageGateDecision::Capture
        );

        gate.subtract_queued();
        gate.capture_succeeded(base, geometry, captured_b);
        assert_eq!(gate.last_cursor, Some(captured_b));
        // A -> B during capture -> A afterwards must capture again; recording
        // the probe A here would incorrectly suppress the frame containing B.
        assert_eq!(
            gate.decide(base + Duration::from_millis(1), geometry, probe_a, false),
            DamageGateDecision::Capture
        );
    }

    #[test]
    fn damage_notifications_require_both_active_id_and_drawable() {
        let base = Instant::now();
        let active = DamageObject {
            id: 41,
            drawable: 42,
        };
        let mut tracker = DamageTracker {
            mode: DamageMode::Active(active),
            gate: clean_damage_gate(base, (640, 480), CursorSnapshot::Disabled),
        };
        let notify = |damage_id, drawable| damage::NotifyEvent {
            damage: damage_id,
            drawable,
            ..Default::default()
        };

        assert!(!tracker.observe_notification(&notify(40, active.drawable)));
        assert!(!tracker.observe_notification(&notify(active.id, 43)));
        assert!(
            !tracker.gate.dirty,
            "stale and unrelated events are ignored"
        );
        assert!(tracker.observe_notification(&notify(active.id, active.drawable)));
        assert!(tracker.observe_notification(&notify(active.id, active.drawable)));
        assert!(
            tracker.gate.dirty,
            "duplicate matching events are idempotent"
        );
    }

    #[test]
    fn damage_lifecycle_rebinds_and_cleanup_consumes_one_active_resource() {
        let first = DamageObject { id: 7, drawable: 8 };
        assert_eq!(
            damage_sync_action(DamageMode::Ready, Some(first.drawable)),
            DamageSyncAction::Attach(first.drawable)
        );
        assert_eq!(
            damage_sync_action(DamageMode::Active(first), Some(first.drawable)),
            DamageSyncAction::None
        );
        assert_eq!(
            damage_sync_action(DamageMode::Active(first), Some(9)),
            DamageSyncAction::Attach(9)
        );
        assert_eq!(
            damage_sync_action(DamageMode::Active(first), None),
            DamageSyncAction::Detach
        );

        let mut tracker = DamageTracker {
            mode: DamageMode::Active(first),
            gate: DamageGateState::new(),
        };
        assert_eq!(tracker.take_active_for_cleanup(), Some(first));
        assert_eq!(tracker.take_active_for_cleanup(), None);
        assert_eq!(tracker.mode, DamageMode::Disabled);
    }

    #[test]
    fn damage_setup_and_cursor_failure_policies_are_fail_safe() {
        assert!(!damage_requested(CaptureSource::Root));
        assert!(damage_requested(CaptureSource::Auto));
        assert!(damage_requested(CaptureSource::Overlay));
        assert!(!supports_damage_version(0, 9));
        assert!(supports_damage_version(1, 0));

        assert_eq!(
            CursorFailure::extension_connection(ConnectionError::UnsupportedExtension).kind,
            CursorFailureKind::Recoverable
        );
        assert_eq!(
            CursorFailure::extension_reply(ReplyError::ConnectionError(
                ConnectionError::UnsupportedExtension
            ))
            .kind,
            CursorFailureKind::Recoverable
        );
        assert_eq!(
            CursorFailure::core_connection(ConnectionError::UnsupportedExtension).kind,
            CursorFailureKind::Fatal
        );
        assert_eq!(
            CursorFailure::core_connection(ConnectionError::IoError(io::Error::other("closed")))
                .kind,
            CursorFailureKind::Fatal
        );
    }

    #[test]
    fn subtract_queue_and_async_rejection_have_distinct_failure_policies() {
        assert_eq!(
            damage_subtract_queue_action(&ConnectionError::UnsupportedExtension),
            DamageSubtractQueueAction::Fatal
        );
        assert_eq!(
            damage_subtract_queue_action(&ConnectionError::IoError(io::Error::other("closed"))),
            DamageSubtractQueueAction::Fatal
        );
        assert_eq!(
            async_x11_error_action(Some(damage::X11_EXTENSION_NAME)),
            AsyncX11ErrorAction::DisableDamage
        );
        assert_eq!(
            async_x11_error_action(Some(render::X11_EXTENSION_NAME)),
            AsyncX11ErrorAction::Fatal
        );
        assert_eq!(async_x11_error_action(None), AsyncX11ErrorAction::Fatal);
    }

    #[test]
    fn premultiplied_cursor_pixels_blend_and_clip() {
        let mut image = RgbImage::from_pixel(2, 1, image::Rgb([255, 255, 255]));
        let cursor = xfixes::GetCursorImageReply {
            width: 2,
            height: 1,
            // Half-transparent premultiplied red, then fully opaque blue.
            cursor_image: vec![0x8080_0000, 0xff00_00ff],
            ..Default::default()
        };
        CursorShape::from_reply(&cursor)
            .unwrap()
            .composite(&mut image, 0, 0, 2, 1);
        assert_eq!(image.get_pixel(0, 0).0, [255, 127, 127]);
        assert_eq!(image.get_pixel(1, 0).0, [0, 0, 255]);

        let clipped = xfixes::GetCursorImageReply {
            width: 1,
            height: 1,
            xhot: 2,
            cursor_image: vec![0xffff_ffff],
            ..Default::default()
        };
        CursorShape::from_reply(&clipped)
            .unwrap()
            .composite(&mut image, 0, 0, 2, 1);
        assert_eq!(image.get_pixel(0, 0).0, [255, 127, 127]);
    }

    #[test]
    fn scaled_cursor_uses_the_encoded_frame_coordinate_space() {
        let mut image = RgbImage::from_pixel(2, 1, image::Rgb([255, 255, 255]));
        let cursor = xfixes::GetCursorImageReply {
            width: 2,
            height: 2,
            cursor_image: vec![0xffff_0000; 4],
            ..Default::default()
        };
        CursorShape::from_reply(&cursor)
            .unwrap()
            .composite(&mut image, 2, 0, 4, 2);
        assert_eq!(image.get_pixel(0, 0).0, [255, 255, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [255, 0, 0]);
    }

    #[test]
    fn cursor_serial_drives_shape_refresh_and_stale_shapes_are_suppressed() {
        let reply = xfixes::GetCursorImageReply {
            width: 1,
            height: 1,
            cursor_serial: 7,
            cursor_image: vec![0xffff_0000],
            ..Default::default()
        };
        let mut cursor = CursorCapture::new(true);
        assert!(cursor.needs_shape());
        cursor.update_shape(&reply).unwrap();
        assert!(!cursor.dirty);
        assert!(!cursor.needs_shape());

        // Redisplaying the same serial never refetches or rescales it.
        cursor.observe_serial(7);
        assert!(!cursor.dirty);
        assert!(!cursor.needs_shape());

        // If a notification and the authoritative reply disagree, do not
        // paint either shape in that frame; fetch once more next frame.
        cursor.observe_serial(8);
        let newer = xfixes::GetCursorImageReply {
            cursor_serial: 9,
            ..reply.clone()
        };
        cursor.update_shape(&newer).unwrap();
        assert!(cursor.dirty);
        let mut image = RgbImage::from_pixel(1, 1, image::Rgb([255, 255, 255]));
        cursor.composite_at(&mut image, 0, 0, 1, 1);
        assert_eq!(image.get_pixel(0, 0).0, [255, 255, 255]);
        assert!(cursor.needs_shape());

        cursor.update_shape(&newer).unwrap();
        assert!(!cursor.dirty);
        cursor.composite_at(&mut image, 0, 0, 1, 1);
        assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0]);
    }

    #[test]
    fn scaled_cursor_allocation_is_reused_until_geometry_changes() {
        let reply = xfixes::GetCursorImageReply {
            width: 2,
            height: 2,
            cursor_serial: 1,
            cursor_image: vec![0xffff_ffff; 4],
            ..Default::default()
        };
        let mut shape = CursorShape::from_reply(&reply).unwrap();
        let mut half = RgbImage::new(2, 1);
        shape.composite(&mut half, 0, 0, 4, 2);
        let first = shape.scaled.as_ref().unwrap();
        let first_key = first.key;
        let first_ptr = first.image.as_raw().as_ptr();

        shape.composite(&mut half, 1, 0, 4, 2);
        let reused = shape.scaled.as_ref().unwrap();
        assert_eq!(reused.key, first_key);
        assert_eq!(reused.image.as_raw().as_ptr(), first_ptr);

        let mut different = RgbImage::new(3, 2);
        shape.composite(&mut different, 0, 0, 4, 2);
        assert_ne!(shape.scaled.as_ref().unwrap().key, first_key);
    }

    #[test]
    fn pointer_position_rejects_other_screens_and_roots() {
        let pointer = QueryPointerReply {
            same_screen: true,
            root: 10,
            root_x: -4,
            root_y: 12,
            ..Default::default()
        };
        assert_eq!(pointer_position(10, &pointer), Some((-4, 12)));
        assert_eq!(pointer_position(11, &pointer), None);
        assert_eq!(
            pointer_position(
                10,
                &QueryPointerReply {
                    same_screen: false,
                    ..pointer
                }
            ),
            None
        );
    }

    #[test]
    fn event_cache_states_invalidate_and_fall_back_independently() {
        let mut geometry = RootGeometryCache::new(1920, 1080, true);
        assert!(!geometry.dirty);
        geometry.invalidate();
        assert!(geometry.dirty);
        assert!(geometry.fall_back_to_polling());
        assert!(!geometry.event_driven);
        assert!(!geometry.fall_back_to_polling());

        let mut compositor = CompositorTracker::new(20, 30, true);
        compositor.invalidate();
        assert!(compositor.dirty);
        assert!(compositor.saw_transition);
        assert!(compositor.fall_back_to_polling());
        assert!(!compositor.event_driven);

        let mut cursor = CursorCapture::new(true);
        assert!(cursor.fall_back_to_polling());
        assert_eq!(cursor.mode, CursorMode::Polling);
        assert!(cursor.needs_shape());
        assert!(!cursor.fall_back_to_polling());

        let disabled = CursorCapture::disabled();
        assert!(!disabled.needs_shape());
    }

    #[test]
    fn root_owner_epochs_republish_without_touching_the_overlay() {
        let mut publishes = 0;
        let mut overlay_actions = 0;
        // A -> NONE -> B may be observed as two notifications or coalesced
        // before the one authoritative owner query. Either transition must
        // re-notify the compositor without acquiring/releasing its overlay.
        for owner in [x11rb::NONE, 42] {
            let decision =
                overlay_sync_decision(CaptureSource::Root, false, owner, false, true, false);
            publishes += usize::from(decision.publish_inhibitor);
            overlay_actions += usize::from(decision.action != OverlaySyncAction::None);
        }
        assert_eq!(publishes, 2);
        assert_eq!(overlay_actions, 0);

        // Auto with Composite unavailable has the same inhibitor obligation.
        let decision = overlay_sync_decision(CaptureSource::Auto, false, 42, false, true, false);
        assert!(decision.publish_inhibitor);
        assert_eq!(decision.action, OverlaySyncAction::None);
    }

    #[test]
    fn overlay_decision_releases_only_at_final_none_and_reacquires_on_epoch() {
        assert_eq!(
            overlay_sync_decision(CaptureSource::Auto, true, x11rb::NONE, true, true, false).action,
            OverlaySyncAction::Release
        );
        assert_eq!(
            overlay_sync_decision(CaptureSource::Auto, true, 42, false, true, false).action,
            OverlaySyncAction::Acquire
        );
        assert_eq!(
            overlay_sync_decision(CaptureSource::Auto, true, 42, true, true, false).action,
            OverlaySyncAction::None
        );
    }

    #[test]
    fn xfixes_capture_requires_version_one() {
        assert!(!supports_xfixes_capture(0, 99));
        assert!(supports_xfixes_capture(1, 0));
        assert!(supports_xfixes_capture(5, 0));
    }

    #[test]
    fn shm_fd_requires_protocol_version_one_two() {
        assert!(!supports_shm_fd_version(0, 99));
        assert!(!supports_shm_fd_version(1, 1));
        assert!(supports_shm_fd_version(1, 2));
        assert!(supports_shm_fd_version(1, 3));
        assert!(supports_shm_fd_version(2, 0));
    }

    #[test]
    fn shm_buffer_size_uses_native_bits_and_scanline_padding() {
        let depth_24_in_32 = Format {
            depth: 24,
            bits_per_pixel: 32,
            scanline_pad: 32,
        };
        assert_eq!(
            shm_buffer_size(1280, 536, depth_24_in_32).unwrap(),
            2_744_320
        );
        assert_eq!(shm_buffer_size(1, 1, depth_24_in_32).unwrap(), 4);
        assert_eq!(shm_buffer_size(3, 1, depth_24_in_32).unwrap(), 12);

        let padded_16 = Format {
            depth: 16,
            bits_per_pixel: 16,
            scanline_pad: 32,
        };
        // Three 16-bit pixels occupy 48 bits and round up to an 8-byte row.
        assert_eq!(shm_buffer_size(3, 2, padded_16).unwrap(), 16);
        assert!(shm_buffer_size(0, 2, padded_16).is_err());
        assert!(shm_buffer_size(2, 0, padded_16).is_err());

        let invalid = Format {
            depth: 24,
            bits_per_pixel: 32,
            scanline_pad: 24,
        };
        assert!(shm_buffer_size(1, 1, invalid).is_err());
        let invalid = Format {
            depth: 24,
            bits_per_pixel: 12,
            scanline_pad: 32,
        };
        assert!(shm_buffer_size(1, 1, invalid).is_err());

        // Valid X11 dimensions can still exceed MIT-SHM's CARD32 size.
        assert!(shm_buffer_size(u16::MAX, u16::MAX, depth_24_in_32).is_err());
    }

    #[test]
    fn shm_reply_must_exactly_match_native_image_and_mapping() {
        assert_eq!(validate_shm_reply(24, 64, 128, 24, 64).unwrap(), 64);
        assert!(validate_shm_reply(24, 64, 128, 16, 64).is_err());
        assert!(validate_shm_reply(24, 64, 128, 24, 60).is_err());
        assert!(validate_shm_reply(24, 64, 128, 24, 68).is_err());
        assert!(validate_shm_reply(24, 64, 63, 24, 64).is_err());
    }

    #[test]
    fn shm_capacity_is_reused_and_only_grows() {
        assert!(shm_needs_growth(None, 64));
        assert!(!shm_needs_growth(Some(64), 64));
        assert!(!shm_needs_growth(Some(128), 64));
        assert!(shm_needs_growth(Some(63), 64));
    }

    #[test]
    fn shm_failure_uses_same_frame_core_before_disabling() {
        let calls = Cell::new(0);
        let outcome = resolve_readback(None, || {
            calls.set(calls.get() + 1);
            Ok::<_, &'static str>(5)
        });
        assert_eq!(calls.get(), 1);
        assert!(matches!(outcome, ReadbackOutcome::Image(5)));

        let calls = Cell::new(0);
        let outcome = resolve_readback(Some(Err("shm")), || {
            calls.set(calls.get() + 1);
            Ok::<_, &'static str>(7)
        });
        assert_eq!(calls.get(), 1);
        match outcome {
            ReadbackOutcome::CoreFallback { image, shm_error } => {
                assert_eq!(image, 7);
                assert_eq!(shm_error, "shm");
            }
            _ => panic!("SHM failure with a valid drawable must use core fallback"),
        }

        let calls = Cell::new(0);
        let outcome = resolve_readback(Some(Ok::<_, &'static str>(9)), || {
            calls.set(calls.get() + 1);
            Ok(10)
        });
        assert_eq!(calls.get(), 0);
        assert!(matches!(outcome, ReadbackOutcome::Image(9)));

        let calls = Cell::new(0);
        let outcome = resolve_readback(Some(Err("shm")), || {
            calls.set(calls.get() + 1);
            Err::<u8, _>("core")
        });
        assert_eq!(calls.get(), 1);
        assert!(matches!(outcome, ReadbackOutcome::Error("core")));
    }
}
