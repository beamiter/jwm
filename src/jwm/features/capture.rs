//! Shared interactive capture target selection for screenshots and recordings.

use crate::backend::api::{Backend, HitTarget};
use crate::config::CONFIG;
use crate::core::models::ClientKey;
use crate::core::types::Rect;
use crate::jwm::Jwm;
use log::{info, warn};

use crate::jwm::features::capture_plan::MIN_SCREENSHOT_SIZE;

const MIN_RECORDING_SIZE: i32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTarget {
    Region,
    Window,
    Monitor,
    Desktop,
}

impl Default for CaptureTarget {
    fn default() -> Self {
        Self::Region
    }
}

impl CaptureTarget {
    pub const fn next(self) -> Self {
        match self {
            Self::Region => Self::Window,
            Self::Window => Self::Monitor,
            Self::Monitor => Self::Desktop,
            Self::Desktop => Self::Region,
        }
    }

    pub const fn previous(self) -> Self {
        match self {
            Self::Region => Self::Desktop,
            Self::Window => Self::Region,
            Self::Monitor => Self::Window,
            Self::Desktop => Self::Monitor,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Region => "region",
            Self::Window => "window",
            Self::Monitor => "monitor",
            Self::Desktop => "desktop",
        }
    }
}

#[derive(Debug, Default)]
pub struct CaptureInteractionState {
    pub screenshot: CaptureTarget,
    pub recording: CaptureTarget,
    swallow_button_release: bool,
    /// Last recording left-press used to detect double-click confirmation.
    /// X11/Wayland button `time` is milliseconds. Screenshot confirmation
    /// separately requires completed clicks rather than press pairs.
    confirm_press: Option<(u32, i32, i32)>,
    screenshot_click: ScreenshotConfirmGesture,
}

const CONFIRM_DOUBLE_CLICK_MS: u32 = 400;
const CONFIRM_DOUBLE_CLICK_SLOP: i32 = 8;

/// A screenshot confirmation requires two completed clicks in the same surface.
/// Selection drags and annotation presses never enter this tracker.
#[derive(Debug, Default)]
struct ScreenshotConfirmGesture {
    pending: Option<(u32, i32, i32, bool)>,
    previous: Option<(u32, i32, i32, bool)>,
}

impl ScreenshotConfirmGesture {
    fn press(&mut self, time: u32, x: i32, y: i32, outside: bool) {
        if self.pending.is_some() {
            self.previous = None;
        }
        self.pending = Some((time, x, y, outside));
    }

    fn near(a: (i32, i32), b: (i32, i32)) -> bool {
        (i64::from(a.0) - i64::from(b.0)).abs() <= i64::from(CONFIRM_DOUBLE_CLICK_SLOP)
            && (i64::from(a.1) - i64::from(b.1)).abs() <= i64::from(CONFIRM_DOUBLE_CLICK_SLOP)
    }

    fn motion(&mut self, x: i32, y: i32, outside: bool) {
        if self
            .pending
            .is_some_and(|(_, px, py, surface)| surface != outside || !Self::near((px, py), (x, y)))
        {
            *self = Self::default();
        }
    }

    fn release(&mut self, time: u32, x: i32, y: i32, outside: bool) -> bool {
        self.motion(x, y, outside);
        let Some(click @ (pressed, px, py, surface)) = self.pending.take() else {
            return false;
        };
        if time.wrapping_sub(pressed) > CONFIRM_DOUBLE_CLICK_MS {
            self.previous = None;
            return false;
        }
        let confirmed = self
            .previous
            .is_some_and(|(previous, ox, oy, old_surface)| {
                pressed.wrapping_sub(previous) <= CONFIRM_DOUBLE_CLICK_MS
                    && surface == old_surface
                    && Self::near((px, py), (ox, oy))
            });
        self.previous = if confirmed { None } else { Some(click) };
        confirmed
    }
}

impl CaptureInteractionState {
    pub(crate) fn swallow_next_button_release(&mut self) {
        self.swallow_button_release = true;
    }

    pub(crate) fn take_swallowed_button_release(&mut self) -> bool {
        std::mem::take(&mut self.swallow_button_release)
    }

    /// Record a left press and return true when it completes a double-click
    /// near the previous press (armed recording start).
    pub(crate) fn note_confirm_double_click(&mut self, time: u32, x: i32, y: i32) -> bool {
        let hit = self.confirm_press.is_some_and(|(prev_t, prev_x, prev_y)| {
            time.wrapping_sub(prev_t) <= CONFIRM_DOUBLE_CLICK_MS
                && (x - prev_x).abs() <= CONFIRM_DOUBLE_CLICK_SLOP
                && (y - prev_y).abs() <= CONFIRM_DOUBLE_CLICK_SLOP
        });
        self.confirm_press = if hit { None } else { Some((time, x, y)) };
        hit
    }

    pub(crate) fn clear_confirm_double_click(&mut self) {
        self.confirm_press = None;
        self.screenshot_click = ScreenshotConfirmGesture::default();
    }

    pub(crate) fn screenshot_confirm_press(&mut self, time: u32, x: i32, y: i32, outside: bool) {
        self.screenshot_click.press(time, x, y, outside);
    }

    pub(crate) fn screenshot_confirm_motion(&mut self, x: i32, y: i32, outside: bool) {
        self.screenshot_click.motion(x, y, outside);
    }

    pub(crate) fn screenshot_confirm_release(
        &mut self,
        time: u32,
        x: i32,
        y: i32,
        outside: bool,
    ) -> bool {
        self.screenshot_click.release(time, x, y, outside)
    }

    /// Back-compat alias used by recording call sites.
    pub(crate) fn note_recording_double_click(&mut self, time: u32, x: i32, y: i32) -> bool {
        self.note_confirm_double_click(time, x, y)
    }

    pub(crate) fn clear_recording_double_click(&mut self) {
        self.clear_confirm_double_click();
    }
}

fn intersect_rect(rect: Rect, bounds: Rect) -> Option<Rect> {
    if rect.w <= 0 || rect.h <= 0 || bounds.w <= 0 || bounds.h <= 0 {
        return None;
    }

    let left = i64::from(rect.x).max(i64::from(bounds.x));
    let top = i64::from(rect.y).max(i64::from(bounds.y));
    let right =
        (i64::from(rect.x) + i64::from(rect.w)).min(i64::from(bounds.x) + i64::from(bounds.w));
    let bottom =
        (i64::from(rect.y) + i64::from(rect.h)).min(i64::from(bounds.y) + i64::from(bounds.h));

    let width = right - left;
    let height = bottom - top;
    if width <= 0 || height <= 0 {
        return None;
    }

    Some(Rect::new(
        i32::try_from(left).ok()?,
        i32::try_from(top).ok()?,
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
    ))
}

impl Jwm {
    /// A crop and its annotations belong to the desktop layout where they
    /// were selected. Do not silently submit a different crop after hotplug.
    pub(crate) fn cancel_capture_selection_for_layout_change(&mut self, backend: &mut dyn Backend) {
        use crate::jwm::features::DeferredGrabAction;

        if self
            .features
            .deferred_grab
            .as_ref()
            .is_some_and(|parked| matches!(parked.action, DeferredGrabAction::Screenshot { .. }))
        {
            self.features.deferred_grab = None;
        }
        // Only selectors own these grabs. An ordinary layout notification
        // must not release another modal UI's input or stop a recording.
        if self.features.screenshot.active {
            self.cancel_screenshot_select(backend);
        }
        if self.features.recording.selecting_region {
            // An active recording adjustment restores its original source
            // through ordinary cancel semantics; the recording keeps running.
            self.cancel_recording_region_interaction(backend);
        }
    }

    fn desktop_capture_rect(&self) -> Option<Rect> {
        (self.s_w > 0 && self.s_h > 0).then(|| Rect::new(0, 0, self.s_w, self.s_h))
    }

    fn clamp_capture_rect(&self, rect: Rect) -> Option<Rect> {
        intersect_rect(rect, self.desktop_capture_rect()?)
    }

    fn monitor_capture_rect(
        &mut self,
        backend: &mut dyn Backend,
        pointer: (f64, f64),
    ) -> Option<Rect> {
        let monitor =
            self.recttomon(backend, pointer.0.floor() as i32, pointer.1.floor() as i32)?;
        let (x, y, width, height) = self.monitor_rect(monitor);
        self.clamp_capture_rect(Rect::new(
            x,
            y,
            i32::try_from(width).ok()?,
            i32::try_from(height).ok()?,
        ))
    }

    /// Monitor whose output rectangle contains the pointer, preferring geometry
    /// over backend output maps so capture probing stays usable under a grab.
    fn monitor_at_capture_pointer(
        &self,
        x: i32,
        y: i32,
    ) -> Option<crate::core::models::MonitorKey> {
        for (mon_key, _) in self.state.monitors.iter() {
            let (mx, my, mw, mh) = self.monitor_rect(mon_key);
            let (Ok(mw), Ok(mh)) = (i32::try_from(mw), i32::try_from(mh)) else {
                continue;
            };
            if x >= mx && y >= my && x < mx.saturating_add(mw) && y < my.saturating_add(mh) {
                return Some(mon_key);
            }
        }
        self.state.sel_mon
    }

    /// Return the full selection rectangle only for a visible, non-chrome
    /// client whose visual contour includes this point.
    fn capture_client_rect_at(
        &self,
        backend: &dyn Backend,
        key: ClientKey,
        x: i32,
        y: i32,
        status_bar_name: &str,
    ) -> Option<Rect> {
        let client = self.state.clients.get(key)?;
        if client.state.is_hidden
            || client.state.is_swallowed
            || client.state.is_dock
            || client.is_status_bar(status_bar_name)
            || !self.is_client_visible_by_key(key)
        {
            return None;
        }
        let rect = Rect::new(
            client.geometry.x,
            client.geometry.y,
            client.total_width(),
            client.total_height(),
        );
        let border = client.geometry.border_w;
        (rect.contains_point(x, y)
            && backend.compositor_window_covers_point(
                client.win,
                x.saturating_sub(rect.x).saturating_sub(border),
                y.saturating_sub(rect.y).saturating_sub(border),
            ))
        .then_some(rect)
    }

    /// Interactive capture grabs the pointer, so backend hit-testing can
    /// see the overlay or miss the clients entirely. Walk the stacking order
    /// using the same geometry and cached visual shape for hints and clicks.
    fn capture_client_at_pointer(
        &self,
        backend: &dyn Backend,
        pointer: (f64, f64),
    ) -> Option<(ClientKey, Rect)> {
        // Rounding can select the adjacent window or output.
        let x = pointer.0.floor() as i32;
        let y = pointer.1.floor() as i32;
        let mon_key = self.monitor_at_capture_pointer(x, y)?;
        let config = CONFIG.load();
        let probe = |key| {
            self.capture_client_rect_at(backend, key, x, y, config.status_bar_name())
                .map(|rect| (key, rect))
        };

        if let Some(stacking) = self.last_stacking.get(mon_key) {
            stacking
                .iter()
                .rev()
                .filter_map(|&win| self.wintoclient(win))
                .find_map(probe)
        } else {
            self.get_monitor_stack(mon_key)
                .iter()
                .copied()
                .find_map(probe)
        }
    }

    fn probe_window_capture_rect(
        &self,
        backend: &dyn Backend,
        pointer: (f64, f64),
    ) -> Option<Rect> {
        let (_, rect) = self.capture_client_at_pointer(backend, pointer)?;
        self.clamp_capture_rect(rect)
    }

    fn window_capture_rect(
        &self,
        backend: &mut dyn Backend,
        hit: HitTarget,
        pointer: (f64, f64),
    ) -> Option<Rect> {
        // Prefer the WM stacking probe: see `capture_client_at_pointer`.
        if let Some(rect) = self.probe_window_capture_rect(backend, pointer) {
            return Some(rect);
        }

        // Fallback for unmanaged / override-redirect surfaces that are not in
        // the client map (menus, tooltips) when the backend can still see them.
        let window = match hit {
            HitTarget::Surface(window) => Some(window),
            HitTarget::Background { .. } => {
                backend.input_ops().window_under_pointer().ok().flatten()
            }
        }?;
        if Some(window) == backend.root_window()
            || Some(window) == backend.compositor_overlay_window()
        {
            return None;
        }

        let x = pointer.0.floor() as i32;
        let y = pointer.1.floor() as i32;
        let rect = if let Some(key) = self.wintoclient(window) {
            self.capture_client_rect_at(backend, key, x, y, CONFIG.load().status_bar_name())?
        } else {
            let geometry = backend.window_ops().get_geometry(window).ok()?;
            let border = i32::try_from(geometry.border).ok()?;
            if !backend.compositor_window_covers_point(
                window,
                x.saturating_sub(geometry.x).saturating_sub(border),
                y.saturating_sub(geometry.y).saturating_sub(border),
            ) {
                return None;
            }
            let border = border.saturating_mul(2);
            Rect::new(
                geometry.x,
                geometry.y,
                i32::try_from(geometry.w).ok()?.saturating_add(border),
                i32::try_from(geometry.h).ok()?.saturating_add(border),
            )
        };

        self.clamp_capture_rect(rect)
    }

    fn capture_target_rect(
        &mut self,
        backend: &mut dyn Backend,
        hit: HitTarget,
        pointer: (f64, f64),
        target: CaptureTarget,
    ) -> Option<Rect> {
        match target {
            CaptureTarget::Region => None,
            CaptureTarget::Window => self.window_capture_rect(backend, hit, pointer),
            CaptureTarget::Monitor => self.monitor_capture_rect(backend, pointer),
            CaptureTarget::Desktop => self.desktop_capture_rect(),
        }
    }

    /// Commit the window currently under the pointer as the screenshot source.
    /// Used for Window mode clicks and for Region mode click-to-pick (a near-
    /// zero drag over a window).
    pub(crate) fn commit_probed_window_screenshot(
        &mut self,
        backend: &mut dyn Backend,
        pointer: (f64, f64),
    ) -> bool {
        let Some(rect) = self.probe_window_capture_rect(backend, pointer) else {
            return false;
        };
        let ok = self.commit_screenshot_rect(backend, rect);
        if ok {
            self.sync_capture_hint(backend);
        }
        ok
    }

    /// Same probe commit for recording source selection.
    pub(crate) fn commit_probed_window_recording(
        &mut self,
        backend: &mut dyn Backend,
        pointer: (f64, f64),
    ) -> bool {
        let Some(rect) = self.probe_window_capture_rect(backend, pointer) else {
            return false;
        };
        let ok = self.apply_recording_rect(backend, rect);
        if ok {
            self.sync_capture_hint(backend);
        }
        ok
    }

    /// Push / clear the bottom-center selection hint chip.
    pub(crate) fn sync_capture_hint(&mut self, backend: &mut dyn Backend) {
        use crate::backend::compositor_common::capture_hint::capture_hint_label;

        if self.features.screenshot.scrolling {
            return;
        }

        if self.features.screenshot.active && !self.features.screenshot.committed {
            let probe = self.probed_capture_hint_title(backend, self.last_mouse_root);
            let label =
                capture_hint_label(true, self.features.capture.screenshot.label(), false, probe);
            backend.compositor_set_capture_hint(Some(label));
            return;
        }
        if self.features.screenshot.active && self.features.screenshot.committed {
            backend.compositor_set_capture_hint(Some(
                self.features.screenshot.editor_hint_label().into(),
            ));
            return;
        }
        if self.features.recording.selecting_region {
            let armed = self.features.recording.region.is_some();
            let label = capture_hint_label(
                false,
                self.features.capture.recording.label(),
                armed,
                if armed {
                    None
                } else {
                    self.probed_capture_hint_title(backend, self.last_mouse_root)
                },
            );
            let label = if self.features.recording.adjusting_region {
                label
            } else {
                format!(
                    "{label} · {} · V video / F GIF",
                    self.selected_recording_format().label()
                )
            };
            backend.compositor_set_capture_hint(Some(label));
            return;
        }
        backend.compositor_set_capture_hint(None);
    }

    /// Soft-probed window title (or class) for the selection hint chip.
    fn probed_capture_hint_title(
        &self,
        backend: &dyn Backend,
        pointer: (f64, f64),
    ) -> Option<&str> {
        let (client_key, _) = self.capture_client_at_pointer(backend, pointer)?;
        let client = self.state.clients.get(client_key)?;
        let name = client.name.trim();
        if !name.is_empty() {
            return Some(name);
        }
        let class = client.class.trim();
        if class.is_empty() { None } else { Some(class) }
    }

    /// Apply a cursor through both the soft set_cursor path and the active
    /// pointer grab (ChangeActivePointerGrab), so X11 selection modes update.
    fn apply_grab_cursor(
        &self,
        backend: &mut dyn Backend,
        kind: crate::backend::common_define::StdCursorKind,
    ) {
        use crate::backend::common_define::StdCursorKind;

        let _ = backend.input_ops().set_cursor(kind);
        if let Ok(handle) = backend.cursor_provider().get(kind) {
            let _ = backend.input_ops().update_grab_cursor(Some(handle.0));
        } else if matches!(kind, StdCursorKind::Crosshair | StdCursorKind::LeftPtr) {
            let _ = backend.input_ops().update_grab_cursor(None);
        }
    }

    /// Update the grab cursor for an armed recording region under the pointer.
    pub(crate) fn sync_recording_selection_cursor(
        &mut self,
        backend: &mut dyn Backend,
        pointer: (f64, f64),
    ) {
        use crate::backend::common_define::StdCursorKind;
        use crate::jwm::features::recording::RecordingPointerIntent;

        if !self.features.recording.selecting_region || self.features.recording.is_region_dragging()
        {
            return;
        }
        if self
            .features
            .recording
            .toolbar
            .as_ref()
            .is_some_and(|toolbar| {
                crate::backend::compositor_common::screenshot_toolbar::hits_toolbar(
                    toolbar.bar,
                    pointer.0 as f32,
                    pointer.1 as f32,
                )
            })
        {
            self.apply_grab_cursor(backend, StdCursorKind::Hand);
            return;
        }
        let kind = if self.features.recording.region.is_some() {
            self.features
                .recording
                .pointer_intent(pointer.0.round() as i32, pointer.1.round() as i32)
                .cursor()
        } else if matches!(
            self.features.capture.recording,
            CaptureTarget::Region | CaptureTarget::Window
        ) && self.probe_window_capture_rect(backend, pointer).is_some()
        {
            // Soft-probe: advertise click-to-pick with a hand.
            StdCursorKind::Hand
        } else {
            RecordingPointerIntent::New.cursor()
        };
        self.apply_grab_cursor(backend, kind);
    }

    /// Crosshair vs hand while screenshot selection is still uncommitted.
    pub(crate) fn sync_screenshot_selection_cursor(
        &mut self,
        backend: &mut dyn Backend,
        pointer: (f64, f64),
    ) {
        use crate::backend::common_define::StdCursorKind;

        if !self.features.screenshot.active
            || self.features.screenshot.committed
            || self.features.screenshot.dragging
        {
            return;
        }
        let kind = if matches!(
            self.features.capture.screenshot,
            CaptureTarget::Region | CaptureTarget::Window
        ) && self.probe_window_capture_rect(backend, pointer).is_some()
        {
            StdCursorKind::Hand
        } else {
            StdCursorKind::Crosshair
        };
        self.apply_grab_cursor(backend, kind);
    }

    pub(crate) fn update_screenshot_crop_drag(
        &mut self,
        backend: &mut dyn Backend,
        x: i32,
        y: i32,
        release: bool,
    ) {
        use super::capture_region::RegionPointerIntent;

        let moving = self.features.screenshot.dragging_crop() == Some(RegionPointerIntent::Move);
        let changed = self
            .features
            .screenshot
            .update_crop_edit(x, y, self.s_w, self.s_h);
        if release {
            self.features
                .screenshot
                .end_crop_edit(false, self.s_w, self.s_h);
        }
        if changed {
            // Moving away and back is still a drag. A later click must start
            // its own double-click sequence even at the original position.
            self.features.capture.clear_confirm_double_click();
            self.sync_screenshot_crop(backend, moving);
        } else if release {
            self.sync_capture_hint(backend);
            self.sync_screenshot_editor_cursor(backend, self.last_mouse_root);
        }
    }

    /// Tool-aware cursor once the screenshot editor owns a committed region.
    /// Inside the selection (or while drawing) the active tool's cursor wins;
    /// over the toolbar or outside the crop, fall back to a plain pointer.
    pub(crate) fn sync_screenshot_editor_cursor(
        &mut self,
        backend: &mut dyn Backend,
        pointer: (f64, f64),
    ) {
        use crate::backend::common_define::StdCursorKind;

        if !self.features.screenshot.active || !self.features.screenshot.committed {
            return;
        }
        if self.features.screenshot.drawing_annotation {
            self.apply_grab_cursor(backend, self.features.screenshot.tool.cursor());
            return;
        }
        if let Some(intent) = self.features.screenshot.dragging_crop() {
            self.apply_grab_cursor(backend, intent.cursor());
            return;
        }
        if self.screenshot_toolbar_contains(pointer.0, pointer.1) {
            self.apply_grab_cursor(backend, StdCursorKind::Hand);
            return;
        }
        let px = pointer.0.round() as i32;
        let py = pointer.1.round() as i32;
        let inside = self
            .features
            .screenshot
            .get_selection_rect()
            .is_some_and(|rect| rect.contains_point(px, py));
        let kind = if let Some(intent) = self.features.screenshot.crop_intent(px, py) {
            intent.cursor()
        } else if inside {
            self.features.screenshot.tool.cursor()
        } else {
            StdCursorKind::LeftPtr
        };
        self.apply_grab_cursor(backend, kind);
    }

    fn commit_screenshot_rect(&mut self, backend: &mut dyn Backend, rect: Rect) -> bool {
        let Some(rect) = self.clamp_capture_rect(rect) else {
            return false;
        };
        if rect.w < MIN_SCREENSHOT_SIZE || rect.h < MIN_SCREENSHOT_SIZE {
            return false;
        }

        self.features.screenshot.select_rect(rect);
        if backend.has_compositor() {
            backend.compositor_set_snap_preview(Some((
                rect.x as f32,
                rect.y as f32,
                rect.w as f32,
                rect.h as f32,
            )));
            self.sync_screenshot_annotation_style(backend);
            self.sync_screenshot_annotation_overlay(backend, false);
        }
        // Picking a window, a monitor or the desktop commits a selection
        // without a drag, so this is the other door into the editor and it
        // needs its tools too.
        self.sync_screenshot_toolbar(backend);
        self.sync_capture_hint(backend);
        self.sync_screenshot_editor_cursor(backend, self.last_mouse_root);
        true
    }

    pub(crate) fn set_screenshot_capture_target(
        &mut self,
        backend: &mut dyn Backend,
        target: CaptureTarget,
    ) {
        self.features.capture.clear_confirm_double_click();
        self.features.capture.screenshot = target;
        self.features.screenshot.reset_selection();
        // Switching source drops the selection, so the strip that belonged to
        // it has to go with it rather than hang over an empty canvas.
        backend.compositor_set_screenshot_toolbar(None);
        backend.compositor_set_annotation_mode(false);
        if backend.has_compositor() {
            backend.compositor_set_snap_preview(None);
        }

        match target {
            CaptureTarget::Monitor | CaptureTarget::Desktop => {
                let hit = HitTarget::Background { output: None };
                if let Some(rect) =
                    self.capture_target_rect(backend, hit, self.last_mouse_root, target)
                {
                    self.commit_screenshot_rect(backend, rect);
                }
            }
            CaptureTarget::Window | CaptureTarget::Region => {
                // Seed the hover highlight immediately so the user does not
                // have to jiggle the pointer before the first window lights up.
                self.preview_screenshot_capture_target(
                    backend,
                    HitTarget::Background { output: None },
                    self.last_mouse_root,
                );
            }
        }

        info!(
            "[capture] screenshot target={} (G region, W window, M monitor, D desktop, Tab cycle; hover probes a window, click picks it)",
            target.label()
        );
        self.sync_capture_hint(backend);
        self.sync_screenshot_selection_cursor(backend, self.last_mouse_root);
    }

    pub(crate) fn cycle_screenshot_capture_target(
        &mut self,
        backend: &mut dyn Backend,
        backwards: bool,
    ) {
        let current = self.features.capture.screenshot;
        let next = if backwards {
            current.previous()
        } else {
            current.next()
        };
        self.set_screenshot_capture_target(backend, next);
    }

    pub(crate) fn commit_screenshot_capture_target(
        &mut self,
        backend: &mut dyn Backend,
        hit: HitTarget,
    ) -> bool {
        let target = self.features.capture.screenshot;
        let Some(rect) = self.capture_target_rect(backend, hit, self.last_mouse_root, target)
        else {
            if target == CaptureTarget::Window {
                warn!("[capture] click a visible window to select it");
            }
            return false;
        };
        self.commit_screenshot_rect(backend, rect)
    }

    pub(crate) fn preview_screenshot_capture_target(
        &mut self,
        backend: &mut dyn Backend,
        hit: HitTarget,
        pointer: (f64, f64),
    ) {
        if !self.features.screenshot.active
            || self.features.screenshot.committed
            || self.features.screenshot.dragging
        {
            return;
        }

        let target = self.features.capture.screenshot;
        // Region and Window both soft-probe the managed window under the
        // cursor. Region keeps drag-to-draw; a near-zero click still commits
        // the probed window on release.
        let preview = match target {
            CaptureTarget::Region | CaptureTarget::Window => self
                .probe_window_capture_rect(backend, pointer)
                .map(|rect| (rect.x as f32, rect.y as f32, rect.w as f32, rect.h as f32)),
            CaptureTarget::Monitor | CaptureTarget::Desktop => self
                .capture_target_rect(backend, hit, pointer, target)
                .map(|rect| (rect.x as f32, rect.y as f32, rect.w as f32, rect.h as f32)),
        };
        backend.compositor_set_snap_preview(preview);
        backend.compositor_force_full_redraw();
        self.sync_capture_hint(backend);
    }

    fn apply_recording_rect(&mut self, backend: &mut dyn Backend, rect: Rect) -> bool {
        let Some(rect) = self.clamp_capture_rect(rect) else {
            return false;
        };
        if rect.w < MIN_RECORDING_SIZE || rect.h < MIN_RECORDING_SIZE {
            warn!(
                "[capture] recording target is too small: {}x{}",
                rect.w, rect.h
            );
            return false;
        }

        self.features.recording.set_region(rect);
        self.sync_recording_region_source(backend);
        self.sync_recording_region_overlay(backend);
        true
    }

    pub(crate) fn set_recording_capture_target(
        &mut self,
        backend: &mut dyn Backend,
        target: CaptureTarget,
    ) {
        self.features.capture.clear_recording_double_click();
        self.features.capture.recording = target;
        self.features.recording.end_region_drag();
        self.sync_recording_region_source(backend);

        match target {
            CaptureTarget::Region => {
                if self.features.recording.adjusting_region {
                    self.features.recording.restore_applied_region();
                    self.sync_recording_region_overlay(backend);
                } else {
                    self.features.recording.region = None;
                }
                self.preview_recording_capture_target(
                    backend,
                    HitTarget::Background { output: None },
                    self.last_mouse_root,
                );
            }
            CaptureTarget::Window => {
                self.features.recording.region = None;
                self.preview_recording_capture_target(
                    backend,
                    HitTarget::Background { output: None },
                    self.last_mouse_root,
                );
            }
            CaptureTarget::Monitor | CaptureTarget::Desktop => {
                let hit = HitTarget::Background { output: None };
                if let Some(rect) =
                    self.capture_target_rect(backend, hit, self.last_mouse_root, target)
                {
                    self.apply_recording_rect(backend, rect);
                }
            }
        }

        info!(
            "[capture] recording target={} (G region, W window, M monitor, D desktop, Tab cycle, Enter confirm; hover probes a window, click picks it)",
            target.label()
        );
        self.sync_capture_hint(backend);
        self.sync_recording_selection_cursor(backend, self.last_mouse_root);
    }

    pub(crate) fn cycle_recording_capture_target(
        &mut self,
        backend: &mut dyn Backend,
        backwards: bool,
    ) {
        let current = self.features.capture.recording;
        let next = if backwards {
            current.previous()
        } else {
            current.next()
        };
        self.set_recording_capture_target(backend, next);
    }

    pub(crate) fn commit_recording_capture_target(
        &mut self,
        backend: &mut dyn Backend,
        hit: HitTarget,
    ) -> bool {
        let target = self.features.capture.recording;
        let Some(rect) = self.capture_target_rect(backend, hit, self.last_mouse_root, target)
        else {
            if target == CaptureTarget::Window {
                warn!("[capture] click a visible window to select it for recording");
            }
            return false;
        };
        self.apply_recording_rect(backend, rect)
    }

    pub(crate) fn preview_recording_capture_target(
        &mut self,
        backend: &mut dyn Backend,
        hit: HitTarget,
        pointer: (f64, f64),
    ) {
        if !self.features.recording.selecting_region {
            return;
        }
        // While a region drag is in flight the overlay follows the drag, not
        // the soft probe.
        if self.features.recording.is_region_dragging() {
            return;
        }
        // Once a region is armed, keep it until the user clicks again or
        // switches mode — otherwise hover would drift the veil away from the
        // rect Enter is about to encode.
        if self.features.recording.region.is_some() {
            return;
        }

        let target = self.features.capture.recording;
        let preview = match target {
            CaptureTarget::Region | CaptureTarget::Window => self
                .probe_window_capture_rect(backend, pointer)
                .and_then(Self::recording_region_tuple),
            CaptureTarget::Monitor | CaptureTarget::Desktop => self
                .capture_target_rect(backend, hit, pointer, target)
                .and_then(Self::recording_region_tuple),
        };
        backend.compositor_set_recording_region_overlay(preview);
        backend.compositor_set_recording_region_interactive(false);
        backend.compositor_force_full_redraw();
        self.sync_capture_hint(backend);
    }

    pub(crate) fn nudge_recording_capture_region(
        &mut self,
        backend: &mut dyn Backend,
        dx: i32,
        dy: i32,
    ) {
        let Some(bounds) = self.desktop_capture_rect() else {
            return;
        };
        let Some(mut region) = self.features.recording.region else {
            return;
        };
        let max_x = (bounds.x + bounds.w - region.w).max(bounds.x);
        let max_y = (bounds.y + bounds.h - region.h).max(bounds.y);
        region.x = region.x.saturating_add(dx).clamp(bounds.x, max_x);
        region.y = region.y.saturating_add(dy).clamp(bounds.y, max_y);
        self.apply_recording_rect(backend, region);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_confirmation_requires_two_completed_clicks() {
        let mut gesture = ScreenshotConfirmGesture::default();
        gesture.press(100, 20, 30, false);
        assert!(!gesture.release(120, 20, 30, false));
        gesture.press(200, 22, 31, false);
        assert!(gesture.release(220, 22, 31, false));
        gesture.press(250, 22, 31, false);
        assert!(!gesture.release(270, 22, 31, false));
    }
    #[test]
    fn screenshot_confirmation_rejects_drag_even_after_pointer_returns() {
        for outside in [false, true] {
            let mut gesture = ScreenshotConfirmGesture::default();
            gesture.press(100, 20, 30, outside);
            assert!(!gesture.release(120, 20, 30, outside));
            gesture.press(200, 20, 30, outside);
            gesture.motion(29, 30, outside);
            gesture.motion(20, 30, outside);
            assert!(!gesture.release(220, 20, 30, outside));
            gesture.press(250, 20, 30, outside);
            assert!(!gesture.release(270, 20, 30, outside));
        }
    }
    #[test]
    fn screenshot_confirmation_rejects_crossing_crop_edge_or_distant_release() {
        for (x, y, outside) in [(29, 30, false), (20, 39, false), (20, 30, true)] {
            let mut gesture = ScreenshotConfirmGesture::default();
            gesture.press(100, 20, 30, false);
            assert!(!gesture.release(120, x, y, outside));
            gesture.press(200, 20, 30, false);
            assert!(!gesture.release(220, 20, 30, false));
        }
        let mut gesture = ScreenshotConfirmGesture::default();
        gesture.press(100, 20, 30, false);
        assert!(!gesture.release(120, 20, 30, false));
        gesture.press(200, 20, 30, true);
        assert!(!gesture.release(220, 20, 30, true));
    }
    #[test]
    fn screenshot_confirmation_obeys_time_slop_and_wraparound() {
        for (gap, dx, expected) in [(400, 8, true), (401, 8, false), (400, 9, false)] {
            let mut gesture = ScreenshotConfirmGesture::default();
            let first = u32::MAX - 100;
            gesture.press(first, 20, 30, false);
            assert!(!gesture.release(first.wrapping_add(20), 20, 30, false));
            gesture.press(first.wrapping_add(gap), 20 + dx, 30, false);
            assert_eq!(
                gesture.release(first.wrapping_add(gap + 20), 20 + dx, 30, false),
                expected
            );
        }
    }
    #[test]
    fn screenshot_confirmation_rejects_long_hold_and_missing_release() {
        let mut gesture = ScreenshotConfirmGesture::default();
        gesture.press(100, 20, 30, false);
        assert!(!gesture.release(501, 20, 30, false));
        gesture.press(550, 20, 30, false);
        assert!(!gesture.release(570, 20, 30, false));
        gesture.press(600, 20, 30, false);
        gesture.press(650, 20, 30, false);
        assert!(!gesture.release(670, 20, 30, false));
    }
    #[test]
    fn screenshot_confirmation_extreme_coordinates_do_not_overflow() {
        let mut gesture = ScreenshotConfirmGesture::default();
        gesture.press(100, i32::MIN, i32::MIN, false);
        assert!(!gesture.release(120, i32::MIN, i32::MIN, false));
        gesture.press(200, i32::MAX, i32::MAX, false);
        assert!(!gesture.release(220, i32::MAX, i32::MAX, false));
    }

    #[test]
    fn layout_change_cancels_screenshot_and_its_pending_retry() {
        use crate::jwm::features::monitor_lock::test_support::LockSpyBackend;
        use crate::jwm::features::screenshot::{ScreenshotTool, TextDraft};
        use crate::jwm::features::{DeferredGrab, DeferredGrabAction};

        let mut backend = LockSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(2500, 100, 640, 360));
        jwm.features.screenshot.set_tool(ScreenshotTool::Text);
        jwm.features.screenshot.text_draft = Some(TextDraft {
            at: (2510.0, 110.0),
            buffer: "unfinished".into(),
        });
        jwm.features
            .screenshot
            .set_output_path("/unused/capture.png".into());
        jwm.features.deferred_grab = Some(DeferredGrab::new(
            DeferredGrabAction::Screenshot {
                output_path: "/unused/retry.png".into(),
            },
            std::time::Instant::now(),
        ));
        jwm.cancel_capture_selection_for_layout_change(&mut backend);
        assert!(!jwm.features.screenshot.active);
        assert!(!jwm.features.screenshot.committed);
        assert!(jwm.features.screenshot.text_draft.is_none());
        assert!(jwm.features.screenshot.output_path.is_none());
        assert!(jwm.features.deferred_grab.is_none());
        assert!(jwm.features.screenshot_completions.is_empty());
        jwm.cancel_capture_selection_for_layout_change(&mut backend);
        assert!(!jwm.features.screenshot.active);
    }

    #[test]
    fn layout_change_discards_only_capture_retries() {
        use crate::jwm::features::monitor_lock::test_support::LockSpyBackend;
        use crate::jwm::features::{DeferredGrab, DeferredGrabAction};

        let mut backend = LockSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.deferred_grab = Some(DeferredGrab::new(
            DeferredGrabAction::Screenshot {
                output_path: "/unused/retry.png".into(),
            },
            std::time::Instant::now(),
        ));
        jwm.cancel_capture_selection_for_layout_change(&mut backend);
        assert!(jwm.features.deferred_grab.is_none());
        let shell = DeferredGrab::new(
            DeferredGrabAction::ShellHub { route: None },
            std::time::Instant::now(),
        );
        jwm.features.deferred_grab = Some(shell.clone());
        jwm.features.overview.active = true;
        jwm.cancel_capture_selection_for_layout_change(&mut backend);
        assert_eq!(jwm.features.deferred_grab, Some(shell));
        assert!(jwm.features.overview.active);
        assert!(backend.overview_modes.is_empty());
    }

    #[test]
    fn layout_change_discards_initial_recording_selection() {
        use crate::jwm::features::monitor_lock::test_support::LockSpyBackend;

        let mut backend = LockSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features
            .recording
            .begin_initial_region_selection("/unused/capture.mp4".into());
        jwm.features
            .recording
            .set_region(Rect::new(2500, 100, 640, 360));
        jwm.cancel_capture_selection_for_layout_change(&mut backend);
        assert!(!jwm.features.recording.active);
        assert!(!jwm.features.recording.selecting_region);
        assert!(jwm.features.recording.region.is_none());
        assert!(jwm.features.recording.pending_output_path.is_none());
    }

    #[test]
    fn layout_change_preserves_running_recording_and_cancels_only_adjustment() {
        use crate::jwm::features::monitor_lock::test_support::LockSpyBackend;

        let mut backend = LockSpyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let original = Rect::new(2500, 100, 640, 360);
        let recording = &mut jwm.features.recording;
        recording.start("/unused/capture.mp4".into());
        recording.start_segment("/unused/segment.mp4".into());
        recording.set_region(original);
        recording.set_output_size_from_region();
        for adjusting in [false, true] {
            if adjusting {
                assert!(jwm.features.recording.begin_region_adjustment());
                jwm.features
                    .recording
                    .set_region(Rect::new(20, 20, 320, 180));
            }
            jwm.cancel_capture_selection_for_layout_change(&mut backend);
            let recording = &jwm.features.recording;
            assert!(recording.active);
            assert!(!recording.selecting_region);
            assert!(!recording.adjusting_region);
            assert_eq!(recording.region, Some(original));
            assert_eq!(recording.output_size, Some((640, 360)));
            assert_eq!(
                recording.output_path.as_deref(),
                Some("/unused/capture.mp4")
            );
            assert_eq!(
                recording.current_segment.as_deref(),
                Some("/unused/segment.mp4")
            );
            assert!(recording.segments.is_empty());
        }
    }

    #[test]
    fn layout_cancellation_hooks_follow_output_identity_guards() {
        use crate::backend::common_define::OutputId;
        use crate::jwm::features::{DeferredGrab, DeferredGrabAction};
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        fn begin_selection(jwm: &mut Jwm) {
            jwm.features.screenshot.start();
            jwm.features
                .screenshot
                .select_rect(Rect::new(100, 100, 640, 360));
            jwm.features.deferred_grab = Some(DeferredGrab::new(
                DeferredGrabAction::Screenshot {
                    output_path: "/unused/retry.png".into(),
                },
                std::time::Instant::now(),
            ));
        }

        fn assert_selection(jwm: &Jwm, active: bool) {
            assert_eq!(jwm.features.screenshot.active, active);
            assert_eq!(jwm.features.deferred_grab.is_some(), active);
        }

        let first = output(1, 0, 0, 1920, 1080);
        let mut backend = DisplaySpyBackend::new(vec![first.clone()]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        begin_selection(&mut jwm);

        // Duplicate startup notifications and unknown identities must not
        // discard a user's selection or its pending input-grab retry.
        jwm.handle_output_added(&mut backend, first).unwrap();
        assert_selection(&jwm, true);
        jwm.handle_output_removed(&mut backend, OutputId(99))
            .unwrap();
        assert_selection(&jwm, true);
        jwm.handle_output_changed(&mut backend, output(99, 1920, 0, 1920, 1080))
            .unwrap();
        assert_selection(&jwm, true);
        assert_eq!(jwm.state.monitors.len(), 1);

        // Real topology changes must cancel both, regardless of which bar
        // retirement/migration helpers the output handler delegates to.
        let second = output(2, 1920, 0, 1920, 1080);
        backend.output_ops.outputs.push(second.clone());
        jwm.handle_output_added(&mut backend, second.clone())
            .unwrap();
        assert_selection(&jwm, false);
        assert_eq!(jwm.state.monitors.len(), 2);

        begin_selection(&mut jwm);
        let mut scaled = second;
        scaled.scale = 1.5;
        backend.output_ops.outputs[1] = scaled.clone();
        jwm.handle_output_changed(&mut backend, scaled).unwrap();
        assert_selection(&jwm, false);

        begin_selection(&mut jwm);
        backend.output_ops.outputs.pop();
        jwm.handle_output_removed(&mut backend, OutputId(2))
            .unwrap();
        assert_selection(&jwm, false);
        assert_eq!(jwm.state.monitors.len(), 1);

        begin_selection(&mut jwm);
        jwm.handle_screen_geometry_change(&mut backend).unwrap();
        assert_selection(&jwm, false);
    }

    #[test]
    fn monitor_capture_keeps_fractional_pointer_on_its_output() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        for vertical in [false, true] {
            let (x, y) = if vertical { (0, 1080) } else { (1920, 0) };
            let mut backend = DisplaySpyBackend::new(vec![
                output(1, 0, 0, 1920, 1080),
                output(2, x, y, 1920, 1080),
            ]);
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let edge = f64::from(if vertical { y } else { x });
            for coordinate in [edge - 0.25, edge.next_down(), edge] {
                let pointer = if vertical {
                    (100.0, coordinate)
                } else {
                    (coordinate, 100.0)
                };
                let expected = if coordinate < edge {
                    Rect::new(0, 0, 1920, 1080)
                } else {
                    Rect::new(x, y, 1920, 1080)
                };
                assert_eq!(
                    jwm.monitor_capture_rect(&mut backend, pointer),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn window_capture_probe_keeps_fractional_pointer_on_its_window() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        for (origin, vertical) in [(0, false), (-1920, false), (0, true), (-1080, true)] {
            let (x, y) = if vertical { (0, origin) } else { (origin, 0) };
            let (next_x, next_y) = if vertical {
                (x, y + 1080)
            } else {
                (x + 1920, y)
            };
            let mut backend = DisplaySpyBackend::new(vec![
                output(1, x, y, 1920, 1080),
                output(2, next_x, next_y, 1920, 1080),
            ]);
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let mut clients = Vec::new();
            for (index, (cx, cy)) in [(x, y), (next_x, next_y)].into_iter().enumerate() {
                let monitor = jwm.state.monitor_order[index];
                let mut client = WMClient::new(WindowId::from_raw(100 + index as u64));
                client.mon = Some(monitor);
                client.state.tags = 1;
                client.state.is_floating = true;
                client.geometry.x = cx;
                client.geometry.y = cy;
                client.geometry.w = 1920;
                client.geometry.h = 1080;
                client.geometry.border_w = 0;
                let key = jwm.insert_client(client);
                jwm.attach_to_monitor(key, monitor);
                jwm.attachstack(key);
                jwm.last_stacking
                    .insert(monitor, vec![WindowId::from_raw(100 + index as u64)]);
                clients.push(key);
            }
            let edge = f64::from(if vertical { next_y } else { next_x });
            for (coordinate, expected) in [
                (edge - 0.25, clients[0]),
                (edge.next_down(), clients[0]),
                (edge, clients[1]),
            ] {
                let pointer = if vertical {
                    (100.0, coordinate)
                } else {
                    (coordinate, 100.0)
                };
                assert_eq!(
                    jwm.capture_client_at_pointer(&backend, pointer)
                        .map(|(key, _)| key),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn capture_probes_the_visible_shape_through_an_overlay_grab() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 800, 600)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mon = jwm.state.monitor_order[0];
        let below = WindowId::from_raw(100);
        let above = WindowId::from_raw(101);
        for (window, name, x, y) in [(below, "Document", 10, 10), (above, "Frame", 30, 60)] {
            let mut client = WMClient::new(window);
            client.name = name.into();
            client.mon = Some(mon);
            client.state.tags = 1;
            client.state.is_floating = true;
            client.geometry.x = x;
            client.geometry.y = y;
            client.geometry.w = 350;
            client.geometry.h = 280;
            client.geometry.border_w = 3;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, mon);
            jwm.attachstack(key);
        }
        jwm.last_stacking.insert(mon, vec![below, above]);
        let hit = HitTarget::Surface(above);
        let top = Rect::new(30, 60, 356, 286);
        let bottom = Rect::new(10, 10, 356, 286);
        backend.bounding_shape = Some((above, vec![Rect::new(0, 0, 50, 280)]));
        // The contour starts inside the border, and its right edge is exclusive.
        for (x, name, expected) in [
            (32.99, "Document", bottom),
            (33., "Frame", top),
            (82.99, "Frame", top),
            (83., "Document", bottom),
        ] {
            let point = (x, 134.);
            assert_eq!(jwm.probed_capture_hint_title(&backend, point), Some(name));
            assert_eq!(
                jwm.window_capture_rect(&mut backend, hit, point),
                Some(expected)
            );
        }
        // An explicit empty shape has no ink. A stale backend hit must not
        // resurrect it, even where there is no window behind it.
        backend.bounding_shape = Some((above, vec![]));
        assert_eq!(
            jwm.probe_window_capture_rect(&backend, (55., 154.)),
            Some(bottom)
        );
        assert_eq!(
            jwm.window_capture_rect(&mut backend, hit, (55., 320.)),
            None
        );
        backend.bounding_shape = None;
        assert_eq!(
            jwm.window_capture_rect(&mut backend, hit, (55., 320.)),
            Some(top)
        );
    }

    #[test]
    fn capture_target_cycles_in_both_directions() {
        assert_eq!(CaptureTarget::Region.next(), CaptureTarget::Window);
        assert_eq!(CaptureTarget::Window.next(), CaptureTarget::Monitor);
        assert_eq!(CaptureTarget::Monitor.next(), CaptureTarget::Desktop);
        assert_eq!(CaptureTarget::Desktop.next(), CaptureTarget::Region);
        assert_eq!(CaptureTarget::Region.previous(), CaptureTarget::Desktop);
    }

    #[test]
    fn swallowed_button_release_is_one_shot() {
        let mut state = CaptureInteractionState::default();
        assert!(!state.take_swallowed_button_release());
        state.swallow_next_button_release();
        assert!(state.take_swallowed_button_release());
        assert!(!state.take_swallowed_button_release());
    }

    #[test]
    fn recording_double_click_requires_near_repeat() {
        let mut state = CaptureInteractionState::default();
        assert!(!state.note_confirm_double_click(1000, 10, 10));
        assert!(state.note_confirm_double_click(1200, 12, 11));
        assert!(!state.note_confirm_double_click(1300, 12, 11));
        assert!(!state.note_confirm_double_click(2000, 12, 11));
        assert!(!state.note_confirm_double_click(2100, 40, 40));
    }

    #[test]
    fn intersection_clips_partially_visible_windows() {
        assert_eq!(
            intersect_rect(Rect::new(-20, 10, 80, 50), Rect::new(0, 0, 100, 100)),
            Some(Rect::new(0, 10, 60, 50))
        );
    }

    #[test]
    fn intersection_rejects_offscreen_or_empty_rectangles() {
        assert_eq!(
            intersect_rect(Rect::new(120, 10, 20, 20), Rect::new(0, 0, 100, 100)),
            None
        );
        assert_eq!(
            intersect_rect(Rect::new(10, 10, 0, 20), Rect::new(0, 0, 100, 100)),
            None
        );
    }

    #[test]
    fn rect_contains_point_is_half_open() {
        let rect = Rect::new(10, 20, 30, 40);
        assert!(rect.contains_point(10, 20));
        assert!(rect.contains_point(39, 59));
        assert!(!rect.contains_point(40, 20));
        assert!(!rect.contains_point(10, 60));
        assert!(!rect.contains_point(9, 20));
    }
}
