//! Native Wayland viewer. Desktop input, clipboard and grabs are confined to
//! the desktop mode. The individual-window path is read-only unless an
//! explicit scoped input mode is enabled and admitted.
//! A buffer release only frees storage. Only wp_presentation.presented earns ACK.
use super::RemoteResult;
use super::frame::{FrameInfo, RecyclableDecodedFrame};
use super::window_size::WindowSize;
use super::x11_viewer::ViewerEvent;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::memfd::{MFdFlags, memfd_create};
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

#[cfg(test)]
#[path = "wayland_viewer_clipboard_title.rs"]
mod clipboard_title;
#[path = "wayland_viewer_cursor.rs"]
mod cursor;
#[path = "wayland_viewer_damage.rs"]
mod damage;
#[path = "wayland_viewer_desktop.rs"]
mod desktop;
#[path = "wayland_viewer_display_menu.rs"]
mod display_menu;
#[cfg(feature = "remote-h264")]
#[path = "wayland_viewer_gpu.rs"]
mod gpu;
#[path = "wayland_viewer_handoff.rs"]
mod handoff;
#[path = "wayland_viewer_keyboard.rs"]
mod keyboard;
#[path = "wayland_viewer_pointer.rs"]
mod pointer;
#[cfg(all(test, feature = "backend-wayland-udev"))]
#[path = "wayland_viewer_popup_presentation.rs"]
pub(crate) mod popup_presentation;
#[path = "wayland_viewer_scale.rs"]
mod scale;

#[cfg(all(test, feature = "backend-wayland-udev"))]
thread_local! {
    static POINTER_BUTTON_DISPATCH_OBSERVER: std::cell::RefCell<Option<std::sync::Arc<std::sync::Mutex<(u64,u64)>>>> = const { std::cell::RefCell::new(None) };
}
/// Counts actual left-button Dispatch entries, including revoked early returns.
#[cfg(all(test, feature = "backend-wayland-udev"))]
pub(crate) fn with_pointer_button_dispatch_observer<T>(
    observer: std::sync::Arc<std::sync::Mutex<(u64, u64)>>,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            POINTER_BUTTON_DISPATCH_OBSERVER.with(|s| {
                s.borrow_mut().take();
            });
        }
    }
    POINTER_BUTTON_DISPATCH_OBSERVER.with(|s| {
        assert!(s.borrow().is_none());
        *s.borrow_mut() = Some(observer);
    });
    let _reset = Reset;
    run()
}

// Only observes successful commits and actually drained presented sequences.
#[cfg(all(test, feature = "backend-wayland-udev"))]
type ControlFrameObservation = std::sync::Arc<std::sync::Mutex<(Option<u64>, Option<u64>)>>;
#[cfg(all(test, feature = "backend-wayland-udev"))]
thread_local! {
    static CONTROL_FRAME_OBSERVER: std::cell::RefCell<Option<ControlFrameObservation>> = const { std::cell::RefCell::new(None) };
}
#[cfg(all(test, feature = "backend-wayland-udev"))]
pub(crate) fn with_wayland_control_frame_observer<T>(
    observer: ControlFrameObservation,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CONTROL_FRAME_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    CONTROL_FRAME_OBSERVER.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(observer);
    });
    let _reset = Reset;
    run()
}
#[cfg(all(test, feature = "backend-wayland-udev"))]
thread_local! {
    static CONTROL_SCROLL_OBSERVER: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicU64>>> = const { std::cell::RefCell::new(None) };
}
/// Observe consumed native axis groups, including dropped Waiting groups.
/// This count cannot authorize, present or enqueue an action.
#[cfg(all(test, feature = "backend-wayland-udev"))]
pub(crate) fn with_wayland_control_scroll_observer<T>(
    observer: std::sync::Arc<std::sync::atomic::AtomicU64>,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CONTROL_SCROLL_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    CONTROL_SCROLL_OBSERVER.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(observer);
    });
    let _reset = Reset;
    run()
}
/// Test-only ledger of actual drained presentation completions, never feedback injection.
#[cfg(all(test, feature = "backend-wayland-udev"))]
type PresentedTimeObservation = std::sync::Arc<std::sync::Mutex<Vec<(u64, Instant)>>>;
#[cfg(all(test, feature = "backend-wayland-udev"))]
thread_local! {
    static PRESENTED_TIME_OBSERVER: std::cell::RefCell<Option<PresentedTimeObservation>> = const { std::cell::RefCell::new(None) };
}
#[cfg(all(test, feature = "backend-wayland-udev"))]
pub(crate) fn with_wayland_presented_time_observer<T>(
    observer: PresentedTimeObservation,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PRESENTED_TIME_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    PRESENTED_TIME_OBSERVER.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(observer);
    });
    let _reset = Reset;
    run()
}
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DIMENSION: u16 = 16_384;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_RETAINED_BYTES: usize = 128 * 1024 * 1024;
// Separate bounded upload working storage, not part of the SHM allocation budget.
const MAX_UPLOAD_SCRATCH_BYTES: usize = 256 * 1024;

fn dimensions(width: u16, height: u16) -> RemoteResult<()> {
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err("Wayland viewer dimensions exceed bounded SHM capacity".into());
    }
    Ok(())
}

fn bounded_buffer_scale((width, height): (u16, u16), preferred: i32) -> u16 {
    let pixels = u64::from(width) * u64::from(height);
    let cap = (MAX_PIXELS / pixels).isqrt() as u16;
    let cap = cap.min(MAX_DIMENSION / width.max(height)).max(1);
    preferred.clamp(1, i32::from(cap)) as u16
}
/// Upload complete native-endian XRGB rows, including black letterbox pixels.
/// All scratch is caller-owned and reused; write_all handles partial writes and
/// Interrupted. No presentation or buffer lifecycle changes happen in this helper.
fn upload_xrgb(
    writer: &mut impl Write,
    image: &image::RgbImage,
    width: u16,
    height: u16,
    scratch: &mut [u8],
) -> io::Result<()> {
    dimensions(width, height)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    if image.width() == 0 || image.height() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty upload image",
        ));
    }
    let row_bytes = usize::from(width) * 4;
    if scratch.len() > MAX_UPLOAD_SCRATCH_BYTES || scratch.len() < row_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid upload scratch size",
        ));
    }
    let rows_per_chunk = scratch.len() / row_bytes;
    let encoded = u16::try_from(image.width())
        .ok()
        .zip(u16::try_from(image.height()).ok());
    let layout = encoded
        .and_then(|encoded| damage::Layout::new(encoded, (width, height)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid upload image size"))?;
    for first_y in (0..usize::from(height)).step_by(rows_per_chunk) {
        let rows = rows_per_chunk.min(usize::from(height) - first_y);
        let chunk = &mut scratch[..rows * row_bytes];
        layout.pack_rows(image.as_raw(), 0, first_y, width, chunk);
        writer.write_all(chunk)?;
    }
    Ok(())
}

pub(super) fn socket_path(display: Option<&str>) -> RemoteResult<PathBuf> {
    let name = display
        .map(str::to_owned)
        .or_else(|| std::env::var("WAYLAND_DISPLAY").ok())
        .unwrap_or_else(|| "wayland-0".into());
    if name.is_empty() || name.as_bytes().contains(&0) {
        return Err("invalid Wayland display".into());
    }
    let path = Path::new(&name);
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    if path.components().count() != 1 {
        return Err("Wayland display must be a single name or absolute path".into());
    }
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or("missing XDG_RUNTIME_DIR")?);
    if !runtime.is_absolute() {
        return Err("XDG_RUNTIME_DIR must be absolute".into());
    }
    Ok(runtime.join(path))
}
struct Pending {
    upscaled: bool,
    mapping: pointer::Mapping,
    token: u64,
    sequence: u64,
    source_epoch: u64,
    geometry_epoch: u64,
    generation: u64,
    acknowledge: bool,
    presented: bool,
    started: Instant,
}

struct ObsoleteFeedback {
    token: u64,
    started: Instant,
}

#[derive(Debug)]
pub(super) struct PresentationDiscarded;

impl std::fmt::Display for PresentationDiscarded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wayland compositor discarded frame; no presentation ACK")
    }
}

impl std::error::Error for PresentationDiscarded {}

#[derive(Clone, Copy, Debug)]
pub(super) enum PresentationTimeout {
    Current,
    Obsolete,
}

impl std::fmt::Display for PresentationTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Current => "Wayland presentation deadline expired",
            Self::Obsolete => "obsolete Wayland presentation deadline expired",
        })
    }
}

impl std::error::Error for PresentationTimeout {}

enum Failure {
    Message(&'static str),
    Discarded,
    Timeout(PresentationTimeout),
}

impl From<&'static str> for Failure {
    fn from(message: &'static str) -> Self {
        Self::Message(message)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewportRedraw {
    AwaitingAck,
    AlreadyAcked,
}
#[derive(Clone, Copy)]
struct SlotMeta {
    size: (u16, u16),
    bytes: usize,
    busy: bool,
}
struct Slot {
    id: u64,
    meta: SlotMeta,
    buffer: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    file: File,
    damage: damage::SlotDamage,
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}
#[derive(Debug, PartialEq, Eq)]
enum SlotPlan {
    Reuse(usize),
    Allocate,
    Replace(usize),
}
type RetirementScope = (u64, (u16, u16), Option<(u64, u64)>);
fn retirement_scope_matches(before: RetirementScope, after: RetirementScope) -> bool {
    before == after
}
fn storage_can_submit(pending: bool, completed: bool, slots: usize, has_idle: bool) -> bool {
    !pending && !completed && (slots < 2 || (slots == 2 && has_idle))
}
fn plan_slot(slots: &[SlotMeta], size: (u16, u16)) -> RemoteResult<SlotPlan> {
    dimensions(size.0, size.1)?;
    if slots.len() > 2 {
        return Err("Wayland SHM slot count exceeded".into());
    }
    let total = slots
        .iter()
        .try_fold(0usize, |sum, slot| sum.checked_add(slot.bytes))
        .filter(|total| *total <= MAX_RETAINED_BYTES)
        .ok_or("Wayland SHM accounting overflow")?;
    if let Some(index) = slots
        .iter()
        .position(|slot| !slot.busy && slot.size == size)
    {
        return Ok(SlotPlan::Reuse(index));
    }
    let idle = slots.iter().position(|slot| !slot.busy);
    let bytes = usize::from(size.0) * usize::from(size.1) * 4;
    let retained = total - idle.map_or(0, |index| slots[index].bytes);
    if retained
        .checked_add(bytes)
        .is_none_or(|sum| sum > MAX_RETAINED_BYTES)
    {
        return Err("Wayland retained SHM exceeds 128 MiB".into());
    }
    match idle {
        Some(index) => Ok(SlotPlan::Replace(index)),
        None if slots.len() < 2 => Ok(SlotPlan::Allocate),
        None => Err("both Wayland SHM slots remain busy".into()),
    }
}
fn control_repair_busy(
    keyboard: &keyboard::Keyboard,
    pointer: &pointer::Pointer,
    collected: &[ViewerEvent],
) -> bool {
    keyboard.revoked.is_some()
        || keyboard.pending_keys()
        || pointer.repair_busy()
        || !collected.is_empty()
}
impl State {
    fn control_collect(&mut self) {
        if !self.control_mode {
            return;
        }
        self.pointer.check();
        if let Some(reason) = self.keyboard.revoked.or(self.pointer.revoked) {
            self.keyboard.revoke(reason);
            self.pointer.revoke(reason);
            self.control_events.clear();
            return;
        }
        if !self.handoff.forwarding() {
            self.keyboard.take_events();
            self.pointer.take_events();
            self.control_events.clear();
            return;
        }
        self.control_events.extend(self.keyboard.take_events());
        let pointer_events = self.pointer.take_events();
        if pointer_events.iter().any(|event| {
            matches!(
                event,
                ViewerEvent::WaylandPointerCancel
                    | ViewerEvent::WaylandPointerButtonCancel { .. }
                    | ViewerEvent::WaylandDragRelease { cancelled: true }
            )
        }) {
            // Layout/new-frame cancellation also clears already collected pointer
            // edges. Keyboard dispatch order is retained.
            self.control_events.retain(|event| {
                matches!(
                    event,
                    ViewerEvent::Key { .. } | ViewerEvent::WaylandDragRelease { .. }
                )
            });
        }
        for event in pointer_events {
            use super::x11_viewer::WaylandPointerEventKind::{LeftDown, Motion};
            if self.pointer.gestures
                && matches!((self.control_events.last(), event),
                    (Some(ViewerEvent::WaylandPointer { frame_sequence: old, kind: Motion, .. }),
                     ViewerEvent::WaylandPointer { frame_sequence, kind: LeftDown, .. }) if *old == frame_sequence)
            {
                // The press carries the current position and the frame's only ticket.
                self.control_events.pop();
            }
            if matches!(event, ViewerEvent::WaylandDragMotion { .. })
                && let Some(last @ ViewerEvent::WaylandDragMotion { .. }) =
                    self.control_events.last_mut()
            {
                *last = event;
            } else {
                self.control_events.push(event);
            }
        }
        if self.control_events.len() > 64 {
            self.keyboard.revoke("Wayland control event bound exceeded");
            self.pointer.revoke("Wayland control event bound exceeded");
            self.control_events.clear();
        }
    }
}
struct Retirement {
    id: u64,
    bytes: usize,
    started: Instant,
}
struct SourceChange {
    started: Instant,
    accepted: bool,
}

struct OutputScale {
    name: u32,
    output: wl_output::WlOutput,
    committed: i32,
    pending: Option<i32>,
    entered: bool,
}

struct State {
    #[cfg(feature = "remote-h264")]
    gpu: gpu::State,
    #[cfg(all(test, feature = "backend-wayland-udev"))]
    popup_live: std::sync::Arc<popup_presentation::Live>,
    control_mode: bool,
    managed_control_viewport: bool,
    managed_control_preparing: bool,
    managed_resize_pending: bool,
    handoff: handoff::Handoff,
    control_events: Vec<ViewerEvent>,
    pointer: pointer::Pointer,
    keyboard: keyboard::Keyboard,
    desktop: Option<Box<desktop::Desktop>>,
    desktop_globals: desktop::Globals,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    presentation: Option<wp_presentation::WpPresentation>,
    globals: Vec<u32>,
    xrgb: bool,
    argb: bool,
    configured: bool,
    width: u16,
    height: u16,
    outputs: Vec<OutputScale>,
    preferred_scale: Option<i32>,
    proposed: Option<(u16, u16)>,
    role_id: u64,
    source_change: Option<SourceChange>,
    generation: u64,
    scope: Option<(u64, u64)>,
    pending: Option<Pending>,
    // Current and retiring commits share a two-feedback limit. Storage is
    // accounted separately and always needs its own buffer release.
    obsolete_feedback: Vec<ObsoleteFeedback>,
    viewport_redraw: Option<ViewportRedraw>,
    view_only_session: bool,
    slots: Vec<Slot>,
    retirement: Option<Retirement>,
    blocked_since: Option<Instant>,
    completed: Vec<u64>,
    closed: bool,
    failure: Option<Failure>,
}
impl State {
    fn new(width: u16, height: u16) -> Self {
        Self {
            #[cfg(feature = "remote-h264")]
            gpu: gpu::State::new(),
            #[cfg(all(test, feature = "backend-wayland-udev"))]
            popup_live: std::sync::Arc::new(popup_presentation::Live::default()),
            control_mode: false,
            managed_control_viewport: false,
            managed_control_preparing: false,
            managed_resize_pending: false,
            control_events: Vec::new(),
            handoff: handoff::Handoff::default(),
            pointer: pointer::Pointer::default(),
            keyboard: keyboard::Keyboard::default(),
            desktop: None,
            desktop_globals: desktop::Globals::default(),
            compositor: None,
            shm: None,
            wm: None,
            presentation: None,
            globals: Vec::new(),
            xrgb: false,
            argb: false,
            configured: false,
            width,
            height,
            outputs: Vec::new(),
            preferred_scale: None,
            proposed: None,
            role_id: 1,
            source_change: None,
            generation: 1,
            scope: None,
            pending: None,
            obsolete_feedback: Vec::with_capacity(2),
            viewport_redraw: None,
            view_only_session: false,
            slots: Vec::new(),
            retirement: None,
            blocked_since: None,
            completed: Vec::new(),
            closed: false,
            failure: None,
        }
    }

    fn buffer_scale(&self) -> u16 {
        let preference = self.preferred_scale.unwrap_or_else(|| {
            self.outputs
                .iter()
                .filter(|output| output.entered)
                .map(|output| output.committed)
                .max()
                .unwrap_or(1)
        });
        bounded_buffer_scale((self.width, self.height), preference)
    }

    fn buffer_size(&self) -> (u16, u16) {
        let scale = self.buffer_scale();
        (self.width * scale, self.height * scale)
    }

    fn scale_changed(&mut self, previous: u16) {
        if self.configured && previous != self.buffer_scale() {
            self.resize_viewport();
        }
    }

    fn pump(&mut self, conn: &Connection, queue: &mut EventQueue<Self>) -> RemoteResult<bool> {
        let pumped = pump_connection(conn, queue, self);
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        if pumped.is_err() || self.closed {
            self.popup_live.end();
        }
        let work = pumped?;
        self.control_collect();
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        CONTROL_SCROLL_OBSERVER.with(|slot| {
            if let Some(observer) = slot.borrow().as_ref() {
                observer.store(
                    self.pointer.scroll_frames_observed,
                    std::sync::atomic::Ordering::Release,
                );
            }
        });
        if self.pending.as_ref().is_some_and(|p| p.presented) {
            self.pending = None;
        }
        // Released storage remains allocated and charged until reused or safely
        // replaced. Presentation alone never makes its bytes writable.
        if self.storage_blocked() {
            self.blocked_since.get_or_insert_with(Instant::now);
        } else {
            self.blocked_since = None;
        }
        Ok(work)
    }

    fn feedback_deadline(&self) -> Option<(Instant, PresentationTimeout)> {
        self.pending
            .iter()
            .map(|p| (p.started + TIMEOUT, PresentationTimeout::Current))
            .chain(
                self.obsolete_feedback
                    .iter()
                    .map(|f| (f.started + TIMEOUT, PresentationTimeout::Obsolete)),
            )
            .chain(
                self.desktop
                    .as_ref()
                    .and_then(|d| d.background_deadline())
                    .map(|at| (at, PresentationTimeout::Current)),
            )
            .min_by_key(|(at, _)| *at)
    }

    fn check(&mut self) -> RemoteResult<()> {
        if let Some(d) = &self.desktop {
            d.check()?;
        }
        self.handoff.check()?;
        if let Some(failure) = &self.failure {
            return Err(match failure {
                Failure::Message(message) => (*message).into(),
                Failure::Discarded => PresentationDiscarded.into(),
                Failure::Timeout(timeout) => (*timeout).into(),
            });
        }
        if let Some(retirement) = &self.retirement {
            if retirement.started.elapsed() >= TIMEOUT {
                return Err("Wayland SHM retirement deadline expired".into());
            }
            let total = self.slots.iter().try_fold(retirement.bytes, |sum, slot| {
                sum.checked_add(slot.meta.bytes)
            });
            if total.is_none_or(|bytes| bytes > MAX_RETAINED_BYTES) {
                return Err("Wayland retiring SHM exceeds 128 MiB".into());
            }
        }
        if let Some((at, reason)) = self.feedback_deadline()
            && Instant::now() >= at
        {
            return Err(reason.into());
        }
        if self
            .source_change
            .as_ref()
            .is_some_and(|change| change.started.elapsed() >= TIMEOUT)
        {
            return Err("Wayland source switch deadline expired".into());
        }
        if self.blocked_since.is_some_and(|at| at.elapsed() >= TIMEOUT) && self.storage_blocked() {
            return Err("both Wayland frame buffers remained busy past deadline".into());
        }
        Ok(())
    }

    fn storage_blocked(&self) -> bool {
        #[cfg(feature = "remote-h264")]
        if self.gpu.storage_blocked() {
            return true;
        }
        self.slots.iter().filter(|slot| slot.meta.busy).count() >= 2
    }
    fn invalidate_layout(&mut self) {
        self.pointer.revoke("Wayland pointer geometry changed");
        if self.keyboard.requested {
            self.keyboard.revoke("Wayland viewer geometry changed");
        }
        self.invalidate_viewport();
    }

    fn invalidate_viewport(&mut self) {
        if let Some(d) = &mut self.desktop {
            d.invalidate();
        }
        self.invalidate_backing();
    }

    fn invalidate_backing(&mut self) {
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        self.popup_live.invalidate();
        // Even a resize-and-restore invalidates every cached destination.
        for slot in &mut self.slots {
            slot.damage = damage::SlotDamage::default();
        }
        #[cfg(feature = "remote-h264")]
        self.gpu.invalidate_backings();
        self.generation = match self.generation.checked_add(1) {
            Some(next) => next,
            None => {
                self.failure = Some("Wayland surface generation exhausted".into());
                return;
            }
        };
    }

    fn is_view_only_session(&self) -> bool {
        self.view_only_session && !self.keyboard.requested && !self.pointer.requested
    }

    fn supports_continuous_viewport(&self) -> bool {
        self.is_view_only_session() || self.managed_control_viewport || self.desktop.is_some()
    }

    fn pending_is_obsolete(&self, pending: &Pending) -> bool {
        self.supports_continuous_viewport()
            && self.viewport_redraw.is_some()
            && pending.generation != self.generation
    }

    fn advance_generation(&mut self) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !pending.presented && !self.pending_is_obsolete(pending))
            || !self.completed.is_empty()
        {
            self.failure = Some("Wayland surface changed before presentation completed".into());
        }
        if self.managed_control_preparing {
            // The new role has no input lease yet. Refresh its mapping without
            // tearing down the clean local seat before the first native proof.
            self.pointer.invalidate_mapping();
            self.invalidate_viewport();
        } else {
            self.invalidate_layout();
        }
        self.completed.clear();
    }

    fn resize_viewport(&mut self) {
        self.queue_redraw(false);
    }

    fn queue_redraw(&mut self, retry_discarded: bool) {
        if !self.supports_continuous_viewport() {
            self.advance_generation();
            return;
        }
        let acknowledge = self.viewport_redraw == Some(ViewportRedraw::AwaitingAck)
            || !self.completed.is_empty()
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.acknowledge && !pending.presented);
        if self.managed_control_viewport {
            self.pointer.invalidate_mapping();
            self.managed_resize_pending = true;
        }
        if retry_discarded && let Some(desktop) = &mut self.desktop {
            desktop.discard_picture();
            self.invalidate_backing();
        } else {
            self.invalidate_viewport();
        }
        self.viewport_redraw = Some(if acknowledge {
            ViewportRedraw::AwaitingAck
        } else {
            ViewportRedraw::AlreadyAcked
        });
        self.completed.clear();
    }

    fn finish_feedback(&mut self, token: u64, presented: bool) -> Result<(), Failure> {
        if let Some(index) = self
            .obsolete_feedback
            .iter()
            .position(|feedback| feedback.token == token)
        {
            let feedback = self.obsolete_feedback.swap_remove(index);
            if feedback.started.elapsed() >= TIMEOUT {
                return Err(Failure::Timeout(PresentationTimeout::Obsolete));
            }
            return Ok(());
        }
        let obsolete = self
            .pending
            .as_ref()
            .is_some_and(|p| self.pending_is_obsolete(p));
        let pending = self
            .pending
            .as_mut()
            .filter(|p| p.token == token && !p.presented)
            .ok_or("stale or duplicate Wayland presentation feedback")?;
        if pending.started.elapsed() >= TIMEOUT {
            return Err(Failure::Timeout(PresentationTimeout::Current));
        }
        if obsolete {
            pending.presented = true;
            return Ok(());
        }
        if pending.generation != self.generation
            || self.scope != Some((pending.source_epoch, pending.geometry_epoch))
        {
            return Err("stale or duplicate Wayland presentation feedback".into());
        }
        if !presented {
            if self.desktop.as_mut().is_some_and(|d| {
                d.retry_discarded(pending.started, Instant::now(), pending.upscaled)
            }) {
                // A desktop may be temporarily covered. Invalidate input,
                // repaint our retained image and wait for the replacement
                // commit's own feedback. Window leases stay terminal.
                self.queue_redraw(true);
                self.pending = None;
                return Ok(());
            }
            return Err(Failure::Discarded);
        }
        pending.presented = true;
        if let Some(d) = &mut self.desktop {
            d.presented(pending.mapping);
        }
        if pending.acknowledge {
            if !self.completed.is_empty() {
                return Err("unconsumed Wayland presentation completion".into());
            }
            self.pointer.presented(pending.mapping);
            self.completed.push(pending.sequence);
        }
        Ok(())
    }

    fn retire_presentation(&mut self) -> RemoteResult<()> {
        self.scope = None;
        self.completed.clear();
        self.viewport_redraw = None;
        if let Some(previous) = self.pending.take()
            && !previous.presented
        {
            self.retire_feedback(previous);
        }
        self.check()
    }

    fn retire_feedback(&mut self, pending: Pending) {
        self.obsolete_feedback.push(ObsoleteFeedback {
            token: pending.token,
            started: pending.started,
        });
    }
}

struct ViewerSurface {
    viewport: Option<wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport>,
    surface: wl_surface::WlSurface,
    xdg_surface: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
}

impl ViewerSurface {
    fn create(state: &State, qh: &QueueHandle<State>, title: &str) -> Self {
        let id = state.role_id;
        let surface = state.compositor.as_ref().unwrap().create_surface(qh, id);
        surface.set_buffer_scale(1);
        let xdg_surface = state.wm.as_ref().unwrap().get_xdg_surface(&surface, qh, id);
        let toplevel = xdg_surface.get_toplevel(qh, id);
        toplevel.set_title(title.to_owned());
        toplevel.set_app_id("jwm-remote-readonly".into());
        surface.commit();
        Self {
            viewport: None,
            surface,
            xdg_surface,
            toplevel,
        }
    }

    fn destroy(&mut self) {
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        // Supersede the last picture even on compositors that defer discarding
        // feedback until the final reference to the old surface goes away.
        // Only an actual feedback event can retire the old presentation token.
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        self.toplevel.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
    }
}

// Discover the actual viewer globals before allocating a window. The GPU
// doctor stops here and uses only linux-dmabuf feedback and buffer creation.
struct Unmapped {
    registry: wl_registry::WlRegistry,
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
}

impl Unmapped {
    fn open(stream: UnixStream, width: u16, height: u16, deadline: Instant) -> RemoteResult<Self> {
        stream.set_nonblocking(true)?;
        let conn = Connection::from_socket(stream)?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut state = State::new(width, height);
        // Bounded nonblocking pumping instead of an unbounded roundtrip.
        while state.compositor.is_none()
            || state.shm.is_none()
            || state.wm.is_none()
            || state.presentation.is_none()
            || !state.xrgb
        {
            pump_connection(&conn, &mut queue, &mut state)?;
            if Instant::now() >= deadline {
                return Err(
                    "Wayland viewer requires compositor, XRGB SHM, xdg-shell and wp_presentation"
                        .into(),
                );
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(Self {
            registry,
            conn,
            queue,
            state,
        })
    }
}

pub(super) struct WaylandViewer {
    #[cfg(all(test, feature = "backend-wayland-udev"))]
    popup_presentation: popup_presentation::Bridge,
    registry: wl_registry::WlRegistry,
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    role: ViewerSurface,
    base_title: String,
    pointer_title_status: Option<&'static str>,
    token: u64,
    slot_identity: u64,
    upload_scratch: Box<[u8]>,
    // Retain the actual submitted predecessor, not the last received frame.
    // Tile snapshots can patch this canvas across latest-only mailbox drops.
    last_frame: Option<RecyclableDecodedFrame>,
    #[cfg(feature = "remote-h264")]
    last_native: Option<(ffmpeg_next::frame::Video, super::frame::FrameInfo)>,
    write_pending: std::cell::Cell<bool>,
}
impl WaylandViewer {
    pub(super) fn connect(
        display: Option<&str>,
        width: u16,
        height: u16,
        window_size: Option<WindowSize>,
        title: &str,
    ) -> RemoteResult<Self> {
        let stream = jwm_ipc_transport::connect(&socket_path(display)?, TIMEOUT)?;
        Self::connect_stream(stream, width, height, window_size, title)
    }
    #[cfg(all(test, feature = "backend-wayland-udev"))]
    pub(crate) fn connect_test_stream(
        stream: UnixStream,
        width: u16,
        height: u16,
        window_size: Option<WindowSize>,
        title: &str,
    ) -> RemoteResult<Self> {
        Self::connect_stream(stream, width, height, window_size, title)
    }
    fn connect_stream(
        stream: UnixStream,
        width: u16,
        height: u16,
        window_size: Option<WindowSize>,
        title: &str,
    ) -> RemoteResult<Self> {
        let (width, height) = window_size.map_or((width, height), |s| (s.width, s.height));
        dimensions(width, height)?;
        if title.len() > 1024 || title.as_bytes().contains(&0) {
            return Err("invalid Wayland viewer title".into());
        }
        let deadline = Instant::now() + TIMEOUT;
        let Unmapped {
            registry,
            conn,
            mut queue,
            mut state,
        } = Unmapped::open(stream, width, height, deadline)?;
        let qh = queue.handle();
        let role = ViewerSurface::create(&state, &qh, title);
        while !state.configured {
            pump_connection(&conn, &mut queue, &mut state)?;
            if state.closed {
                return Err("Wayland viewer closed during configuration".into());
            }
            if Instant::now() >= deadline {
                return Err("Wayland viewer configure deadline expired".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(Self {
            registry,
            conn,
            queue,
            state,
            role,
            base_title: title.to_owned(),
            pointer_title_status: None,
            token: 0,
            slot_identity: 0,
            upload_scratch: vec![0; MAX_UPLOAD_SCRATCH_BYTES].into_boxed_slice(),
            last_frame: None,
            #[cfg(feature = "remote-h264")]
            last_native: None,
            write_pending: std::cell::Cell::new(false),
            #[cfg(all(test, feature = "backend-wayland-udev"))]
            popup_presentation: popup_presentation::Bridge::default(),
        })
    }
    fn pump(&mut self) -> RemoteResult<bool> {
        self.state.pump(&self.conn, &mut self.queue)
    }
    pub(super) fn enable_view_only_session(&mut self) {
        self.state.view_only_session = true;
    }
    fn keyboard_fence(&mut self, deadline: Instant) -> RemoteResult<()> {
        let id = self
            .state
            .keyboard
            .fence
            .checked_add(1)
            .ok_or("keyboard fence exhausted")?;
        self.state.keyboard.fence = id;
        self.conn
            .display()
            .sync(&self.queue.handle(), keyboard::KeyboardFence(id));
        while self.state.keyboard.fence_done != id {
            self.pump()?;
            self.state.keyboard.check()?;
            if self.state.closed || Instant::now() >= deadline {
                self.state
                    .keyboard
                    .revoke("Wayland keyboard fence closed or expired");
                return self.state.keyboard.check();
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
    pub(super) fn enable_wayland_control(
        &mut self,
        scroll_enabled: bool,
        horizontal_enabled: bool,
        managed_viewport: bool,
        gestures: bool,
    ) -> RemoteResult<[u8; 32]> {
        if self.state.keyboard.requested || self.state.pointer.requested || self.state.control_mode
        {
            return Err(
                "Wayland control cannot be re-enabled or combined with an input mode".into(),
            );
        }
        let deadline = Instant::now() + TIMEOUT;
        let fresh_role = managed_viewport && self.state.is_view_only_session();
        if fresh_role {
            self.state.keyboard.reset_for_new_role();
        }
        self.keyboard_fence(deadline)?;
        if fresh_role {
            self.state.pointer.reset_for_new_role();
        }
        if self.state.keyboard.ambiguous || self.state.keyboard.seats.len() != 1 {
            return Err("Wayland control requires exactly one unambiguous seat".into());
        }
        let (name, version) = self.state.keyboard.seats[0];
        if version < 5 {
            return Err("Wayland control requires a frame-capable seat".into());
        }
        self.state.control_mode = true;
        self.state.managed_control_viewport = managed_viewport;
        self.state.managed_control_preparing = fresh_role;
        self.state.pointer.scroll_enabled = scroll_enabled;
        self.state.pointer.horizontal_enabled = horizontal_enabled;
        self.state.pointer.gestures = gestures;
        self.state.keyboard.requested = true;
        self.state.pointer.requested = true;
        self.state.keyboard.surface = Some(self.role.surface.clone());
        self.state.pointer.surface = Some(self.role.surface.clone());
        let seat = self
            .registry
            .bind::<wayland_client::protocol::wl_seat::WlSeat, _, _>(
                name,
                version.min(7),
                &self.queue.handle(),
                (),
            );
        self.state.keyboard.seat = Some(seat.clone());
        self.state.pointer.seat = Some(seat);
        self.role.toplevel.set_app_id("jwm-remote-control".into());
        loop {
            self.pump()?;
            self.state.keyboard.check()?;
            if let Some(digest) = self.state.keyboard.digest {
                if self.state.pointer.device.is_some() {
                    return Ok(digest);
                }
            }
            if self.state.closed || Instant::now() >= deadline {
                self.disable_wayland_control();
                return Err("Wayland control initialization expired".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    /// A close or a managed configure awaiting presentation defers admission.
    pub(super) fn check_wayland_control(&mut self, initial: bool) -> RemoteResult<bool> {
        if !self.state.control_mode {
            return Err("Wayland control is disabled".into());
        }
        self.fence_pointer_events_inner(true)?;
        self.state.control_collect();
        self.state.keyboard.check()?;
        if self.state.closed {
            return Ok(false);
        }
        if initial && self.state.managed_resize_pending {
            return Ok(false);
        }
        if initial
            && (!self.state.handoff.forwarding()
                || !self.state.keyboard.clean_ready()
                || !self.state.pointer.locally_ready()
                || self.state.control_events.iter().any(|event| {
                    matches!(
                        event,
                        ViewerEvent::Key { .. }
                            | ViewerEvent::WaylandPointer { .. }
                            | ViewerEvent::WaylandDragMotion { .. }
                            | ViewerEvent::WaylandDragRelease { .. }
                            | ViewerEvent::WaylandPointerButtonCancel { pressed: true }
                    )
                })
                || self.state.pointer.control_busy())
        {
            self.disable_wayland_control();
            return Err("Wayland control requires clean dual focus and actual presentation".into());
        }
        if initial {
            self.state.managed_control_preparing = false;
        }
        Ok(true)
    }
    pub(super) fn disable_wayland_control(&mut self) {
        self.state.managed_control_preparing = false;
        if self.state.handoff.enabled {
            self.state.handoff.fail("local control disabled");
        }
        self.state
            .keyboard
            .revoke("Wayland control permanently disabled");
        self.state
            .pointer
            .revoke("Wayland control permanently disabled");
        self.state.control_events.clear();
    }
    pub(super) fn release_managed_control(&mut self) -> RemoteResult<()> {
        if self.state.is_view_only_session() {
            return Ok(());
        }
        if !self.state.control_mode || self.state.handoff.enabled {
            return Err("managed release requires one-shot Wayland control".into());
        }
        self.disable_wayland_control();
        if let Some(keyboard) = self.state.keyboard.device.take() {
            keyboard.release();
        }
        if let Some(pointer) = self.state.pointer.device.take() {
            pointer.release();
        }
        // Combined control binds one seat and uses the same proxy for both devices.
        self.state.pointer.seat = None;
        if let Some(seat) = self.state.keyboard.seat.take() {
            seat.release();
        }
        self.state.keyboard.requested = false;
        self.state.pointer.requested = false;
        self.state.control_mode = false;
        self.state.managed_control_viewport = false;
        self.state.managed_resize_pending = false;
        self.enable_view_only_session();
        self.prepare_wait()
    }
    pub(super) fn managed_control_focus_left(&self) -> bool {
        let reasons = [self.state.keyboard.revoked, self.state.pointer.revoked];
        self.state.control_mode
            && !self.state.handoff.enabled
            && self.state.failure.is_none()
            && reasons.iter().any(Option::is_some)
            && reasons.into_iter().flatten().all(|reason| {
                matches!(
                    reason,
                    keyboard::FOCUS_LEFT | pointer::FOCUS_LEFT | pointer::WINDOW_DEACTIVATED
                )
            })
    }

    pub(super) fn managed_layout_generation(&self) -> Option<u64> {
        self.state
            .managed_control_viewport
            .then_some(self.state.generation)
    }

    pub(super) fn managed_control_focus_ready(&self) -> bool {
        self.state.managed_control_viewport
            && self.state.keyboard.clean_ready()
            && self.state.pointer.focus_ready()
    }
    pub(super) fn enable_wayland_keyboard(
        &mut self,
        _display: Option<&str>,
    ) -> RemoteResult<[u8; 32]> {
        if self.state.keyboard.requested || self.state.pointer.requested {
            return Err("Wayland keyboard cannot be re-enabled or combined with pointer".into());
        }
        // Enumerate without binding any seat in the default read-only path.
        let deadline = Instant::now() + TIMEOUT;
        self.keyboard_fence(deadline)?;
        if self.state.keyboard.ambiguous || self.state.keyboard.seats.len() != 1 {
            return Err("Wayland keyboard requires exactly one unambiguous seat".into());
        }
        let (name, version) = self.state.keyboard.seats[0];
        if version < 4 {
            return Err("Wayland keyboard requires repeat-info capable seat".into());
        }
        self.state.keyboard.requested = true;
        self.role.toplevel.set_app_id("jwm-remote-keyboard".into());
        self.state.keyboard.surface = Some(self.role.surface.clone());
        self.state.keyboard.seat = Some(
            self.registry
                .bind::<wayland_client::protocol::wl_seat::WlSeat, _, _>(
                    name,
                    version.min(7),
                    &self.queue.handle(),
                    (),
                ),
        );
        loop {
            self.pump()?;
            self.state.keyboard.check()?;
            if self.state.closed || Instant::now() >= deadline {
                self.state
                    .keyboard
                    .revoke("Wayland keyboard initialization expired");
                return Err("Wayland keyboard initialization expired".into());
            }
            if let Some(digest) = self.state.keyboard.digest {
                return Ok(digest);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    pub(super) fn check_wayland_keyboard(&mut self, initial: bool) -> RemoteResult<()> {
        if !self.state.keyboard.requested {
            return Err("Wayland keyboard is disabled".into());
        }
        let deadline = Instant::now() + TIMEOUT;
        self.keyboard_fence(deadline)?;
        if initial {
            if self.state.keyboard.pending_keys() {
                self.state
                    .keyboard
                    .revoke("local keyboard input preceded lease activation");
                return self.state.keyboard.check();
            }
            while !self.state.keyboard.clean_ready() {
                self.pump()?;
                self.state.keyboard.check()?;
                if self.state.keyboard.pending_keys() {
                    self.state
                        .keyboard
                        .revoke("local keyboard input preceded lease activation");
                    return self.state.keyboard.check();
                }
                if self.state.closed || Instant::now() >= deadline {
                    self.state
                        .keyboard
                        .revoke("Wayland keyboard did not acquire clean own-surface focus");
                    return self.state.keyboard.check();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        self.state.keyboard.check()
    }
    pub(super) fn disable_wayland_keyboard(&mut self) {
        self.state
            .keyboard
            .revoke("Wayland keyboard permanently disabled");
    }
    pub(super) fn enable_wayland_pointer(
        &mut self,
        scroll_enabled: bool,
        horizontal_enabled: bool,
    ) -> RemoteResult<()> {
        if self.state.pointer.requested || self.state.keyboard.requested {
            return Err("Wayland pointer cannot be re-enabled or combined with keyboard".into());
        }
        let deadline = Instant::now() + TIMEOUT;
        self.keyboard_fence(deadline)?; // Enumeration fence only; binds no keyboard.
        if self.state.keyboard.ambiguous || self.state.keyboard.seats.len() != 1 {
            return Err("Wayland pointer requires exactly one seat".into());
        }
        let (name, version) = self.state.keyboard.seats[0];
        if version < 5 {
            return Err("Wayland pointer requires frame-capable seat".into());
        }
        self.state.pointer.requested = true;
        self.state.pointer.scroll_enabled = scroll_enabled;
        self.state.pointer.horizontal_enabled = horizontal_enabled;
        self.state.pointer.surface = Some(self.role.surface.clone());
        self.role.toplevel.set_app_id("jwm-remote-pointer".into());
        self.state.pointer.seat = Some(self.registry.bind(
            name,
            version.min(7),
            &self.queue.handle(),
            pointer::PointerSeat,
        ));
        loop {
            self.pump()?;
            if let Some(reason) = self.state.pointer.revoked {
                return Err(reason.into());
            }
            if self.state.closed || Instant::now() >= deadline {
                self.state
                    .pointer
                    .revoke("Wayland pointer initialization expired");
                return Err("Wayland pointer initialization expired".into());
            }
            if self.state.pointer.device.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    pub(super) fn wayland_pointer_ready(&mut self, sequence: Option<u64>) -> RemoteResult<()> {
        if !self.state.pointer.requested
            || !(self.state.pointer.scroll_enabled || self.state.pointer.horizontal_enabled)
            || self.state.pointer.revoked.is_some()
            || self.state.pointer.ready() == sequence
        {
            return Ok(());
        }
        // A rising Ready gate must not promote scroll already queued by the
        // compositor while Waiting. Keep admission closed through a real sync.
        if self.state.control_mode {
            // These edges may already have left Pointer.completed for the
            // ordered combined queue. A new gate cannot authorize old scroll.
            self.state.control_events.retain(|event| {
                !matches!(
                    event,
                    ViewerEvent::WaylandPointer {
                        kind: super::x11_viewer::WaylandPointerEventKind::ScrollUp
                            | super::x11_viewer::WaylandPointerEventKind::ScrollDown
                            | super::x11_viewer::WaylandPointerEventKind::ScrollLeft
                            | super::x11_viewer::WaylandPointerEventKind::ScrollRight,
                        ..
                    }
                )
            });
        }
        self.state.pointer.set_ready(None);
        if sequence.is_none() || self.state.pointer.revoked.is_some() {
            return Ok(());
        }
        let snapshot = (
            self.state.generation,
            self.viewport(),
            self.state.scope,
            self.state.pointer.mapping(),
        );
        self.fence_pointer_events_inner(true)?;
        if self.state.pointer.revoked.is_none()
            && !self.state.closed
            && snapshot
                == (
                    self.state.generation,
                    self.viewport(),
                    self.state.scope,
                    self.state.pointer.mapping(),
                )
            && snapshot.3.is_some_and(|map| Some(map.sequence) == sequence)
            && self.state.pointer.locally_ready()
        {
            self.state.pointer.set_ready(sequence);
        }
        Ok(())
    }
    #[cfg(all(test, feature = "backend-wayland-udev"))]
    pub(crate) fn scroll_frames_observed_for_test(&self) -> u64 {
        self.state.pointer.scroll_frames_observed
    }
    /// Snapshot after normal event polling; no dispatch, focus change or release.
    pub(super) fn wayland_pointer_repair_busy(&self) -> bool {
        self.state.pointer.repair_busy()
    }
    /// Read-only local state after polling. Pending releases remain queued and
    /// unfinished device frames retain their original timeout.
    #[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
    pub(super) fn wayland_control_clean_for_resume(&self) -> bool {
        self.state.keyboard.clean_ready() && !self.wayland_control_repair_busy()
    }
    pub(super) fn wayland_control_repair_busy(&self) -> bool {
        self.state.control_mode
            && (self.state.closed
                || self.state.failure.is_some()
                || control_repair_busy(
                    &self.state.keyboard,
                    &self.state.pointer,
                    &self.state.control_events,
                ))
    }
    pub(super) fn wayland_pointer_presented(&mut self, sequence: u64) {
        self.state.pointer.confirm(sequence);
        if self
            .state
            .pointer
            .mapping()
            .is_some_and(|map| map.sequence == sequence)
        {
            self.state.managed_resize_pending = false;
        }
    }
    /// A host Ready is not local scroll readiness until the event-history fence
    /// completed for this exact currently presented mapping.
    pub(super) fn local_scroll_ready(&self, sequence: u64) -> bool {
        !(self.state.pointer.scroll_enabled || self.state.pointer.horizontal_enabled)
            || (self.state.pointer.ready() == Some(sequence)
                && self
                    .state
                    .pointer
                    .mapping()
                    .is_some_and(|map| map.sequence == sequence)
                && self.state.pointer.locally_ready())
    }
    pub(super) fn set_wayland_pointer_status(&mut self, status: &'static str) {
        let status = if self.state.pointer.revoked.is_some() {
            "Pointer: Revoked"
        } else if !self.state.pointer.locally_ready() {
            "Pointer: Waiting for local focus/presentation"
        } else if (self.state.pointer.scroll_enabled || self.state.pointer.horizontal_enabled)
            && !self
                .state
                .pointer
                .mapping()
                .is_some_and(|map| self.local_scroll_ready(map.sequence))
        {
            "Pointer: Waiting for local scroll synchronization"
        } else {
            status
        };
        if pointer_title_status_changed(&mut self.pointer_title_status, status) {
            self.role
                .toplevel
                .set_title(format!("{} — {status}", self.base_title));
        }
    }
    fn fence_pointer_events(&mut self) -> RemoteResult<()> {
        self.fence_pointer_events_inner(false)
    }
    fn fence_pointer_events_inner(&mut self, force: bool) -> RemoteResult<()> {
        // A close discards the entire input batch; it does not need a new
        // admission fence and must not manufacture an input-history failure.
        if self.state.closed {
            return Ok(());
        }
        if !force && !self.state.pointer.needs_fence() {
            return Ok(());
        }
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        run_pointer_fence_hook();
        let Some(id) = self.state.pointer.begin_fence() else {
            return Ok(());
        };
        self.conn
            .display()
            .sync(&self.queue.handle(), pointer::PointerFence(id));
        let deadline = Instant::now() + TIMEOUT;
        while self.state.pointer.fence_done != id {
            if let Err(error) = self.pump() {
                self.state
                    .pointer
                    .revoke("Wayland pointer history fence failed");
                return Err(error);
            }
            self.state.pointer.check();
            if self.state.closed {
                return Ok(());
            }
            if Instant::now() >= deadline {
                self.state
                    .pointer
                    .revoke("Wayland pointer history fence expired");
                return Ok(());
            }
            if self.state.pointer.revoked.is_some() {
                return Ok(());
            }
            if self.state.pointer.fence_done != id {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }
    pub(super) fn is_desktop_viewer(&self) -> bool {
        self.state.desktop.is_some()
    }
    pub(super) fn poll_events(&mut self) -> RemoteResult<Vec<ViewerEvent>> {
        self.pump()?;
        if let Some(desktop) = &mut self.state.desktop {
            let now = Instant::now();
            desktop.expire_delays(now);
            desktop.repeat_menu_arrow(now, self.state.closed);
            desktop.poll_file_drop(now, self.state.closed);
            self.paint_display_menu();
            self.paint_cursor_plane()?;
            self.desktop_title();
            // The transport loop writes ACKs after polling local events.
            // Keep this batch until the peer knows the newly drawn scope.
            if !self.state.closed && !self.state.completed.is_empty() {
                return Ok(Vec::new());
            }
            return Ok(self
                .state
                .desktop
                .as_mut()
                .unwrap()
                .events(self.state.closed));
        }
        // An input frame does not fence xdg/registry history. Synchronize the
        // same connection before releasing this batch, never future events.
        if self.state.control_mode {
            self.fence_pointer_events_inner(true)?;
            self.state.control_collect();
            self.state.keyboard.check()?;
            if self.state.closed {
                self.state.control_events.clear();
                return Ok(vec![ViewerEvent::Close]);
            }
            return Ok(std::mem::take(&mut self.state.control_events));
        }
        self.fence_pointer_events()?;
        let mut events = self.state.keyboard.take_events();
        events.extend(self.state.pointer.take_events());
        if self.state.closed {
            events.clear();
            events.push(ViewerEvent::Close);
        }
        Ok(events)
    }
    pub(super) fn viewport(&self) -> (u16, u16) {
        (self.state.width, self.state.height)
    }
    pub(super) fn can_submit_frame(&self) -> bool {
        let pending_blocks =
            self.state.pending.as_ref().is_some_and(|pending| {
                !pending.presented && !self.state.pending_is_obsolete(pending)
            });
        #[cfg(feature = "remote-h264")]
        if self.state.gpu.storage_blocked() {
            return false;
        }
        !self.state.closed
            && self.state.configured
            && !self
                .state
                .desktop
                .as_ref()
                .is_some_and(|d| d.retry_pending(Instant::now()))
            && self.state.obsolete_feedback.len()
                + usize::from(self.state.pending.as_ref().is_some_and(|p| !p.presented))
                < 2
            && self
                .state
                .source_change
                .as_ref()
                .is_none_or(|change| change.accepted)
            && self.state.retirement.is_none()
            && storage_can_submit(
                pending_blocks,
                !self.state.completed.is_empty(),
                self.state.slots.len(),
                self.state.slots.iter().any(|slot| !slot.meta.busy),
            )
            && self.state.failure.is_none()
    }
    pub(super) fn draw_recyclable(&mut self, frame: RecyclableDecodedFrame) -> RemoteResult<bool> {
        self.draw_rgb(frame, true)
    }

    pub(super) fn draw_rgb(
        &mut self,
        mut frame: RecyclableDecodedFrame,
        acknowledge: bool,
    ) -> RemoteResult<bool> {
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        self.state.popup_live.invalidate();
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        if self.popup_presentation.occupied() {
            return Ok(false);
        }
        self.pump()?;
        #[cfg(feature = "remote-h264")]
        self.state.gpu.invalidate_backings();
        if !self.can_submit_frame() {
            return Ok(false);
        }
        let scope = (frame.source_epoch(), frame.geometry_epoch());
        self.prepare_draw_scope(scope)?;
        let Some((index, upload)) = self.prepare_slot(frame.dimensions())? else {
            return Ok(false);
        };
        if let Some(previous) = self.last_frame.as_mut() {
            frame.reuse_canvas_from(previous);
        }
        let delta = incremental_damage(self.last_frame.as_ref(), &frame, upload.size);
        // Replace immediately after transferring its RGB allocation. On any
        // upload error below the session ends without attaching partial pixels.
        self.last_frame = None;
        self.commit_prepared(index, upload, &frame, delta, acknowledge)?;
        #[cfg(feature = "remote-h264")]
        {
            self.last_native = None;
            self.state.gpu.leave_native();
        }
        self.last_frame = Some(frame);
        Ok(true)
    }

    fn prepare_draw_scope(&mut self, scope: (u64, u64)) -> RemoteResult<()> {
        self.state.pointer.invalidate_frame_mapping();
        if self.state.scope.is_some_and(|old| old.0 != scope.0) {
            return self.invalidate_source(String::new(), false);
        }
        if self.state.scope.is_some_and(|old| old != scope) {
            self.state.advance_generation();
        }
        self.state.check()
    }

    fn prepare_slot(
        &mut self,
        encoded: (u32, u32),
    ) -> RemoteResult<Option<(usize, scale::Upload)>> {
        let encoded = (u16::try_from(encoded.0)?, u16::try_from(encoded.1)?);
        super::frame::validate_dimensions(encoded.0, encoded.1)?;
        // The retirement fence can dispatch a newer configure. Replan after
        // the old storage is retired, before writing a replacement buffer.
        while !self.state.closed {
            let upload = self.state.upload_plan(encoded);
            let (width, height) = upload.size;
            let metas: Vec<_> = self.state.slots.iter().map(|slot| slot.meta).collect();
            match plan_slot(&metas, (width, height))? {
                SlotPlan::Reuse(index) => return Ok(Some((index, upload))),
                SlotPlan::Replace(index) => self.retire_slot(index)?,
                SlotPlan::Allocate => {
                    let bytes = usize::from(width) * usize::from(height) * 4;
                    return Ok(Some((self.allocate_slot(width, height, bytes)?, upload)));
                }
            }
        }
        Ok(None)
    }

    fn commit_prepared(
        &mut self,
        index: usize,
        upload: scale::Upload,
        frame: &RecyclableDecodedFrame,
        delta: Option<super::frame::DamageRegions>,
        acknowledge: bool,
    ) -> RemoteResult<()> {
        let image = frame.image();
        if image.dimensions() != frame.dimensions() {
            return Err("invalid Wayland frame dimensions".into());
        }
        let (width, height) = upload.size;
        dimensions(width, height)?;
        // Busy slots accumulate metadata only; release is still the sole
        // permission to write their storage. Each slot may lag by many commits.
        for slot in &mut self.state.slots {
            let changes = if slot.meta.size == upload.size {
                delta
            } else {
                None
            };
            slot.damage.accumulate(changes, upload.size);
        }
        let slot = &mut self.state.slots[index];
        if slot.meta.busy {
            return Err("refusing to overwrite busy Wayland SHM storage".into());
        }
        let dirty = slot.damage.regions((width, height));
        if slot.damage.is_full() {
            slot.file.seek(SeekFrom::Start(0))?;
            upload_xrgb(
                &mut slot.file,
                image,
                width,
                height,
                &mut self.upload_scratch,
            )?;
        } else {
            damage::upload_regions(
                &mut slot.file,
                image.as_raw(),
                (image.width() as u16, image.height() as u16),
                (width, height),
                &dirty,
                &mut self.upload_scratch,
            )?;
        }
        slot.damage.uploaded();
        let buffer = slot.buffer.clone();
        slot.meta.busy = true;
        self.commit_buffer(&buffer, frame.info(), upload, dirty, acknowledge)
    }

    fn commit_buffer(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
        info: FrameInfo,
        upload: scale::Upload,
        dirty: super::frame::DamageRegions,
        acknowledge: bool,
    ) -> RemoteResult<()> {
        let (width, height) = upload.size;
        let sequence = info.sequence;
        let scope = (info.source_epoch, info.geometry_epoch);
        let encoded = (
            u16::try_from(info.encoded_size.0)?,
            u16::try_from(info.encoded_size.1)?,
        );
        let scale = self.state.buffer_scale();
        self.token = self
            .token
            .checked_add(1)
            .ok_or("Wayland viewer token exhausted")?;
        if let Some(previous) = self.state.pending.take()
            && !previous.presented
        {
            if !self.state.obsolete_feedback.is_empty()
                || !self.state.pending_is_obsolete(&previous)
            {
                return Err("cannot retire current Wayland presentation".into());
            }
            self.state.retire_feedback(previous);
        }
        self.state.viewport_redraw = None;
        self.state.scope = Some(scope);
        let qh = self.queue.handle();
        let _feedback =
            self.state
                .presentation
                .as_ref()
                .unwrap()
                .feedback(&self.role.surface, &qh, self.token);
        self.state.pending = Some(Pending {
            upscaled: upload.upscaled_by_compositor(),
            mapping: pointer::Mapping {
                sequence,
                source_epoch: scope.0,
                geometry_epoch: scope.1,
                generation: self.state.generation,
                viewport: self.viewport(),
                // Keep physical content geometry independent of SHM storage.
                buffer_scale: scale,
                encoded,
                source: info.source_size,
            },
            token: self.token,
            sequence,
            source_epoch: scope.0,
            geometry_epoch: scope.1,
            generation: self.state.generation,
            acknowledge,
            presented: false,
            started: Instant::now(),
        });
        // Test capture observers can hold this same lock while dispatching and
        // reading back the owned compositor. Acquire before emitting commit,
        // so its sequence cannot race ahead of the pixels being inspected.
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        let commit_observer = CONTROL_FRAME_OBSERVER.with(|slot| slot.borrow().clone());
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        let mut commit_observation = commit_observer.as_ref().map(|o| o.lock().unwrap());
        self.role.apply_upload(&self.state, &qh, upload)?;
        self.role.surface.attach(Some(buffer), 0, 0);
        // The slot's accumulated damage covers every change since the last
        // attached image too. Keepalives/NativeProof still require a fresh
        // compositor redraw and presentation proof, even with zero SHM writes.
        if dirty.as_slice().is_empty() {
            self.role
                .surface
                .damage_buffer(0, 0, i32::from(width), i32::from(height));
        }
        for &rect in dirty.as_slice() {
            let (x, y, w, h) = upload.damage(rect);
            self.role
                .surface
                .damage_buffer(i32::from(x), i32::from(y), i32::from(w), i32::from(h));
        }
        self.role.surface.commit();
        self.prepare_wait()?;
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        if let Some(observation) = commit_observation.as_mut() {
            observation.0 = Some(sequence);
        }
        Ok(())
    }
    fn retire_slot(&mut self, index: usize) -> RemoteResult<()> {
        if self.state.retirement.is_some() || self.state.slots[index].meta.busy {
            return Err("cannot retire busy Wayland SHM storage".into());
        }
        let snapshot = (self.state.generation, self.viewport(), self.state.scope);
        let slot = self.state.slots.remove(index);
        self.state.retirement = Some(Retirement {
            id: slot.id,
            bytes: slot.meta.bytes,
            started: Instant::now(),
        });
        let id = slot.id;
        // Merely dropping the local fd is not a server-side memory fence.
        // Keep these bytes charged until the server has processed both destroys.
        drop(slot);
        self.conn.display().sync(&self.queue.handle(), id);
        while self.state.retirement.is_some() {
            self.prepare_wait()?;
            pump_connection(&self.conn, &mut self.queue, &mut self.state)?;
            if !self.state.supports_continuous_viewport()
                && (self.state.closed
                    || !retirement_scope_matches(
                        snapshot,
                        (self.state.generation, self.viewport(), self.state.scope),
                    ))
            {
                return Err("Wayland viewer changed while retiring SHM storage".into());
            }
            self.state.check()?;
            if self.state.retirement.is_some() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }
    fn allocate_slot(&mut self, width: u16, height: u16, bytes: usize) -> RemoteResult<usize> {
        let id = self
            .slot_identity
            .checked_add(1)
            .ok_or("Wayland buffer identity exhausted")?;
        let file = File::from(memfd_create(c"jwm-readonly-viewer", MFdFlags::MFD_CLOEXEC)?);
        file.set_len(u64::try_from(bytes)?)?;
        let qh = self.queue.handle();
        let pool = self.state.shm.as_ref().unwrap().create_pool(
            file.as_fd(),
            i32::try_from(bytes)?,
            &qh,
            (),
        );
        let buffer = pool.create_buffer(
            0,
            i32::from(width),
            i32::from(height),
            i32::from(width) * 4,
            wl_shm::Format::Xrgb8888,
            &qh,
            id,
        );
        self.slot_identity = id;
        let index = self.state.slots.len();
        self.state.slots.push(Slot {
            id,
            meta: SlotMeta {
                size: (width, height),
                bytes,
                busy: false,
            },
            buffer,
            pool,
            file,
            damage: damage::SlotDamage::default(),
        });
        Ok(index)
    }
    /// Only one desktop commit can complete before the viewer drains it.
    /// A resize or retry may have used a different path from the first draw.
    pub(super) fn presented_with_viewport(&self, sequence: u64) -> bool {
        self.role.viewport.is_some()
            && self
                .state
                .desktop
                .as_ref()
                .and_then(|d| d.presented)
                .is_some_and(|map| map.sequence == sequence)
    }

    pub(super) fn take_presented_sequences(&mut self) -> RemoteResult<Vec<u64>> {
        self.pump()?;
        let sequences = std::mem::take(&mut self.state.completed);
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        PRESENTED_TIME_OBSERVER.with(|slot| {
            if let Some(observer) = slot.borrow().as_ref() {
                let drained_at = Instant::now();
                let mut ledger = observer.lock().unwrap();
                assert!(
                    ledger.len().saturating_add(sequences.len()) <= 4096,
                    "test presentation time ledger exhausted"
                );
                ledger.extend(
                    sequences
                        .iter()
                        .copied()
                        .map(|sequence| (sequence, drained_at)),
                );
            }
        });
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        if let Some(sequence) = sequences.last().copied() {
            CONTROL_FRAME_OBSERVER.with(|slot| {
                if let Some(observer) = slot.borrow().as_ref() {
                    observer.lock().unwrap().1 = Some(sequence);
                }
            });
        }
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        self.popup_presentation.observe_presented(
            &sequences,
            self.token,
            self.state.generation,
            self.state.scope,
        )?;
        Ok(sequences)
    }
    pub(super) fn prepare_wait(&mut self) -> RemoteResult<()> {
        // Clipboard state can change after poll_events, even on a still picture.
        // Publish the final title without re-entering the grab or cursor path.
        if self
            .state
            .desktop
            .as_ref()
            .is_some_and(|d| d.clipboard_title_dirty)
        {
            self.publish_desktop_title();
        }
        self.write_pending.set(flush_pending(&self.conn)?);
        Ok(())
    }
    pub(super) fn has_pending_events(&mut self) -> RemoteResult<bool> {
        let work = self.pump()?;
        Ok(work
            || self.state.closed
            || !self.state.completed.is_empty()
            || self.state.desktop.as_ref().is_some_and(|d| d.pending())
            || self.state.pointer.has_events())
    }
    pub(super) fn connection_fd(&self) -> BorrowedFd<'_> {
        self.conn.as_fd()
    }
    pub(super) fn next_event_deadline(&self) -> Option<Instant> {
        let pending = self
            .state
            .feedback_deadline()
            .map(|(at, _)| at)
            .into_iter()
            .chain(
                self.state
                    .source_change
                    .as_ref()
                    .map(|change| change.started + TIMEOUT),
            )
            .chain(self.state.blocked_since.map(|at| at + TIMEOUT))
            .chain(self.state.desktop.as_ref().and_then(|d| d.event_deadline()))
            .min();
        let pending = match (pending, self.state.pointer.deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if self.write_pending.get() {
            Some(
                pending.map_or(Instant::now() + Duration::from_millis(5), |p| {
                    p.min(Instant::now() + Duration::from_millis(5))
                }),
            )
        } else {
            pending
        }
    }
    pub(super) fn user_close_requested(&self) -> bool {
        self.state.closed
    }
    pub(super) fn request_close(&mut self) {
        self.state.closed = true;
        #[cfg(all(test, feature = "backend-wayland-udev"))]
        self.state.popup_live.end();
    }
    pub(super) fn prepare_frame_geometry(&mut self, epoch: u64) -> RemoteResult<bool> {
        let changed = self.state.scope.is_some_and(|(_, old)| old != epoch);
        if changed {
            self.state.advance_generation();
            self.state.check()?;
        }
        Ok(changed)
    }
    pub(super) fn refresh_pending_redraw(&mut self) -> RemoteResult<()> {
        self.pump()?;
        if !self.can_submit_frame()
            || self.state.viewport_redraw.is_none()
            || self.last_frame.is_none()
        {
            return Ok(());
        }
        let encoded = self.last_frame.as_ref().unwrap().dimensions();
        let Some((index, upload)) = self.prepare_slot(encoded)? else {
            return Ok(());
        };
        let acknowledge = self.state.viewport_redraw == Some(ViewportRedraw::AwaitingAck);
        let frame = self.last_frame.take().unwrap();
        let result = self.commit_prepared(index, upload, &frame, None, acknowledge);
        self.last_frame = Some(frame);
        result
    }
    /// A new connection may reuse every numeric frame, geometry and source
    /// identifier. Retire feedback by its local token and leave submitted
    /// storage charged until the compositor actually releases it.
    fn retire_stream(&mut self) -> RemoteResult<()> {
        self.last_frame = None;
        #[cfg(feature = "remote-h264")]
        {
            self.last_native = None;
        }
        self.state.retire_presentation()
    }

    pub(super) fn begin_source_change(&mut self, label: String) -> RemoteResult<()> {
        if (!self.state.is_view_only_session() && self.state.desktop.is_none())
            || !self.state.configured
            || self.state.source_change.is_some()
        {
            return Err(
                "Wayland source selection requires a configured desktop or view-only session"
                    .into(),
            );
        }
        self.state.role_id = self
            .state
            .role_id
            .checked_add(1)
            .ok_or("Wayland surface role identity exhausted")?;
        self.state.source_change = Some(SourceChange {
            started: Instant::now(),
            accepted: false,
        });
        self.state.invalidate_layout();
        self.state.configured = false;
        self.state.proposed = None;
        self.state.preferred_scale = None;
        for output in &mut self.state.outputs {
            output.entered = false;
        }
        self.retire_stream()?;
        if let Some(d) = &mut self.state.desktop {
            // Withdraw constraints while the old surface is still valid.
            d.detach_surface();
        }
        self.role.destroy();
        #[cfg(feature = "remote-h264")]
        {
            self.state.gpu.reset_role();
        }
        self.base_title = if self.state.desktop.is_some() {
            Self::clean_source_label(&label)
        } else {
            "jwm-remote — switching source".into()
        };
        let title = self.state.changed_desktop_title(&self.base_title);
        self.role = ViewerSurface::create(
            &self.state,
            &self.queue.handle(),
            title.as_deref().unwrap_or(&self.base_title),
        );
        let menu_scale = self
            .state
            .desktop
            .as_ref()
            .and_then(|_| self.watch_menu_scale());
        if let Some(d) = &mut self.state.desktop {
            self.role.toplevel.set_app_id("jwm-remote-desktop".into());
            d.menu_scale = menu_scale;
            d.surface = Some(self.role.surface.clone());
        }
        self.prepare_wait()
    }

    pub(super) fn invalidate_source(
        &mut self,
        label: String,
        explicitly_selected: bool,
    ) -> RemoteResult<()> {
        if explicitly_selected
            && let Some(change) = self
                .state
                .source_change
                .as_mut()
                .filter(|change| !change.accepted)
        {
            change.accepted = true;
            self.set_source_label(label);
            return self.state.check();
        }
        self.state.pointer.revoke("Wayland pointer source changed");
        self.state.failure = Some(if self.state.desktop.is_some() {
            "Wayland viewer rejected a source change without a matching desktop selection".into()
        } else {
            "Wayland viewer rejected a source change without a matching view-only selection".into()
        });
        self.state.completed.clear();
        self.state.check()
    }
    pub(super) fn source_presented(&mut self, _epoch: u64) {
        if self.state.source_change.take().is_some() {
            // Only an acknowledged presentation ends the switch. Publishing a
            // title must not trigger hover entry or change input ownership.
            self.publish_desktop_title();
        }
    }
    fn clean_source_label(label: &str) -> String {
        label
            .chars()
            .filter(|c| !c.is_control())
            .take(super::source_wire::MAX_SOURCE_LABEL_LEN)
            .collect()
    }
    pub(super) fn set_source_label(&mut self, label: String) {
        let label = Self::clean_source_label(&label);
        if label != self.base_title {
            self.base_title = label;
            self.pointer_title_status = None;
            if self.state.desktop.is_some() {
                self.desktop_title();
            } else {
                self.role.toplevel.set_title(self.base_title.clone());
            }
        }
    }
}
fn incremental_damage(
    previous: Option<&RecyclableDecodedFrame>,
    frame: &RecyclableDecodedFrame,
    viewport: (u16, u16),
) -> Option<super::frame::DamageRegions> {
    let previous = previous?;
    let delta = frame.damage()?;
    if delta.base_sequence != previous.sequence()
        || frame.source_epoch() != previous.source_epoch()
        || frame.geometry_epoch() != previous.geometry_epoch()
        || frame.dimensions() != previous.dimensions()
        || (frame.source_width(), frame.source_height())
            != (previous.source_width(), previous.source_height())
    {
        return None;
    }
    let encoded = (
        u16::try_from(frame.dimensions().0).ok()?,
        u16::try_from(frame.dimensions().1).ok()?,
    );
    damage::map_regions(encoded, viewport, &delta.regions)
}

fn pointer_title_status_changed(cached: &mut Option<&'static str>, status: &'static str) -> bool {
    if *cached == Some(status) {
        return false;
    }
    *cached = Some(status);
    true
}

fn flush_pending(conn: &Connection) -> RemoteResult<bool> {
    match conn.flush() {
        Ok(()) => Ok(false),
        Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(e) => Err(e.into()),
    }
}

fn pump_connection(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
) -> RemoteResult<bool> {
    let mut dispatched = queue.dispatch_pending(state)?;
    state.check()?;
    let backend = conn.backend();
    dispatched += backend.dispatch_inner_queue()?;
    dispatched += queue.dispatch_pending(state)?;
    let Some(guard) = backend.prepare_read() else {
        return Ok(true);
    };
    let needs_write = flush_pending(conn)?;
    let mut flags = PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP;
    if needs_write {
        flags |= PollFlags::POLLOUT;
    }
    let mut fds = [PollFd::new(backend.poll_fd(), flags)];
    match poll(&mut fds, PollTimeout::ZERO) {
        Ok(_) => {}
        Err(nix::errno::Errno::EINTR) => return Ok(dispatched > 0),
        Err(e) => return Err(e.into()),
    }
    let ready = fds[0].revents().unwrap_or(PollFlags::empty());
    if ready.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
        return Err("Wayland viewer disconnected".into());
    }
    if ready.contains(PollFlags::POLLIN) {
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
    } else {
        drop(guard);
    }
    dispatched += queue.dispatch_pending(state)?;
    state.check()?;
    Ok(dispatched > 0)
}
impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                match interface.as_str() {
                    #[cfg(feature = "remote-h264")]
                    "zwp_linux_dmabuf_v1" if version >= 4 => {
                        state.gpu.global.get_or_insert(name);
                        return;
                    }
                    "jwm_remote_viewer_handoff_manager_v1"
                        if state.handoff.manager.is_none() && version >= 2 =>
                    {
                        // Version 2 includes stationary-pointer spatial guards.
                        // Old compositors cannot safely authorize this mode.
                        state.handoff.manager = Some(registry.bind(name, version.min(3), qh, ()));
                        state.handoff.global = Some(name);
                        return;
                    }
                    "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                        state.desktop_globals.inhibit = Some(name);
                        return;
                    }
                    "wp_viewporter" if version >= 1 => {
                        state.desktop_globals.viewporter.get_or_insert(name);
                        return;
                    }
                    "wp_fractional_scale_manager_v1" if version >= 1 => {
                        state.desktop_globals.fractional_scale.get_or_insert(name);
                        return;
                    }
                    "wp_cursor_shape_manager_v1" => {
                        state.desktop_globals.cursors = Some(name);
                        return;
                    }
                    "jwm_remote_desktop_v1" if version >= 3 => {
                        state.desktop_globals.jwm_desktop = Some(name);
                        return;
                    }
                    "wl_data_device_manager" if version >= 3 => {
                        state.desktop_globals.data_device = Some(name);
                        return;
                    }
                    "xdg_activation_v1" => {
                        state.desktop_globals.activation = Some(name);
                        return;
                    }
                    "zwp_pointer_constraints_v1" => {
                        state.desktop_globals.constraints = Some(name);
                        return;
                    }
                    "wl_seat" => {
                        if let Some(d) = &mut state.desktop {
                            d.disconnected();
                        }
                        state
                            .pointer
                            .revoke("Wayland pointer seat topology changed");
                        state.keyboard.global(name, version);
                        return;
                    }
                    "wl_output" if version >= 2 => {
                        state.outputs.push(OutputScale {
                            name,
                            output: registry.bind(name, version.min(3), qh, ()),
                            committed: 1,
                            pending: None,
                            entered: false,
                        });
                        return;
                    }
                    "wl_compositor" if state.compositor.is_none() && version >= 4 => {
                        state.compositor = Some(registry.bind(name, version.min(6), qh, ()))
                    }
                    "wl_shm" if state.shm.is_none() => {
                        state.shm = Some(registry.bind(name, 1, qh, ()))
                    }
                    "xdg_wm_base" if state.wm.is_none() => {
                        state.wm = Some(registry.bind(name, version.min(6), qh, ()))
                    }
                    "wp_presentation" if state.presentation.is_none() => {
                        state.presentation = Some(registry.bind(name, 1, qh, ()))
                    }
                    _ => return,
                }
                if state.globals.len() >= 4 {
                    state.failure = Some("duplicate Wayland globals".into());
                } else {
                    state.globals.push(name);
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                #[cfg(feature = "remote-h264")]
                state.gpu.remove_global(name);
                if let Some(index) = state.outputs.iter().position(|output| output.name == name) {
                    let previous = state.buffer_scale();
                    let output = state.outputs.swap_remove(index).output;
                    if output.version() >= 3 {
                        output.release();
                    }
                    state.scale_changed(previous);
                }
                if state.handoff.global == Some(name) && state.handoff.enabled {
                    state.handoff.fail("local handoff global removed");
                }
                if state.desktop_globals.viewporter == Some(name) {
                    state.desktop_globals.viewporter = None;
                    if let Some(manager) = state.desktop.as_mut().and_then(|d| d.viewporter.take())
                    {
                        manager.destroy();
                    }
                }
                if state.desktop_globals.cursors == Some(name) {
                    state.desktop_globals.cursors = None;
                }
                if state.desktop_globals.fractional_scale == Some(name) {
                    state.desktop_globals.fractional_scale = None;
                }
                if state.desktop_globals.jwm_desktop == Some(name) {
                    state.desktop_globals.jwm_desktop = None;
                    if let Some(d) = &mut state.desktop {
                        d.disable_reverse_drop();
                    }
                }
                if state.desktop_globals.data_device == Some(name) {
                    state.desktop_globals.data_device = None;
                    if let Some(d) = &mut state.desktop {
                        d.disable_forward_drop();
                    }
                }
                if state.desktop_globals.activation == Some(name) {
                    state.desktop_globals.activation = None;
                    if let Some(d) = &mut state.desktop {
                        d.remove_activation();
                    }
                }
                if state.desktop_globals.inhibit == Some(name) {
                    state.desktop_globals.inhibit = None;
                    if let Some(d) = &mut state.desktop {
                        d.manager_removed(true);
                    }
                }
                if state.desktop_globals.constraints == Some(name) {
                    state.desktop_globals.constraints = None;
                    if let Some(d) = &mut state.desktop {
                        d.manager_removed(false);
                    }
                }
                if state.keyboard.seats.iter().any(|(id, _)| *id == name) {
                    if let Some(d) = &mut state.desktop {
                        d.disconnected();
                    }
                    state.pointer.revoke("Wayland pointer seat removed");
                }
                state.keyboard.removed(name);
                if state.globals.contains(&name) {
                    state.failure = Some("required Wayland global removed".into());
                }
            }
            _ => {}
        }
    }
}
impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let previous = state.buffer_scale();
        let Some(output) = state
            .outputs
            .iter_mut()
            .find(|entry| &entry.output == output)
        else {
            return;
        };
        match event {
            wl_output::Event::Scale { factor } if factor > 0 => output.pending = Some(factor),
            wl_output::Event::Done => {
                if let Some(factor) = output.pending.take() {
                    output.committed = factor;
                    state.scale_changed(previous);
                }
            }
            _ => {}
        }
    }
}
impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format {
            format: WEnum::Value(format),
        } = event
        {
            state.xrgb |= format == wl_shm::Format::Xrgb8888;
            state.argb |= format == wl_shm::Format::Argb8888;
        }
    }
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, u64> for State {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        role_id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if *role_id != state.role_id {
            return;
        }
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                #[cfg(all(test, feature = "backend-wayland-udev"))]
                state.popup_live.invalidate();
                state
                    .pointer
                    .activation_for_handoff(&states, state.handoff.expects_focus_exit());
                if state.pointer.requested
                    && !state.managed_control_viewport
                    && state.configured
                    && ((width != 0 && width != i32::from(state.width))
                        || (height != 0 && height != i32::from(state.height)))
                {
                    state
                        .pointer
                        .revoke("Wayland pointer resize history changed");
                }
                let width = if width == 0 {
                    Some(state.width)
                } else {
                    u16::try_from(width).ok()
                };
                let height = if height == 0 {
                    Some(state.height)
                } else {
                    u16::try_from(height).ok()
                };
                match width.zip(height) {
                    Some((w, h)) if dimensions(w, h).is_ok() => state.proposed = Some((w, h)),
                    _ => state.failure = Some("invalid Wayland configured dimensions".into()),
                }
            }
            xdg_toplevel::Event::Close => {
                #[cfg(all(test, feature = "backend-wayland-udev"))]
                state.popup_live.end();
                state.closed = true;
            }
            _ => {}
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, u64> for State {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        role_id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if *role_id == state.role_id
            && let xdg_surface::Event::Configure { serial } = event
        {
            if let Some((w, h)) = state.proposed.take() {
                if state.configured && (w, h) != (state.width, state.height) {
                    state.resize_viewport();
                }
                state.width = w;
                state.height = h;
            }
            state.configured = true;
            surface.ack_configure(serial);
        }
    }
}
impl Dispatch<wl_surface::WlSurface, u64> for State {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        role_id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if *role_id != state.role_id {
            return;
        }
        let previous = state.buffer_scale();
        match event {
            wl_surface::Event::PreferredBufferScale { factor } => {
                if factor <= 0 {
                    state.failure = Some("Wayland compositor sent an invalid buffer scale".into());
                } else {
                    state.preferred_scale = Some(factor);
                }
            }
            wl_surface::Event::Enter { output } => {
                if let Some(entry) = state
                    .outputs
                    .iter_mut()
                    .find(|entry| entry.output == output)
                {
                    entry.entered = true;
                }
            }
            wl_surface::Event::Leave { output } => {
                if let Some(entry) = state
                    .outputs
                    .iter_mut()
                    .find(|entry| entry.output == output)
                {
                    entry.entered = false;
                }
            }
            wl_surface::Event::PreferredBufferTransform { transform }
                if transform
                    != WEnum::Value(wayland_client::protocol::wl_output::Transform::Normal) =>
            {
                state.failure = Some("Wayland viewer only supports normal transform".into())
            }
            _ => {}
        }
        state.scale_changed(previous);
    }
}
impl Dispatch<wl_callback::WlCallback, u64> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            match state.retirement.as_ref() {
                Some(retirement)
                    if retirement.id == *id && retirement.started.elapsed() < TIMEOUT =>
                {
                    state.retirement = None;
                }
                _ => state.failure = Some("stale or expired Wayland SHM retirement fence".into()),
            }
        }
    }
}
impl Dispatch<wl_buffer::WlBuffer, u64> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        token: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            match state.slots.iter_mut().find(|slot| slot.id == *token) {
                Some(slot) if slot.meta.busy => slot.meta.busy = false,
                _ => state.failure = Some("stale or duplicate Wayland buffer release".into()),
            }
        }
    }
}
impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, u64> for State {
    fn event(
        state: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        token: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let result = match event {
            wp_presentation_feedback::Event::Presented { .. } => {
                state.finish_feedback(*token, true)
            }
            wp_presentation_feedback::Event::Discarded => state.finish_feedback(*token, false),
            wp_presentation_feedback::Event::SyncOutput { .. } => Ok(()),
            _ => Err("unsupported Wayland presentation feedback".into()),
        };
        if let Err(error) = result {
            state.failure = Some(error);
        }
    }
}
wayland_client::delegate_noop!(State: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore wp_presentation::WpPresentation);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn control_repair_busy_preserves_collected_release_and_revocation() {
        let mut keyboard = keyboard::Keyboard::default();
        let pointer = pointer::Pointer::default();
        assert!(!control_repair_busy(&keyboard, &pointer, &[]));
        let events = vec![ViewerEvent::Key {
            keycode: 50,
            pressed: false,
        }];
        for _ in 0..2 {
            assert!(control_repair_busy(&keyboard, &pointer, &events));
        }
        assert_eq!(
            events,
            vec![ViewerEvent::Key {
                keycode: 50,
                pressed: false
            }]
        );
        keyboard.revoke("test local revocation");
        assert!(control_repair_busy(&keyboard, &pointer, &[]));
        assert!(control_repair_busy(&keyboard, &pointer, &[]));
    }

    #[test]
    fn pointer_title_status_cache_only_updates_for_final_display_changes() {
        let mut cached = None;
        assert!(pointer_title_status_changed(
            &mut cached,
            "Pointer: Waiting for local focus/presentation"
        ));
        for _ in 0..100 {
            assert!(!pointer_title_status_changed(
                &mut cached,
                "Pointer: Waiting for local focus/presentation"
            ));
        }
        assert!(pointer_title_status_changed(&mut cached, "Pointer: Ready"));
        assert!(!pointer_title_status_changed(&mut cached, "Pointer: Ready"));
        assert!(pointer_title_status_changed(
            &mut cached,
            "Pointer: Revoked"
        ));
        cached = None; // A changed source label requires one refreshed title.
        assert!(pointer_title_status_changed(
            &mut cached,
            "Pointer: Revoked"
        ));
    }

    #[test]
    fn retirement_cannot_rehabilitate_changed_generation_viewport_or_source() {
        let before = (7, (800, 600), Some((1, 3)));
        assert!(retirement_scope_matches(before, before));
        for after in [
            (8, (800, 600), Some((1, 3))),
            (7, (640, 480), Some((1, 3))),
            (7, (800, 600), Some((2, 3))),
            (7, (800, 600), Some((1, 4))),
        ] {
            assert!(!retirement_scope_matches(before, after));
        }
    }
    fn slot(size: (u16, u16), busy: bool) -> SlotMeta {
        SlotMeta {
            size,
            bytes: usize::from(size.0) * usize::from(size.1) * 4,
            busy,
        }
    }
    #[test]
    fn released_storage_is_reused_but_busy_storage_never_is() {
        let size = (800, 600);
        assert_eq!(
            plan_slot(&[slot(size, false)], size).unwrap(),
            SlotPlan::Reuse(0)
        );
        assert_eq!(
            plan_slot(&[slot(size, true)], size).unwrap(),
            SlotPlan::Allocate
        );
        assert_eq!(
            plan_slot(&[slot(size, true), slot(size, false)], size).unwrap(),
            SlotPlan::Reuse(1)
        );
        assert!(plan_slot(&[slot(size, true), slot(size, true)], size).is_err());
    }
    #[test]
    fn resize_replaces_only_idle_slot_and_keeps_busy_old_size_charged() {
        let old = (4096, 4096);
        let size = (800, 600);
        assert_eq!(
            plan_slot(&[slot(old, true), slot(old, false)], size).unwrap(),
            SlotPlan::Replace(1)
        );
        assert_eq!(
            plan_slot(&[slot(old, true)], old).unwrap(),
            SlotPlan::Allocate
        );
        assert!(plan_slot(&[slot(old, true), slot(old, true)], size).is_err());
        assert!(plan_slot(&[], (4097, 4096)).is_err());
    }
    #[test]
    fn accounting_includes_idle_and_detects_overflow_and_slot_excess() {
        let corrupt = SlotMeta {
            size: (1, 1),
            bytes: usize::MAX,
            busy: false,
        };
        assert!(plan_slot(&[corrupt, slot((1, 1), false)], (1, 1)).is_err());
        assert!(plan_slot(&[slot((1, 1), false); 3], (1, 1)).is_err());
        assert!(
            plan_slot(
                &[SlotMeta {
                    bytes: MAX_RETAINED_BYTES + 1,
                    ..slot((1, 1), false)
                }],
                (1, 1)
            )
            .is_err()
        );
    }
    #[test]
    fn release_does_not_bypass_pending_feedback_or_unconsumed_ack() {
        assert!(!storage_can_submit(true, false, 1, true));
        assert!(!storage_can_submit(false, true, 1, true));
        assert!(storage_can_submit(false, false, 1, false));
        assert!(!storage_can_submit(false, false, 2, false));
        assert!(storage_can_submit(false, false, 2, true));
        assert!(!storage_can_submit(false, false, 3, true));
    }

    #[test]
    fn viewer_output_scale_respects_the_physical_buffer_budget() {
        assert_eq!(bounded_buffer_scale((400, 300), 2), 2);
        assert_eq!(bounded_buffer_scale((1920, 1080), 3), 2);
        assert_eq!(bounded_buffer_scale((3840, 2160), 2), 1);
        assert_eq!(bounded_buffer_scale((MAX_DIMENSION, 1), 2), 1);
        assert_eq!(bounded_buffer_scale((1, 1), i32::MAX), 4096);
    }

    #[test]
    fn native_viewer_shm_dimensions_are_bounded() {
        assert!(dimensions(1, 1).is_ok());
        assert!(dimensions(4096, 4096).is_ok());
        assert!(dimensions(0, 600).is_err());
        assert!(dimensions(16385, 1).is_err());
        assert!(dimensions(4097, 4096).is_err());
    }
    #[test]
    fn explicit_display_rejects_empty_or_relative_paths_without_environment_fallback() {
        assert!(socket_path(Some("")).is_err());
        assert!(socket_path(Some("nested/wayland-0")).is_err());
        assert!(socket_path(Some("bad\0name")).is_err());
        assert_eq!(
            socket_path(Some("/owned/test/socket")).unwrap(),
            PathBuf::from("/owned/test/socket")
        );
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;
    use crate::remote::frame::{DamageRegions, FrameDamage, new_decode_buffer_pool};
    use image::{Rgb, RgbImage};

    // Keep the pre-optimization row algorithm as an independent byte oracle.
    fn reference(image: &RgbImage, width: u16, height: u16) -> Vec<u8> {
        let (iw, ih) = (u64::from(image.width()), u64::from(image.height()));
        let (dw, dh) = if u64::from(width) * ih <= u64::from(height) * iw {
            (u32::from(width), (u64::from(width) * ih / iw).max(1) as u32)
        } else {
            (
                (u64::from(height) * iw / ih).max(1) as u32,
                u32::from(height),
            )
        };
        let (ox, oy) = ((u32::from(width) - dw) / 2, (u32::from(height) - dh) / 2);
        let mut bytes = Vec::new();
        let mut row = vec![0; usize::from(width) * 4];
        for y in 0..u32::from(height) {
            row.fill(0);
            if y >= oy && y < oy + dh {
                let sy = ((u64::from(y - oy) * ih) / u64::from(dh)) as u32;
                for x in 0..dw {
                    let sx = ((u64::from(x) * iw) / u64::from(dw)) as u32;
                    let rgb = image.get_pixel(sx, sy).0;
                    let pixel =
                        (u32::from(rgb[0]) << 16) | (u32::from(rgb[1]) << 8) | u32::from(rgb[2]);
                    let at = ((x + ox) * 4) as usize;
                    row[at..at + 4].copy_from_slice(&pixel.to_ne_bytes());
                }
            }
            bytes.extend_from_slice(&row);
        }
        bytes
    }
    #[derive(Default)]
    struct Writer {
        bytes: Vec<u8>,
        calls: usize,
        limit: Option<usize>,
        interrupt_at: Option<usize>,
        fail_at: Option<(usize, io::ErrorKind)>,
    }
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.interrupt_at == Some(self.calls) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if let Some((call, kind)) = self.fail_at
                && call == self.calls
            {
                if kind == io::ErrorKind::WriteZero {
                    return Ok(0);
                }
                return Err(kind.into());
            }
            let count = self.limit.unwrap_or(bytes.len()).min(bytes.len());
            self.bytes.extend_from_slice(&bytes[..count]);
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn image(width: u32, height: u32) -> RgbImage {
        RgbImage::from_fn(width, height, |x, y| {
            Rgb([(x * 13 + y) as u8, (y * 17 + x) as u8, (x ^ y) as u8])
        })
    }
    fn frame(sequence: u64) -> RecyclableDecodedFrame {
        RecyclableDecodedFrame::new(sequence, 17, 13, image(17, 13), new_decode_buffer_pool())
    }
    #[test]
    fn incremental_damage_requires_the_exact_frame_baseline_and_geometry() {
        let previous = frame(7);
        let delta = Some(FrameDamage {
            base_sequence: 7,
            regions: DamageRegions::from_rect(Some((3, 2, 1, 1))),
        });
        let current = frame(9).with_damage(delta);
        assert_eq!(
            incremental_damage(Some(&previous), &current, (17, 13))
                .unwrap()
                .as_slice(),
            &[(3, 2, 1, 1)]
        );
        assert!(incremental_damage(None, &current, (17, 13)).is_none());
        for current in [
            frame(9),
            frame(9).with_damage(Some(FrameDamage {
                base_sequence: 8,
                ..delta.unwrap()
            })),
            frame(9).with_damage(delta).with_source_epoch(2),
            frame(9).with_damage(delta).with_geometry_epoch(2),
            RecyclableDecodedFrame::new(9, 17, 13, image(13, 17), new_decode_buffer_pool())
                .with_damage(delta),
            RecyclableDecodedFrame::new(9, 18, 13, image(17, 13), new_decode_buffer_pool())
                .with_damage(delta),
        ] {
            assert!(incremental_damage(Some(&previous), &current, (17, 13)).is_none());
        }
    }

    #[test]
    fn validated_unchanged_frame_preserves_empty_damage_without_losing_sequence() {
        let previous = frame(7);
        let current = frame(8).with_damage(Some(FrameDamage {
            base_sequence: 7,
            regions: DamageRegions::default(),
        }));
        assert!(
            incremental_damage(Some(&previous), &current, (31, 19))
                .unwrap()
                .as_slice()
                .is_empty()
        );
        assert_eq!(current.sequence(), 8);
    }
    #[test]
    fn chunk_upload_matches_old_rows_for_odd_scaling_black_bars_and_reused_scratch() {
        let mut scratch = vec![0xa5; MAX_UPLOAD_SCRATCH_BYTES];
        for (iw, ih, width, height) in [
            (1, 1, 1, 1),
            (3, 7, 13, 9),
            (7, 3, 9, 13),
            (13, 11, 7, 5),
            (1, 37, 15, 11),
            (37, 1, 11, 15),
            (17, 13, 641, 479),
        ] {
            let image = image(iw, ih);
            let mut writer = Writer::default();
            upload_xrgb(&mut writer, &image, width, height, &mut scratch).unwrap();
            assert_eq!(writer.bytes, reference(&image, width, height));
            assert_eq!(
                writer.bytes.len(),
                usize::from(width) * usize::from(height) * 4
            );
        }
    }
    #[test]
    fn counting_writer_observes_chunk_calls_instead_of_rows_and_no_tail_garbage() {
        let image = image(17, 13);
        let mut scratch = vec![0xff; MAX_UPLOAD_SCRATCH_BYTES];
        let mut writer = Writer::default();
        upload_xrgb(&mut writer, &image, 640, 480, &mut scratch).unwrap();
        assert_eq!(writer.calls, 5);
        assert_eq!(writer.bytes, reference(&image, 640, 480));
        let mut tiny = vec![0xff; 17 * 4 * 2 + 3];
        let mut writer = Writer::default();
        upload_xrgb(&mut writer, &image, 17, 19, &mut tiny).unwrap();
        assert_eq!(writer.calls, 10);
        assert_eq!(writer.bytes, reference(&image, 17, 19));
        // Maximum legal width gives a 64 KiB row: four rows per full
        // scratch, and an exact one-row tail must not expose stale bytes.
        let mut writer = Writer::default();
        upload_xrgb(&mut writer, &image, 16384, 9, &mut scratch).unwrap();
        assert_eq!(writer.calls, 3);
        assert_eq!(writer.bytes, reference(&image, 16384, 9));
        // A non-integral scratch boundary must round DOWN to complete rows.
        let mut writer = Writer::default();
        upload_xrgb(
            &mut writer,
            &image,
            16384,
            9,
            &mut scratch[..MAX_UPLOAD_SCRATCH_BYTES - 1],
        )
        .unwrap();
        assert_eq!(writer.calls, 3);
        assert_eq!(writer.bytes, reference(&image, 16384, 9));
    }
    #[test]
    fn short_writes_and_interrupted_preserve_exact_pixels() {
        let image = image(3, 7);
        let mut scratch = vec![0; 13 * 4 * 2];
        let mut writer = Writer {
            limit: Some(3),
            interrupt_at: Some(2),
            ..Writer::default()
        };
        upload_xrgb(&mut writer, &image, 13, 9, &mut scratch).unwrap();
        assert_eq!(writer.bytes, reference(&image, 13, 9));
    }
    #[test]
    fn write_zero_and_mid_upload_error_stop_without_further_writes() {
        let image = image(3, 7);
        let mut scratch = vec![0; 13 * 4 * 2];
        for kind in [io::ErrorKind::WriteZero, io::ErrorKind::Other] {
            let mut writer = Writer {
                fail_at: Some((2, kind)),
                ..Writer::default()
            };
            assert_eq!(
                upload_xrgb(&mut writer, &image, 13, 9, &mut scratch)
                    .unwrap_err()
                    .kind(),
                kind
            );
            assert_eq!(writer.calls, 2);
            assert_eq!(writer.bytes, reference(&image, 13, 9)[..104]);
        }
    }
    #[test]
    fn invalid_scratch_or_dimensions_write_nothing() {
        for length in [0, 13 * 4 - 1, MAX_UPLOAD_SCRATCH_BYTES + 1] {
            let mut scratch = vec![0; length];
            let mut writer = Writer::default();
            assert!(upload_xrgb(&mut writer, &image(3, 7), 13, 9, &mut scratch).is_err());
            assert_eq!(writer.calls, 0);
        }
        let mut scratch = vec![0; MAX_UPLOAD_SCRATCH_BYTES];
        let mut writer = Writer::default();
        assert!(upload_xrgb(&mut writer, &image(1, 1), 0, 1, &mut scratch).is_err());
        assert!(upload_xrgb(&mut writer, &RgbImage::new(0, 1), 1, 1, &mut scratch).is_err());
        assert_eq!(writer.calls, 0);
    }
}

#[cfg(test)]
#[path = "wayland_viewer_upload_benchmark.rs"]
mod upload_benchmark;

// A test may pause only after a real completed pointer frame exists, before
// its real protocol fence. This never supplies state, presentation or authority.
#[cfg(all(test, feature = "backend-wayland-udev"))]
thread_local! {
    static POINTER_FENCE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
        std::cell::RefCell::new(None)
    };
}
#[cfg(all(test, feature = "backend-wayland-udev"))]
pub(crate) fn with_pointer_fence_hook<T>(
    hook: impl FnOnce() + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Box<dyn FnOnce()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            POINTER_FENCE_HOOK.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let _restore = Restore(POINTER_FENCE_HOOK.with(|slot| slot.replace(Some(Box::new(hook)))));
    run()
}
#[cfg(all(test, feature = "backend-wayland-udev"))]
fn run_pointer_fence_hook() {
    let hook = POINTER_FENCE_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
#[path = "wayland_viewer_damage_benchmark.rs"]
mod damage_benchmark;
