//! 鼠标交互处理模块
//!
//! 这个模块包含鼠标拖动窗口和调整窗口大小的功能。
//!
//! 所有交互式拖拽都先经过一个"死区"（`behavior.drag_threshold_px`）：
//! 按下后指针位移未超过阈值前，窗口不浮动也不移动；一次没有位移的
//! 单击不放不会破坏平铺布局。越过阈值后按 [`DragMode`] 升级。

use crate::backend::api::{AstronomyDragEnd, Backend, InteractionAction, ResizeEdge};
use crate::backend::common_define::{Mods, WindowId};
use crate::core::models::{ClientKey, MonitorKey};
use crate::jwm::Jwm;
use crate::jwm::geometry::GeometryConstraints;
use crate::jwm::types::WMArgEnum;
use log::{debug, error};

/// How an in-flight pointer drag will act on its window once it crosses the
/// drag threshold.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DragMode {
    /// Float the window (keeping its geometry) and move it with the pointer.
    MoveFloat,
    /// Client-initiated title-bar move. Keep the original edge snap behavior.
    ClientMove,
    /// Keep the window tiled; the drag only picks a new layout slot, shown
    /// as a snap preview and committed on release.
    Reorder,
    /// Float the window (keeping its geometry) and resize it from this edge.
    Resize(ResizeEdge),
    /// Keep a master tiled and resize within its captured workspace/layout.
    ResizeTiled(ResizeEdge, crate::jwm::layout::resize::ResizeScope),
}

/// A pointer drag the WM is watching. Armed on button press (or a client's
/// `_NET_WM_MOVERESIZE` request) with a track-only pointer grab; dormant
/// until the pointer travels `behavior.drag_threshold_px` from the press.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DragCtl {
    pub client: ClientKey,
    pub win: WindowId,
    pub mode: DragMode,
    pub start_root: (f64, f64),
    /// Set once the threshold was crossed and the mode's side effects ran.
    pub activated: bool,
    /// Pre-drag state, so `_NET_WM_MOVERESIZE_CANCEL` (e.g. Esc in a GTK
    /// drag) can put everything back.
    pub was_floating: bool,
    pub orig_geom: (i32, i32, i32, i32),
    pub orig_index: Option<usize>,
    pub mon: Option<MonitorKey>,
    /// Maximize state when the drag was armed; activation unmaximizes in place
    /// and `cancel_pointer_drag` reinstates it.
    pub orig_maximize: crate::core::maximize::MaximizeSnapshot,
}

impl DragCtl {
    fn can_cancel_layout(self) -> bool {
        self.activated && matches!(self.mode, DragMode::Reorder | DragMode::MoveFloat)
    }
}

impl Jwm {
    /// Keep the keyboard free during a pointer grab. Register only Escape
    /// while a WM move owns a window, including Alt and Shift during a move.
    pub(super) fn layout_cancel_key(&self, modifiers: Mods) -> bool {
        self.shortcut_passthrough_owner.is_none()
            && self.drag_ctl.is_some_and(|ctl| {
                ctl.can_cancel_layout()
                    && (modifiers.is_empty()
                        || (matches!(ctl.mode, DragMode::MoveFloat)
                            && !modifiers.intersects(!(Mods::ALT | Mods::SHIFT))))
            })
    }

    fn refresh_drag_shortcuts(&mut self, backend: &mut dyn Backend) {
        if backend.root_window().is_some()
            && let Err(e) = self.grabkeys(backend)
        {
            log::warn!("could not update the drag cancel shortcut: {e}");
        }
    }

    pub(super) fn take_pointer_drag(&mut self, backend: &mut dyn Backend) -> Option<DragCtl> {
        let ctl = self.drag_ctl.take()?;
        if ctl.can_cancel_layout() {
            self.refresh_drag_shortcuts(backend);
        }
        Some(ctl)
    }
}

/// The renderer owns the temporary scene. The WM owns only the output and
/// view on which the shell is withdrawn and navigation gestures are accepted.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CelestialTour {
    pub(super) output: MonitorKey,
    tags: u32,
}

impl CelestialTour {
    /// Only wheel steps in the side margins navigate. Side buttons work
    /// across the output. The rest of the wallpaper keeps its camera controls.
    fn step_forward(
        self,
        output: MonitorKey,
        button: u8,
        local_x: f64,
        width: f64,
    ) -> Option<bool> {
        if self.output != output {
            return None;
        }
        let edge = (width * 0.06).max(32.0);
        match button {
            8 | 9 => Some(button == 9),
            4 | 5 if local_x < edge || local_x >= width - edge => Some(button == 4),
            _ => None,
        }
    }
}

/// A desktop gesture owns its starting output until release. The compositor
/// captures the presented body or panorama and its original projection, so
/// crossing another output/window cannot retarget or rescale a gesture.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WallpaperDrag {
    output: MonitorKey,
    bounds: (i32, i32, i32, i32),
    pub(crate) last: (f64, f64),
    start: (f64, f64),
    /// Once a drag leaves the click slop it never becomes a click again, even
    /// if the pointer returns to its press position before release.
    moved: bool,
    kind: WallpaperDragKind,
    cancel_probe: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WallpaperDragKind {
    Astronomy,
    SolarSystem,
}

impl WallpaperDrag {
    const CLICK_SLOP_PX: f64 = 4.0;

    fn contains(bounds: (i32, i32, i32, i32), point: (f64, f64)) -> bool {
        let (x, y, width, height) = bounds;
        width > 0
            && height > 0
            && point.0.is_finite()
            && point.1.is_finite()
            && point.0 >= f64::from(x)
            && point.1 >= f64::from(y)
            && point.0 < f64::from(x) + f64::from(width)
            && point.1 < f64::from(y) + f64::from(height)
    }

    fn moved_to(self, point: (f64, f64)) -> Self {
        Self {
            last: point,
            moved: self.moved
                || (point.0 - self.start.0).hypot(point.1 - self.start.1) > Self::CLICK_SLOP_PX,
            ..self
        }
    }
}

impl Jwm {
    /// Retire only the grab we acquired; never release a modal/window owner.
    /// Cancellation cannot activate the planet that happened to be pressed.
    pub(crate) fn cancel_wallpaper_drag(&mut self, backend: &mut dyn Backend) {
        self.finish_wallpaper_drag(backend, false);
    }

    fn finish_wallpaper_drag(&mut self, backend: &mut dyn Backend, released: bool) {
        if let Some(drag) = self.wallpaper_drag.take() {
            match drag.kind {
                WallpaperDragKind::Astronomy => {
                    backend.compositor_astronomy_end_drag(if !released {
                        AstronomyDragEnd::Cancel
                    } else if drag.moved {
                        AstronomyDragEnd::Release
                    } else {
                        AstronomyDragEnd::Click
                    });
                }
                WallpaperDragKind::SolarSystem => {
                    backend.compositor_solar_system_end_drag(released && !drag.moved);
                }
            }
            if let Err(error) = backend.input_ops().ungrab_pointer() {
                log::warn!("could not release wallpaper pointer: {error}");
            }
        }
    }

    fn wallpaper_pointer_unowned(&self) -> bool {
        self.drag_ctl.is_none()
            && self.tab_drag.is_none()
            && self.grab_holding_mode_on_screen().is_none()
            && !self.features.system_ui.is_active()
    }

    pub(super) fn exit_celestial_tour(&mut self, backend: &mut dyn Backend) {
        let Some(tour) = self.features.celestial_tour.take() else {
            return;
        };
        if self
            .wallpaper_drag
            .is_some_and(|drag| drag.output == tour.output)
        {
            self.cancel_wallpaper_drag(backend);
        }
        let (x, y) = self.last_mouse_root;
        // Restoration cannot depend on the old compositor still existing.
        backend.compositor_celestial_tour(x, y, false);
        self.sync_celestial_tour_bar(backend, tour.output);
    }

    pub(super) fn reconcile_celestial_tour(&mut self, backend: &mut dyn Backend) {
        let Some(tour) = self.features.celestial_tour else {
            return;
        };
        if self.state.sel_mon != Some(tour.output)
            || self
                .state
                .monitors
                .get(tour.output)
                .is_none_or(|m| m.get_active_tags() != tour.tags)
            || self.monitor_key_is_locked(tour.output)
            || !backend.has_compositor()
            || !backend.compositor_celestial_touring()
        {
            self.exit_celestial_tour(backend);
        }
    }

    fn wallpaper_drag_output_valid(&self, drag: WallpaperDrag) -> bool {
        self.state.monitors.get(drag.output).is_some_and(|m| {
            let g = &m.geometry;
            (g.m_x, g.m_y, g.m_w, g.m_h) == drag.bounds
        })
    }

    fn wallpaper_drag_valid(&self, backend: &dyn Backend, drag: WallpaperDrag) -> bool {
        self.wallpaper_pointer_unowned()
            && self.wallpaper_drag_output_valid(drag)
            && !self.point_is_locked(
                f64::from(drag.bounds.0) + f64::from(drag.bounds.2) * 0.5,
                f64::from(drag.bounds.1) + f64::from(drag.bounds.3) * 0.5,
            )
            && match drag.kind {
                WallpaperDragKind::Astronomy => backend.compositor_astronomy_drag_active(),
                WallpaperDragKind::SolarSystem => backend.compositor_solar_system_drag_active(),
            }
    }

    /// Called only after configured mouse bindings and ordinary surface/tab/UI
    /// dispatch have declined an unmodified background press.
    pub(crate) fn try_wallpaper_press(&mut self, backend: &mut dyn Backend, button: u8) {
        if self.wallpaper_drag.is_some() || !matches!(button, 1..=5 | 8 | 9) {
            return;
        }
        // This is the press event itself. The server may already have
        // processed a fast drag/release or a second, queued gesture. Admission
        // uses the original Background target, which already accounts for
        // X11 children, rather than the live pointer's future child/position.
        let (x, y) = self.last_mouse_root;
        if !self.wallpaper_pointer_unowned()
            || self.point_is_locked(x, y)
            || self.window_tab_at(x, y).is_some()
        {
            return;
        }
        let Some((output, bounds)) = self.state.monitors.iter().find_map(|(key, m)| {
            let g = &m.geometry;
            let bounds = (g.m_x, g.m_y, g.m_w, g.m_h);
            WallpaperDrag::contains(bounds, (x, y)).then_some((key, bounds))
        }) else {
            return;
        };
        if button == 2 {
            if self.state.sel_mon != Some(output) {
                return;
            }
            if self.features.celestial_tour.is_some() {
                self.exit_celestial_tour(backend);
            } else if backend.compositor_celestial_tour(x, y, true) {
                self.features.celestial_tour = Some(CelestialTour {
                    output,
                    tags: self.state.monitors[output].get_active_tags(),
                });
                self.sync_celestial_tour_bar(backend, output);
            }
            return;
        }
        // A focus or tag change and the next press may be in one native batch.
        self.reconcile_celestial_tour(backend);
        if let Some(forward) = self.features.celestial_tour.and_then(|tour| {
            tour.step_forward(output, button, x - f64::from(bounds.0), f64::from(bounds.2))
        }) {
            // A rate-limited step must not fall through to camera zoom.
            backend.compositor_celestial_step(x, y, forward);
            return;
        }
        if matches!(button, 8 | 9) {
            return;
        }
        let solar = backend.compositor_solar_system_interactive();
        if button == 1 {
            let kind = if solar && backend.compositor_solar_system_begin_drag(x, y) {
                WallpaperDragKind::SolarSystem
            } else if backend.compositor_astronomy_begin_drag(x, y) {
                WallpaperDragKind::Astronomy
            } else {
                return;
            };
            // Default mask is release + motion on both X11 transports.
            if matches!(backend.input_ops().grab_pointer(0, None), Ok(true)) {
                self.wallpaper_drag = Some(WallpaperDrag {
                    output,
                    bounds,
                    last: (x, y),
                    start: (x, y),
                    moved: false,
                    kind,
                    cancel_probe: None,
                });
            } else {
                // A refused grab cannot leave a frozen globe/camera behind,
                // and must never ungrab whichever subsystem already owns it.
                match kind {
                    WallpaperDragKind::Astronomy => backend.compositor_astronomy_abort_drag(),
                    WallpaperDragKind::SolarSystem => backend.compositor_solar_system_abort_drag(),
                }
            }
        } else if button == 3 {
            if !solar || !backend.compositor_solar_system_leave_closeup(x, y) {
                backend.compositor_astronomy_reset(x, y);
            }
        } else {
            let steps = if button == 4 { 1.0 } else { -1.0 };
            if !solar || !backend.compositor_solar_system_zoom(x, y, steps) {
                backend.compositor_astronomy_zoom(x, y, steps);
            }
        }
    }

    /// Advance from ordered pointer events. Continuing a grab does not
    /// hit-test another body or change projection at an output seam.
    pub(crate) fn move_wallpaper_drag(
        &mut self,
        backend: &mut dyn Backend,
        root_x: f64,
        root_y: f64,
    ) {
        let Some(drag) = self.wallpaper_drag else {
            return;
        };
        if !root_x.is_finite()
            || !root_y.is_finite()
            || !self.wallpaper_drag_valid(backend, drag)
            || self.point_is_locked(root_x, root_y)
        {
            self.cancel_wallpaper_drag(backend);
            return;
        }
        if (root_x, root_y) == drag.last {
            return;
        }
        let accepted = match drag.kind {
            WallpaperDragKind::Astronomy => {
                backend.compositor_astronomy_drag_motion(root_x, root_y)
            }
            WallpaperDragKind::SolarSystem => {
                backend.compositor_solar_system_drag_motion(root_x, root_y)
            }
        };
        if !accepted {
            self.cancel_wallpaper_drag(backend);
            return;
        }
        self.wallpaper_drag = Some(drag.moved_to((root_x, root_y)));
    }

    pub(crate) fn release_wallpaper_drag(&mut self, backend: &mut dyn Backend, button: u8) {
        if button != 1 {
            return;
        }
        // A fast drag can end without a final MotionNotify. Commit the
        // release endpoint before deciding whether this was a planet click.
        let (x, y) = self.last_mouse_root;
        self.move_wallpaper_drag(backend, x, y);
        self.finish_wallpaper_drag(backend, true);
    }

    fn defer_wallpaper_pointer_cancel(&mut self, backend: &mut dyn Backend) {
        if self
            .wallpaper_drag
            .is_none_or(|drag| drag.cancel_probe.is_some())
        {
            return;
        }
        if let Some(token) = backend.input_ops().request_pointer_event_drain() {
            if let Some(drag) = self.wallpaper_drag.as_mut() {
                drag.cancel_probe = Some(token);
            }
        } else {
            self.cancel_wallpaper_drag(backend);
        }
    }

    pub(crate) fn wallpaper_pointer_events_drained(
        &mut self,
        backend: &mut dyn Backend,
        token: u64,
    ) {
        if self
            .wallpaper_drag
            .is_some_and(|drag| drag.cancel_probe == Some(token))
        {
            self.cancel_wallpaper_drag(backend);
        }
    }

    pub(crate) fn tick_wallpaper_drag(&mut self, backend: &mut dyn Backend) {
        let Some(drag) = self.wallpaper_drag else {
            return;
        };
        if !self.wallpaper_drag_valid(backend, drag) {
            self.cancel_wallpaper_drag(backend);
            return;
        }
        let Ok((x, y, mask, _)) = backend.input_ops().query_pointer_root() else {
            self.defer_wallpaper_pointer_cancel(backend);
            return;
        };
        let point = (f64::from(x), f64::from(y));
        // The watchdog only detects cancellation. Integrating this live
        // position would skip queued endpoints and turn a fast solar drag
        // into a click on the wrong planet.
        if self.point_is_locked(point.0, point.1) {
            self.cancel_wallpaper_drag(backend);
        } else if mask & (1 << 8) == 0 {
            // QueryPointer may itself prefetch the release. Only a native
            // queue fence can retire this owner after its ordered tail.
            self.defer_wallpaper_pointer_cancel(backend);
        }
    }

    /// A managed header wins over edge snapping only inside a real tag hit.
    /// Resolve this again on release, even when the last motion hit a different tag.
    pub(super) fn header_tag_drop(
        &self,
        x: f64,
        y: f64,
    ) -> Option<(MonitorKey, u32, crate::core::types::Rect)> {
        let ctl = self.drag_ctl?;
        if !matches!(ctl.mode, DragMode::MoveFloat) || !x.is_finite() || !y.is_finite() {
            return None;
        }
        if !ctl.activated
            && (x - ctl.start_root.0).hypot(y - ctl.start_root.1)
                < f64::from(crate::config::CONFIG.load().drag_threshold_px())
        {
            return None;
        }
        let (rx, ry) = (x.floor() as i32, y.floor() as i32);
        self.secondary_bars.values().find_map(|bar| {
            let panel = self.state.clients.get(bar.client_key?)?;
            let g = &panel.geometry;
            let (tag, rect) =
                bar.tag_targets
                    .hit(crate::core::types::Rect::new(g.x, g.y, g.w, g.h), rx, ry)?;
            let target = panel.mon?;
            let client = self.state.clients.get(ctl.client)?;
            if bar.window != Some(panel.win)
                || !panel.state.is_dock
                || panel.state.is_hidden
                || self.state.monitors.get(target)?.num != bar.monitor_id
                || !self.monitor_shows_status_bar(target)
                || self.monitor_key_is_locked(target)
                || tag & crate::config::CONFIG.load().tagmask() == 0
                || client.win != ctl.win
                || client.mon != ctl.mon
                || client.state.is_sticky
                || client.state.is_fullscreen
                || !self.is_application_focus_eligible(ctl.client)
                || self.client_is_on_locked_monitor(ctl.client)
                || !self.is_client_visible_by_key(ctl.client)
            {
                return None;
            }
            Some((target, tag, rect))
        })
    }

    /// 开始鼠标拖动窗口（Alt+左键拖动）
    ///
    /// - 越过拖拽死区后，平铺窗口自动切换为浮动
    /// - 全屏窗口不能拖动
    pub fn movemouse(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let client_key = self.get_selected_client_key().ok_or("No client selected")?;

        // 提升窗口堆叠顺序
        self.restack(backend, self.state.sel_mon)?;

        self.start_pointer_drag(backend, client_key, DragMode::MoveFloat)
    }

    /// 开始鼠标调整窗口大小（Alt+右键拖动）
    ///
    /// - 越过拖拽死区后，master 在布局内调整；其他窗口保留原浮动行为
    /// - 全屏窗口不能调整大小
    /// - 根据鼠标位置智能选择调整边缘/角
    pub fn resizemouse(
        &mut self,
        backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let client_key = self.get_selected_client_key().ok_or("No client selected")?;

        let (is_fullscreen, win_id) = if let Some(c) = self.state.clients.get(client_key) {
            (c.state.is_fullscreen, c.win)
        } else {
            return Ok(());
        };

        if is_fullscreen {
            return Ok(());
        }

        self.restack(backend, self.state.sel_mon)?;

        // Wayland/udev 通常不能 warp 指针，所以根据鼠标落点选择更直观的 resize 边/角：
        // - 靠近边：Top/Bottom/Left/Right
        // - 靠近角：TopLeft/TopRight/BottomLeft/BottomRight
        // - 中间区域：退化为象限选择（避免出现"怎么拖都不动"的感觉）
        let geom = backend.window_ops().get_geometry(win_id)?;
        let (px, py) = backend.input_ops().get_pointer_position()?;

        let w = (geom.w as f64).max(1.0);
        let h = (geom.h as f64).max(1.0);

        let rel_x = px - geom.x as f64;
        let rel_y = py - geom.y as f64;

        // Dynamic grip size: small windows still get a usable edge area.
        let threshold = 24.0_f64.min(w / 3.0).min(h / 3.0).max(8.0);

        let near_left = rel_x <= threshold;
        let near_right = rel_x >= (w - threshold);
        let near_top = rel_y <= threshold;
        let near_bottom = rel_y >= (h - threshold);

        let edge = if near_top && near_left {
            ResizeEdge::TopLeft
        } else if near_top && near_right {
            ResizeEdge::TopRight
        } else if near_bottom && near_left {
            ResizeEdge::BottomLeft
        } else if near_bottom && near_right {
            ResizeEdge::BottomRight
        } else if near_top {
            ResizeEdge::Top
        } else if near_bottom {
            ResizeEdge::Bottom
        } else if near_left {
            ResizeEdge::Left
        } else if near_right {
            ResizeEdge::Right
        } else {
            // Not near any border: pick a quadrant as a reasonable default.
            let left = rel_x < (w / 2.0);
            let top = rel_y < (h / 2.0);
            match (top, left) {
                (true, true) => ResizeEdge::TopLeft,
                (true, false) => ResizeEdge::TopRight,
                (false, true) => ResizeEdge::BottomLeft,
                (false, false) => ResizeEdge::BottomRight,
            }
        };

        let mode = if matches!(arg, WMArgEnum::Int(1)) {
            DragMode::Resize(edge)
        } else {
            self.resize_drag_mode(client_key, edge)
        };
        self.start_pointer_drag(backend, client_key, mode)
    }

    /// Explicit compatibility action: a resize drag floats even a master.
    pub fn resizemouse_float(
        &mut self,
        backend: &mut dyn Backend,
        _arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.resizemouse(backend, &WMArgEnum::Int(1))
    }

    /// Arm a deferred pointer drag on `client_key`: capture the pre-drag
    /// state, grab the pointer in track-only mode, and wait for the motion
    /// handler to cross the drag threshold. On backends without track
    /// support the drag is silently abandoned.
    pub(crate) fn start_pointer_drag(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        mode: DragMode,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // One pointer gesture owns its original geometry and cancel snapshot.
        // Repeated presses or client requests must not replace that owner.
        if self.wallpaper_drag.is_some()
            || self.drag_ctl.is_some()
            || self.grab_holding_mode_on_screen().is_some()
        {
            return Ok(());
        }
        let Some(client) = self.state.clients.get(client_key) else {
            return Ok(());
        };
        if client.state.is_fullscreen {
            return Ok(());
        }
        let win = client.win;
        let was_floating = client.state.is_floating;
        let orig_geom = (
            client.geometry.x,
            client.geometry.y,
            client.geometry.w,
            client.geometry.h,
        );
        let mon = client.mon;
        let orig_index = mon.and_then(|mk| {
            self.get_monitor_clients(mk)
                .iter()
                .position(|&k| k == client_key)
        });
        let orig_maximize = self.maximize_snapshot(client_key);
        // A fast Alt-drag may already be over the target by the time the
        // backend answers QueryPointer. Keep the actual press as its origin.
        let start_root = if matches!(mode, DragMode::MoveFloat) {
            self.last_mouse_root
        } else {
            backend
                .input_ops()
                .get_pointer_position()
                .unwrap_or(self.last_mouse_root)
        };
        let intent = match mode {
            DragMode::Resize(edge) | DragMode::ResizeTiled(edge, _) => {
                InteractionAction::Resize(edge)
            }
            DragMode::MoveFloat | DragMode::ClientMove | DragMode::Reorder => {
                InteractionAction::Move
            }
        };

        if backend.begin_track(win, intent)? {
            if let DragMode::ResizeTiled(_, scope) = mode {
                self.arm_tiled_resize(backend, client_key, scope);
            }
            debug!("Armed pointer drag for window {:?} as {:?}", win, mode);
            self.drag_ctl = Some(DragCtl {
                client: client_key,
                win,
                mode,
                start_root,
                activated: false,
                was_floating,
                orig_geom,
                orig_index,
                mon,
                orig_maximize,
            });
        }
        Ok(())
    }

    /// The armed drag crossed the drag threshold: run its mode's side
    /// effects (float the window, hand the pointer to the backend's real
    /// move/resize). Reorder drags stay a track-only grab for their whole
    /// life — the window never leaves the tiling.
    pub(crate) fn activate_pointer_drag(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some((client, win, mode)) = self.drag_ctl.as_ref().map(|c| (c.client, c.win, c.mode))
        else {
            return Ok(());
        };
        if let Some(ctl) = self.drag_ctl.as_mut() {
            ctl.activated = true;
        }
        if self.layout_cancel_key(Mods::empty()) {
            self.refresh_drag_shortcuts(backend);
        }
        // A maximized window leaves maximize where it stands before the
        // pointer takes it over: its rect becomes the plain floating rect the
        // drag moves or resizes, and the arrange refit no longer owns it.
        // `cancel_pointer_drag` reinstates the snapshot taken at arm time.
        let unmaximize_first = matches!(
            mode,
            DragMode::MoveFloat | DragMode::ClientMove | DragMode::Resize(_)
        ) && self
            .state
            .clients
            .get(client)
            .is_some_and(|c| c.state.is_maximize_realized());
        if unmaximize_first {
            self.unmaximize_in_place(backend, client)?;
        }
        match mode {
            DragMode::MoveFloat | DragMode::ClientMove => {
                self.enable_floating_keep_geometry(backend, client)?;
                backend.begin_move(win)?;
                // Notify compositor of window move start (for wobbly windows effect)
                if backend.has_compositor() {
                    backend.compositor_notify_window_move_start(win);
                }
            }
            DragMode::Resize(edge) => {
                self.enable_floating_keep_geometry(backend, client)?;
                backend.begin_resize(win, edge)?;
            }
            DragMode::ResizeTiled(_, _) | DragMode::Reorder => {}
        }
        Ok(())
    }

    /// `_NET_WM_MOVERESIZE_CANCEL` (e.g. Esc during a GTK header-bar drag):
    /// end the grab and put the window back where the drag found it.
    pub(crate) fn cancel_pointer_drag(&mut self, backend: &mut dyn Backend) {
        // A client CANCEL without a WM-owned gesture must not release a
        // screenshot/panel's grab or clear its preview.
        let Some(ctl) = self.take_pointer_drag(backend) else {
            return;
        };
        let _ = backend.handle_button_release(0);
        if backend.has_snap_preview_renderer() {
            backend.compositor_set_snap_preview(None);
            backend.compositor_set_snap_hint(None);
        }
        // Tiled state belongs to the scope, not necessarily the dragged
        // client: a different pre-grab anchor can survive this client's death.
        // The shared finish path validates that saved anchor before retaining it.
        if let DragMode::ResizeTiled(_, scope) = ctl.mode {
            self.finish_tiled_resize(backend, ctl.mon, scope, true);
            return;
        }
        // The window may have disappeared before a modal takes over. End its
        // owner without reinserting a retired client key into monitor order.
        if !self.state.clients.contains_key(ctl.client) {
            return;
        }
        if !ctl.activated {
            return;
        }
        if matches!(ctl.mode, DragMode::MoveFloat | DragMode::ClientMove)
            && backend.has_compositor()
        {
            backend.compositor_notify_window_move_end(ctl.win);
        }
        match ctl.mode {
            // Tiled resize was restored above. Reorder never touched tiling.
            DragMode::ResizeTiled(_, _) | DragMode::Reorder => {}
            DragMode::MoveFloat | DragMode::ClientMove | DragMode::Resize(_) => {
                if ctl.was_floating {
                    let (x, y, w, h) = ctl.orig_geom;
                    self.resize_client(backend, ctl.client, x, y, w, h, false);
                } else {
                    if let Some(c) = self.state.clients.get_mut(ctl.client) {
                        c.state.is_floating = false;
                        c.state.is_drag_floating = false;
                    }
                    if let (Some(mk), Some(idx)) = (ctl.mon, ctl.orig_index) {
                        if let Some(list) = self.state.monitor_clients.get_mut(mk) {
                            list.retain(|&k| k != ctl.client);
                            list.insert(idx.min(list.len()), ctl.client);
                        }
                    }
                    self.arrange(backend, ctl.mon);
                }
                // Activation dropped maximize in place; the cancelled drag
                // gives it back along with the geometry.
                if ctl.orig_maximize.axes.any()
                    && let Err(e) =
                        self.reinstate_maximize_snapshot(backend, ctl.client, ctl.orig_maximize)
                {
                    error!(
                        "Could not reinstate maximize on {:?} after a cancelled drag: {}",
                        ctl.win, e
                    );
                }
                if let Some(mk) = ctl.mon {
                    self.broadcast_monitor_bar_ipc(backend, mk);
                }
            }
        }
    }

    /// 检查窗口拖动/调整大小后是否需要切换显示器
    ///
    /// 如果窗口移动到了另一个显示器，自动将其迁移过去
    pub(crate) fn check_monitor_consistency(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 类似于之前的 check_monitor_change_after_resize
        let client_key = match self.get_selected_client_key() {
            Some(k) => k,
            None => return Ok(()),
        };

        let home = match self.state.clients.get(client_key) {
            Some(client) => client.mon,
            None => return Ok(()),
        };

        let target_monitor = self.monitor_for_client_drop(client_key);
        if let Some(target_mon_key) = target_monitor {
            if Some(target_mon_key) != home {
                // Nobody can see a window behind a lock shade. Moving the
                // window there and selecting that monitor would also hand it
                // the focus (`focus(None)` picks the head of the monitor's
                // stack, where `sendmon` just put it), so the drop stays on
                // its own monitor instead.
                if self.monitor_key_is_locked(target_mon_key) {
                    self.pull_back_from_locked_output(backend, client_key);
                    return Ok(());
                }
                self.sendmon_after_drop(backend, client_key, target_mon_key);
                self.state.sel_mon = Some(target_mon_key);
                self.focus(backend, None)?;
            }
        }
        Ok(())
    }

    /// Put a floating window dropped mostly on a locked output
    /// back inside its own monitor's work area, and remember that rect as
    /// its floating geometry. Its monitor keeps it, but a window left
    /// straddling the shade would sit on that monitor out of sight.
    ///
    /// Tiled, fullscreen and maximized windows are left alone: the layout,
    /// fullscreen and the maximize refit own their rects. So is a window
    /// whose own monitor is locked, which has nowhere visible to go.
    pub(crate) fn pull_back_from_locked_output(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) {
        let Some(client) = self.state.clients.get(client_key) else {
            return;
        };
        if !client.state.is_floating
            || client.state.is_fullscreen
            || client.state.is_maximize_realized()
        {
            return;
        }
        let Some(home) = client.mon.filter(|&mon| !self.monitor_key_is_locked(mon)) else {
            return;
        };
        let Some(area) = self.monitor_work_area(home) else {
            return;
        };
        let (mut x, mut y) = (client.geometry.x, client.geometry.y);
        let (w, h) = (client.geometry.w, client.geometry.h);
        GeometryConstraints::clamp_rect_to_boundary(
            &mut x,
            &mut y,
            client.total_width(),
            client.total_height(),
            &area,
        );
        if (x, y) == (client.geometry.x, client.geometry.y) {
            return;
        }
        debug!(
            "Pulling {:?} back from a locked output to ({x}, {y})",
            client.win
        );
        self.resize_client(backend, client_key, x, y, w, h, false);
        if let Some(client) = self.state.clients.get_mut(client_key)
            && !client.state.is_pip
        {
            client.geometry.floating_x = client.geometry.x;
            client.geometry.floating_y = client.geometry.y;
            client.geometry.floating_w = client.geometry.w;
            client.geometry.floating_h = client.geometry.h;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::{DragCtl, DragMode};
    use crate::backend::api::{
        Backend, BackendDiagnostics, Capabilities, CloseResult, ColorAllocator,
        CompositorAnnotation, CompositorBenchmark, CompositorControl, CompositorMedia,
        CompositorWindowEffects, CompositorWorkspaceEffects, CursorProvider, DisplayControl,
        EventHandler, Geometry, HitTarget, InputOps, KeyOps, OutputOps, PropertyOps,
        RenderScheduler, WindowAttributes, WindowChanges, WindowOps,
    };
    use crate::backend::common_define::{Pixel, WindowId};
    use crate::backend::error::BackendError;
    use crate::backend::wayland_dummy_ops::{
        DummyColorAllocator, DummyCursorProvider, DummyInputOps, DummyKeyOps, DummyPropertyOps,
    };
    use crate::core::controller::WMController;
    use crate::core::maximize::MaximizeSnapshot;
    use crate::core::models::WMClient;
    use crate::jwm::Jwm;
    use crate::jwm::monitor::test_support::{SpyOutputOps, output};
    use crate::jwm::types::WMArgEnum;

    /// Window ops that remember the last rect configured per window and
    /// answer `get_geometry` with it, the way a server reports where a drag
    /// left a window.
    #[derive(Default)]
    struct DropWindowOps {
        rects: Mutex<HashMap<WindowId, Geometry>>,
    }

    impl DropWindowOps {
        fn place(&self, win: WindowId, x: i32, y: i32, w: u32, h: u32) {
            self.rects.lock().expect("window rects lock").insert(
                win,
                Geometry {
                    x,
                    y,
                    w,
                    h,
                    border: 0,
                },
            );
        }
    }

    impl WindowOps for DropWindowOps {
        fn set_position(&self, _win: WindowId, _x: i32, _y: i32) -> Result<(), BackendError> {
            Ok(())
        }
        fn configure(
            &self,
            win: WindowId,
            x: i32,
            y: i32,
            w: u32,
            h: u32,
            _border: u32,
        ) -> Result<(), BackendError> {
            self.place(win, x, y, w, h);
            Ok(())
        }
        fn set_decoration_style(
            &self,
            _win: WindowId,
            _border_width: u32,
            _border_color: Pixel,
        ) -> Result<(), BackendError> {
            Ok(())
        }
        fn raise_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }
        fn map_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }
        fn unmap_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }
        fn close_window(&self, _win: WindowId) -> Result<CloseResult, BackendError> {
            Ok(CloseResult::Graceful)
        }
        fn set_input_focus(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }
        fn set_input_focus_root(&self) -> Result<(), BackendError> {
            Ok(())
        }
        fn get_window_attributes(&self, _win: WindowId) -> Result<WindowAttributes, BackendError> {
            Ok(WindowAttributes {
                override_redirect: false,
                map_state_viewable: true,
            })
        }
        fn get_geometry(&self, win: WindowId) -> Result<Geometry, BackendError> {
            self.rects
                .lock()
                .expect("window rects lock")
                .get(&win)
                .copied()
                .ok_or_else(|| BackendError::Message(format!("no rect for {win:?}")))
        }
        fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError> {
            Ok(Vec::new())
        }
        fn flush(&self) -> Result<(), BackendError> {
            Ok(())
        }
        fn kill_client(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }
        fn apply_window_changes(
            &self,
            _win: WindowId,
            _changes: WindowChanges,
        ) -> Result<(), BackendError> {
            Ok(())
        }
    }

    /// A composited two-output backend whose pointer drags always end on
    /// release, so `on_button_release` takes the drag path.
    struct DropSpyBackend {
        window_ops: DropWindowOps,
        input_ops: DummyInputOps,
        property_ops: DummyPropertyOps,
        output_ops: SpyOutputOps,
        key_ops: DummyKeyOps,
        cursor_provider: DummyCursorProvider,
        color_allocator: DummyColorAllocator,
    }

    impl CompositorBenchmark for DropSpyBackend {}
    impl BackendDiagnostics for DropSpyBackend {}
    impl CompositorControl for DropSpyBackend {}
    impl CompositorMedia for DropSpyBackend {}
    impl CompositorWorkspaceEffects for DropSpyBackend {}
    impl CompositorWindowEffects for DropSpyBackend {}
    impl CompositorAnnotation for DropSpyBackend {}
    impl DisplayControl for DropSpyBackend {}
    impl RenderScheduler for DropSpyBackend {
        fn has_compositor(&self) -> bool {
            true
        }
    }

    impl Backend for DropSpyBackend {
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        fn root_window(&self) -> Option<WindowId> {
            Some(WindowId::from_raw(0))
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn check_existing_wm(&self) -> Result<(), BackendError> {
            Ok(())
        }
        fn window_ops(&self) -> &dyn WindowOps {
            &self.window_ops
        }
        fn input_ops(&self) -> &dyn InputOps {
            &self.input_ops
        }
        fn property_ops(&self) -> &dyn PropertyOps {
            &self.property_ops
        }
        fn output_ops(&self) -> &dyn OutputOps {
            &self.output_ops
        }
        fn key_ops(&self) -> &dyn KeyOps {
            &self.key_ops
        }
        fn key_ops_mut(&mut self) -> &mut dyn KeyOps {
            &mut self.key_ops
        }
        fn cursor_provider(&mut self) -> &mut dyn CursorProvider {
            &mut self.cursor_provider
        }
        fn color_allocator(&mut self) -> &mut dyn ColorAllocator {
            &mut self.color_allocator
        }
        fn run(&mut self, _handler: &mut dyn EventHandler) -> Result<(), BackendError> {
            Ok(())
        }
        fn handle_button_release(&mut self, _time: u32) -> Result<bool, BackendError> {
            Ok(true)
        }
    }

    /// Regression: the snap and reorder plans refuse a locked monitor, so a
    /// floating drag released over one falls through to the plain drop,
    /// whose monitor check moved the window behind the shade, selected that
    /// monitor and focused the window there. The real release now leaves
    /// the window, the selection and the focus on the unlocked monitor and
    /// pulls the window back inside it.
    #[test]
    fn a_floating_drop_on_a_locked_output_stays_on_its_own_monitor() {
        let mut backend = DropSpyBackend {
            window_ops: DropWindowOps::default(),
            input_ops: DummyInputOps,
            property_ops: DummyPropertyOps,
            output_ops: SpyOutputOps {
                authoritative: true,
                outputs: vec![output(1, 0, 0, 1920, 1080), output(2, 1920, 0, 1920, 1080)],
                ..SpyOutputOps::default()
            },
            key_ops: DummyKeyOps,
            cursor_provider: DummyCursorProvider,
            color_allocator: DummyColorAllocator,
        };
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let (shown, shaded) = (jwm.state.monitor_order[0], jwm.state.monitor_order[1]);
        assert_eq!(jwm.state.monitors[shaded].num, 1);

        let win = WindowId::from_raw(0x5e01);
        let mut client = WMClient::new(win);
        client.mon = Some(shown);
        client.state.tags = jwm.state.monitors[shown].get_active_tags();
        client.state.is_floating = true;
        (client.geometry.x, client.geometry.y) = (200, 150);
        (client.geometry.w, client.geometry.h) = (600, 400);
        (client.geometry.floating_x, client.geometry.floating_y) = (200, 150);
        (client.geometry.floating_w, client.geometry.floating_h) = (600, 400);
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, shown);
        jwm.focus(&mut backend, Some(key)).expect("focus");
        assert_eq!(jwm.get_selected_client_key(), Some(key));
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1))
            .expect("monitor 1 locks");

        // The drag carried the window just below the shaded output's top
        // edge; that is where the server has it on release.
        backend.window_ops.place(win, 1800, 20, 600, 400);
        jwm.last_mouse_root = (2300.0, 40.0);
        jwm.drag_ctl = Some(DragCtl {
            client: key,
            win,
            mode: DragMode::MoveFloat,
            start_root: (500.0, 170.0),
            activated: true,
            was_floating: true,
            orig_geom: (200, 150, 600, 400),
            orig_index: Some(0),
            mon: Some(shown),
            orig_maximize: MaximizeSnapshot::default(),
        });
        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            1,
            0,
        );

        assert!(jwm.drag_ctl.is_none());
        assert_eq!(jwm.state.sel_mon, Some(shown), "the shade was selected");
        assert_eq!(jwm.get_selected_client_key(), Some(key));
        assert!(
            !jwm.client_is_on_locked_monitor(key),
            "focus behind the shade"
        );
        let client = &jwm.state.clients[key];
        assert_eq!(client.mon, Some(shown));
        assert!(jwm.state.monitor_clients[shown].contains(&key));
        assert!(!jwm.state.monitor_clients[shaded].contains(&key));

        // Pulled back inside the unlocked output, at the drop's height,
        // and remembered as its floating rect.
        let area = jwm.monitor_work_area(shown).expect("work area");
        let (x, y, w, h) = client.rect();
        assert_eq!((w, h), (600, 400));
        assert!(
            x >= area.x && x + client.total_width() <= area.x + area.w,
            "x {x} leaves {area:?}"
        );
        assert!(
            y >= area.y && y + client.total_height() <= area.y + area.h,
            "y {y} leaves {area:?}"
        );
        assert_eq!(
            (
                client.geometry.floating_x,
                client.geometry.floating_y,
                client.geometry.floating_w,
                client.geometry.floating_h,
            ),
            (x, y, w, h)
        );
        let server = backend.window_ops.get_geometry(win).expect("server rect");
        assert_eq!((server.x, server.y), (x, y), "the server has it back");
    }

    /// Regression: when the selection had left the dragged window mid-drag,
    /// the release settled the window on the output under its origin with
    /// no lock check, so a drop over a locked output sent the window behind
    /// the shade. It now stays on its own monitor, pulled back inside it,
    /// and the selection is left alone.
    #[test]
    fn an_unselected_floating_drop_on_a_locked_output_stays_on_its_own_monitor() {
        let mut backend = DropSpyBackend {
            window_ops: DropWindowOps::default(),
            input_ops: DummyInputOps,
            property_ops: DummyPropertyOps,
            output_ops: SpyOutputOps {
                authoritative: true,
                outputs: vec![output(1, 0, 0, 1920, 1080), output(2, 1920, 0, 1920, 1080)],
                ..SpyOutputOps::default()
            },
            key_ops: DummyKeyOps,
            cursor_provider: DummyCursorProvider,
            color_allocator: DummyColorAllocator,
        };
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let (shown, shaded) = (jwm.state.monitor_order[0], jwm.state.monitor_order[1]);
        assert_eq!(jwm.state.monitors[shaded].num, 1);

        let tags = jwm.state.monitors[shown].get_active_tags();
        let floating_client = |raw: u64, x: i32| {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(shown);
            client.state.tags = tags;
            client.state.is_floating = true;
            (client.geometry.x, client.geometry.y) = (x, 150);
            (client.geometry.w, client.geometry.h) = (600, 400);
            (client.geometry.floating_x, client.geometry.floating_y) = (x, 150);
            (client.geometry.floating_w, client.geometry.floating_h) = (600, 400);
            client
        };
        let win = WindowId::from_raw(0x5e02);
        let key = jwm.insert_client(floating_client(0x5e02, 200));
        jwm.attach_to_monitor(key, shown);
        let other = jwm.insert_client(floating_client(0x5e03, 900));
        jwm.attach_to_monitor(other, shown);
        jwm.focus(&mut backend, Some(key)).expect("focus");
        jwm.lock_monitor(&mut backend, &WMArgEnum::Int(1))
            .expect("monitor 1 locks");

        jwm.drag_ctl = Some(DragCtl {
            client: key,
            win,
            mode: DragMode::MoveFloat,
            start_root: (500.0, 170.0),
            activated: true,
            was_floating: true,
            orig_geom: (200, 150, 600, 400),
            orig_index: Some(0),
            mon: Some(shown),
            orig_maximize: MaximizeSnapshot::default(),
        });
        // The selection moves on while the pointer still carries the window.
        jwm.focus(&mut backend, Some(other)).expect("focus");
        assert_eq!(jwm.get_selected_client_key(), Some(other));

        backend.window_ops.place(win, 1800, 20, 600, 400);
        jwm.last_mouse_root = (2300.0, 40.0);
        <Jwm as WMController>::on_button_release(
            &mut jwm,
            &mut backend,
            HitTarget::Background { output: None },
            1,
            0,
        );

        assert!(jwm.drag_ctl.is_none());
        assert_eq!(jwm.state.sel_mon, Some(shown));
        assert_eq!(jwm.get_selected_client_key(), Some(other));
        let client = &jwm.state.clients[key];
        assert_eq!(client.mon, Some(shown), "the window went behind the shade");
        assert!(jwm.state.monitor_clients[shown].contains(&key));
        assert!(!jwm.state.monitor_clients[shaded].contains(&key));

        let area = jwm.monitor_work_area(shown).expect("work area");
        let (x, y, w, h) = client.rect();
        assert_eq!((w, h), (600, 400));
        assert!(
            x >= area.x && x + client.total_width() <= area.x + area.w,
            "x {x} leaves {area:?}"
        );
        assert!(
            y >= area.y && y + client.total_height() <= area.y + area.h,
            "y {y} leaves {area:?}"
        );
        assert_eq!(
            (
                client.geometry.floating_x,
                client.geometry.floating_y,
                client.geometry.floating_w,
                client.geometry.floating_h,
            ),
            (x, y, w, h)
        );
        let server = backend.window_ops.get_geometry(win).expect("server rect");
        assert_eq!((server.x, server.y), (x, y), "the server has it back");
    }

    #[test]
    fn majority_overlap_drop_updates_ownership_and_tags_without_stealing_selection() {
        for (selected_drag, target_height, drop_rect) in [
            (true, 1080, (1800, 150, 600, 400)),
            (false, 1080, (1800, 150, 600, 400)),
            (true, 720, (1800, 600, 800, 600)),
            (false, 720, (1800, 600, 800, 600)),
        ] {
            let mut backend = DropSpyBackend {
                window_ops: DropWindowOps::default(),
                input_ops: DummyInputOps,
                property_ops: DummyPropertyOps,
                output_ops: SpyOutputOps {
                    authoritative: true,
                    outputs: vec![
                        output(1, 0, 0, 1920, 1080),
                        output(2, 1920, 0, 1920, target_height),
                    ],
                    ..SpyOutputOps::default()
                },
                key_ops: DummyKeyOps,
                cursor_provider: DummyCursorProvider,
                color_allocator: DummyColorAllocator,
            };
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let (home, target) = (jwm.state.monitor_order[0], jwm.state.monitor_order[1]);
            jwm.state.monitors[target].tag_set = [2, 2];
            let mut add_client = |raw, x| {
                let mut client = WMClient::new(WindowId::from_raw(raw));
                client.mon = Some(home);
                client.state.tags = 1;
                client.state.is_floating = true;
                client.geometry.x = x;
                client.geometry.y = 150;
                client.geometry.w = 600;
                client.geometry.h = 400;
                client.geometry.border_w = 0;
                let key = jwm.insert_client(client);
                jwm.attach_to_monitor(key, home);
                key
            };
            let dragged = add_client(0x5e04, 200);
            let other = add_client(0x5e05, 900);
            let selected = if selected_drag { dragged } else { other };
            jwm.focus(&mut backend, Some(selected)).unwrap();
            let win = jwm.state.clients[dragged].win;
            jwm.drag_ctl = Some(DragCtl {
                client: dragged,
                win,
                mode: DragMode::MoveFloat,
                start_root: (500.0, 170.0),
                activated: true,
                was_floating: true,
                orig_geom: (200, 150, 600, 400),
                orig_index: Some(0),
                mon: Some(home),
                orig_maximize: MaximizeSnapshot::default(),
            });
            // The origin remains on home. On the shorter target, the center
            // is outside it too, despite its winning visible overlap.
            backend.window_ops.place(
                win,
                drop_rect.0,
                drop_rect.1,
                drop_rect.2 as u32,
                drop_rect.3 as u32,
            );
            jwm.last_mouse_root = (2100.0, 350.0);
            <Jwm as WMController>::on_button_release(
                &mut jwm,
                &mut backend,
                HitTarget::Background { output: None },
                1,
                0,
            );
            assert!(jwm.drag_ctl.is_none());
            assert_eq!(jwm.state.clients[dragged].mon, Some(target));
            assert_eq!(jwm.state.clients[dragged].state.tags, 2);
            assert!(!jwm.state.monitor_clients[home].contains(&dragged));
            assert!(jwm.state.monitor_clients[target].contains(&dragged));
            assert_eq!(jwm.state.clients[dragged].rect(), drop_rect);
            assert_eq!(jwm.get_selected_client_key(), Some(selected));
            assert_eq!(
                jwm.state.sel_mon,
                Some(if selected_drag { target } else { home })
            );
        }
    }
}
