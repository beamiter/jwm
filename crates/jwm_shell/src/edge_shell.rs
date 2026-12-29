//! Companion X11/XWayland surfaces for the official bar. Only the narrow
//! reveal sensors remain mapped while hidden; the desktop is never covered by
//! a fullscreen input window. One event-driven worker owns all three surfaces.
use crate::wallpaper::{OpaqueWallpaper, RootPixmapSource};
#[path = "dock_hover.rs"]
mod dock_hover;
#[path = "edge_painter.rs"]
pub(crate) mod painter;
use anyhow::{Context as _, Result};
use cairo::{Context, Format, ImageSurface};
use painter::{Painter, material, rounded};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::Instant;

use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    self, AtomEnum, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ImageFormat,
    KeyButMask, PropMode, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use xbar_core::components::DockStep;
use xbar_core::config::BarConfig;
use xbar_core::edge_shell::{
    EdgeReveal, EdgeShellConfig, RevealMode, panel_geometry, trigger_geometry,
};
use xbar_core::glass::{GlassBackdrop, GlassParams};
use xbar_core::model::{BarSnapshot, UserAction};
use xbar_core::shell_palette::SemanticTokens;
use xbar_core::{BarEdge, BarPlacement, MonitorGeometry, ThemeMode};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Bound {
        session: u64,
        generation: u64,
        action: Box<Action>,
    },
    Model(UserAction),
    Level {
        audio: bool,
        percent: i32,
    },
    FocusWindow {
        id: u64,
        incarnation: u64,
    },
    PreviewTask {
        id: u64,
        incarnation: u64,
        geometry: xbar_core::DockItemGeometry,
        visible: bool,
    },
    CycleTasks,
    /// Local to the clicked panel; never sent over the WM action channel.
    HidePanel,
    /// Explicit local keyboard mode; hover never requests keyboard focus.
    KeyboardMode,
    ToggleAgents,
    Files,
    Terminal,
    Browser,
    /// Open or raise JWM's player, including when no MPRIS player is running.
    MediaOpen,
    MediaPrevious,
    MediaNext,
}

impl Action {
    /// Only minimized-window actions depend on the current projection.
    /// Ordinary tasks carry their own window incarnation.
    pub fn requires_minimized_generation(&self) -> bool {
        matches!(
            self,
            Self::Model(
                UserAction::RestoreWindow { .. }
                    | UserAction::PreviewWindow { .. }
                    | UserAction::SetDockGeometry { .. }
            )
        )
    }
}

/// One coalesced, authoritative state. Superseded snapshots never queue up.
pub struct ShellState {
    pub output: MonitorGeometry,
    pub snapshot: BarSnapshot,
    pub config: Option<EdgeShellConfig>,
    pub visible: Option<bool>,
    pub tasks: Option<Vec<crate::ipc::Task>>,
    pub tokens: Option<xbar_core::shell_palette::SemanticTokens>,
    pub font: Option<String>,
    pub agents: Option<xbar_core::agent_summary::AgentSummary>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PanelIdentity {
    pub output: i32,
    pub role: BarEdge,
    pub window: u64,
}

struct Shared {
    latest: Option<ShellState>,
    stopped: bool,
    acknowledgements: Vec<UserAction>,
}

pub struct EdgeShell {
    shared: Arc<Mutex<Shared>>,
    wake: UnixStream,
    worker: Option<JoinHandle<()>>,
    panels: Vec<PanelIdentity>,
    alive: Arc<AtomicBool>,
}

/// Round up so a sub-millisecond remainder cannot busy-poll the worker.
pub(crate) fn poll_millis(deadline: Instant) -> i32 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_nanos()
        .div_ceil(1_000_000)
        .min(i32::MAX as u128) as i32
}

impl EdgeShell {
    pub fn start(
        config: BarConfig,
        output: MonitorGeometry,
        snapshot: BarSnapshot,
        handler: Arc<dyn Fn(Action) + Send + Sync>,
    ) -> Result<Option<Self>> {
        Self::start_state(
            config,
            ShellState {
                output,
                snapshot,
                config: None,
                visible: None,
                tasks: None,
                tokens: None,
                font: None,
                agents: None,
            },
            handler,
        )
    }

    pub fn start_managed(
        config: BarConfig,
        state: ShellState,
        handler: Arc<dyn Fn(Action) + Send + Sync>,
    ) -> Result<Option<Self>> {
        Self::start_state(config, state, handler)
    }

    fn start_state(
        config: BarConfig,
        state: ShellState,
        handler: Arc<dyn Fn(Action) + Send + Sync>,
    ) -> Result<Option<Self>> {
        if !config.edge_shell.enabled {
            return Ok(None);
        }
        if config.presentation.edge != BarEdge::Top {
            log::warn!(
                "The four-edge desktop needs a top primary bar. Set status_bar.position='top' in the JWM configuration (or presentation.position='top' for a standalone bar); the current single-edge placement is preserved."
            );
            return Ok(None);
        }
        let shared = Arc::new(Mutex::new(Shared {
            latest: Some(state),
            stopped: false,
            acknowledgements: Vec::new(),
        }));
        let worker_shared = shared.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let worker_alive = alive.clone();
        let (wake, mut receiver) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        receiver.set_nonblocking(true)?;
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("edge-shell".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    let initial = worker_shared.lock().unwrap().latest.take().unwrap();
                    let managed = initial.visible.is_some();
                    let mut host = Host::new(config, handler, managed)?;
                    host.update(initial)?;
                    let _ = ready_tx.send(Ok::<_, String>(host.identities()));
                    loop {
                        let now = Instant::now();
                        host.events(now)?;
                        host.timers(now)?;
                        {
                            let mut shared = worker_shared.lock().unwrap();
                            if shared.stopped {
                                break;
                            }
                            for action in shared.acknowledgements.drain(..) {
                                host.acknowledge(action);
                            }
                            if let Some(state) = shared.latest.take() {
                                drop(shared);
                                host.update(state)?;
                            }
                        }
                        host.conn.flush()?;
                        host.events(Instant::now())?;
                        host.conn.flush()?;
                        let pointer_poll = host.shown
                            && host.panels.iter().any(|panel| {
                                panel.mapped && host.config.mode(panel.edge) == RevealMode::Hover
                            });
                        let timeout = host
                            .panels
                            .iter()
                            .filter(|panel| panel.pressed.is_none())
                            .flat_map(|panel| {
                                panel
                                    .reveal
                                    .deadline()
                                    .into_iter()
                                    .chain(panel.reveal.frame_deadline())
                            })
                            .chain(host.panels.iter().filter_map(|p| p.dock.deadline()))
                            .chain(host.preview.deadline())
                            .min()
                            .map_or(-1, poll_millis);
                        let timeout = if host.preview.active.is_some() || host.preview_ack.is_some()
                        {
                            if timeout < 0 { 100 } else { timeout.min(100) }
                        } else {
                            timeout
                        };
                        let timeout = if pointer_poll {
                            if timeout < 0 { 50 } else { timeout.min(50) }
                        } else {
                            timeout
                        };
                        let mut fds = [
                            libc::pollfd {
                                fd: host.conn.stream().as_raw_fd(),
                                events: libc::POLLIN,
                                revents: 0,
                            },
                            libc::pollfd {
                                fd: receiver.as_raw_fd(),
                                events: libc::POLLIN,
                                revents: 0,
                            },
                        ];
                        // Both descriptors remain owned until this worker exits.
                        let result =
                            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
                        if result < 0
                            && std::io::Error::last_os_error().kind()
                                != std::io::ErrorKind::Interrupted
                        {
                            return Err(std::io::Error::last_os_error().into());
                        }
                        let mut bytes = [0; 64];
                        while receiver.read(&mut bytes).is_ok_and(|read| read > 0) {}
                    }
                    host.withdraw_dock();
                    Ok(())
                })();
                worker_alive.store(false, Ordering::Release);
                if let Err(error) = result {
                    let _ = ready_tx.send(Err(error.to_string()));
                    log::error!("edge shell stopped: {error:#}");
                }
            })?;
        let mut shell = Self {
            shared,
            wake,
            worker: Some(worker),
            panels: Vec::new(),
            alive,
        };
        shell.panels = ready_rx
            .recv_timeout(std::time::Duration::from_secs(10))?
            .map_err(anyhow::Error::msg)?;
        Ok(Some(shell))
    }

    pub fn update(&mut self, output: MonitorGeometry, snapshot: BarSnapshot) {
        self.update_managed(ShellState {
            output,
            snapshot,
            config: None,
            visible: None,
            tasks: None,
            tokens: None,
            font: None,
            agents: None,
        });
    }

    pub fn update_managed(&mut self, state: ShellState) {
        self.shared.lock().unwrap().latest = Some(state);
        let _ = self.wake.write(&[1]);
    }

    pub fn acknowledge(&mut self, action: UserAction) {
        let mut state = self.shared.lock().unwrap();
        if state.acknowledgements.len() < 64 {
            state.acknowledgements.push(action);
        }
        let _ = self.wake.write(&[1]);
    }
    pub fn panels(&self) -> &[PanelIdentity] {
        &self.panels
    }
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

impl Drop for EdgeShell {
    fn drop(&mut self) {
        self.shared.lock().unwrap().stopped = true;
        let _ = self.wake.write(&[1]);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Hit {
    pub(crate) rect: [f64; 4],
    pub(crate) action: Action,
    /// Normalized slider, mapped to an existing model adjustment on input.
    pub(crate) slider: Option<(bool, f64, f64)>,
    pub(crate) enabled: bool,
    pub(crate) slider_value: Option<xbar_core::Percent>,
}

impl Hit {
    pub(crate) fn is_task(&self) -> bool {
        matches!(
            self.action,
            Action::FocusWindow { .. } | Action::Model(UserAction::RestoreWindow { .. })
        )
    }

    pub(crate) fn browses_dock(&self) -> bool {
        self.enabled && (self.is_task() || self.action == Action::CycleTasks)
    }

    /// Several controls open the same page. Keep the physical target and
    /// slider identity, but let provider readings change during a gesture.
    pub(crate) fn same_control(&self, other: &Self) -> bool {
        self.enabled
            && other.enabled
            && self.rect == other.rect
            && self.action == other.action
            && self.slider == other.slider
    }

    pub(crate) fn scroll_action(&self, snapshot: &BarSnapshot, step: i32) -> Option<UserAction> {
        if !self.enabled || step == 0 {
            return None;
        }
        if let Some((audio, ..)) = self.slider {
            return Some(if audio {
                UserAction::AdjustVolume(step)
            } else {
                UserAction::AdjustBrightness(step)
            });
        }
        let Action::Model(UserAction::ViewTagOn { monitor, .. }) = self.action else {
            return None;
        };
        if snapshot.monitor != monitor || snapshot.tags.len() < 2 {
            return None;
        }
        let tags = snapshot.view().header_tags();
        let nav = xbar_core::controls::WorkspaceNavigation::new(&tags, snapshot.active_tag)?;
        Some(UserAction::ViewTagOn {
            tag: if step > 0 { nav.previous } else { nav.next },
            monitor,
        })
    }

    fn diagnostic(&self) -> serde_json::Value {
        let mut value =
            serde_json::json!({"rect":self.rect,"kind":"control","enabled":self.enabled});
        match &self.action {
            Action::FocusWindow { id, .. } => {
                value["kind"] = "task".into();
                value["id"] = (*id).into();
            }
            Action::Model(UserAction::RestoreWindow { window, .. }) => {
                value["kind"] = "task".into();
                value["id"] = window.get().into();
            }
            Action::Model(UserAction::ViewTagOn { tag, .. }) => {
                value["kind"] = "workspace".into();
                value["index"] = tag.index().into();
            }
            Action::CycleTasks => value["kind"] = "task_overflow".into(),
            Action::HidePanel => value["kind"] = "hide_panel".into(),
            Action::KeyboardMode => value["kind"] = "keyboard_mode".into(),
            Action::ToggleAgents => value["kind"] = "agent_toggle".into(),
            Action::Model(UserAction::OpenShellHub(xbar_core::ShellRoute::AgentSessions)) => {
                value["kind"] = "agent_sessions".into()
            }
            Action::MediaOpen => value["kind"] = "media_open".into(),
            Action::MediaPrevious => value["kind"] = "media_previous".into(),
            Action::MediaNext => value["kind"] = "media_next".into(),
            Action::Model(UserAction::MediaPlayPause) => value["kind"] = "media_play_pause".into(),
            _ => {}
        }
        if let Some((audio, top, length)) = self.slider {
            // The full grip is clickable beyond both ends of the value track.
            value["track"] = serde_json::json!([top, length]);
            value["kind"] = if audio {
                "audio_slider"
            } else {
                "brightness_slider"
            }
            .into();
            value["value"] = serde_json::json!(self.slider_value);
        }
        value
    }
    pub(crate) fn contains(&self, x: f64, y: f64) -> bool {
        let [left, top, width, height] = self.rect;
        self.enabled && x >= left && x < left + width && y >= top && y < top + height
    }
}

/// A composited panel keeps its full scene in the X server. A slide then
/// needs only a clipped pixmap copy, even for a Dock with many labels.
pub(crate) struct X11Buffer {
    scene: u32,
    slide: Option<u32>,
    width: u32,
    height: u32,
    controls_ready: Option<bool>,
    controls_ready_atom: u32,
}

impl X11Buffer {
    // Diagnostic rectangles remain in logical panel coordinates. Advertise
    // when the corresponding frame has reached those coordinates, without
    // changing hit testing or continuously rewriting the property.
    fn publish_controls_ready(
        &mut self,
        conn: &RustConnection,
        window: u32,
        ready: bool,
    ) -> Result<()> {
        if self.controls_ready != Some(ready) {
            conn.change_property32(
                PropMode::REPLACE,
                window,
                self.controls_ready_atom,
                AtomEnum::CARDINAL,
                &[u32::from(ready)],
            )?;
            self.controls_ready = Some(ready);
        }
        Ok(())
    }
}

pub(crate) struct Panel {
    pub(crate) dock: dock_hover::DockHover,
    pub(crate) task_offset: usize,
    pub(crate) agents_expanded: bool,
    pub(crate) edge: BarEdge,
    pub(crate) window: u32,
    pub(crate) sensor: u32,
    pub(crate) sensor_rect: BarPlacement,
    pub(crate) mapped: bool,
    pub(crate) sensor_mapped: bool,
    pub(crate) applied_mode: Option<RevealMode>,
    pub(crate) gc: u32,
    pub(crate) back_buffer: Option<X11Buffer>,
    pub(crate) reveal: EdgeReveal,
    pub(crate) placement: BarPlacement,
    pub(crate) hits: Vec<Hit>,
    pub(crate) hovered: Option<usize>,
    pub(crate) pressed: Option<Hit>,
}

impl Panel {
    /// Keep the reading under the pointer while providers catch up. Stop
    /// previewing on release, cancellation, or a change in the hit map.
    pub(crate) fn drag_level(&mut self, y: f64, initial: bool) -> Option<Action> {
        let hit = self.pressed.as_mut()?;
        let (audio, top, height) = hit.slider?;
        if !hit.enabled || height <= 0.0 || !y.is_finite() {
            return None;
        }
        let percent = ((1.0 - (y - top) / height).clamp(0.0, 1.0) * 100.0).round() as u8;
        let value = xbar_core::Percent::from_whole(percent).ok()?;
        if !initial && hit.slider_value == Some(value) {
            return None;
        }
        hit.slider_value = Some(value);
        Some(Action::Level {
            audio,
            percent: i32::from(percent),
        })
    }

    /// Show feedback across the whole scrollable card. Presses still
    /// use the exact icon and grip rectangles, never these extended zones.
    pub(crate) fn hover_index(
        &self,
        x: f64,
        y: f64,
        tokens: Option<SemanticTokens>,
    ) -> Option<usize> {
        if self.edge == BarEdge::Right {
            let density = tokens
                .map_or(1.0, |t| f64::from(t.density))
                .clamp(0.8, 1.25);
            if let Some(level) = self.hits.iter().position(|hit| {
                let [left, top, width, height] = hit.rect;
                hit.slider.is_some()
                    && hit.enabled
                    && x >= left
                    && x < left + width
                    && y >= top - painter::LEVEL_TOP * density
                    && y < top + height + painter::LEVEL_FOOT * density
            }) {
                return Some(level);
            }
        }
        self.hits.iter().position(|hit| hit.contains(x, y))
    }

    pub(crate) fn scroll_hit(
        &self,
        x: f64,
        y: f64,
        tokens: Option<SemanticTokens>,
    ) -> Option<&Hit> {
        if self.pressed.is_some() {
            return None;
        }
        if let Some(index) = self.hover_index(x, y, tokens) {
            return self.hits.get(index);
        }
        // The middle of the old single column becomes the gutter in a
        // two-column row. Scrolling there still steps the active workspace.
        // The gap remains neutral for clicks and button feedback.
        if self.edge == BarEdge::Left {
            for pair in self.hits.windows(2) {
                let [left, top, w, h] = pair[0].rect;
                if top == pair[1].rect[1]
                    && y >= top
                    && y < top + h
                    && x >= left + w
                    && x < pair[1].rect[0]
                    && pair.iter().all(|hit| {
                        hit.enabled
                            && matches!(hit.action, Action::Model(UserAction::ViewTagOn { .. }))
                    })
                {
                    return Some(&pair[0]);
                }
            }
        }
        None
    }

    pub(crate) fn browse_tasks(&mut self, count: usize, step: DockStep) -> bool {
        if self.edge != BarEdge::Bottom
            || self.pressed.is_some()
            || !self.hits.iter().any(|h| h.action == Action::CycleTasks)
        {
            return false;
        }
        let visible = self.hits.iter().filter(|h| h.is_task()).count();
        let next = step.offset(self.task_offset, visible, count);
        if next == self.task_offset {
            return false;
        }
        self.task_offset = next;
        true
    }

    /// Keep the invalidation keys next to the shared scene. Clock, CPU and
    /// network ticks belong to the header and do not change any sidebar.
    pub(crate) fn snapshot_changed(edge: BarEdge, old: &BarSnapshot, new: &BarSnapshot) -> bool {
        if old.theme != new.theme
            || old.monitor != new.monitor
            || old.wm_session_id != new.wm_session_id
        {
            return true;
        }
        match edge {
            BarEdge::Left => old.tags != new.tags || old.active_tag != new.active_tag,
            BarEdge::Right => old.audio != new.audio || old.brightness != new.brightness,
            BarEdge::Bottom => {
                old.wm_sequence != new.wm_sequence
                    || old.minimized_windows != new.minimized_windows
                    || old.client_name != new.client_name
                    || old.media != new.media
            }
            BarEdge::Top => true,
        }
    }

    pub(crate) fn motion_ms(tokens: Option<SemanticTokens>) -> u32 {
        // Keep the old immediate reveal until the user's motion preference
        // arrives. Standalone themes deliberately opt out of this feed.
        tokens.map_or(0, |t| t.motion_ms)
    }

    /// Retire stale presses immediately, even if repaint has to wait for a buffer.
    /// The next committed hit map revalidates the remaining controls.
    pub(crate) fn invalidate_projection_press(&mut self, new_session: bool) {
        if new_session
            || self
                .pressed
                .as_ref()
                .is_some_and(|hit| hit.action.requires_minimized_generation())
        {
            self.pressed = None;
        }
    }

    /// A repaint can move, replace or disable a target during a gesture.
    /// A live level change alone must not interrupt a slider drag.
    pub(crate) fn validate_press(&mut self) {
        if let Some(pressed) = &self.pressed
            && !self.hits.iter().any(|hit| hit.same_control(pressed))
        {
            self.pressed = None;
        }
    }

    fn local(&self, x: i16, y: i16) -> (f64, f64) {
        let (dx, dy) = self.reveal.offset(self.edge, self.placement);
        (f64::from(x) - f64::from(dx), f64::from(y) - f64::from(dy))
    }

    /// A button sliding past the pointer must not open a window preview.
    pub(crate) fn hover_preview(&self) -> Option<Preview> {
        if self.pressed.is_some()
            || !self.reveal.visible()
            || self.reveal.frame_deadline().is_some()
        {
            return None;
        }
        match self.hits.get(self.hovered?)?.action {
            Action::Model(action) => Preview::from_action(action),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Preview {
    pub(crate) window: xbar_core::WindowToken,
    pub(crate) session: u64,
    pub(crate) generation: u64,
    pub(crate) geometry: xbar_core::DockItemGeometry,
}

/// Keep minimized previews on the same dwell as running tasks. A pending
/// target is never a lease. Retire any old lease immediately on a switch.
#[derive(Default)]
pub(crate) struct PreviewHover {
    pub(crate) active: Option<Preview>,
    pending: Option<(Preview, Instant)>,
}

impl PreviewHover {
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending.map(|(_, at)| at)
    }

    /// Returns true only if the previous preview needs immediate withdrawal.
    pub(crate) fn select(&mut self, next: Option<Preview>, now: Instant) -> bool {
        if next == self.active.or(self.pending.map(|(target, _)| target)) {
            return false;
        }
        self.pending = next.map(|target| (target, now + dock_hover::DWELL));
        self.active.take().is_some()
    }

    pub(crate) fn advance(&mut self, now: Instant) -> bool {
        if let Some((target, at)) = self.pending
            && now >= at
        {
            self.pending = None;
            self.active = Some(target);
            return true;
        }
        false
    }
}

impl Preview {
    pub(crate) fn epoch_current(self, snapshot: &BarSnapshot) -> bool {
        self.session == snapshot.wm_session_id
            && self.generation == snapshot.wm_sequence.unwrap_or_default()
    }

    pub(crate) fn is_current(self, snapshot: &BarSnapshot) -> bool {
        self.epoch_current(snapshot)
            && snapshot
                .minimized_windows
                .iter()
                .any(|item| item.token == self.window && item.preview_available())
    }
    pub(crate) fn action(self, visible: bool, renewal: bool) -> UserAction {
        UserAction::PreviewWindow {
            window: self.window,
            wm_session_id: self.session,
            minimized_generation: self.generation,
            geometry: self.geometry,
            visible,
            renewal,
        }
    }
    pub(crate) fn from_action(action: UserAction) -> Option<Self> {
        match action {
            UserAction::RestoreWindow {
                window,
                wm_session_id,
                minimized_generation,
                geometry,
            }
            | UserAction::PreviewWindow {
                window,
                wm_session_id,
                minimized_generation,
                geometry,
                ..
            } => Some(Self {
                window,
                session: wm_session_id,
                generation: minimized_generation,
                geometry,
            }),
            _ => None,
        }
    }
}

struct Host {
    conn: Rc<RustConnection>,
    screen: usize,
    depth: u8,
    visual: u32,
    colormap: u32,
    config: EdgeShellConfig,
    panels: Vec<Panel>,
    output: MonitorGeometry,
    snapshot: Option<BarSnapshot>,
    tasks: Vec<crate::ipc::Task>,
    tokens: Option<xbar_core::shell_palette::SemanticTokens>,
    font: String,
    agents: Option<xbar_core::agent_summary::AgentSummary>,
    last_task_refresh: Option<Instant>,
    shown: bool,
    visibility_known: bool,
    config_stamp: Option<(std::time::SystemTime, u64)>,
    last_config_check: Instant,
    last_pointer_check: Instant,
    // A moving control can slide under a stationary pointer without a new
    // MotionNotify. Store surface coordinates, never animated coordinates.
    pointer: Option<(u32, i16, i16)>,
    glass: GlassBackdrop<OpaqueWallpaper>,
    frosted_params: GlassParams,
    handler: Arc<dyn Fn(Action) + Send + Sync>,
    managed: bool,
    preview: PreviewHover,
    preview_ack: Option<Preview>,
    preview_sent: Instant,
    reported_dock: std::collections::HashMap<xbar_core::WindowToken, xbar_core::DockItemGeometry>,
    reported_shelf: Option<(u64, u64, BarPlacement)>,
    published_identity: Option<(u64, i32)>,
}

impl Host {
    fn new(
        config: BarConfig,
        handler: Arc<dyn Fn(Action) + Send + Sync>,
        managed: bool,
    ) -> Result<Self> {
        let (conn, screen) = xbar_core::x11_connection::connect(None)
            .context("four-edge panels require X11 or XWayland")?;
        let conn = Rc::new(conn);
        let root = &conn.setup().roots[screen];
        // Prefer a true ARGB visual; the compositor blends the capsule and
        // transparent passage. 24-bit X servers use the wallpaper fallback.
        let composited = crate::wallpaper::compositor_active(&conn, screen);
        let visual = root
            .allowed_depths
            .iter()
            .filter(|_| composited)
            .find(|depth| depth.depth == 32)
            .and_then(|depth| {
                depth
                    .visuals
                    .iter()
                    .find(|visual| visual.class == xproto::VisualClass::TRUE_COLOR)
            })
            .map(|visual| (32, visual.visual_id))
            .unwrap_or((root.root_depth, root.root_visual));
        // Rootless XWayland cannot route compositor pointer events to an
        // InputOnly X window: it has no Wayland surface. Give its trigger a
        // transparent ARGB backing surface; ordinary X11 can use InputOnly.
        let mapped_triggers = std::env::var_os("WAYLAND_DISPLAY")
            .is_some_and(|value| !value.is_empty())
            || conn
                .query_extension(b"XWAYLAND")?
                .reply()
                .is_ok_and(|extension| extension.present);
        let trigger_visual = if mapped_triggers {
            let visual = root
                .allowed_depths
                .iter()
                .find(|depth| depth.depth == 32)
                .and_then(|depth| {
                    depth
                        .visuals
                        .iter()
                        .find(|visual| visual.class == xproto::VisualClass::TRUE_COLOR)
                })
                .context("XWayland edge triggers require a transparent 32-bit visual")?;
            let map = conn.generate_id()?;
            conn.create_colormap(
                xproto::ColormapAlloc::NONE,
                map,
                root.root,
                visual.visual_id,
            )?
            .check()?;
            Some((visual.visual_id, map))
        } else {
            None
        };
        let colormap = conn.generate_id()?;
        conn.create_colormap(xproto::ColormapAlloc::NONE, colormap, root.root, visual.1)?
            .check()?;
        let source = config
            .glass
            .file_source(
                u32::from(root.width_in_pixels),
                u32::from(root.height_in_pixels),
                [180, 215, 246],
            )
            .map_or_else(
                || OpaqueWallpaper::Root(RootPixmapSource::new(conn.clone(), screen)),
                |file| OpaqueWallpaper::FileThenRoot {
                    file,
                    root: RootPixmapSource::new(conn.clone(), screen),
                },
            );
        let frosted_params = config.glass.params();
        let glass = GlassBackdrop::new(source, frosted_params).with_fallback([180, 215, 246]);
        // RootPixmapSource subscribes to wallpaper properties on this same
        // connection. Merge the root mask *after* constructing it, so that
        // subscription cannot discard the window-stacking notifications.
        conn.change_window_attributes(
            root.root,
            &xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
        let output = MonitorGeometry {
            x: 0,
            y: 0,
            width: u32::from(root.width_in_pixels),
            height: u32::from(root.height_in_pixels),
        };
        let mut host = Self {
            conn,
            screen,
            depth: visual.0,
            visual: visual.1,
            colormap,
            config: config.edge_shell,
            panels: Vec::new(),
            output,
            snapshot: None,
            tasks: Vec::new(),
            tokens: None,
            font: config.font,
            agents: None,
            last_task_refresh: None,
            shown: true,
            visibility_known: false,
            config_stamp: config_stamp(),
            last_config_check: Instant::now(),
            last_pointer_check: Instant::now(),
            pointer: None,
            glass,
            frosted_params,
            handler,
            managed,
            preview: PreviewHover::default(),
            preview_ack: None,
            preview_sent: Instant::now(),
            reported_dock: std::collections::HashMap::new(),
            reported_shelf: None,
            published_identity: None,
        };
        for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
            let mode = host.config.mode(edge);
            let window = host.conn.generate_id()?;
            let sensor = host.conn.generate_id()?;
            let gc = host.conn.generate_id()?;
            let root = host.conn.setup().roots[screen].root;
            host.conn
                .create_window(
                    host.depth,
                    window,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    host.visual,
                    &CreateWindowAux::new()
                        .override_redirect(1)
                        .background_pixel(0)
                        .border_pixel(0)
                        .colormap(host.colormap)
                        .event_mask(
                            EventMask::EXPOSURE
                                | EventMask::ENTER_WINDOW
                                | EventMask::LEAVE_WINDOW
                                | EventMask::POINTER_MOTION
                                | EventMask::BUTTON_PRESS
                                | EventMask::BUTTON_RELEASE,
                        ),
                )?
                .check()?;
            let mut trigger_attributes = CreateWindowAux::new().override_redirect(1).event_mask(
                // Do not select ButtonPress here. A press on the thin
                // strip still belongs to the desktop, including root grabs.
                EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_RELEASE,
            );
            let (trigger_depth, trigger_class, trigger_visual_id) =
                if let Some((visual, map)) = trigger_visual {
                    trigger_attributes = trigger_attributes
                        .background_pixel(0)
                        .border_pixel(0)
                        .colormap(map);
                    (32, WindowClass::INPUT_OUTPUT, visual)
                } else {
                    (0, WindowClass::INPUT_ONLY, 0)
                };
            host.conn
                .create_window(
                    trigger_depth,
                    sensor,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    trigger_class,
                    trigger_visual_id,
                    &trigger_attributes,
                )?
                .check()?;
            let trigger_name = format!("jwm-edge-trigger-{}", edge.as_str());
            host.conn.change_property8(
                PropMode::REPLACE,
                sensor,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                trigger_name.as_bytes(),
            )?;
            host.conn
                .create_gc(
                    gc,
                    window,
                    &CreateGCAux::new().foreground(0).graphics_exposures(0),
                )?
                .check()?;
            let name = format!("jwm-edge-{}", edge.as_str());
            host.conn.change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                name.as_bytes(),
            )?;
            host.conn.change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"jwm-edge-shell\0JwmEdgeShell\0",
            )?;
            let atom = |name: &[u8]| -> Result<u32> {
                Ok(host.conn.intern_atom(false, name)?.reply()?.atom)
            };
            let dock = atom(b"_NET_WM_WINDOW_TYPE_DOCK")?;
            host.conn.change_property32(
                PropMode::REPLACE,
                window,
                atom(b"_NET_WM_WINDOW_TYPE")?,
                AtomEnum::ATOM,
                &[dock],
            )?;
            host.conn.change_property32(
                PropMode::REPLACE,
                sensor,
                atom(b"_NET_WM_WINDOW_TYPE")?,
                AtomEnum::ATOM,
                &[dock],
            )?;
            host.conn.change_property8(
                PropMode::REPLACE,
                sensor,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"jwm-edge-trigger\0JwmEdgeShell\0",
            )?;
            host.panels.push(Panel {
                task_offset: 0,
                agents_expanded: false,
                edge,
                window,
                sensor,
                sensor_rect: BarPlacement {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
                mapped: false,
                sensor_mapped: false,
                applied_mode: None,
                gc,
                back_buffer: None,
                reveal: EdgeReveal::new(mode),
                placement: BarPlacement {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
                hits: Vec::new(),
                hovered: None,
                dock: Default::default(),
                pressed: None,
            });
        }
        Ok(host)
    }

    fn identities(&self) -> Vec<PanelIdentity> {
        self.panels
            .iter()
            .map(|panel| PanelIdentity {
                output: self
                    .snapshot
                    .as_ref()
                    .map_or(0, |snapshot| snapshot.monitor.0),
                role: panel.edge,
                window: u64::from(panel.window),
            })
            .collect()
    }

    fn update(&mut self, state: ShellState) -> Result<()> {
        let ShellState {
            mut output,
            snapshot,
            config,
            visible,
            tasks,
            tokens,
            font,
            agents,
        } = state;
        let new_session = self
            .snapshot
            .as_ref()
            .is_some_and(|old| old.wm_session_id != snapshot.wm_session_id);
        if new_session
            || self
                .snapshot
                .as_ref()
                .is_some_and(|old| old.wm_sequence != snapshot.wm_sequence)
        {
            self.set_preview(None);
            self.preview_ack = None;
            self.reported_dock.clear();
            self.tasks.clear();
            self.last_task_refresh = None;
            self.visibility_known = false;
            for panel in &mut self.panels {
                panel.invalidate_projection_press(new_session);
            }
        }
        let config_changed = if let Some(config) = config {
            self.apply_config(config)?
        } else {
            self.reload_config()?
        };
        let was_shown = self.shown;
        if let Some(visible) = visible {
            self.shown = visible;
            self.visibility_known = true;
        } else if snapshot.wm_available {
            // Transient IPC timeouts must not masquerade as a hide/lock event.
            // Before the first authoritative observation, stay hidden.
            match crate::ipc::monitor(snapshot.monitor.0) {
                Ok(Some(monitor)) => {
                    self.visibility_known = true;
                    self.shown =
                        monitor.show_bar && !monitor.has_visible_fullscreen && !monitor.locked;
                    output = MonitorGeometry {
                        x: monitor.x,
                        y: monitor.y,
                        width: monitor.w,
                        height: monitor.h,
                    };
                }
                _ if !self.visibility_known => self.shown = false,
                _ => {}
            }
        }
        if was_shown && !self.shown {
            self.set_preview(None);
            self.pointer = None;
            for panel in &mut self.panels {
                panel.reveal = EdgeReveal::new(self.config.mode(panel.edge));
                panel.pressed = None;
                panel.hovered = None;
            }
        }
        let moved = self.output != output;
        let font_changed = font.as_ref().is_some_and(|font| *font != self.font);
        if let Some(font) = font {
            self.font = font;
        }
        let style_changed = self.tokens != tokens || font_changed;
        let agents_changed = self.agents != agents;
        let previous = self.snapshot.replace(snapshot);
        self.agents = agents;
        self.tokens = tokens;
        self.output = output;
        if !self.shown || self.config.mode(BarEdge::Bottom) == RevealMode::Disabled {
            self.withdraw_dock();
            self.set_preview(None);
        }
        let tasks_changed = if let Some(tasks) = tasks {
            let changed = self.tasks != tasks;
            self.tasks = tasks;
            changed
        } else {
            self.refresh_tasks()
        };
        let identity = (
            self.snapshot.as_ref().unwrap().wm_session_id,
            self.snapshot.as_ref().unwrap().monitor.0,
        );
        if self.managed && self.published_identity != Some(identity) {
            for panel in &self.panels {
                let atom = |name: &[u8]| -> Result<u32> {
                    Ok(self.conn.intern_atom(false, name)?.reply()?.atom)
                };
                self.conn.change_property8(
                    PropMode::REPLACE,
                    panel.window,
                    AtomEnum::WM_NAME,
                    AtomEnum::STRING,
                    format!(
                        "jwm-shell-{}-{}",
                        self.snapshot.as_ref().unwrap().monitor.0,
                        panel.edge.as_str()
                    )
                    .as_bytes(),
                )?;
                self.conn.change_property32(
                    PropMode::REPLACE,
                    panel.window,
                    atom(b"_NET_WM_PID")?,
                    AtomEnum::CARDINAL,
                    &[std::process::id()],
                )?;
                let session = self.snapshot.as_ref().unwrap().wm_session_id;
                self.conn.change_property32(
                    PropMode::REPLACE,
                    panel.window,
                    atom(b"_JWM_SHELL_SESSION")?,
                    AtomEnum::CARDINAL,
                    &[session as u32, (session >> 32) as u32],
                )?;
                self.conn.change_property32(
                    PropMode::REPLACE,
                    panel.window,
                    atom(b"_JWM_SHELL_OUTPUT")?,
                    AtomEnum::CARDINAL,
                    &[self.snapshot.as_ref().unwrap().monitor.0 as u32],
                )?;
                self.conn.change_property8(
                    PropMode::REPLACE,
                    panel.window,
                    atom(b"_JWM_SHELL_ROLE")?,
                    AtomEnum::STRING,
                    panel.edge.as_str().as_bytes(),
                )?;
                self.conn.change_property8(
                    PropMode::REPLACE,
                    panel.sensor,
                    AtomEnum::WM_NAME,
                    AtomEnum::STRING,
                    format!("jwm-shell-trigger-{}-{}", identity.1, panel.edge.as_str()).as_bytes(),
                )?;
                self.conn.change_property32(
                    PropMode::REPLACE,
                    panel.sensor,
                    atom(b"_NET_WM_PID")?,
                    AtomEnum::CARDINAL,
                    &[std::process::id()],
                )?;
                self.conn.change_property32(
                    PropMode::REPLACE,
                    panel.sensor,
                    atom(b"_JWM_SHELL_OUTPUT")?,
                    AtomEnum::CARDINAL,
                    &[identity.1 as u32],
                )?;
                self.conn.change_property8(
                    PropMode::REPLACE,
                    panel.sensor,
                    atom(b"_JWM_SHELL_TRIGGER")?,
                    AtomEnum::STRING,
                    panel.edge.as_str().as_bytes(),
                )?;
            }
            self.published_identity = Some(identity);
        }
        for index in 0..self.panels.len() {
            if moved || Panel::motion_ms(self.tokens) == 0 {
                self.panels[index].reveal.settle();
            }
            self.place(index)?;
            let edge = self.panels[index].edge;
            if style_changed
                || moved
                || config_changed
                || was_shown != self.shown
                || (tasks_changed && edge == BarEdge::Bottom)
                || (agents_changed && edge.is_vertical())
                || previous.as_ref().is_none_or(|old| {
                    Panel::snapshot_changed(edge, old, self.snapshot.as_ref().unwrap())
                })
            {
                self.paint(index)?;
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    fn query_pointer(&self) -> Result<xproto::QueryPointerReply> {
        let root = self.conn.setup().roots[self.screen].root;
        // Query the sprite window, not just its coordinates. Rootless
        // XWayland can retain the last X11 coordinates after a native client
        // receives the pointer, but clears the root's child in that case.
        // This also reports the actual window during an X11 pointer grab,
        // whose synthetic crossing events describe a different destination.
        Ok(self.conn.query_pointer(root)?.reply()?)
    }

    fn pointer_keeps_hover(&self, index: usize) -> Result<bool> {
        let panel = &self.panels[index];
        let pointer = self.query_pointer()?;
        // Check held buttons at the reveal deadline without intercepting
        // desktop clicks or disturbing drags on an already open panel.
        if !panel.reveal.presented()
            && pointer
                .mask
                .intersects(KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3)
        {
            return Ok(false);
        }
        Ok((panel.sensor_mapped && pointer.child == panel.sensor)
            || (panel.mapped && pointer.child == panel.window))
    }

    fn reload_config(&mut self) -> Result<bool> {
        if self.managed {
            return Ok(false);
        }
        if self.last_config_check.elapsed() < std::time::Duration::from_millis(200) {
            return Ok(false);
        }
        self.last_config_check = Instant::now();
        let stamp = config_stamp();
        if stamp == self.config_stamp {
            return Ok(false);
        }
        self.config_stamp = stamp;
        let next = match BarConfig::load_default() {
            Ok(config) => config.edge_shell,
            Err(error) => {
                log::warn!("Keeping previous edge modes: {error}");
                return Ok(false);
            }
        };
        self.apply_config(next)
    }

    fn apply_config(&mut self, next: EdgeShellConfig) -> Result<bool> {
        if next == self.config {
            return Ok(false);
        }
        let pointer = self.query_pointer()?.child;
        for panel in &mut self.panels {
            let old = self.config.mode(panel.edge);
            let mode = next.mode(panel.edge);
            if mode != old {
                let inside = (panel.mapped && pointer == panel.window)
                    || (panel.sensor_mapped && pointer == panel.sensor);
                panel.reveal.set_mode(mode, inside);
                panel.pressed = None;
                panel.hovered = None;
            }
        }
        self.config = next;
        Ok(true)
    }

    fn place(&mut self, index: usize) -> Result<()> {
        let panel = &mut self.panels[index];
        let mode = self.config.mode(panel.edge);
        let show_sensor = self.shown
            && mode != RevealMode::Disabled
            && (mode == RevealMode::Hover || !panel.reveal.visible());
        let show_panel = self.shown && mode != RevealMode::Disabled && panel.reveal.presented();
        let sensor_rect = trigger_geometry(self.output, panel.edge, self.config.trigger_pixels);
        if panel.sensor_rect != sensor_rect {
            self.conn.configure_window(
                panel.sensor,
                &xproto::ConfigureWindowAux::new()
                    .x(sensor_rect.x)
                    .y(sensor_rect.y)
                    .width(sensor_rect.width)
                    .height(sensor_rect.height),
            )?;
            panel.sensor_rect = sensor_rect;
        }
        if panel.sensor_mapped != show_sensor {
            if show_sensor {
                self.conn.map_window(panel.sensor)?;
            } else {
                self.conn.unmap_window(panel.sensor)?;
            }
            panel.sensor_mapped = show_sensor;
        }
        let rect = panel_geometry(self.output, panel.edge, true, self.config.trigger_pixels);
        if panel.placement == rect && panel.mapped == show_panel && panel.applied_mode == Some(mode)
        {
            return Ok(());
        }
        panel.placement = rect;
        panel.applied_mode = Some(mode);
        if show_panel {
            self.conn.configure_window(
                panel.window,
                &xproto::ConfigureWindowAux::new()
                    .x(rect.x)
                    .y(rect.y)
                    .width(rect.width)
                    .height(rect.height)
                    .stack_mode(xproto::StackMode::ABOVE),
            )?;
        }
        // Only pinned panels reserve space. Interior monitor edges must never
        // advertise a deep root strut that eats a neighbouring output.
        let root = self
            .conn
            .get_geometry(self.conn.setup().roots[self.screen].root)?
            .reply()?;
        let mut strut = [0u32; 12];
        if show_panel && mode == RevealMode::Always {
            let (x, y) = (self.output.x.max(0) as u32, self.output.y.max(0) as u32);
            match panel.edge {
                BarEdge::Left if self.output.x == 0 => {
                    strut[0] = rect.width;
                    strut[4] = y;
                    strut[5] = y + self.output.height.saturating_sub(1);
                }
                BarEdge::Right
                    if i64::from(self.output.x) + i64::from(self.output.width)
                        == i64::from(root.width) =>
                {
                    strut[1] = rect.width;
                    strut[6] = y;
                    strut[7] = y + self.output.height.saturating_sub(1);
                }
                BarEdge::Bottom
                    if i64::from(self.output.y) + i64::from(self.output.height)
                        == i64::from(root.height) =>
                {
                    strut[3] = rect.height;
                    strut[10] = x;
                    strut[11] = x + self.output.width.saturating_sub(1);
                }
                _ => {}
            }
        }
        let atom = self
            .conn
            .intern_atom(false, b"_NET_WM_STRUT_PARTIAL")?
            .reply()?
            .atom;
        self.conn.change_property32(
            PropMode::REPLACE,
            panel.window,
            atom,
            AtomEnum::CARDINAL,
            &strut,
        )?;

        if !show_panel {
            if self
                .pointer
                .is_some_and(|(window, ..)| window == panel.window)
            {
                self.pointer = None;
            }
            if let Some(buffer) = panel.back_buffer.as_mut() {
                buffer.publish_controls_ready(&self.conn, panel.window, false)?;
            }
            self.conn.unmap_window(panel.window)?;
        }
        // Mapping is deferred until paint has a complete backing pixmap, so
        // the first revealed frame cannot briefly show the black background.
        panel.mapped = show_panel;
        // The full-edge input strip stays above the painted window. Crossing
        // between them is a transfer within one panel, not a pointer exit.
        if show_sensor {
            self.conn.configure_window(
                panel.sensor,
                &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
            )?;
        }
        Ok(())
    }

    fn timers(&mut self, now: Instant) -> Result<()> {
        if self.preview.advance(now) {
            self.send_preview(false);
        } else if self.preview_sent.elapsed() >= std::time::Duration::from_millis(300) {
            self.send_preview(true);
        }
        if !self.shown {
            self.tick_dock(now)?;
            return Ok(());
        }
        if self.last_pointer_check.elapsed() >= std::time::Duration::from_millis(50)
            && self
                .panels
                .iter()
                .any(|panel| panel.mapped && self.config.mode(panel.edge) == RevealMode::Hover)
        {
            self.last_pointer_check = Instant::now();
            let pointer = self.query_pointer()?.child;
            for panel in &mut self.panels {
                if !panel.mapped
                    || self.config.mode(panel.edge) != RevealMode::Hover
                    || panel.pressed.is_some()
                {
                    continue;
                }
                let inside =
                    pointer == panel.window || (panel.sensor_mapped && pointer == panel.sensor);
                if inside {
                    panel.reveal.enter(now, &self.config);
                } else if panel.reveal.deadline().is_none() {
                    panel.reveal.leave(now, &self.config);
                }
            }
        }
        for index in 0..self.panels.len() {
            if !self.panels[index].reveal.visible()
                && self.panels[index]
                    .reveal
                    .deadline()
                    .is_some_and(|deadline| deadline <= now)
                && !self.pointer_keeps_hover(index)?
            {
                self.panels[index].reveal.leave(now, &self.config);
            }
            if self.panels[index].reveal.visible()
                && self.panels[index]
                    .reveal
                    .deadline()
                    .is_some_and(|deadline| deadline <= now)
                && self.pointer_keeps_hover(index)?
            {
                self.panels[index].reveal.enter(now, &self.config);
            }
            let panel = &mut self.panels[index];
            let was_visible = panel.reveal.visible();
            if panel.pressed.is_some()
                || !panel
                    .reveal
                    .tick_animated(now, Panel::motion_ms(self.tokens))
            {
                continue;
            }
            let changed = was_visible != panel.reveal.visible();
            if changed {
                panel.hovered = None;
                if panel.edge == BarEdge::Bottom {
                    if panel.reveal.visible() {
                        self.refresh_tasks();
                    } else {
                        self.set_preview(None);
                        self.withdraw_dock();
                    }
                }
            }
            self.place(index)?;
            if !self.panels[index].mapped {
                continue;
            }
            let hover_changed = self.update_hover(index, now);
            if changed || hover_changed || self.depth != 32 {
                self.paint(index)?;
            } else {
                // Only the translation changed. Keep the existing glyphs,
                // glass material and input map for the whole slide.
                Self::present(&self.conn, &mut self.panels[index], self.depth)?;
            }
        }
        self.tick_dock(now)
    }

    fn update_hover(&mut self, index: usize, now: Instant) -> bool {
        let panel = &mut self.panels[index];
        let Some((window, x, y)) = self.pointer else {
            return false;
        };
        if window != panel.window || !panel.reveal.visible() {
            return false;
        }
        let (x, y) = panel.local(x, y);
        if panel.edge == BarEdge::Bottom && panel.pressed.is_none() {
            panel.dock.pointer(Some((x, y)), now);
        }
        let next = panel.hover_index(x, y, self.tokens);
        let changed = panel.hovered != next;
        panel.hovered = next;
        let preview = panel.hover_preview();
        self.set_preview(preview);
        changed
    }

    fn browse_tasks(&mut self, index: usize, step: DockStep) -> Result<()> {
        if self.panels[index].browse_tasks(self.tasks.len(), step) {
            self.set_preview(None);
            if let Some(action) = self.panels[index].dock.reset() {
                self.send(action);
            }
            self.paint(index)?;
        }
        Ok(())
    }

    fn tick_dock(&mut self, now: Instant) -> Result<()> {
        let Some(index) = self.panels.iter().position(|p| p.edge == BarEdge::Bottom) else {
            return Ok(());
        };
        let panel = &mut self.panels[index];
        let (paint, action) = if self.shown && panel.mapped && panel.reveal.visible() {
            panel
                .dock
                .advance(now, self.tokens, panel.placement, &panel.hits, self.managed)
        } else {
            (false, panel.dock.reset())
        };
        if let Some(action) = action {
            self.send(action);
        }
        if paint {
            self.paint(index)?;
        }
        Ok(())
    }

    fn refresh_tasks(&mut self) -> bool {
        if self.managed {
            return false;
        }
        if !self
            .panels
            .iter()
            .any(|panel| panel.edge == BarEdge::Bottom && panel.reveal.visible())
        {
            return false;
        }
        let now = Instant::now();
        if self
            .last_task_refresh
            .is_some_and(|last| now.duration_since(last) < std::time::Duration::from_millis(500))
        {
            return false;
        }
        self.last_task_refresh = Some(now);
        let Some(snapshot) = self.snapshot.as_ref() else {
            return false;
        };
        let tasks = match crate::ipc::tasks(snapshot.monitor.0) {
            Ok(tasks) => tasks,
            Err(error) => {
                log::debug!("task inventory unavailable: {error:#}");
                return false;
            }
        };
        let changed = self.tasks != tasks;
        self.tasks = tasks;
        changed
    }

    fn events(&mut self, now: Instant) -> Result<()> {
        let mut restack = false;
        while let Some(event) = self.conn.poll_for_event()? {
            if let Event::Error(error) = &event {
                log::error!("edge-shell X11 request failed: {error:?}");
                continue;
            }
            let changed = match &event {
                Event::MapNotify(e) if !e.override_redirect => Some(e.window),
                Event::ConfigureNotify(e) if !e.override_redirect => Some(e.window),
                _ => None,
            };
            if let Some(window) = changed {
                if !self
                    .panels
                    .iter()
                    .any(|panel| window == panel.window || window == panel.sensor)
                {
                    restack = true;
                }
                continue;
            }
            let window = match &event {
                Event::Expose(e) => e.window,
                Event::EnterNotify(e) => e.event,
                Event::LeaveNotify(e) => e.event,
                Event::MotionNotify(e) => e.event,
                Event::ButtonPress(e) => e.event,
                Event::ButtonRelease(e) => e.event,
                _ => continue,
            };
            let Some(index) = self
                .panels
                .iter()
                .position(|panel| panel.window == window || panel.sensor == window)
            else {
                continue;
            };
            // Ignore queued crossings after a global hide. Otherwise a stale
            // Enter can arm a deadline while the hidden host skips timers.
            if !self.shown {
                continue;
            }
            // Drags can enter from another window without a ButtonPress
            // here. X11 reports the mask from just before each event.
            let dock =
                window == self.panels[index].window && self.panels[index].edge == BarEdge::Bottom;
            let buttons = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
            let dock_drag = dock
                && match &event {
                    Event::EnterNotify(e) => e.state.intersects(buttons),
                    Event::MotionNotify(e) => e.state.intersects(buttons),
                    Event::ButtonPress(e) => matches!(e.detail, 1..=3),
                    _ => false,
                };
            if dock_drag {
                self.pointer = None;
                self.panels[index].dock.pointer(None, now);
                self.set_preview(None);
            } else if dock
                && let Event::ButtonRelease(e) = &event
                && matches!(e.detail, 1..=3)
            {
                let released = match e.detail {
                    1 => KeyButMask::BUTTON1,
                    2 => KeyButMask::BUTTON2,
                    _ => KeyButMask::BUTTON3,
                };
                if (e.state & buttons) == released {
                    self.pointer = Some((window, e.event_x, e.event_y));
                    if e.detail != 1 && self.update_hover(index, now) {
                        self.paint(index)?;
                    }
                }
            }
            match event {
                Event::Expose(e) if e.count == 0 => self.paint(index)?,
                // Activating a pointer grab synthesizes a crossing to the
                // grab window without moving the pointer. It must not change
                // hover ownership. Ungrab crossings still describe the actual
                // destination, and pointer-window polling recovers exits made
                // while another client's grab suppressed our crossing events.
                Event::EnterNotify(e) if e.mode != xproto::NotifyMode::GRAB => {
                    let panel = &mut self.panels[index];
                    if e.event == panel.sensor {
                        // A pointer released at the edge after a desktop grab
                        // is not a fresh approach. Require an actual crossing.
                        if !panel.reveal.presented()
                            && (e.mode == xproto::NotifyMode::UNGRAB
                                || e.state.intersects(
                                    KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3,
                                ))
                        {
                            panel.reveal.leave(now, &self.config);
                            continue;
                        }
                        panel.reveal.enter_sensor(
                            now,
                            &self.config,
                            panel.edge,
                            (f64::from(e.event_x), f64::from(e.event_y)),
                        );
                    } else {
                        panel.reveal.enter(now, &self.config);
                        self.pointer = (!dock_drag).then_some((window, e.event_x, e.event_y));
                        if self.update_hover(index, now) {
                            self.paint(index)?;
                        }
                    }
                }
                Event::LeaveNotify(e) if e.mode != xproto::NotifyMode::GRAB => {
                    if self.pointer.is_some_and(|(w, ..)| w == window) {
                        self.pointer = None;
                    }
                    // A queued exit still breaks an unfinished dwell even if
                    // the pointer has already returned by the time we read it.
                    let panel = &mut self.panels[index];
                    if e.event == panel.sensor && !panel.reveal.presented() {
                        panel.reveal.leave(now, &self.config);
                        continue;
                    }
                    if !self.pointer_keeps_hover(index)? {
                        self.panels[index].reveal.leave(now, &self.config);
                    }
                    self.panels[index].hovered = None;
                    if self.panels[index].edge == BarEdge::Bottom {
                        self.panels[index].dock.pointer(None, now);
                        self.set_preview(None);
                    }
                    self.paint(index)?;
                }
                Event::MotionNotify(e) => {
                    let panel = &mut self.panels[index];
                    if e.event == panel.sensor {
                        panel.reveal.sensor_motion(
                            now,
                            &self.config,
                            panel.edge,
                            (f64::from(e.event_x), f64::from(e.event_y)),
                        );
                        continue;
                    }
                    self.pointer = (!dock_drag).then_some((window, e.event_x, e.event_y));
                    let (_, y) = panel.local(e.event_x, e.event_y);
                    let level = panel.drag_level(y, false);
                    let changed = level.is_some();
                    if let Some(action) = level {
                        self.send(action);
                    }
                    if self.update_hover(index, now) || changed {
                        self.paint(index)?;
                    }
                }
                Event::ButtonPress(e) => {
                    let panel = &self.panels[index];
                    if window != panel.window || !panel.reveal.visible() {
                        continue;
                    }
                    let (x, y) = panel.local(e.event_x, e.event_y);
                    let hit = self.panels[index]
                        .hits
                        .iter()
                        .find(|hit| hit.contains(x, y))
                        .cloned();
                    if e.detail == 1 {
                        let panel = &mut self.panels[index];
                        panel.pressed = hit;
                        if let Some(action) = panel.drag_level(y, true) {
                            self.send(action);
                        }
                        if self.panels[index].pressed.is_some() {
                            self.paint(index)?;
                        }
                    } else if matches!(e.detail, 4..=7)
                        && let Some(hit) = panel.scroll_hit(x, y, self.tokens)
                    {
                        if hit.browses_dock() {
                            let step = if matches!(e.detail, 4 | 6) {
                                DockStep::Previous
                            } else {
                                DockStep::Next
                            };
                            self.browse_tasks(index, step)?;
                        } else if matches!(e.detail, 4 | 5)
                            && let Some(snapshot) = self.snapshot.as_ref()
                            && let Some(action) =
                                hit.scroll_action(snapshot, if e.detail == 4 { 5 } else { -5 })
                        {
                            self.send(Action::Model(action));
                        }
                    }
                }
                Event::ButtonRelease(e) if e.event == self.panels[index].sensor => {
                    // Short clicks and wheel notches can finish well before
                    // the deadline, when QueryPointer no longer sees a button.
                    let panel = &mut self.panels[index];
                    if !panel.reveal.presented() {
                        panel.reveal.leave(now, &self.config);
                    }
                }
                Event::ButtonRelease(e) if e.detail == 1 => {
                    let (x, y) = self.panels[index].local(e.event_x, e.event_y);
                    if let Some(action) = self.panels[index].drag_level(y, false) {
                        self.send(action);
                    }
                    let pressed = self.panels[index].pressed.take();
                    let refresh_hover =
                        self.panels[index].edge == BarEdge::Bottom && self.update_hover(index, now);
                    if pressed.is_some() || refresh_hover {
                        self.paint(index)?;
                    }
                    if let Some(pressed) = pressed
                        && window == self.panels[index].window
                        && self.panels[index].reveal.visible()
                        && pressed.slider.is_none()
                        && let Some(hit) = self.panels[index]
                            .hits
                            .iter()
                            .find(|hit| hit.contains(x, y))
                        && hit.same_control(&pressed)
                    {
                        if pressed.action == Action::HidePanel {
                            let panel = &mut self.panels[index];
                            panel.reveal.dismiss();
                            panel.hovered = None;
                            if panel.edge == BarEdge::Bottom {
                                self.set_preview(None);
                                self.withdraw_dock();
                            }
                            self.place(index)?;
                        } else if pressed.action == Action::ToggleAgents {
                            self.panels[index].agents_expanded =
                                !self.panels[index].agents_expanded;
                            self.paint(index)?;
                        } else if pressed.action == Action::CycleTasks {
                            self.browse_tasks(index, DockStep::Page)?;
                        } else {
                            self.send(pressed.action);
                        }
                    }
                }
                _ => {}
            }
        }
        if restack {
            for panel in &self.panels {
                if panel.mapped {
                    self.conn.configure_window(
                        panel.window,
                        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
                    )?;
                }
                if panel.sensor_mapped {
                    self.conn.configure_window(
                        panel.sensor,
                        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn withdraw_dock(&mut self) {
        if !self.managed || (self.reported_shelf.is_none() && self.reported_dock.is_empty()) {
            return;
        }
        if let Some(snapshot) = self.snapshot.as_ref() {
            let mut windows = vec![None];
            windows.extend(self.reported_dock.keys().copied().map(Some));
            for window in windows {
                self.send(Action::Model(UserAction::SetDockGeometry {
                    window,
                    wm_session_id: snapshot.wm_session_id,
                    minimized_generation: snapshot.wm_sequence.unwrap_or_default(),
                    geometry: Default::default(),
                }));
            }
        }
        self.reported_shelf = None;
        self.reported_dock.clear();
    }

    fn acknowledge(&mut self, action: UserAction) {
        if let UserAction::PreviewWindow { visible, .. } = action {
            let preview = Preview::from_action(action);
            if !preview.is_some_and(|preview| {
                self.snapshot
                    .as_ref()
                    .is_some_and(|snapshot| preview.epoch_current(snapshot))
            }) {
                return;
            }
            if visible {
                self.preview_ack = preview;
            } else if self.preview_ack == preview {
                self.preview_ack = None;
            }
            self.send_preview(false);
        }
    }

    fn set_preview(&mut self, preview: Option<Preview>) {
        let preview = preview.filter(|preview| {
            self.snapshot
                .as_ref()
                .is_some_and(|snapshot| preview.is_current(snapshot))
        });
        if self.preview.select(preview, Instant::now()) {
            self.send_preview(false);
        }
    }

    fn send_preview(&mut self, renewal: bool) {
        self.preview.active = self.preview.active.filter(|preview| {
            self.snapshot
                .as_ref()
                .is_some_and(|snapshot| preview.is_current(snapshot))
        });
        self.preview_ack = self.preview_ack.filter(|preview| {
            self.snapshot
                .as_ref()
                .is_some_and(|snapshot| preview.epoch_current(snapshot))
        });
        // Fresh ENTER remains fresh until its IPC request is acknowledged.
        // A delivered enter retired before acknowledgement receives a LEAVE.
        let action = preview_delivery(self.preview.active, self.preview_ack, renewal);
        if let Some(action) = action {
            self.preview_sent = Instant::now();
            self.send(Action::Model(action));
        }
    }

    fn send(&self, action: Action) {
        let action = if self.managed {
            let Some(snapshot) = self.snapshot.as_ref() else {
                return;
            };
            Action::Bound {
                session: snapshot.wm_session_id,
                generation: snapshot.wm_sequence.unwrap_or_default(),
                action: Box::new(action),
            }
        } else {
            action
        };
        (self.handler)(action);
    }

    /// Atomically present a complete frame. Server-side copy clipping keeps
    /// the translated pixels inside this output, including at interior edges.
    fn present(conn: &RustConnection, panel: &mut Panel, depth: u8) -> Result<()> {
        let Some(buffer) = panel.back_buffer.as_mut() else {
            return Ok(());
        };
        let (width, height) = (buffer.width as u16, buffer.height as u16);
        let (dx, dy) = panel.reveal.offset(panel.edge, panel.placement);
        let pixmap = if depth == 32 && (dx, dy) != (0, 0) {
            let frame = match buffer.slide {
                Some(frame) => frame,
                None => {
                    let frame = conn.generate_id()?;
                    conn.create_pixmap(depth, frame, panel.window, width, height)?
                        .check()?;
                    buffer.slide = Some(frame);
                    frame
                }
            };
            conn.poly_fill_rectangle(
                frame,
                panel.gc,
                &[xproto::Rectangle {
                    x: 0,
                    y: 0,
                    width,
                    height,
                }],
            )?;
            conn.copy_area(
                buffer.scene,
                frame,
                panel.gc,
                0,
                0,
                dx as i16,
                dy as i16,
                width,
                height,
            )?;
            frame
        } else {
            buffer.scene
        };
        conn.change_window_attributes(
            panel.window,
            &xproto::ChangeWindowAttributesAux::new().background_pixmap(pixmap),
        )?;
        let controls_ready = panel.reveal.controls_settled();
        // Invalidate before mapping a moving surface; publish a positive
        // witness only after the settled backing frame has been copied.
        if !controls_ready {
            buffer.publish_controls_ready(conn, panel.window, false)?;
        }
        conn.map_window(panel.window)?;
        conn.copy_area(pixmap, panel.window, panel.gc, 0, 0, 0, 0, width, height)?;
        if controls_ready {
            buffer.publish_controls_ready(conn, panel.window, true)?;
        }
        Ok(())
    }

    fn paint(&mut self, index: usize) -> Result<()> {
        if !self.shown || !self.panels[index].mapped {
            return Ok(());
        }
        let panel = &mut self.panels[index];
        let p = panel.placement;
        if let Some(previous) = &panel.back_buffer
            && (previous.width, previous.height) != (p.width, p.height)
        {
            self.conn.free_pixmap(previous.scene)?;
            if let Some(slide) = previous.slide {
                self.conn.free_pixmap(slide)?;
            }
            panel.back_buffer = None;
        }
        if panel.back_buffer.is_none() {
            let scene = self.conn.generate_id()?;
            self.conn
                .create_pixmap(
                    self.depth,
                    scene,
                    panel.window,
                    p.width as u16,
                    p.height as u16,
                )?
                .check()?;
            panel.back_buffer = Some(X11Buffer {
                scene,
                slide: None,
                width: p.width,
                height: p.height,
                controls_ready: None,
                controls_ready_atom: self
                    .conn
                    .intern_atom(false, b"_JWM_EDGE_CONTROLS_READY")?
                    .reply()?
                    .atom,
            });
        }
        let pixmap = panel.back_buffer.as_ref().unwrap().scene;
        let mut surface = ImageSurface::create(Format::ARgb32, p.width as i32, p.height as i32)?;
        let ctx = Context::new(&surface)?;
        let previous_hits = panel.hits.clone();
        panel.hits.clear();
        self.glass.cache_mut().set_params(GlassParams::clear());
        if self.depth != 32
            && let Some(backdrop) = self.glass.ensure(p.x, p.y, p.width, p.height)
        {
            ctx.set_source_surface(backdrop, 0.0, 0.0)?;
            ctx.paint()?;
        }
        self.glass.cache_mut().set_params(self.frosted_params);
        if panel.reveal.presented()
            && let Some(snapshot) = self.snapshot.as_ref()
        {
            // The non-composited X11 fallback paints an opaque wallpaper.
            // Keep that background anchored while only the capsule moves.
            let (dx, dy) = if self.depth == 32 {
                (0, 0)
            } else {
                panel.reveal.offset(panel.edge, p)
            };
            ctx.translate(f64::from(dx), f64::from(dy));
            let (x, y, w, h) = if panel.edge.is_vertical() {
                (
                    12.0,
                    0.0,
                    f64::from(p.width).max(24.0) - 24.0,
                    f64::from(p.height),
                )
            } else {
                (
                    0.0,
                    0.0,
                    f64::from(p.width),
                    f64::from(p.height).max(24.0) - 12.0,
                )
            };
            rounded(
                &ctx,
                x + 0.5,
                y + 0.5,
                (w - 1.0).max(1.0),
                (h - 1.0).max(1.0),
                self.tokens.map_or(32.0, |tokens| f64::from(tokens.radius)),
            );
            ctx.save()?;
            ctx.clip();
            if self.depth != 32
                && let Some(backdrop) = self.glass.ensure(p.x, p.y, p.width, p.height)
            {
                ctx.set_source_surface(backdrop, -f64::from(dx), -f64::from(dy))?;
                ctx.paint()?;
            }
            painter::set_font(Some(&self.font));
            let dark = snapshot.theme == ThemeMode::Dark;
            material(&ctx, [x, y, w, h], dark, self.tokens)?;
            ctx.restore()?;
            rounded(
                &ctx,
                x + 0.5,
                y + 0.5,
                (w - 1.0).max(1.0),
                (h - 1.0).max(1.0),
                self.tokens.map_or(32.0, |tokens| f64::from(tokens.radius)),
            );
            ctx.set_source_rgba(1.0, 1.0, 1.0, if dark { 0.22 } else { 0.72 });
            ctx.set_line_width(1.0);
            ctx.stroke()?;
            let mut painter = Painter {
                ctx: &ctx,
                panel,
                snapshot,
                tasks: &self.tasks,
                dark,
                tokens: self.tokens,
                agents: self.agents,
            };
            ctx.save()?;
            ctx.rectangle(x, y, w, h);
            ctx.clip();
            painter.draw(x, y, w, h)?;
            ctx.restore()?;
        } else if self.depth != 32 {
            // A 24-bit sensor stays subtle when no compositor is present.
            ctx.set_source_rgb(0.43, 0.70, 0.96);
            ctx.paint()?;
        }
        drop(ctx);
        let controls_changed = previous_hits != panel.hits;
        if controls_changed {
            panel.validate_press();
            let controls: Vec<_> = panel.hits.iter().map(Hit::diagnostic).collect();
            let property = self
                .conn
                .intern_atom(false, b"_JWM_EDGE_CONTROLS")?
                .reply()?
                .atom;
            let utf8 = self.conn.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
            self.conn.change_property8(
                PropMode::REPLACE,
                panel.window,
                property,
                utf8,
                &serde_json::to_vec(&controls)?,
            )?;
        }
        surface.flush();
        // Limit each request to 32 KiB; large high-DPI docks must also work
        // without the BIG-REQUESTS extension.
        let stride = surface.stride() as usize;
        // Include the PutImage request header in the wire budget. Widths
        // such as 90 px otherwise produce 32,784-byte full chunks.
        let rows = ((32_768 - 24) / stride).max(1);
        let bytes = surface.data()?;
        for start in (0..p.height as usize).step_by(rows) {
            let count = rows.min(p.height as usize - start);
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                panel.gc,
                p.width as u16,
                count as u16,
                0,
                start as i16,
                0,
                self.depth,
                &bytes[start * stride..(start + count) * stride],
            )?;
        }
        Self::present(&self.conn, panel, self.depth)?;
        // Changing page or switching windows can replace the task beneath
        // a stationary cursor. Retire its old preview and start a fresh dwell
        // against the newly committed hit map before renewing any leases.
        if controls_changed && panel.edge == BarEdge::Bottom {
            self.update_hover(index, Instant::now());
        }
        let panel = &self.panels[index];
        if self.managed && panel.edge == BarEdge::Bottom && panel.reveal.visible() {
            let items: std::collections::HashMap<_, _> = panel
                .hits
                .iter()
                .filter_map(|hit| {
                    if let Action::Model(UserAction::RestoreWindow {
                        window, geometry, ..
                    }) = hit.action
                    {
                        Some((window, geometry))
                    } else {
                        None
                    }
                })
                .collect();
            let snapshot = self.snapshot.as_ref().unwrap();
            let shelf = (
                snapshot.wm_session_id,
                snapshot.wm_sequence.unwrap_or_default(),
                p,
            );
            if self.reported_shelf == Some(shelf) && self.reported_dock == items {
                return Ok(());
            }
            self.reported_shelf = Some(shelf);
            let mut reports = vec![UserAction::SetDockGeometry {
                window: None,
                wm_session_id: snapshot.wm_session_id,
                minimized_generation: snapshot.wm_sequence.unwrap_or_default(),
                geometry: xbar_core::DockItemGeometry::new(p.x, p.y, p.width, p.height),
            }];
            for (window, geometry) in &items {
                reports.push(UserAction::SetDockGeometry {
                    window: Some(*window),
                    wm_session_id: snapshot.wm_session_id,
                    minimized_generation: snapshot.wm_sequence.unwrap_or_default(),
                    geometry: *geometry,
                });
            }
            for window in self
                .reported_dock
                .keys()
                .filter(|window| !items.contains_key(window))
            {
                reports.push(UserAction::SetDockGeometry {
                    window: Some(*window),
                    wm_session_id: snapshot.wm_session_id,
                    minimized_generation: snapshot.wm_sequence.unwrap_or_default(),
                    geometry: Default::default(),
                });
            }
            self.reported_dock = items;
            for action in reports {
                self.send(Action::Model(action));
            }
        }
        Ok(())
    }
}

fn config_stamp() -> Option<(std::time::SystemTime, u64)> {
    let (path, _) = BarConfig::default_path()?;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

pub(crate) fn preview_delivery(
    desired: Option<Preview>,
    acknowledged: Option<Preview>,
    renewal: bool,
) -> Option<UserAction> {
    if acknowledged != desired {
        if let Some(previous) = acknowledged {
            Some(previous.action(false, false))
        } else {
            desired.map(|next| next.action(true, false))
        }
    } else if renewal {
        acknowledged.map(|current| current.action(true, true))
    } else {
        None
    }
}

/// Inspect the production Cairo scene without a display connection. Native
/// adapters cannot expose X properties, so diagnostics and acceptance fixtures
/// use the same hit allocation that paints their surfaces.
pub fn inspect_controls(state: &ShellState, edge: BarEdge) -> Result<Vec<serde_json::Value>> {
    inspect_controls_with_keyboard(state, edge, false)
}

pub fn inspect_controls_with_keyboard(
    state: &ShellState,
    edge: BarEdge,
    keyboard: bool,
) -> Result<Vec<serde_json::Value>> {
    let config = state.config.clone().unwrap_or_default();
    let placement = panel_geometry(state.output, edge, true, config.trigger_pixels);
    let mut panel = Panel {
        task_offset: 0,
        agents_expanded: false,
        edge,
        window: 0,
        sensor: 0,
        sensor_rect: trigger_geometry(state.output, edge, config.trigger_pixels),
        mapped: true,
        sensor_mapped: false,
        applied_mode: Some(RevealMode::Always),
        gc: 0,
        back_buffer: None,
        reveal: EdgeReveal::new(RevealMode::Always),
        placement,
        hits: Vec::new(),
        hovered: None,
        dock: Default::default(),
        pressed: None,
    };
    let surface = ImageSurface::create(Format::ARgb32, 1, 1)?;
    let ctx = Context::new(&surface)?;
    let (x, y, w, h) = if edge.is_vertical() {
        (
            12.0,
            0.0,
            f64::from(placement.width).max(24.0) - 24.0,
            f64::from(placement.height),
        )
    } else {
        (
            0.0,
            0.0,
            f64::from(placement.width),
            f64::from(placement.height).max(24.0) - 12.0,
        )
    };
    let mut painter = Painter {
        ctx: &ctx,
        panel: &mut panel,
        snapshot: &state.snapshot,
        tasks: state.tasks.as_deref().unwrap_or_default(),
        dark: state.snapshot.theme == ThemeMode::Dark,
        tokens: state.tokens,
        agents: state.agents,
    };
    if keyboard {
        painter.draw_with_keyboard(x, y, w, h, false)?;
    } else {
        painter.draw(x, y, w, h)?;
    }
    Ok(panel
        .hits
        .iter()
        .map(|hit| {
            let mut value = hit.diagnostic();
            if let Some((_, top, length)) = hit.slider {
                value["track"] = serde_json::json!([f64::from(placement.y) + top, length]);
            }
            let [x, y, w, h] = hit.rect;
            value["rect"] =
                serde_json::json!([f64::from(placement.x) + x, f64::from(placement.y) + y, w, h]);
            value
        })
        .collect())
}

#[cfg(test)]
mod lease_tests {
    use super::*;

    #[test]
    fn sidebar_updates_follow_only_their_visible_dependencies() {
        use BarEdge::{Bottom, Left, Right};
        let old = xbar_core::BarModel::default().snapshot();
        let changed = |new: &BarSnapshot| {
            [Left, Right, Bottom].map(|edge| Panel::snapshot_changed(edge, &old, new))
        };
        let mut new = old.clone();
        new.time.push('1');
        assert_eq!(changed(&new), [false; 3]);
        new.tags[0].urgent = !old.tags[0].urgent;
        assert_eq!(changed(&new), [true, false, false]);
        new = old.clone();
        new.audio.muted = !old.audio.muted;
        assert_eq!(changed(&new), [false, true, false]);
        new = old.clone();
        new.wm_sequence = Some(old.wm_sequence.unwrap_or_default() + 1);
        assert_eq!(changed(&new), [false, false, true]);
        new = old.clone();
        new.theme = if old.theme == xbar_core::ThemeMode::Dark {
            xbar_core::ThemeMode::Light
        } else {
            xbar_core::ThemeMode::Dark
        };
        assert_eq!(changed(&new), [true; 3]);
    }

    #[test]
    fn retired_epoch_ack_cannot_block_fresh_owner_and_preview_flag_is_respected() {
        let mut snapshot = xbar_core::BarModel::new(xbar_core::ModelConfig::default())
            .unwrap()
            .snapshot();
        snapshot.wm_session_id = 7;
        snapshot.wm_sequence = Some(3);
        snapshot
            .minimized_windows
            .push(xbar_core::model::MinimizedWindow {
                token: xbar_core::WindowToken(41),
                flags: xbar_core::model::MINIMIZED_WINDOW_FLAG_PREVIEW_AVAILABLE,
                ..Default::default()
            });
        let old = Preview {
            window: xbar_core::WindowToken(41),
            session: 7,
            generation: 2,
            geometry: Default::default(),
        };
        let fresh = Preview {
            generation: 3,
            ..old
        };
        assert!(!old.epoch_current(&snapshot));
        let delivered_old = Some(old).filter(|preview| preview.epoch_current(&snapshot));
        assert_eq!(
            preview_delivery(Some(fresh), delivered_old, false),
            Some(fresh.action(true, false))
        );
        snapshot.minimized_windows[0].flags = 0;
        assert!(!fresh.is_current(&snapshot));
        assert_eq!(
            preview_delivery(None, Some(fresh), false),
            Some(fresh.action(false, false))
        );
        snapshot.wm_session_id += 1;
        assert!(!fresh.epoch_current(&snapshot));
    }

    fn preview(window: u64) -> Preview {
        Preview {
            window: xbar_core::WindowToken(window),
            session: 19,
            generation: 27,
            geometry: xbar_core::DockItemGeometry::new(-1200, 700, 160, 52),
        }
    }
    #[test]
    fn minimized_dwell_survives_motion_but_never_follows_a_replacement() {
        let mut hover = PreviewHover::default();
        let t = Instant::now();
        let at = |ms| t + std::time::Duration::from_millis(ms);
        let a = preview(37);
        assert!(!hover.select(Some(a), t));
        assert!(!hover.select(Some(a), at(235)));
        assert!(!hover.advance(at(239)));
        assert_eq!(hover.deadline(), Some(at(240)));
        assert!(hover.advance(at(240)));
        assert!(!hover.select(Some(a), at(270)));
        assert!(hover.deadline().is_none());
        let b = Preview {
            generation: a.generation + 1,
            ..a
        };
        assert!(hover.select(Some(b), at(300)));
        assert_eq!(
            preview_delivery(hover.active, Some(a), false),
            Some(a.action(false, false))
        );
        assert!(!hover.select(Some(preview(38)), at(530)));
        assert!(!hover.advance(at(540)));
        assert_eq!(hover.deadline(), Some(at(770)));
        assert!(!hover.select(None, at(755)));
        assert!(!hover.advance(at(900)));
        assert!(hover.active.is_none() && hover.deadline().is_none());
    }
    #[test]
    fn fresh_enter_retries_until_acknowledged_then_renews() {
        let wanted = preview(37);
        assert!(matches!(
            preview_delivery(Some(wanted), None, false),
            Some(UserAction::PreviewWindow {
                visible: true,
                renewal: false,
                ..
            })
        ));
        assert!(matches!(
            preview_delivery(Some(wanted), None, true),
            Some(UserAction::PreviewWindow {
                visible: true,
                renewal: false,
                ..
            })
        ));
        assert!(preview_delivery(Some(wanted), Some(wanted), false).is_none());
        assert!(matches!(
            preview_delivery(Some(wanted), Some(wanted), true),
            Some(UserAction::PreviewWindow {
                visible: true,
                renewal: true,
                ..
            })
        ));
    }
    #[test]
    fn delivered_enter_retired_before_ack_receives_compensating_leave() {
        let previous = preview(37);
        let next = preview(38);
        assert!(
            matches!(preview_delivery(None,Some(previous),false),Some(UserAction::PreviewWindow {visible:false,window,..}) if window.get()==37)
        );
        assert!(
            matches!(preview_delivery(Some(next),Some(previous),true),Some(UserAction::PreviewWindow {visible:false,window,..}) if window.get()==37)
        );
        assert!(
            matches!(preview_delivery(Some(next),None,false),Some(UserAction::PreviewWindow {visible:true,renewal:false,window,..}) if window.get()==38)
        );
    }
}
