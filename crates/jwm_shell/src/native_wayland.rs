//! Native wlr-layer-shell adapter. The Cairo scene, hit regions, actions and
//! reveal state are shared with the X11 adapter; only surfaces/input differ.
use anyhow::{Context as _, Result, bail};
use cairo::{Context, Format, ImageSurface};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_region, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use xbar_core::{
    BarEdge, BarPlacement, ControlScroll, ScrollDelta, ScrollPhase, ThemeMode, UserAction,
    components::DockStep,
    config::BarConfig,
    edge_shell::{EdgeReveal, RevealMode, contains_pointer, panel_geometry, trigger_geometry},
    presentation::{NodeId, PointerAction},
};

use crate::edge_shell::{
    Action, Hit, Panel, PanelIdentity, Preview, PreviewHover, ShellState,
    painter::{Painter, material, rounded},
    preview_delivery,
};

struct Shared {
    latest: Option<ShellState>,
    acknowledgements: Vec<UserAction>,
    stopped: bool,
}

pub struct NativeShell {
    shared: Arc<Mutex<Shared>>,
    wake: UnixStream,
    worker: Option<JoinHandle<()>>,
    panels: Vec<PanelIdentity>,
    alive: Arc<AtomicBool>,
}

impl NativeShell {
    pub fn start_managed(
        config: BarConfig,
        state: ShellState,
        scale: f64,
        connector: Option<String>,
        handler: Arc<dyn Fn(Action) + Send + Sync>,
    ) -> Result<Option<Self>> {
        if !config.edge_shell.enabled {
            return Ok(None);
        }
        static NEXT_WORKER: AtomicU64 = AtomicU64::new(1);
        let worker_identity = NEXT_WORKER.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(Mutex::new(Shared {
            latest: Some(state),
            acknowledgements: Vec::new(),
            stopped: false,
        }));
        let alive = Arc::new(AtomicBool::new(true));
        let worker_shared = shared.clone();
        let worker_alive = alive.clone();
        let (wake, mut receiver) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        receiver.set_nonblocking(true)?;
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let bootstrap_deadline = Instant::now() + Duration::from_secs(9);
        let worker = std::thread::Builder::new()
            .name("shell-wayland".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    let initial = worker_shared.lock().unwrap().latest.take().unwrap();
                    let conn = crate::wayland_bootstrap::connect(bootstrap_deadline, &worker_alive)
                        .context("connect native Wayland shell")?;
                    let mut bootstrap = crate::wayland_bootstrap::Deadline::start(
                        &conn,
                        bootstrap_deadline,
                        Arc::clone(&worker_alive),
                    )?;
                    let (globals, mut queue) = registry_queue_init::<Host>(&conn)?;
                    let qh = queue.handle();
                    let compositor = CompositorState::bind(&globals, &qh)?;
                    let shell = LayerShell::bind(&globals, &qh)
                        .context("JWM wlr-layer-shell global missing")?;
                    let shm = Shm::bind(&globals, &qh)?;
                    let viewporter =
                        globals.bind::<wp_viewporter::WpViewporter, _, _>(&qh, 1..=1, ())?;
                    let mut host = Host {
                        registry: RegistryState::new(&globals),
                        outputs: OutputState::new(&globals, &qh),
                        seats: SeatState::new(&globals, &qh),
                        compositor,
                        shm,
                        pool: None,
                        panels: Vec::new(),
                        pointer: None,
                        scroll: NativeScroll {
                            controls: ControlScroll::with_policy(config.presentation.scroll),
                            ..Default::default()
                        },
                        keyboard: None,
                        keyboard_panel: None,
                        keyboard_entered: false,
                        keyboard_focus: None,
                        keyboard_modifiers: 0,
                        bound_output: None,
                        scale: scale.clamp(0.25, 8.0),
                        state: initial,
                        handler,
                        preview: PreviewHover::default(),
                        acknowledged: None,
                        last_preview: Instant::now(),
                        reported_shelf: None,
                        reported_dock: std::collections::HashMap::new(),
                        stopped: false,
                        error: None,
                    };
                    queue.roundtrip(&mut host)?;
                    let candidates: Vec<_> = host.outputs.outputs().collect();
                    let output = candidates
                        .iter()
                        .find(|output| {
                            host.outputs.info(output).is_some_and(|info| {
                                connector
                                    .as_ref()
                                    .is_some_and(|name| info.name.as_ref() == Some(name))
                            })
                        })
                        .or_else(|| (candidates.len() == 1).then(|| &candidates[0]))
                        .context("cannot uniquely bind shell to Wayland output connector")?
                        .clone();
                    host.bound_output = Some(output.clone());
                    host.pool = Some(SlotPool::new(1024 * 1024, &host.shm)?);
                    for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
                        let namespace = format!(
                            "jwm-shell-{}-{}-{}-{}-{}",
                            host.state.snapshot.wm_session_id,
                            host.state.snapshot.monitor.0,
                            edge.as_str(),
                            std::process::id(),
                            worker_identity
                        );
                        let layer = shell.create_layer_surface(
                            &qh,
                            host.compositor.create_surface(&qh),
                            Layer::Top,
                            Some(namespace.clone()),
                            Some(&output),
                        );
                        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
                        let viewport = viewporter.get_viewport(layer.wl_surface(), &qh, ());
                        let sensor = shell.create_layer_surface(
                            &qh,
                            host.compositor.create_surface(&qh),
                            Layer::Top,
                            Some(format!("{namespace}-sensor")),
                            Some(&output),
                        );
                        sensor.set_keyboard_interactivity(KeyboardInteractivity::None);
                        let sensor_viewport = viewporter.get_viewport(sensor.wl_surface(), &qh, ());
                        let placement = panel_geometry(
                            host.state.output,
                            edge,
                            true,
                            config.edge_shell.trigger_pixels,
                        );
                        let scene = Panel {
                            task_offset: 0,
                            agents_expanded: false,
                            edge,
                            window: 0,
                            sensor: 0,
                            sensor_rect: trigger_geometry(
                                host.state.output,
                                edge,
                                config.edge_shell.trigger_pixels,
                            ),
                            mapped: false,
                            sensor_mapped: false,
                            applied_mode: None,
                            gc: 0,
                            back_buffer: None,
                            reveal: EdgeReveal::new(config.edge_shell.mode(edge)),
                            placement,
                            hits: Vec::new(),
                            hovered: None,
                            dock: Default::default(),
                            pressed: None,
                        };
                        host.panels.push(NativePanel {
                            scene,
                            layer,
                            sensor,
                            viewport,
                            sensor_viewport,
                            configured: false,
                            sensor_configured: false,
                            namespace,
                            pointer_inside: false,
                            pointer_position: None,
                            presented_offset: (0, 0),
                            view: None,
                            presented: false,
                            pointer_down: false,
                            sensor_inside: false,
                            dirty: true,
                            buffers: Vec::new(),
                            sensor_buffers: Vec::new(),
                            sensor_size: None,
                            input_regions: None,
                            buffer_pressure: false,
                        });
                    }
                    host.configure_surfaces(&qh)?;
                    queue.roundtrip(&mut host)?;
                    host.draw(&qh)?;
                    conn.flush()?;
                    // Native object IDs are local to this Wayland connection. Use
                    // the compositor's namespace inventory to register its actual
                    // backend-neutral WindowId, never a guessed wl_proxy ID.
                    let deadline =
                        (Instant::now() + Duration::from_secs(5)).min(bootstrap_deadline);
                    let identities = loop {
                        let inventory =
                            crate::ipc::request("get_windows", serde_json::Value::Null)?;
                        let rows = inventory.as_array().context("invalid window inventory")?;
                        let ids: Vec<_> = host
                            .panels
                            .iter()
                            .filter_map(|panel| {
                                rows.iter()
                                    .find(|row| {
                                        row.get("name").and_then(|name| name.as_str())
                                            == Some(panel.namespace.as_str())
                                    })
                                    .and_then(|row| row.get("id").and_then(|id| id.as_u64()))
                                    .map(|window| PanelIdentity {
                                        output: host.state.snapshot.monitor.0,
                                        role: panel.scene.edge,
                                        window,
                                    })
                            })
                            .collect();
                        if ids.len() == 3 {
                            break ids;
                        }
                        if Instant::now() >= deadline {
                            bail!("native layer surfaces did not enter JWM inventory");
                        }
                        queue.dispatch_pending(&mut host)?;
                        conn.flush()?;
                        std::thread::sleep(Duration::from_millis(20));
                    };
                    bootstrap.finish();
                    let _ = ready_tx.send(Ok::<_, String>(identities));
                    loop {
                        queue.dispatch_pending(&mut host)?;
                        {
                            let mut shared = worker_shared.lock().unwrap();
                            if shared.stopped || host.stopped {
                                break;
                            }
                            for action in shared.acknowledgements.drain(..) {
                                host.acknowledge(action);
                            }
                            if let Some(state) = shared.latest.take() {
                                drop(shared);
                                host.update(state, &qh)?;
                            }
                        }
                        if let Some(error) = host.error.take() {
                            bail!("native shell: {error}");
                        }
                        host.timers(&qh)?;
                        conn.flush()?;
                        if let Some(read) = queue.prepare_read() {
                            let mut fds = [
                                libc::pollfd {
                                    fd: read.connection_fd().as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                                libc::pollfd {
                                    fd: receiver.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            ];
                            let timeout = host.poll_timeout();
                            let result = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
                            if result < 0
                                && std::io::Error::last_os_error().kind()
                                    != std::io::ErrorKind::Interrupted
                            {
                                return Err(std::io::Error::last_os_error().into());
                            }
                            if fds[0].revents & libc::POLLIN != 0 {
                                read.read()?;
                            } else {
                                drop(read);
                            }
                            let mut bytes = [0; 64];
                            while receiver.read(&mut bytes).is_ok_and(|read| read > 0) {}
                        }
                    }
                    host.set_preview(None);
                    host.withdraw_geometry();
                    conn.flush()?;
                    Ok(())
                })();
                if let Err(error) = result {
                    let _ = ready_tx.send(Err(format!("{error:#}")));
                    log::error!("native shell worker stopped: {error:#}");
                }
                worker_alive.store(false, Ordering::Release);
            })?;
        let mut host = Self {
            shared,
            wake,
            worker: Some(worker),
            panels: Vec::new(),
            alive,
        };
        let panels = ready_rx
            .recv_timeout(Duration::from_secs(10))?
            .map_err(anyhow::Error::msg)?;
        host.panels = panels;
        Ok(Some(host))
    }

    pub fn update_managed(&mut self, state: ShellState) {
        self.shared.lock().unwrap().latest = Some(state);
        let _ = self.wake.write(&[1]);
    }
    pub fn acknowledge(&mut self, action: UserAction) {
        let mut shared = self.shared.lock().unwrap();
        if shared.acknowledgements.len() < 64 {
            shared.acknowledgements.push(action);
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
impl Drop for NativeShell {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.shared.lock().unwrap().stopped = true;
        let _ = self.wake.write(&[1]);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Leave a transparent strip beside the artwork. Sliding the viewport across
/// this backing buffer lets the compositor translate a stationary scene
/// without rasterizing text or allocating new SHM frames on animation ticks.
#[derive(Clone, Copy)]
struct SlideView {
    width: u32,
    height: u32,
    edge: BarEdge,
}

impl SlideView {
    fn extent(self) -> (u32, u32) {
        if self.edge.is_vertical() {
            (self.width * 2, self.height)
        } else {
            (self.width, self.height * 2)
        }
    }

    fn origin(self) -> (i32, i32) {
        match self.edge {
            BarEdge::Right => (self.width as i32, 0),
            BarEdge::Bottom => (0, self.height as i32),
            _ => (0, 0),
        }
    }

    fn source(self, (dx, dy): (i32, i32)) -> (i32, i32) {
        let (x, y) = self.origin();
        (x - dx, y - dy)
    }

    fn apply(self, viewport: &wp_viewport::WpViewport, offset: (i32, i32)) {
        let (x, y) = self.source(offset);
        viewport.set_source(
            f64::from(x),
            f64::from(y),
            f64::from(self.width),
            f64::from(self.height),
        );
    }
}

struct NativePanel {
    scene: Panel,
    layer: LayerSurface,
    sensor: LayerSurface,
    viewport: wp_viewport::WpViewport,
    sensor_viewport: wp_viewport::WpViewport,
    configured: bool,
    sensor_configured: bool,
    namespace: String,
    pointer_inside: bool,
    pointer_position: Option<(f64, f64)>,
    // Input always follows the last successfully committed buffer. Under
    // buffer pressure, the reveal clock may lead the displayed content.
    presented_offset: (i32, i32),
    view: Option<SlideView>,
    presented: bool,
    pointer_down: bool,
    sensor_inside: bool,
    dirty: bool,
    buffers: Vec<Buffer>,
    sensor_buffers: Vec<Buffer>,
    sensor_size: Option<(u32, u32)>,
    // None until the first explicit region commit (default input is infinite).
    input_regions: Option<[Option<BarPlacement>; 2]>,
    buffer_pressure: bool,
}
impl NativePanel {
    fn contains_pointer(
        &self,
        output: xbar_core::MonitorGeometry,
        scale: f64,
        position: (f64, f64),
    ) -> bool {
        let rect = input_rect(output, self.scene.placement, self.scene.edge, scale);
        contains_pointer(rect, position.0.floor() as i32, position.1.floor() as i32)
    }

    fn cancel_press(&mut self) {
        self.pointer_down = false;
        self.scene.pressed = None;
    }

    fn reset_pointer(&mut self, now: Instant) {
        self.cancel_press();
        self.scene.hovered = None;
        self.scene.dock.pointer(None, now);
        self.pointer_inside = false;
        self.sensor_inside = false;
        self.pointer_position = None;
    }

    fn commit_view(&mut self, output: xbar_core::MonitorGeometry, view: SlideView) {
        let p = self.scene.placement;
        let offset = self.scene.reveal.offset(self.scene.edge, p);
        view.apply(&self.viewport, offset);
        self.layer.wl_surface().damage(0, 0, i32::MAX, i32::MAX);
        self.layer.commit();
        let (x, y) = content_offset(output, p, self.scene.edge);
        self.presented_offset = (x + offset.0, y + offset.1);
        self.view = Some(view);
    }

    fn update_hover(
        &mut self,
        now: Instant,
        buttons_held: bool,
        tokens: Option<xbar_core::shell_palette::SemanticTokens>,
    ) -> Option<Option<Preview>> {
        if !self.pointer_inside || self.pointer_down || buttons_held {
            return None;
        }
        let (x, y) = presented_point(self.pointer_position?, self.presented_offset);
        let interactive = self.presented && self.scene.reveal.visible();
        let previous = self.scene.hovered;
        self.scene.hovered = if interactive {
            self.scene.hover_index(x, y, tokens)
        } else {
            None
        };
        if self.scene.edge == BarEdge::Bottom {
            self.scene.dock.pointer(interactive.then_some((x, y)), now);
        }
        self.dirty |= previous != self.scene.hovered;
        Some(self.scene.hover_preview())
    }
}

struct Host {
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    compositor: CompositorState,
    shm: Shm,
    pool: Option<SlotPool>,
    panels: Vec<NativePanel>,
    pointer: Option<wl_pointer::WlPointer>,
    scroll: NativeScroll,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keyboard_panel: Option<usize>,
    // A request and a compositor focus grant are separate events.
    keyboard_entered: bool,
    keyboard_focus: Option<Hit>,
    keyboard_modifiers: u32,
    bound_output: Option<wl_output::WlOutput>,
    scale: f64,
    state: ShellState,
    handler: Arc<dyn Fn(Action) + Send + Sync>,
    preview: PreviewHover,
    acknowledged: Option<Preview>,
    last_preview: Instant,
    reported_shelf: Option<(u64, u64, BarPlacement)>,
    reported_dock: std::collections::HashMap<xbar_core::WindowToken, xbar_core::DockItemGeometry>,
    stopped: bool,
    error: Option<String>,
}
impl Host {
    fn send(&self, action: Action) {
        (self.handler)(Action::Bound {
            session: self.state.snapshot.wm_session_id,
            generation: self.state.snapshot.wm_sequence.unwrap_or_default(),
            action: Box::new(action),
        });
    }
    fn config(&self) -> xbar_core::edge_shell::EdgeShellConfig {
        self.state.config.clone().unwrap_or_default()
    }
    fn shown(&self) -> bool {
        self.state.visible.unwrap_or(true) && self.config().enabled
    }
    fn logical(&self, physical: u32) -> u32 {
        (f64::from(physical) / self.scale).round().max(1.0) as u32
    }
    fn configure_surfaces(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let config = self.config();
        let shown = self.shown();
        if !shown || config.mode(BarEdge::Bottom) == RevealMode::Disabled {
            self.set_preview(None);
        }
        if !shown
            || self.keyboard_panel.is_some_and(|index| {
                config.mode(self.panels[index].scene.edge) == RevealMode::Disabled
            })
        {
            self.leave_keyboard(false);
        }
        let motion_ms = Panel::motion_ms(self.state.tokens);
        for index in 0..self.panels.len() {
            let edge = self.panels[index].scene.edge;
            let p = panel_geometry(self.state.output, edge, true, config.trigger_pixels);
            let sensor_rect = trigger_geometry(self.state.output, edge, config.trigger_pixels);
            let (w, h) = surface_extent(self.state.output, p, edge);
            let (sw, sh) = surface_extent(self.state.output, sensor_rect, edge);
            let (lw, lh, lsw, lsh) = (
                self.logical(w),
                self.logical(h),
                self.logical(sw),
                self.logical(sh),
            );
            let cross = self.logical(if edge.is_vertical() {
                p.width
            } else {
                p.height
            }) as i32;
            let panel = &mut self.panels[index];
            let mode = config.mode(edge);
            if panel.scene.applied_mode != Some(mode) {
                panel
                    .scene
                    .reveal
                    .set_mode(mode, panel.pointer_inside || panel.sensor_inside);
                panel.scene.applied_mode = Some(mode);
            }
            if panel.scene.placement != p || motion_ms == 0 {
                panel.scene.reveal.settle();
            }
            if !shown || mode == RevealMode::Disabled {
                // Retire stale pixels even if both SHM slots are busy. Moving
                // to the transparent strip keeps the layer identity intact.
                if panel.presented
                    && let Some(view) = panel.view
                {
                    let hidden = EdgeReveal::new(RevealMode::Disabled);
                    view.apply(&panel.viewport, hidden.offset(edge, panel.scene.placement));
                    panel.layer.wl_surface().damage(0, 0, i32::MAX, i32::MAX);
                }
                panel.scene.reveal.set_mode(mode, false);
                panel.reset_pointer(Instant::now());
                panel.scene.hits.clear();
                panel.presented = false;
            }
            panel.scene.placement = p;
            panel.scene.sensor_rect = sensor_rect;
            let anchor = match edge {
                BarEdge::Left => Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM,
                BarEdge::Right => Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM,
                _ => Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            };
            panel.layer.set_anchor(anchor);
            panel.sensor.set_anchor(anchor);
            panel.layer.set_size(
                if edge.is_vertical() { lw } else { 0 },
                if edge.is_vertical() { 0 } else { lh },
            );
            panel.sensor.set_size(
                if edge.is_vertical() { lsw } else { 0 },
                if edge.is_vertical() { 0 } else { lsh },
            );
            let pinned = shown && mode == RevealMode::Always;
            panel
                .layer
                .set_exclusive_zone(if pinned { cross } else { -1 });
            // Overlay inputs must use the actual output edge, independent of
            // any pinned sibling's exclusive rectangle.
            panel.sensor.set_exclusive_zone(-1);
            // Positive exclusive layers are arranged left/right/bottom. Undo
            // the side strips when stretching the bottom surface, retaining
            // the shared scene's exact physical desktop origin.
            let left = if pinned
                && edge == BarEdge::Bottom
                && config.mode(BarEdge::Left) == RevealMode::Always
            {
                (f64::from(
                    panel_geometry(
                        self.state.output,
                        BarEdge::Left,
                        true,
                        config.trigger_pixels,
                    )
                    .width,
                ) / self.scale)
                    .round() as i32
            } else {
                0
            };
            let right = if pinned
                && edge == BarEdge::Bottom
                && config.mode(BarEdge::Right) == RevealMode::Always
            {
                (f64::from(
                    panel_geometry(
                        self.state.output,
                        BarEdge::Right,
                        true,
                        config.trigger_pixels,
                    )
                    .width,
                ) / self.scale)
                    .round() as i32
            } else {
                0
            };
            panel.layer.set_margin(0, -right, 0, -left);
            panel.sensor.set_margin(0, 0, 0, 0);
            panel.viewport.set_destination(lw as i32, lh as i32);
            panel
                .sensor_viewport
                .set_destination(lsw as i32, lsh as i32);
            panel.layer.commit();
            panel.sensor.commit();
            panel.dirty = true;
        }
        self.update_input(qh)?;
        Ok(())
    }
    fn update_input(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let shown = self.shown();
        let config = self.config();
        for panel in &mut self.panels {
            let edge = panel.scene.edge;
            let rect = |p| input_rect(self.state.output, p, edge, self.scale);
            let mode = config.mode(edge);
            let sensor_active = shown
                && mode != RevealMode::Disabled
                && (mode == RevealMode::Hover || !panel.scene.reveal.visible());
            let regions = [
                (shown && panel.presented).then(|| rect(panel.scene.placement)),
                sensor_active.then(|| rect(panel.scene.sensor_rect)),
            ];
            for (i, layer) in [&panel.layer, &panel.sensor].into_iter().enumerate() {
                if panel.input_regions.is_some_and(|old| old[i] == regions[i]) {
                    continue;
                }
                let region = self.compositor.wl_compositor().create_region(qh, ());
                if let Some(r) = regions[i] {
                    region.add(r.x, r.y, r.width as i32, r.height as i32);
                }
                layer.wl_surface().set_input_region(Some(&region));
                region.destroy();
                layer.commit();
            }
            panel.input_regions = Some(regions);
        }
        Ok(())
    }
    fn update(&mut self, state: ShellState, qh: &QueueHandle<Self>) -> Result<()> {
        let new_session = self.state.snapshot.wm_session_id != state.snapshot.wm_session_id;
        let new_generation = self.state.snapshot.wm_sequence != state.snapshot.wm_sequence;
        if new_session || new_generation {
            self.set_preview(None);
            self.acknowledged = None;
            self.reported_shelf = None;
            self.reported_dock.clear();
            for panel in &mut self.panels {
                panel.scene.invalidate_projection_press(new_session);
                // Keep the implicit grab until release even if its action expired.
                // Hover and reveal timers must wait for the physical release.
                if new_session {
                    panel.pointer_down = false;
                }
                if new_session || panel.scene.edge == BarEdge::Bottom {
                    panel.scene.hovered = None;
                }
            }
        }
        let reconfigure = self.state.output != state.output
            || self.state.visible != state.visible
            || self.state.config != state.config;
        let style_changed = self.state.tokens != state.tokens || self.state.font != state.font;
        let tasks_changed = self.state.tasks != state.tasks;
        let agents_changed = self.state.agents != state.agents;
        for panel in &mut self.panels {
            let edge = panel.scene.edge;
            if style_changed && Panel::motion_ms(state.tokens) == 0 {
                panel.scene.reveal.settle();
            }
            // A hidden panel draws the latest snapshot on its first frame.
            // Still retire an outgoing surface when motion is disabled.
            if panel.presented || panel.scene.reveal.presented() {
                panel.dirty |= style_changed
                    || (tasks_changed && edge == BarEdge::Bottom)
                    || (agents_changed && edge.is_vertical())
                    || Panel::snapshot_changed(edge, &self.state.snapshot, &state.snapshot);
            }
        }
        self.state = state;
        if reconfigure {
            self.configure_surfaces(qh)?;
        }
        self.draw(qh)
    }
    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let shown = self.shown();
        crate::edge_shell::painter::set_font(self.state.font.as_deref());
        let output = self.state.output;
        let snapshot = &self.state.snapshot;
        let tasks = self.state.tasks.as_deref().unwrap_or_default();
        let mut next_hover = None;
        let mut input_changed = false;
        let mut lost_focus = false;
        let keyboard_available = self.keyboard.is_some();
        let keyboard_edge = self
            .keyboard_panel
            .and_then(|index| self.panels.get(index))
            .map(|panel| panel.scene.edge);
        for panel in &mut self.panels {
            if !panel.configured || !panel.dirty {
                continue;
            }
            let p = panel.scene.placement;
            let (width, height) = surface_extent(output, p, panel.scene.edge);
            let view = SlideView {
                width,
                height,
                edge: panel.scene.edge,
            };
            let (width, height) = view.extent();
            let pool = self
                .pool
                .as_mut()
                .context("native shell buffer pool not initialized")?;
            let Some(buffer_index) = reusable_buffer(pool, &mut panel.buffers, width, height)?
            else {
                // The compositor has not released either frame. Keep the latest
                // coalesced scene dirty rather than growing shared memory.
                if cfg!(debug_assertions) && !panel.buffer_pressure {
                    log::info!(
                        "native {:?} framebuffer pressure at generation {:?}",
                        panel.scene.edge,
                        snapshot.wm_sequence
                    );
                }
                panel.buffer_pressure = true;
                continue;
            };
            if cfg!(debug_assertions) && panel.buffer_pressure {
                log::info!(
                    "native {:?} framebuffer pressure recovered at generation {:?}",
                    panel.scene.edge,
                    snapshot.wm_sequence
                );
            }
            panel.buffer_pressure = false;
            let mut surface = ImageSurface::create(Format::ARgb32, width as i32, height as i32)?;
            let ctx = Context::new(&surface)?;
            let presented = shown && panel.scene.reveal.presented();
            let (dx, dy) = content_offset(output, p, panel.scene.edge);
            if presented {
                let (ox, oy) = view.origin();
                ctx.translate(f64::from(dx + ox), f64::from(dy + oy));
                let (x, y, w, h) = if panel.scene.edge.is_vertical() {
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
                let dark = snapshot.theme == ThemeMode::Dark;
                rounded(
                    &ctx,
                    x + 0.5,
                    y + 0.5,
                    (w - 1.0).max(1.0),
                    (h - 1.0).max(1.0),
                    self.state
                        .tokens
                        .map_or(32.0, |tokens| f64::from(tokens.radius)),
                );
                ctx.save()?;
                ctx.clip();
                material(&ctx, [x, y, w, h], dark, self.state.tokens)?;
                ctx.restore()?;
                rounded(
                    &ctx,
                    x + 0.5,
                    y + 0.5,
                    (w - 1.0).max(1.0),
                    (h - 1.0).max(1.0),
                    self.state
                        .tokens
                        .map_or(32.0, |tokens| f64::from(tokens.radius)),
                );
                ctx.set_source_rgba(1.0, 1.0, 1.0, if dark { 0.22 } else { 0.72 });
                ctx.set_line_width(1.0);
                ctx.stroke()?;
                let focus = self
                    .keyboard_focus
                    .as_ref()
                    .filter(|_| keyboard_edge == Some(panel.scene.edge));
                let unique_before = focus
                    .is_some_and(|hit| unique_keyboard_target(&panel.scene.hits, hit).is_some());
                panel.scene.hits.clear();
                let mut painter = Painter {
                    ctx: &ctx,
                    panel: &mut panel.scene,
                    snapshot,
                    tasks,
                    dark,
                    tokens: self.state.tokens,
                    agents: self.state.agents,
                };
                ctx.save()?;
                ctx.rectangle(x, y, w, h);
                ctx.clip();
                if keyboard_available {
                    painter.draw_with_keyboard(
                        x,
                        y,
                        w,
                        h,
                        keyboard_edge == Some(painter.panel.edge),
                    )?;
                } else {
                    painter.draw(x, y, w, h)?;
                }
                let focused = focus.and_then(|focus| {
                    let hits = &painter.panel.hits;
                    if unique_before && let Some(hit) = unique_keyboard_target(hits, focus) {
                        return Some(hit);
                    }
                    hits.iter().find(|hit| hit.same_control(focus))
                });
                if let Some(hit) = focused {
                    self.keyboard_focus = Some(hit.clone());
                    let [fx, fy, fw, fh] = hit.rect;
                    rounded(
                        &ctx,
                        fx + 1.5,
                        fy + 1.5,
                        (fw - 3.0).max(1.0),
                        (fh - 3.0).max(1.0),
                        8.0,
                    );
                    let focus = self
                        .state
                        .tokens
                        .map_or([0.12, 0.55, 1.0, 1.0], |tokens| tokens.focus);
                    ctx.set_source_rgba(
                        f64::from(focus[0]),
                        f64::from(focus[1]),
                        f64::from(focus[2]),
                        f64::from(focus[3]),
                    );
                    ctx.set_line_width(3.0);
                    ctx.stroke()?;
                } else if keyboard_edge == Some(painter.panel.edge) {
                    lost_focus = true;
                }
                ctx.restore()?;
            } else {
                panel.scene.hits.clear();
            }
            drop(ctx);
            surface.flush();
            let data = surface.data()?;
            let buffer = &panel.buffers[buffer_index];
            let canvas = pool
                .canvas(buffer)
                .context("native buffer became busy while drawing")?;
            canvas.copy_from_slice(&data);
            buffer.attach_to(panel.layer.wl_surface())?;
            panel
                .layer
                .wl_surface()
                .damage_buffer(0, 0, width as i32, height as i32);
            panel.commit_view(output, view);
            panel.scene.validate_press();
            input_changed |= panel.presented != presented;
            panel.presented = presented;
            if panel.sensor_configured {
                let (sw, sh) = surface_extent(output, panel.scene.sensor_rect, panel.scene.edge);
                // A transparent sensor keeps its committed content until resized.
                // Updating the painted panel does not require another SHM upload.
                if panel.sensor_size != Some((sw, sh))
                    && let Some(index) = reusable_buffer(pool, &mut panel.sensor_buffers, sw, sh)?
                {
                    let buffer = &panel.sensor_buffers[index];
                    if let Some(canvas) = pool.canvas(buffer) {
                        canvas.fill(0);
                        buffer.attach_to(panel.sensor.wl_surface())?;
                        panel
                            .sensor
                            .wl_surface()
                            .damage_buffer(0, 0, sw as i32, sh as i32);
                        panel.sensor.commit();
                        panel.sensor_size = Some((sw, sh));
                    }
                }
            }
            panel.dirty = false;
            if let Some(preview) = panel.update_hover(
                Instant::now(),
                !self.scroll.buttons.is_empty(),
                self.state.tokens,
            ) {
                next_hover = Some(preview);
            }
        }
        if lost_focus {
            self.leave_keyboard(false);
        }
        if let Some(preview) = next_hover {
            self.set_preview(preview);
        }
        if input_changed {
            self.update_input(qh)?;
        }
        self.report_geometry();
        Ok(())
    }
    fn withdraw_geometry(&mut self) {
        if self.reported_shelf.take().is_none() && self.reported_dock.is_empty() {
            return;
        }
        let session = self.state.snapshot.wm_session_id;
        let generation = self.state.snapshot.wm_sequence.unwrap_or_default();
        let windows: Vec<_> = self
            .reported_dock
            .drain()
            .map(|(window, _)| Some(window))
            .chain(std::iter::once(None))
            .collect();
        for window in windows {
            self.send(Action::Model(UserAction::SetDockGeometry {
                window,
                wm_session_id: session,
                minimized_generation: generation,
                geometry: Default::default(),
            }));
        }
    }

    fn report_geometry(&mut self) {
        let Some(panel) = self
            .panels
            .iter()
            .find(|panel| panel.scene.edge == BarEdge::Bottom)
        else {
            return;
        };
        if !self.shown() || !panel.scene.reveal.visible() {
            self.withdraw_geometry();
            return;
        }
        let placement = panel.scene.placement;
        let items: std::collections::HashMap<_, _> = panel
            .scene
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
        let session = self.state.snapshot.wm_session_id;
        let generation = self.state.snapshot.wm_sequence.unwrap_or_default();
        let shelf = (session, generation, placement);
        if self.reported_shelf == Some(shelf) && self.reported_dock == items {
            return;
        }
        self.reported_shelf = Some(shelf);
        self.send(Action::Model(UserAction::SetDockGeometry {
            window: None,
            wm_session_id: session,
            minimized_generation: generation,
            geometry: xbar_core::DockItemGeometry::new(
                placement.x,
                placement.y,
                placement.width,
                placement.height,
            ),
        }));
        for (window, geometry) in &items {
            self.send(Action::Model(UserAction::SetDockGeometry {
                window: Some(*window),
                wm_session_id: session,
                minimized_generation: generation,
                geometry: *geometry,
            }));
        }
        for window in self
            .reported_dock
            .keys()
            .filter(|window| !items.contains_key(window))
        {
            self.send(Action::Model(UserAction::SetDockGeometry {
                window: Some(*window),
                wm_session_id: session,
                minimized_generation: generation,
                geometry: Default::default(),
            }));
        }
        self.reported_dock = items;
    }

    fn poll_timeout(&self) -> i32 {
        let reveal = self
            .panels
            .iter()
            .enumerate()
            .filter(|(index, panel)| self.keyboard_panel != Some(*index) && !panel.pointer_down)
            .filter(|(_, panel)| !panel.buffer_pressure)
            .flat_map(|(_, panel)| {
                panel
                    .scene
                    .reveal
                    .deadline()
                    .into_iter()
                    .chain(panel.scene.reveal.frame_deadline())
            })
            .min();
        let preview = if self.preview.active != self.acknowledged {
            Some(self.last_preview + Duration::from_millis(100))
        } else if self.preview.active.is_some() {
            Some(self.last_preview + Duration::from_millis(250))
        } else {
            None
        };
        reveal
            .into_iter()
            .chain(preview)
            .chain(self.preview.deadline())
            .chain(
                self.panels
                    .iter()
                    .filter(|p| !p.buffer_pressure)
                    .filter_map(|p| p.scene.dock.deadline()),
            )
            .chain(
                self.panels
                    .iter()
                    .any(|p| p.dirty && p.configured && !p.buffer_pressure)
                    .then(|| Instant::now() + Duration::from_millis(16)),
            )
            .min()
            .map_or(-1, crate::edge_shell::poll_millis)
    }

    fn timers(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let now = Instant::now();
        let motion_ms = Panel::motion_ms(self.state.tokens);
        let mut next_hover = None;
        for (index, panel) in self.panels.iter_mut().enumerate() {
            if self.keyboard_panel != Some(index)
                && !panel.pointer_down
                && !panel.buffer_pressure
                && panel.scene.reveal.tick_animated(now, motion_ms)
            {
                if !panel.dirty
                    && panel.presented
                    && panel.scene.reveal.presented()
                    && let Some(view) = panel.view
                {
                    panel.commit_view(self.state.output, view);
                    if let Some(preview) =
                        panel.update_hover(now, !self.scroll.buttons.is_empty(), self.state.tokens)
                    {
                        next_hover = Some(preview);
                    }
                } else {
                    // First/last frames also update the input region and hit map.
                    panel.dirty = true;
                }
            }
        }
        if let Some(preview) = next_hover {
            self.set_preview(preview);
        }
        let shown = self.shown() && self.keyboard_panel.is_none();
        if let Some(panel) = self
            .panels
            .iter_mut()
            .find(|p| p.scene.edge == BarEdge::Bottom)
        {
            let scene = &mut panel.scene;
            let (paint, action) = if shown && scene.reveal.visible() {
                scene
                    .dock
                    .advance(now, self.state.tokens, scene.placement, &scene.hits, true)
            } else {
                (false, scene.dock.reset())
            };
            panel.dirty |= paint;
            if let Some(action) = action {
                self.send(action);
            }
        }
        if self.preview.advance(now) {
            self.send_preview(false);
        } else if self.last_preview.elapsed() >= Duration::from_millis(100) {
            self.send_preview(self.last_preview.elapsed() >= Duration::from_millis(250));
        }
        self.draw(qh)
    }
    fn set_preview(&mut self, preview: Option<Preview>) {
        let preview = preview.filter(|preview| {
            self.keyboard_panel.is_none() && preview.is_current(&self.state.snapshot)
        });
        if self.preview.select(preview, Instant::now()) {
            self.send_preview(false);
        }
    }
    fn send_preview(&mut self, renewal: bool) {
        self.preview.active = self
            .preview
            .active
            .filter(|preview| preview.is_current(&self.state.snapshot));
        self.acknowledged = self
            .acknowledged
            .filter(|preview| preview.epoch_current(&self.state.snapshot));
        if let Some(action) = preview_delivery(self.preview.active, self.acknowledged, renewal) {
            self.send(Action::Model(action));
            self.last_preview = Instant::now();
        }
    }
    fn acknowledge(&mut self, action: UserAction) {
        if let UserAction::PreviewWindow { visible, .. } = action {
            let preview = Preview::from_action(action);
            if !preview.is_some_and(|preview| preview.epoch_current(&self.state.snapshot)) {
                return;
            }
            if visible {
                self.acknowledged = preview;
            } else if self.acknowledged == preview {
                self.acknowledged = None;
            }
            self.send_preview(false);
        }
    }

    fn enter_keyboard(&mut self, index: usize) {
        if self.keyboard.is_none() {
            return;
        }
        if self.keyboard_panel == Some(index) {
            self.leave_keyboard(false);
            return;
        }
        self.leave_keyboard(false);
        self.keyboard_panel = Some(index);
        let panel = &mut self.panels[index];
        panel.scene.reveal.settle();
        self.keyboard_focus = panel
            .scene
            .hits
            .iter()
            .find(|hit| hit.enabled && hit.action != Action::KeyboardMode)
            .cloned();
        // Exclusive is requested only after the explicit keyboard control.
        panel
            .layer
            .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        panel.layer.commit();
        panel.dirty = true;
        self.set_preview(None);
    }

    fn leave_keyboard(&mut self, dismiss: bool) {
        if let Some(index) = self.keyboard_panel.take()
            && let Some(panel) = self.panels.get_mut(index)
        {
            panel
                .layer
                .set_keyboard_interactivity(KeyboardInteractivity::None);
            panel.layer.commit();
            if dismiss {
                panel
                    .scene
                    .reveal
                    .dismiss_with_pointer(panel.pointer_inside || panel.sensor_inside);
            }
            panel.scene.hovered = None;
            panel.scene.pressed = None;
            panel.dirty = true;
        }
        self.keyboard_entered = false;
        self.keyboard_focus = None;
        self.keyboard_modifiers = 0;
    }

    fn browse_tasks(&mut self, index: usize, step: DockStep) {
        let count = self.state.tasks.as_ref().map_or(0, Vec::len);
        let panel = &mut self.panels[index];
        if !panel.scene.browse_tasks(count, step) {
            return;
        }
        panel.dirty = true;
        let leave = panel.scene.dock.reset();
        self.set_preview(None);
        if let Some(action) = leave {
            self.send(action);
        }
    }

    fn keyboard_key(&mut self, key: u32) {
        let Some(index) = self.keyboard_panel else {
            return;
        };
        if key == evdev::ESC {
            self.leave_keyboard(true);
            return;
        }
        let scene = &self.panels[index].scene;
        if scene.edge == BarEdge::Left
            && let Some(action) = workspace_key(&self.state.snapshot, key, self.keyboard_modifiers)
        {
            self.leave_keyboard(false);
            self.send(Action::Model(action));
            return;
        }
        let hits = &scene.hits;
        let Some(step) = self
            .keyboard_focus
            .as_ref()
            .and_then(|focus| keyboard_step(hits, focus, key, scene.edge, self.keyboard_modifiers))
        else {
            // A disappearing/replaced control must never activate its successor.
            self.leave_keyboard(false);
            return;
        };
        match step {
            KeyboardStep::Ignore => {}
            KeyboardStep::Focus(next) => {
                self.keyboard_focus = Some(hits[next].clone());
                self.panels[index].dirty = true;
            }
            KeyboardStep::Adjust(action) => self.send(Action::Model(action)),
            KeyboardStep::Activate(action) => match action {
                Action::HidePanel => self.leave_keyboard(true),
                Action::KeyboardMode => self.leave_keyboard(false),
                Action::ToggleAgents => {
                    self.panels[index].scene.agents_expanded =
                        !self.panels[index].scene.agents_expanded;
                    self.panels[index].dirty = true;
                }
                Action::CycleTasks => self.browse_tasks(index, DockStep::Page),
                action => {
                    self.leave_keyboard(false);
                    self.send(action);
                }
            },
        }
    }

    fn clear_panel_hover(&mut self, index: usize, now: Instant) {
        let panel = &mut self.panels[index];
        self.scroll.controls.hover(None, panel.scene.edge, now);
        panel.pointer_inside = false;
        panel.pointer_position = None;
        panel.scene.dock.pointer(None, now);
        panel.scene.hovered = None;
        panel.dirty = true;
        self.set_preview(None);
    }

    fn input(&mut self, event: &PointerEvent) -> Result<()> {
        let Some((index, sensor)) = self.panels.iter().enumerate().find_map(|(index, panel)| {
            if &event.surface == panel.layer.wl_surface() {
                Some((index, false))
            } else if &event.surface == panel.sensor.wl_surface() {
                Some((index, true))
            } else {
                None
            }
        }) else {
            return Ok(());
        };
        let now = Instant::now();
        self.scroll.observe_buttons(&event.kind, now);
        let config = self.config();
        if !self.shown() || config.mode(self.panels[index].scene.edge) == RevealMode::Disabled {
            self.panels[index].cancel_press();
            return Ok(());
        }
        let position = (event.position.0 * self.scale, event.position.1 * self.scale);
        let (x, y) = presented_point(position, self.panels[index].presented_offset);
        let interactive =
            !sensor && self.panels[index].presented && self.panels[index].scene.reveal.visible();
        if sensor
            && matches!(
                event.kind,
                PointerEventKind::Press { .. } | PointerEventKind::Axis { .. }
            )
        {
            // A drag or scroll is not a request to reveal a hidden panel.
            // Wait for a new crossing, including after inertial scrolling.
            let reveal = &mut self.panels[index].scene.reveal;
            if !reveal.presented() {
                reveal.leave(now, &config);
            }
        }
        match event.kind {
            PointerEventKind::Enter { .. } => {
                let panel = &mut self.panels[index];
                if sensor {
                    panel.sensor_inside = true;
                    panel
                        .scene
                        .reveal
                        .enter_sensor(now, &config, panel.scene.edge, position);
                    return Ok(());
                }
                panel.pointer_inside = true;
                panel.pointer_position = Some(position);
                panel.scene.reveal.enter(now, &config);
                panel.dirty = true;
                if let Some(preview) =
                    panel.update_hover(now, !self.scroll.buttons.is_empty(), self.state.tokens)
                {
                    self.set_preview(preview);
                }
            }
            PointerEventKind::Leave { .. } => {
                if sensor {
                    self.panels[index].sensor_inside = false;
                } else {
                    // A compositor may revoke the grab on focus loss or lock
                    // without sending a release. Let the hide timer run again.
                    self.panels[index].cancel_press();
                    self.clear_panel_hover(index, now);
                }
                let panel = &mut self.panels[index];
                if !panel.sensor_inside && !panel.pointer_inside {
                    panel.scene.reveal.leave(now, &config);
                }
            }
            PointerEventKind::Motion { .. } if sensor => {
                let scene = &mut self.panels[index].scene;
                scene
                    .reveal
                    .sensor_motion(now, &config, scene.edge, position);
            }
            PointerEventKind::Motion { .. } => {
                let panel = &mut self.panels[index];
                // After an implicit grab, motion can resume on the same
                // surface without an intervening leave/enter pair.
                if !panel.pointer_inside && !panel.pointer_down {
                    if !panel.presented
                        || !panel.contains_pointer(self.state.output, self.scale, event.position)
                    {
                        return Ok(());
                    }
                    panel.pointer_inside = true;
                    panel.scene.reveal.enter(now, &config);
                }
                panel.pointer_position = Some(position);
                let preview =
                    panel.update_hover(now, !self.scroll.buttons.is_empty(), self.state.tokens);
                let hovered = panel.scene.scroll_hit(x, y, self.state.tokens);
                self.scroll
                    .controls
                    .hover(hovered.and_then(scroll_target), panel.scene.edge, now);
                if let Some(action) = panel.scene.drag_level(y, false) {
                    panel.dirty = true;
                    self.send(action);
                }
                if let Some(preview) = preview {
                    self.set_preview(preview);
                }
            }
            PointerEventKind::Press { button, .. } if interactive => {
                // Every mouse button can initiate an implicit grab. Never
                // show a task preview under a drag or a quick restore click.
                self.set_preview(None);
                let panel = &mut self.panels[index];
                panel.scene.dock.pointer(None, now);
                if button != 0x110 {
                    return Ok(());
                }
                panel.pointer_down = true;
                let hit = panel
                    .scene
                    .hits
                    .iter()
                    .find(|hit| hit.contains(x, y))
                    .cloned();
                panel.scene.pressed = hit;
                panel.dirty = true;
                if let Some(action) = panel.scene.drag_level(y, true) {
                    self.send(action);
                }
            }
            PointerEventKind::Release { button, .. } if !sensor => {
                // A secondary release must not end a primary-button drag.
                if button != 0x110 && self.panels[index].pointer_down {
                    return Ok(());
                }
                // During an implicit grab, the compositor can deliver the
                // release far outside the panel and defer Leave until motion.
                if !self.panels[index].contains_pointer(
                    self.state.output,
                    self.scale,
                    event.position,
                ) {
                    self.clear_panel_hover(index, now);
                }
                if interactive
                    && button == 0x110
                    && let Some(action) = self.panels[index].scene.drag_level(y, false)
                {
                    self.send(action);
                }
                let panel = &mut self.panels[index];
                // The last release starts a new dwell even without motion.
                panel.dirty |= self.scroll.buttons.is_empty();
                let hit = if button == 0x110 {
                    panel.pointer_down = false;
                    panel.dirty = true;
                    panel.scene.pressed.take()
                } else {
                    None
                };
                if interactive
                    && let Some(hit) = hit
                    && hit.slider.is_none()
                    && panel.pointer_inside
                    && hit.contains(x, y)
                {
                    if hit.action == Action::KeyboardMode {
                        self.enter_keyboard(index);
                    } else if hit.action == Action::HidePanel {
                        self.leave_keyboard(false);
                        let panel = &mut self.panels[index];
                        panel.scene.reveal.dismiss();
                        panel.scene.hovered = None;
                        if panel.scene.edge == BarEdge::Bottom {
                            self.set_preview(None);
                            self.withdraw_geometry();
                        }
                    } else if hit.action == Action::ToggleAgents {
                        self.panels[index].scene.agents_expanded =
                            !self.panels[index].scene.agents_expanded;
                    } else if hit.action == Action::CycleTasks {
                        self.browse_tasks(index, DockStep::Page);
                    } else {
                        self.send(hit.action);
                    }
                }
                let panel = &mut self.panels[index];
                if !panel.pointer_inside && !panel.sensor_inside {
                    panel.scene.reveal.leave(now, &config);
                }
            }
            PointerEventKind::Axis { .. } => {
                let panel = &self.panels[index];
                let scene = &panel.scene;
                // Keep tracking touchpad momentum over sensors and during
                // drags so it cannot activate a control on entry or release.
                let hit = if interactive && !panel.pointer_down {
                    scene.scroll_hit(x, y, self.state.tokens)
                } else {
                    None
                };
                if let Some(step) = scroll_step(
                    &mut self.scroll,
                    scene.edge,
                    hit.and_then(scroll_target),
                    &event.kind,
                    now,
                ) && let Some(hit) = hit
                {
                    if hit.browses_dock() {
                        self.browse_tasks(
                            index,
                            if step > 0 {
                                DockStep::Previous
                            } else {
                                DockStep::Next
                            },
                        );
                    } else if let Some(action) = hit.scroll_action(&self.state.snapshot, step) {
                        self.send(Action::Model(action));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
enum KeyboardStep {
    Focus(usize),
    Adjust(UserAction),
    Activate(Action),
    Ignore,
}

const SHIFT_MASK: u32 = 1;
// XKB core Caps Lock and Num Lock never change the panel shortcuts.
const LOCK_MASKS: u32 = (1 << 1) | (1 << 4);

// Smithay sends Linux input-event-codes.h values (XKB keycode minus 8).
mod evdev {
    pub const ESC: u32 = 1;
    pub const KEY_1: u32 = 2;
    pub const KEY_9: u32 = 10;
    pub const TAB: u32 = 15;
    pub const ENTER: u32 = 28;
    pub const SPACE: u32 = 57;
    pub const KP_ENTER: u32 = 96;
    pub const HOME: u32 = 102;
    pub const UP: u32 = 103;
    pub const LEFT: u32 = 105;
    pub const RIGHT: u32 = 106;
    pub const END: u32 = 107;
    pub const DOWN: u32 = 108;
}

/// The number row selects the matching workspace on this output even
/// when a narrow launcher is showing a different page.
fn workspace_key(
    snapshot: &xbar_core::BarSnapshot,
    key: u32,
    modifiers: u32,
) -> Option<UserAction> {
    // Even Shift + number must not select a workspace.
    if modifiers & !LOCK_MASKS != 0 || !(evdev::KEY_1..=evdev::KEY_9).contains(&key) {
        return None;
    }
    let number = (key - evdev::KEY_1 + 1) as usize;
    let tag = snapshot
        .view()
        .header_tags()
        .into_iter()
        .find(|tag| tag.number == number)?;
    Some(UserAction::ViewTagOn {
        tag: tag.id,
        monitor: snapshot.monitor,
    })
}

/// Side panels paint controls in row order. Arrow keys follow the nearest
/// column across rows, while Tab always visits every enabled control.
fn rail_arrow(hits: &[Hit], current: usize, key: u32) -> KeyboardStep {
    use evdev::*;
    let [x, y, w, _] = hits[current].rect;
    let reverse = key == UP || key == LEFT;
    let mut candidates = (1..=hits.len())
        .map(|i| (current + if reverse { hits.len() - i } else { i }) % hits.len())
        .filter(|&i| hits[i].enabled);
    if key == LEFT || key == RIGHT {
        return candidates
            .next()
            .filter(|&i| {
                hits[i].rect[1] == y
                    && if reverse {
                        hits[i].rect[0] < x
                    } else {
                        hits[i].rect[0] > x
                    }
            })
            .map_or(KeyboardStep::Ignore, KeyboardStep::Focus);
    }
    let Some(next_row) = candidates.find(|&i| hits[i].rect[1] != y) else {
        return KeyboardStep::Ignore;
    };
    let distance = |hit: &Hit| (hit.rect[0] + hit.rect[2] / 2.0 - (x + w / 2.0)).abs();
    let nearest = hits
        .iter()
        .enumerate()
        .filter(|(_, hit)| hit.enabled && hit.rect[1] == hits[next_row].rect[1])
        // At fractional densities an otherwise symmetric pair may differ
        // by a rounding error. Resolve subpixel ties in reading order.
        .min_by_key(|(_, hit)| (distance(hit) * 1024.).round() as u32)
        .map_or(next_row, |(i, _)| i);
    KeyboardStep::Focus(nearest)
}

/// Across a layout change, only move focus when its role and action are
/// unambiguous in both frames. Pointer presses still require the same bounds.
fn unique_keyboard_target<'a>(hits: &'a [Hit], focus: &Hit) -> Option<&'a Hit> {
    let mut matching = hits.iter().filter(|hit| {
        hit.action == focus.action && hit.slider.map(|s| s.0) == focus.slider.map(|s| s.0)
    });
    let hit = matching.next()?;
    (hit.enabled && matching.next().is_none()).then_some(hit)
}

/// Keep the unfiltered paint order. Sliders and their icon buttons can share
/// an action, as can several launchers, so the action alone cannot own focus.
fn keyboard_step(
    hits: &[Hit],
    focus: &Hit,
    key: u32,
    edge: BarEdge,
    modifiers: u32,
) -> Option<KeyboardStep> {
    use evdev::*;
    let current = hits.iter().position(|hit| hit.same_control(focus))?;
    // An exclusive layer may receive desktop shortcuts. Keep focus in place
    // and never treat Alt+Tab or Ctrl+Enter as an unmodified panel key.
    if modifiers & !(LOCK_MASKS | SHIFT_MASK) != 0 {
        return Some(KeyboardStep::Ignore);
    }
    let shift = modifiers & SHIFT_MASK != 0;
    Some(match (key, focus.slider) {
        (HOME, _) => KeyboardStep::Focus(hits.iter().position(|hit| hit.enabled)?),
        (END, _) => KeyboardStep::Focus(hits.iter().rposition(|hit| hit.enabled)?),
        (LEFT | RIGHT, Some((audio, ..))) => {
            let amount = if shift { 1 } else { 5 };
            let step = if key == LEFT { -amount } else { amount };
            KeyboardStep::Adjust(if audio {
                UserAction::AdjustVolume(step)
            } else {
                UserAction::AdjustBrightness(step)
            })
        }
        (LEFT | RIGHT | UP | DOWN, _) if edge.is_vertical() => rail_arrow(hits, current, key),
        (TAB | UP | DOWN | LEFT | RIGHT, _) => {
            let reverse = key == UP || key == LEFT || (key == TAB && shift);
            let next = (1..=hits.len())
                .map(|n| (current + if reverse { hits.len() - n } else { n }) % hits.len())
                .find(|&index| hits[index].enabled)?;
            KeyboardStep::Focus(next)
        }
        // Activating a track must not trigger its icon (e.g. mute).
        (ENTER | KP_ENTER | SPACE, None) => KeyboardStep::Activate(focus.action.clone()),
        _ => KeyboardStep::Ignore,
    })
}

fn scroll_target(hit: &Hit) -> Option<NodeId> {
    if hit.browses_dock() {
        return Some(NodeId::DockShelf);
    }
    match (hit.slider, &hit.action) {
        (Some((true, ..)), _) => Some(NodeId::Audio),
        (Some((false, ..)), _) => Some(NodeId::Brightness),
        (_, Action::Model(UserAction::ViewTagOn { tag, .. })) => Some(NodeId::Tag(*tag)),
        _ => None,
    }
}

/// A Wayland implicit grab can outlive the pressed control, and any
/// button can start one. Track it separately from the primary slider drag.
#[derive(Default)]
struct NativeScroll {
    controls: ControlScroll,
    buttons: Vec<u32>,
}

impl NativeScroll {
    fn observe_buttons(&mut self, event: &PointerEventKind, now: Instant) {
        match *event {
            PointerEventKind::Press { button, .. } => {
                self.controls.button_press(now);
                if !self.buttons.contains(&button) {
                    self.buttons.push(button);
                }
            }
            PointerEventKind::Release { button, .. } => self.buttons.retain(|&b| b != button),
            // A cancelled grab may never deliver the corresponding release.
            PointerEventKind::Leave { .. } => self.buttons.clear(),
            _ => {}
        }
    }
}

/// Wayland reports positive motion downwards in logical surface coordinates.
/// Keep all workspace buttons in one gesture even when switching pages.
fn scroll_step(
    scroll: &mut NativeScroll,
    edge: BarEdge,
    target: Option<NodeId>,
    event: &PointerEventKind,
    now: Instant,
) -> Option<i32> {
    let PointerEventKind::Axis {
        horizontal,
        vertical,
        source,
        ..
    } = *event
    else {
        return None;
    };
    let phase = if vertical.stop || horizontal.stop {
        ScrollPhase::Ended
    } else {
        ScrollPhase::Moved
    };
    let delta = if vertical.discrete != 0 || horizontal.discrete != 0 {
        ScrollDelta::Lines {
            x: -f64::from(horizontal.discrete),
            y: -f64::from(vertical.discrete),
        }
    } else if matches!(
        source,
        Some(wl_pointer::AxisSource::Wheel | wl_pointer::AxisSource::WheelTilt)
    ) {
        // Some seat versions report wheel distance without a discrete count.
        let notch = |axis: AxisScroll| {
            if axis.absolute == 0.0 {
                0.0
            } else {
                -axis.absolute.signum()
            }
        };
        ScrollDelta::Lines {
            x: notch(horizontal),
            y: notch(vertical),
        }
    } else {
        ScrollDelta::Pixels {
            x: -horizontal.absolute,
            y: -vertical.absolute,
        }
    };
    // A frame may bundle several wheel notches. Preserve their combined
    // adjustment while workspace dispatch consumes the direction only.
    let amount = vertical.discrete.saturating_abs().clamp(1, 20) * 5;
    // Deliver the packet without a target so a touchpad gesture started
    // during a grab cannot activate a control just after the final release.
    let target = target.filter(|_| scroll.buttons.is_empty());
    match scroll.controls.step_at(target, edge, delta, phase, now)? {
        PointerAction::ScrollUp => Some(amount),
        PointerAction::ScrollDown => Some(-amount),
        _ => None,
    }
}

/// At most two frames per surface may await wl_buffer.release. SlotPool's
/// allocator otherwise grows indefinitely while an IPC/compositor is paused.
fn reusable_buffer(
    pool: &mut SlotPool,
    buffers: &mut Vec<Buffer>,
    width: u32,
    height: u32,
) -> Result<Option<usize>> {
    buffers
        .retain(|buffer| buffer.stride() == width as i32 * 4 && buffer.height() == height as i32);
    if let Some(index) = buffers
        .iter()
        .position(|buffer| pool.canvas(buffer).is_some())
    {
        return Ok(Some(index));
    }
    if buffers.len() >= 2 {
        return Ok(None);
    }
    let (buffer, _) = pool.create_buffer(
        width as i32,
        height as i32,
        width as i32 * 4,
        wl_shm::Format::Argb8888,
    )?;
    buffers.push(buffer);
    Ok(Some(buffers.len() - 1))
}

fn surface_extent(
    output: xbar_core::MonitorGeometry,
    p: BarPlacement,
    edge: BarEdge,
) -> (u32, u32) {
    if edge.is_vertical() {
        (p.width, output.height.clamp(1, 16384))
    } else {
        (output.width.clamp(1, 16384), p.height)
    }
}
/// Convert physical surface coordinates using the last committed content
/// translation, including reveal motion and the stable full-axis padding.
fn presented_point(point: (f64, f64), offset: (i32, i32)) -> (f64, f64) {
    (point.0 - f64::from(offset.0), point.1 - f64::from(offset.1))
}

/// Use the same rounded, surface-local logical bounds for wl_region and
/// grabbed pointer events. The animation translates the paint, not this region.
fn input_rect(
    output: xbar_core::MonitorGeometry,
    p: BarPlacement,
    edge: BarEdge,
    scale: f64,
) -> BarPlacement {
    let (x, y) = content_offset(output, p, edge);
    BarPlacement {
        x: (f64::from(x) / scale).round() as i32,
        y: (f64::from(y) / scale).round() as i32,
        width: (f64::from(p.width) / scale).round().max(1.0) as u32,
        height: (f64::from(p.height) / scale).round().max(1.0) as u32,
    }
}

fn content_offset(
    output: xbar_core::MonitorGeometry,
    p: BarPlacement,
    edge: BarEdge,
) -> (i32, i32) {
    if edge.is_vertical() {
        (0, p.y.saturating_sub(output.y))
    } else {
        (p.x.saturating_sub(output.x), 0)
    }
}

impl CompositorHandler for Host {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}
impl OutputHandler for Host {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if self.bound_output.as_ref() == Some(&output) {
            self.stopped = true;
        }
    }
}
impl LayerShellHandler for Host {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.stopped = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        _: LayerSurfaceConfigure,
        _: u32,
    ) {
        for panel in &mut self.panels {
            if &panel.layer == layer {
                panel.configured = true;
                panel.dirty = true;
            }
            if &panel.sensor == layer {
                panel.sensor_configured = true;
                panel.dirty = true;
            }
        }
        if let Err(error) = self.draw(qh) {
            self.error = Some(error.to_string());
        }
    }
}
impl SeatHandler for Host {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = Some(seat.get_keyboard(qh, ()));
            for panel in &mut self.panels {
                panel.dirty = true;
            }
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seats.get_pointer(qh, &seat) {
                Ok(pointer) => self.pointer = Some(pointer),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            self.leave_keyboard(false);
            if let Some(keyboard) = self.keyboard.take() {
                keyboard.release();
                for panel in &mut self.panels {
                    panel.dirty = true;
                }
            }
        }
        if capability == Capability::Pointer
            && let Some(pointer) = self.pointer.take()
        {
            self.scroll.buttons.clear();
            self.scroll.controls.reset();
            self.set_preview(None);
            let now = Instant::now();
            let config = self.config();
            for panel in &mut self.panels {
                panel.reset_pointer(now);
                panel.scene.reveal.leave(now, &config);
                panel.dirty |= panel.presented;
            }
            pointer.release();
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}
impl Dispatch<wl_keyboard::WlKeyboard, ()> for Host {
    fn event(
        state: &mut Self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(index) = state.keyboard_panel else {
            return;
        };
        if state.keyboard.as_ref() != Some(keyboard) {
            return;
        }
        match event {
            wl_keyboard::Event::Enter { surface, .. }
                if state.panels[index].layer.wl_surface() == &surface =>
            {
                state.keyboard_entered = true;
                return;
            }
            // When no other client has focus, Sway can deliver the old
            // Leave immediately before the new Enter on the same surface.
            // A pending request must not consume that Leave or stale keys.
            _ if !state.keyboard_entered => return,
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                ..
            } => {
                // Smithay sends the XKB core modifier mask after Enter too.
                // This covers held and sticky Shift without replaying keys.
                state.keyboard_modifiers = mods_depressed | mods_latched | mods_locked;
                return;
            }
            wl_keyboard::Event::Key {
                key,
                state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => state.keyboard_key(key),
            wl_keyboard::Event::Leave { surface, .. }
                if state.panels[index].layer.wl_surface() == &surface =>
            {
                state.leave_keyboard(false)
            }
            _ => return, // Releases and held keys on Enter never activate buttons.
        }
        if let Err(error) = state.update_input(qh).and_then(|_| state.draw(qh)) {
            state.error = Some(error.to_string());
        }
    }
}

impl PointerHandler for Host {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if let Err(error) = self.input(event) {
                self.error = Some(error.to_string());
            }
        }
        // Motion and wheel frames cannot change the layer input regions.
        // Avoid recreating all six regions and committing all six surfaces
        // for every pointer sample. Draw still updates them on visibility changes.
        if events.iter().any(|event| {
            !matches!(
                event.kind,
                PointerEventKind::Motion { .. } | PointerEventKind::Axis { .. }
            )
        }) && let Err(error) = self.update_input(qh)
        {
            self.error = Some(error.to_string());
            return;
        }
        if let Err(error) = self.draw(qh) {
            self.error = Some(error.to_string());
        }
    }
}
impl ShmHandler for Host {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}
delegate_compositor!(Host);
delegate_output!(Host);
delegate_shm!(Host);
delegate_seat!(Host);
delegate_pointer!(Host);
delegate_layer!(Host);
delegate_registry!(Host);
delegate_noop!(Host: ignore wl_region::WlRegion);
delegate_noop!(Host: ignore wp_viewporter::WpViewporter);
delegate_noop!(Host: ignore wp_viewport::WpViewport);
impl ProvidesRegistryState for Host {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(y: f64, action: Action) -> Hit {
        Hit {
            rect: [10., y, 40., 32.],
            action,
            slider: None,
            enabled: true,
            slider_value: None,
        }
    }

    #[test]
    fn duplicate_actions_and_disabled_buttons_do_not_trap_keyboard_focus() {
        let mute = Action::Model(UserAction::ToggleMute);
        let hub = Action::Model(UserAction::OpenShellHub(xbar_core::ShellRoute::Hub));
        let mut hits = [
            button(0., mute.clone()),
            button(40., mute.clone()),
            button(80., hub.clone()),
            button(120., hub.clone()),
            button(160., hub.clone()),
            button(200., hub),
            button(240., Action::HidePanel),
            button(280., Action::KeyboardMode),
        ];
        hits[1].slider = Some((true, 40., 32.));
        hits[3].slider = Some((false, 120., 32.));
        hits[4].enabled = false;
        let step =
            |hits: &[Hit], focus: &Hit, key| keyboard_step(hits, focus, key, BarEdge::Right, 0);
        for (from, to) in [(0, 1), (1, 2), (2, 3), (3, 5), (5, 6), (6, 7), (7, 0)] {
            for key in [15, 108] {
                assert_eq!(step(&hits, &hits[from], key), Some(KeyboardStep::Focus(to)));
            }
            assert_eq!(step(&hits, &hits[to], 103), Some(KeyboardStep::Focus(from)));
            assert_eq!(
                keyboard_step(&hits, &hits[to], 15, BarEdge::Right, SHIFT_MASK),
                Some(KeyboardStep::Focus(from))
            );
        }
        assert_eq!(
            step(&hits, &hits[0], 28),
            Some(KeyboardStep::Activate(mute))
        );
        assert_eq!(step(&hits, &hits[0], 106), Some(KeyboardStep::Ignore));
        assert_eq!(step(&hits, &hits[1], 28), Some(KeyboardStep::Ignore));
        assert_eq!(
            step(&hits, &hits[3], 105),
            Some(KeyboardStep::Adjust(UserAction::AdjustBrightness(-5)))
        );
        let focus = hits[1].clone();
        hits[1].slider_value = Some(xbar_core::Percent::from_whole(55).unwrap());
        assert_eq!(
            step(&hits, &focus, 106),
            Some(KeyboardStep::Adjust(UserAction::AdjustVolume(5)))
        );
        hits[1].enabled = false;
        assert_eq!(step(&hits, &focus, 106), None);
        let focus = hits[5].clone();
        hits[5].rect[1] += 2.;
        assert_eq!(step(&hits, &focus, 28), None);
        hits[5] = button(200., Action::Files);
        assert_eq!(step(&hits, &focus, 28), None);
    }

    #[test]
    fn rail_arrows_preserve_columns_and_tab_keeps_reading_order() {
        use evdev::*;
        let mut hits = [0., 40., 40., 80., 80., 120.].map(|y| button(y, Action::Files));
        for i in [2, 4] {
            hits[i].rect[0] += 44.;
        }
        for i in [0, 5] {
            hits[i].rect[0] += 22.;
        }
        for edge in [BarEdge::Left, BarEdge::Right] {
            for (from, key, to) in [
                (0, DOWN, 1),
                (1, RIGHT, 2),
                (2, DOWN, 4),
                (4, UP, 2),
                (4, LEFT, 3),
                (3, DOWN, 5),
                (0, UP, 5),
                (5, DOWN, 0),
                (1, TAB, 2),
                (2, TAB, 3),
            ] {
                assert_eq!(
                    keyboard_step(&hits, &hits[from], key, edge, 0),
                    Some(KeyboardStep::Focus(to))
                );
            }
            assert_eq!(
                keyboard_step(&hits, &hits[2], RIGHT, edge, 0),
                Some(KeyboardStep::Ignore)
            );
        }
        hits[0].rect[0] += 1e-12;
        assert_eq!(rail_arrow(&hits, 0, DOWN), KeyboardStep::Focus(1));
        hits[4].enabled = false;
        assert_eq!(rail_arrow(&hits, 2, DOWN), KeyboardStep::Focus(3));
        assert_eq!(rail_arrow(&hits, 3, RIGHT), KeyboardStep::Ignore);
        hits[3].enabled = false;
        assert_eq!(rail_arrow(&hits, 2, DOWN), KeyboardStep::Focus(5));
    }

    #[test]
    fn workspace_keys_use_numbered_destinations_on_the_selected_monitor() {
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.monitor = xbar_core::MonitorId(3);
        for n in 1..=9 {
            assert_eq!(
                workspace_key(&snapshot, n + 1, 0),
                Some(UserAction::ViewTagOn {
                    tag: xbar_core::TagId::new((n - 1) as usize).unwrap(),
                    monitor: snapshot.monitor
                })
            );
        }
        for key in [evdev::ESC, 11, evdev::TAB, evdev::ENTER] {
            assert_eq!(workspace_key(&snapshot, key, 0), None);
        }
        for modifier in [SHIFT_MASK, 4, 8, 64, 128] {
            assert_eq!(workspace_key(&snapshot, evdev::KEY_1, modifier), None);
        }
        assert_eq!(
            workspace_key(&snapshot, evdev::KEY_1, 0x12),
            workspace_key(&snapshot, evdev::KEY_1, 0)
        );
    }

    #[test]
    fn desktop_shortcuts_cannot_move_focus_activate_buttons_or_adjust_levels() {
        use evdev::*;
        let mut hits = [button(0., Action::Files), button(40., Action::Files)];
        hits[1].slider = Some((true, 40., 32.));
        let step = |i: usize, key, modifiers| {
            keyboard_step(&hits, &hits[i], key, BarEdge::Right, modifiers).unwrap()
        };
        for modifier in [4, 8, 64, 128, 4 | SHIFT_MASK | LOCK_MASKS] {
            for key in [TAB, ENTER, KP_ENTER, SPACE, DOWN, END] {
                assert_eq!(step(0, key, modifier), KeyboardStep::Ignore);
            }
            assert_eq!(step(1, LEFT, modifier), KeyboardStep::Ignore);
        }
        assert_eq!(
            step(0, ENTER, LOCK_MASKS),
            KeyboardStep::Activate(Action::Files)
        );
        let shift = SHIFT_MASK | LOCK_MASKS;
        assert_eq!(step(1, TAB, shift), KeyboardStep::Focus(0));
        assert_eq!(
            step(1, RIGHT, shift),
            KeyboardStep::Adjust(UserAction::AdjustVolume(1))
        );
    }

    #[test]
    fn keyboard_shortcuts_follow_the_visible_dock_and_skip_disabled_endpoints() {
        let mut hits = [
            button(0., Action::MediaPrevious),
            button(40., Action::MediaOpen),
            button(80., Action::MediaNext),
            button(120., Action::HidePanel),
            button(160., Action::KeyboardMode),
            button(200., Action::MediaPrevious),
        ];
        for index in [0, 2, 5] {
            hits[index].enabled = false;
        }
        let step = |index: usize, key| {
            keyboard_step(&hits, &hits[index], key, BarEdge::Bottom, 0).unwrap()
        };
        assert_eq!(step(3, 102), KeyboardStep::Focus(1)); // Home
        assert_eq!(step(1, 107), KeyboardStep::Focus(4)); // End
        assert_eq!(step(3, 105), KeyboardStep::Focus(1)); // Left
        assert_eq!(step(1, 106), KeyboardStep::Focus(3)); // Right
        assert_eq!(step(1, 105), KeyboardStep::Focus(4));
        assert_eq!(step(4, 106), KeyboardStep::Focus(1));
        for key in [57, 96] {
            assert_eq!(step(3, key), KeyboardStep::Activate(Action::HidePanel));
        }
    }

    #[test]
    fn focus_survives_slider_reflow_but_never_jumps_to_its_icon_or_replacement() {
        let mute = Action::Model(UserAction::ToggleMute);
        let mut old = button(40., mute.clone());
        old.slider = Some((true, 40., 32.));
        let mut hits = [button(0., mute.clone()), button(45., mute)];
        hits[1].slider = Some((true, 45., 32.));
        let renewed = unique_keyboard_target(&hits, &old).unwrap();
        assert_eq!(renewed, &hits[1]);
        assert!(!old.same_control(renewed));
        for (key, delta) in [(105, -1), (106, 1)] {
            assert_eq!(
                keyboard_step(&hits, renewed, key, BarEdge::Right, SHIFT_MASK),
                Some(KeyboardStep::Adjust(UserAction::AdjustVolume(delta)))
            );
        }
        for key in [57, 96] {
            assert_eq!(
                keyboard_step(&hits, renewed, key, BarEdge::Right, 0),
                Some(KeyboardStep::Ignore)
            );
        }
        hits[1].enabled = false;
        assert!(unique_keyboard_target(&hits, &old).is_none());
        hits[1].enabled = true;
        hits[1].slider = None;
        assert!(unique_keyboard_target(&hits, &old).is_none());
        assert!(unique_keyboard_target(&hits, &hits[0]).is_none());
    }

    #[test]
    fn native_touchpad_tail_from_sensor_does_not_adjust_or_navigate() {
        let now = Instant::now();
        let axis = |absolute, source| PointerEventKind::Axis {
            time: 0,
            horizontal: AxisScroll::default(),
            vertical: AxisScroll {
                absolute,
                discrete: 0,
                stop: false,
            },
            source: Some(source),
        };
        let start = axis(2., wl_pointer::AxisSource::Finger);
        let momentum = axis(50., wl_pointer::AxisSource::Finger);
        let wheel = axis(10., wl_pointer::AxisSource::Wheel);
        for (edge, target) in [
            (BarEdge::Right, NodeId::Audio),
            (BarEdge::Right, NodeId::Brightness),
            (
                BarEdge::Left,
                NodeId::Tag(xbar_core::TagId::new(0).unwrap()),
            ),
            (BarEdge::Bottom, NodeId::DockShelf),
        ] {
            let mut scroll = NativeScroll::default();
            assert_eq!(scroll_step(&mut scroll, edge, None, &start, now), None);
            assert_eq!(
                scroll_step(&mut scroll, edge, Some(target), &momentum, now),
                None
            );
            assert_eq!(
                scroll_step(&mut scroll, edge, Some(target), &wheel, now),
                Some(-5)
            );
        }
    }

    #[test]
    fn non_primary_grabs_fence_touchpad_tails_until_a_fresh_gesture() {
        let now = Instant::now();
        let axis = |absolute, source| PointerEventKind::Axis {
            time: 0,
            horizontal: AxisScroll::default(),
            vertical: AxisScroll {
                absolute,
                ..Default::default()
            },
            source: Some(source),
        };
        let start = axis(2., wl_pointer::AxisSource::Finger);
        let tail = axis(52., wl_pointer::AxisSource::Finger);
        let wheel = axis(10., wl_pointer::AxisSource::Wheel);
        for (edge, target) in [
            (BarEdge::Right, NodeId::Audio),
            (BarEdge::Right, NodeId::Brightness),
            (
                BarEdge::Left,
                NodeId::Tag(xbar_core::TagId::new(0).unwrap()),
            ),
            (BarEdge::Bottom, NodeId::DockShelf),
        ] {
            let step = |scroll: &mut NativeScroll, event, time| {
                scroll_step(scroll, edge, Some(target), event, time)
            };
            for button in [0x111, 0x112, 0x113] {
                let mut scroll = NativeScroll::default();
                let press = PointerEventKind::Press {
                    time: 0,
                    button,
                    serial: 1,
                };
                let release = PointerEventKind::Release {
                    time: 0,
                    button,
                    serial: 2,
                };
                scroll.observe_buttons(&press, now);
                assert_eq!(step(&mut scroll, &start, now), None);
                scroll.observe_buttons(&release, now);
                assert_eq!(step(&mut scroll, &tail, now), None);
                let fresh = now + Duration::from_secs(1);
                assert_eq!(step(&mut scroll, &tail, fresh), Some(-5));
                assert_eq!(step(&mut scroll, &wheel, fresh), Some(-5));
            }
        }
    }

    #[test]
    fn a_partial_release_keeps_scroll_blocked_but_a_cancelled_grab_does_not() {
        let now = Instant::now();
        let mut scroll = NativeScroll::default();
        let wheel = PointerEventKind::Axis {
            time: 0,
            horizontal: AxisScroll::default(),
            vertical: AxisScroll {
                discrete: 1,
                ..Default::default()
            },
            source: Some(wl_pointer::AxisSource::Wheel),
        };
        let step = |scroll: &mut NativeScroll| {
            scroll_step(scroll, BarEdge::Right, Some(NodeId::Audio), &wheel, now)
        };
        for button in [0x111, 0x112] {
            scroll.observe_buttons(
                &PointerEventKind::Press {
                    time: 0,
                    button,
                    serial: 1,
                },
                now,
            );
        }
        scroll.observe_buttons(
            &PointerEventKind::Release {
                time: 0,
                button: 0x112,
                serial: 2,
            },
            now,
        );
        assert_eq!(step(&mut scroll), None);
        scroll.observe_buttons(&PointerEventKind::Leave { serial: 3 }, now);
        assert_eq!(step(&mut scroll), Some(-5));
    }

    #[test]
    fn native_scroll_respects_gesture_ownership_and_wheel_direction() {
        let mut scroll = NativeScroll::default();
        let now = Instant::now();
        let mut axis = |target, absolute, discrete, source, stop| {
            let event = PointerEventKind::Axis {
                time: 0,
                horizontal: AxisScroll::default(),
                vertical: AxisScroll {
                    absolute,
                    discrete,
                    stop,
                },
                source,
            };
            scroll_step(&mut scroll, BarEdge::Left, Some(target), &event, now)
        };
        let first = NodeId::Tag(xbar_core::TagId::new(0).unwrap());
        let next = NodeId::Tag(xbar_core::TagId::new(1).unwrap());
        let finger = Some(wl_pointer::AxisSource::Finger);
        let wheel = Some(wl_pointer::AxisSource::Wheel);
        assert_eq!(axis(first, 20., 0, finger, false), None);
        assert_eq!(axis(first, 21., 0, finger, false), Some(-5));
        // Switching the page under the pointer cannot re-arm the gesture.
        assert_eq!(axis(next, 45., 0, finger, true), None);
        assert_eq!(axis(next, 45., 0, finger, false), None);
        assert_eq!(axis(next, -10., -1, wheel, false), Some(5));
        assert_eq!(axis(next, -10., 0, wheel, false), Some(5));
        assert_eq!(axis(next, 10., 1, wheel, false), Some(-5));
        assert_eq!(axis(NodeId::Audio, 20., 2, wheel, false), Some(-10));
        assert_eq!(axis(NodeId::Audio, -18., 0, finger, false), Some(5));
        assert_eq!(axis(NodeId::Audio, -18., 0, finger, false), Some(5));
        assert_eq!(axis(NodeId::Brightness, -18., 0, finger, false), None);
    }

    #[test]
    fn native_full_axis_surfaces_retain_exact_shared_scene_anchor() {
        let output = xbar_core::MonitorGeometry {
            x: -1280,
            y: 120,
            width: 1280,
            height: 800,
        };
        for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
            let panel = panel_geometry(output, edge, true, 2);
            let (w, h) = surface_extent(output, panel, edge);
            let (x, y) = content_offset(output, panel, edge);
            assert!(x >= 0 && y >= 0);
            assert!(x as u32 + panel.width <= w && y as u32 + panel.height <= h);
            if edge.is_vertical() {
                assert_eq!(h, output.height);
            } else {
                assert_eq!(w, output.width);
            }
        }
    }
    #[test]
    fn grab_release_uses_rounded_logical_input_bounds_with_full_axis_padding() {
        let output = xbar_core::MonitorGeometry {
            x: -1280,
            y: 120,
            width: 1280,
            height: 800,
        };
        for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
            let panel = panel_geometry(output, edge, true, 2);
            for scale in [1.0, 1.25, 2.0] {
                let r = input_rect(output, panel, edge, scale);
                assert!(contains_pointer(r, r.x, r.y));
                let (end_x, end_y) = (r.x + r.width as i32, r.y + r.height as i32);
                assert!(contains_pointer(r, end_x - 1, end_y - 1));
                assert!(!contains_pointer(r, end_x, end_y - 1));
                assert!(!contains_pointer(r, end_x - 1, end_y));
                // Transparent full-axis padding and the desktop centre are
                // both outside the panel, even on a negative-origin output.
                assert!(!contains_pointer(r, 0, 0));
                assert!(!contains_pointer(
                    r,
                    (640.0 / scale) as i32,
                    (400.0 / scale) as i32
                ));
            }
        }
    }

    #[test]
    fn slide_view_crops_the_scene_without_scaling_or_sampling_past_the_buffer() {
        let output = xbar_core::MonitorGeometry {
            x: -740,
            y: -650,
            width: 740,
            height: 650,
        };
        for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
            let p = panel_geometry(output, edge, true, 2);
            let (width, height) = surface_extent(output, p, edge);
            let view = SlideView {
                width,
                height,
                edge,
            };
            let (w, h) = view.extent();
            let (x, y) = view.origin();
            let hidden = EdgeReveal::new(RevealMode::Hover).offset(edge, p);
            for step in 0..=20 {
                let offset = (hidden.0 * step / 20, hidden.1 * step / 20);
                let (sx, sy) = view.source(offset);
                assert!(sx >= 0 && sy >= 0 && sx as u32 + width <= w && sy as u32 + height <= h);
                assert_eq!((x - sx, y - sy), offset);
            }
            let (sx, sy) = view.source(hidden);
            assert!((x - sx).unsigned_abs() == width || (y - sy).unsigned_abs() == height);
        }
    }

    #[test]
    fn native_scaled_hit_testing_uses_committed_translation_under_buffer_pressure() {
        let output = xbar_core::MonitorGeometry {
            x: -1280,
            y: 120,
            width: 1280,
            height: 800,
        };
        let config = xbar_core::edge_shell::EdgeShellConfig {
            reveal_delay_ms: 0,
            ..Default::default()
        };
        let now = Instant::now();
        for edge in [BarEdge::Left, BarEdge::Right, BarEdge::Bottom] {
            let placement = panel_geometry(output, edge, true, 2);
            let base = content_offset(output, placement, edge);
            let mut reveal = EdgeReveal::new(RevealMode::Hover);
            reveal.enter(now, &config);
            reveal.tick_animated(now, 180);
            reveal.tick_animated(now + Duration::from_millis(60), 180);
            let motion = reveal.offset(edge, placement);
            let committed = (base.0 + motion.0, base.1 + motion.1);
            let center = (
                f64::from(placement.width) / 2.,
                f64::from(placement.height) / 2.,
            );
            let hit = Hit {
                rect: [center.0 - 4., center.1 - 4., 8., 8.],
                action: Action::KeyboardMode,
                slider: None,
                enabled: true,
                slider_value: None,
            };
            // The next frame has advanced, but its SHM buffer is still busy.
            reveal.tick_animated(now + Duration::from_millis(140), 180);
            let newer = reveal.offset(edge, placement);
            for scale in [1., 1.25, 2.] {
                let logical = (
                    (center.0 + f64::from(committed.0)) / scale,
                    (center.1 + f64::from(committed.1)) / scale,
                );
                let physical = (logical.0 * scale, logical.1 * scale);
                let point = presented_point(physical, committed);
                assert!(hit.contains(point.0, point.1));
                let uncommitted = presented_point(physical, (base.0 + newer.0, base.1 + newer.1));
                assert!(!hit.contains(uncommitted.0, uncommitted.1));
            }
        }
    }
}
