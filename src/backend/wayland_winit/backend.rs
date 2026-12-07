use crate::backend::api::{
    Backend, BackendDiagnostics, BackendEvent, Capabilities, ColorAllocator, CompositorAnnotation,
    CompositorBenchmark, CompositorControl, CompositorMedia, CompositorWindowEffects,
    CompositorWorkspaceEffects, CursorProvider, DisplayControl, EventHandler, HitTarget, InputOps,
    KeyOps, MaximizeAxes, NetWmState, OutputInfo, OutputOps, PropertyOps, RenderScheduler,
    ScreenInfo, SystemUiOverlay, WindowOps,
};
use crate::backend::common_define::{KeySym, Mods, OutputId, WindowId};
use crate::backend::error::BackendError;
use crate::backend::wayland::state::JwmWaylandState;
use crate::backend::{wayland_dummy_ops, wayland_key_ops};
use crate::config::CONFIG;
use crate::sync_ext::MutexExt;

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use smithay::backend::input::{
    AbsolutePositionEvent, Event as InputEventExt, InputBackend, InputEvent, InputTime,
    KeyboardKeyEvent, PointerButtonEvent, PointerMotionEvent,
};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Id, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{Color32F, ImportAll, ImportEgl, ImportMem};
use smithay::backend::winit::{
    self as smithay_winit, WinitEvent, WinitEventLoop, WinitGraphicsBackend,
};
use smithay::desktop::space::SurfaceTree;
use smithay::desktop::utils::{send_frames_surface_tree, under_from_surface_tree};
use smithay::desktop::{WindowSurfaceType, layer_map_for_output};
use smithay::input::keyboard::{FilterResult, ModifiersState};
use smithay::input::pointer::{ButtonEvent, MotionEvent};
use smithay::output::{Mode as WlMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::channel::{self, Sender};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, Mode, PostAction};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{self, Display, DisplayHandle, Resource};
use smithay::utils::{
    Logical, Physical, Point, Rectangle, SERIAL_COUNTER as SCOUNTER, Scale, Transform,
};
use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};
use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;

smithay::backend::renderer::element::render_elements! {
    pub WinitRenderElement<R> where R: ImportAll + ImportMem;
    Surface=WaylandSurfaceRenderElement<R>,
    Solid=SolidColorRenderElement,
    Preview=crate::backend::wayland::preview::PreviewElement<R>,
    Eva=smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement<R>,
}

#[derive(Clone)]
struct SendWrapper<T>(T);
unsafe impl<T> Send for SendWrapper<T> {}

impl<T> std::ops::Deref for SendWrapper<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> std::ops::DerefMut for SendWrapper<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

// Diagnostic only: no polling or rendering cadence change.
mod wheel_phase_probe {
    use smithay::utils::{Clock, Monotonic};
    use std::cell::Cell;

    #[derive(Clone, Copy, Default)]
    struct Frame {
        dispatch_start: u64,
        dispatch_end: u64,
        sleep_start: u64,
        wake: u64,
    }

    #[derive(Clone, Copy, Default)]
    struct State {
        frame: Frame,
        previous: Frame,
        receipt_count: u16,
        midpoll_started_us: u64,
        successful_submits: u64,
    }

    thread_local! {
        static STATE: Cell<Option<State>> = const { Cell::new(None) };
    }

    fn monotonic_us() -> u64 {
        Clock::<Monotonic>::new().now().as_micros()
    }

    pub fn enabled() -> bool {
        STATE.get().is_some()
    }

    pub fn begin_midpoll() -> Option<u16> {
        STATE.with(|slot| {
            let mut state = slot.get()?;
            state.midpoll_started_us = monotonic_us();
            slot.set(Some(state));
            Some(state.receipt_count)
        })
    }

    pub fn finish_midpoll(previous_count: Option<u16>) -> bool {
        STATE.with(|slot| {
            let Some(mut state) = slot.get() else {
                return false;
            };
            state.midpoll_started_us = 0;
            slot.set(Some(state));
            previous_count.is_some_and(|before| before < state.receipt_count)
        })
    }

    pub fn configure() {
        STATE.set(
            (std::env::var_os("JWM_DIAGNOSTIC_WHEEL_PHASE").as_deref()
                == Some(std::ffi::OsStr::new("1")))
            .then(State::default),
        );
    }

    fn record(f: impl FnOnce(&mut State)) {
        STATE.with(|slot| {
            if let Some(mut state) = slot.get() {
                f(&mut state);
                slot.set(Some(state));
            }
        });
    }

    pub fn dispatch_start() {
        record(|state| {
            state.previous = state.frame;
            state.frame = Frame {
                dispatch_start: monotonic_us(),
                ..Frame::default()
            };
        });
    }

    pub fn note_successful_submit() {
        record(|state| state.successful_submits = state.successful_submits.saturating_add(1));
    }
    pub fn dispatch_end() {
        record(|state| state.frame.dispatch_end = monotonic_us());
    }

    pub fn sleep_start() {
        record(|state| state.frame.sleep_start = monotonic_us());
    }

    pub fn wake() {
        record(|state| state.frame.wake = monotonic_us());
    }

    pub struct AxisReceipt {
        state: State,
        wire_ms: u32,
        callback_us: u64,
    }

    pub fn axis_arrived(wire_ms: u32) -> Option<AxisReceipt> {
        STATE.with(|slot| {
            let mut state = slot.get()?;
            if state.receipt_count >= 1024 {
                return None;
            }
            state.receipt_count += 1;
            slot.set(Some(state));
            Some(AxisReceipt {
                state,
                wire_ms,
                callback_us: monotonic_us(),
            })
        })
    }

    impl AxisReceipt {
        pub fn emit(self) {
            let previous = self.state.previous;
            eprintln!(
                "jwm-nested-wheel-phase sequence={} wire_ms={} callback_us={} dispatch_us={} previous_dispatch_us={} previous_dispatch_end_us={} previous_sleep_us={} previous_wake_us={} midpoll_dispatch_us={} successful_submits={}",
                self.state.receipt_count,
                self.wire_ms,
                self.callback_us,
                self.state.frame.dispatch_start,
                previous.dispatch_start,
                previous.dispatch_end,
                previous.sleep_start,
                previous.wake,
                self.state.midpoll_started_us,
                self.state.successful_submits,
            );
        }
    }
}

struct SharedState {
    pointer_x: f64,
    pointer_y: f64,
    mods_state: u16,
    /// A system-UI overlay is on screen, so the WM owns the keyboard the way
    /// an X11 keyboard grab would and needs to see key releases too — the
    /// held-modifier window switcher commits on nothing else.
    system_ui_grab_active: bool,
    host_focused: bool,
    ime_pointer_regions: Vec<NestedImePointerRegion>,
    ime_pressed_buttons: HashSet<u32>,
    /// Cached key bindings (mods, keysym) for key event suppression.
    key_bindings: Vec<(Mods, KeySym)>,
    /// xkb keycode (0..=255) -> base (unmodified) keysym.
    keysym_table: Vec<KeySym>,
    /// xkb keycodes that were intercepted on press and should be intercepted on release.
    suppressed_keycodes: HashSet<u8>,

    outputs: Vec<OutputInfo>,
    output_key_to_id: HashMap<u64, OutputId>,
    next_output_raw: u64,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            pointer_x: 0.0,
            pointer_y: 0.0,
            mods_state: 0,
            system_ui_grab_active: false,
            host_focused: false,
            ime_pointer_regions: Vec::new(),
            ime_pressed_buttons: HashSet::new(),
            key_bindings: Vec::new(),
            keysym_table: vec![0; 256],
            suppressed_keycodes: HashSet::new(),
            outputs: Vec::new(),
            output_key_to_id: HashMap::new(),
            next_output_raw: 0,
        }
    }
}

impl SharedState {
    fn replace_key_bindings(&mut self, bindings: &[(Mods, KeySym)]) {
        let allowed_mods = Mods::SHIFT
            | Mods::CONTROL
            | Mods::ALT
            | Mods::SUPER
            | Mods::MOD2
            | Mods::MOD3
            | Mods::MOD5;
        self.key_bindings = bindings
            .iter()
            .map(|(mods, keysym)| (*mods & allowed_mods, *keysym))
            .collect();
        // Keep suppressed_keycodes: releases still belong to intercepted presses
        // even if their bindings were removed by this reload.
    }

    fn suppresses_key_binding(&self, keycode: u8, clean_mods: Mods) -> bool {
        let keysym = self.keysym_table[keycode as usize];
        self.key_bindings
            .iter()
            .any(|(mods, symbol)| *symbol == keysym && *mods == clean_mods)
    }
}

fn pointer_button_detail(button_code: u32) -> u8 {
    match button_code {
        272 => 1, // BTN_LEFT
        273 => 3, // BTN_RIGHT
        274 => 2, // BTN_MIDDLE
        275 => 8, // BTN_SIDE
        276 => 9, // BTN_EXTRA
        _ => (button_code & 0xFF) as u8,
    }
}

fn mods_from_smithay(mods: &ModifiersState) -> Mods {
    let mut out = Mods::empty();

    if mods.shift {
        out |= Mods::SHIFT;
    }
    if mods.ctrl {
        out |= Mods::CONTROL;
    }
    if mods.alt {
        out |= Mods::ALT;
    }
    if mods.logo {
        out |= Mods::SUPER;
    }
    if mods.caps_lock {
        out |= Mods::CAPS;
    }
    if mods.num_lock {
        out |= Mods::NUMLOCK;
    }

    out
}

struct WaylandOutputOps {
    shared: Arc<Mutex<SharedState>>,
}

impl OutputOps for WaylandOutputOps {
    fn enumerate_outputs(&self) -> Vec<OutputInfo> {
        self.shared.lock_safe().outputs.clone()
    }

    fn screen_info(&self) -> ScreenInfo {
        let shared = self.shared.lock_safe();
        let mut w = 0i32;
        let mut h = 0i32;
        for o in &shared.outputs {
            w = w.max(o.x + o.width);
            h = h.max(o.y + o.height);
        }
        if w == 0 {
            w = 1280;
        }
        if h == 0 {
            h = 720;
        }
        ScreenInfo {
            width: w,
            height: h,
        }
    }

    fn output_at(&self, x: i32, y: i32) -> Option<OutputId> {
        let shared = self.shared.lock_safe();
        shared
            .outputs
            .iter()
            .find(|o| x >= o.x && y >= o.y && x < (o.x + o.width) && y < (o.y + o.height))
            .map(|o| o.id)
    }
}

struct WaylandWindowOps {
    state: SendWrapper<*mut JwmWaylandState>,
    flush_tx: Sender<()>,
    flush_pending: Arc<AtomicBool>,
}

unsafe impl Send for WaylandWindowOps {}

impl WaylandWindowOps {
    unsafe fn with_state_mut<R>(&self, f: impl FnOnce(&mut JwmWaylandState) -> R) -> R {
        unsafe { f(&mut *self.state.0) }
    }

    fn request_flush(&self) {
        if !self.flush_pending.swap(true, Ordering::SeqCst) {
            let _ = self.flush_tx.send(());
        }
    }
}

impl WindowOps for WaylandWindowOps {
    fn set_position(&self, win: WindowId, x: i32, y: i32) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                if let Some(geo) = state.window_geometry.get_mut(&win) {
                    let bw = geo.border as i32;
                    geo.x = x + bw;
                    geo.y = y + bw;
                    // XWayland clients also need their X11 root-coordinate
                    // geometry updated; moving only the compositor texture
                    // leaves popup positions and client ConfigureNotify stale.
                    if let Some(x11) = state.x11_surfaces.get(&win) {
                        let _ = x11.configure(Some(Rectangle::new(
                            (geo.x, geo.y).into(),
                            (geo.w as i32, geo.h as i32).into(),
                        )));
                    }
                }
                state.needs_redraw = true;
            });
        }
        self.request_flush();
        Ok(())
    }

    fn configure(
        &self,
        win: WindowId,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        border: u32,
    ) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                state.pending_initial_configure.remove(&win);
                let bw = border as i32;
                state.window_geometry.insert(
                    win,
                    crate::backend::api::Geometry {
                        x: x + bw,
                        y: y + bw,
                        w,
                        h,
                        border,
                    },
                );
                if let Some(toplevel) = state.try_lookup_toplevel(win) {
                    toplevel.with_pending_state(|s| {
                        s.size = Some((w as i32, h as i32).into());
                    });
                }
                // Nested outputs always resend; this also pays a pending
                // set/unset_maximized reply with the state policy staged.
                state.send_toplevel_configure(win, true);
                if let Some(x11) = state.x11_surfaces.get(&win) {
                    let _ = x11.configure(Some(Rectangle::new(
                        (x + bw, y + bw).into(),
                        (w as i32, h as i32).into(),
                    )));
                }
                state.reconstrain_popups_for_toplevel(win);
                state.needs_redraw = true;
            });
        }
        self.request_flush();
        Ok(())
    }

    fn set_decoration_style(
        &self,
        _win: WindowId,
        _border_width: u32,
        _border_color: crate::backend::common_define::Pixel,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn raise_window(&self, win: WindowId) -> Result<(), BackendError> {
        unsafe { self.with_state_mut(|state| state.raise_window(win))? };
        self.request_flush();
        Ok(())
    }

    fn map_window(&self, win: WindowId) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                state.set_manager_window_mapped(win, true);
            });
        }
        self.request_flush();
        Ok(())
    }

    fn unmap_window(&self, win: WindowId) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                state.set_manager_window_mapped(win, false);
            });
        }
        self.request_flush();
        Ok(())
    }

    fn set_input_focus(&self, win: WindowId) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                if let Some(surface) = state.surface_for_window(win) {
                    state.set_keyboard_focus(Some(surface), SCOUNTER.next_serial());
                }
            });
        }
        self.request_flush();
        Ok(())
    }

    fn set_input_focus_root(&self) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                if let Some(kbd) = state.seat.get_keyboard() {
                    kbd.set_focus(state, None, SCOUNTER.next_serial());
                }
            });
        }
        self.request_flush();
        Ok(())
    }

    fn close_window(
        &self,
        win: WindowId,
    ) -> Result<crate::backend::api::CloseResult, BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                if let Some(toplevel) = state.try_lookup_toplevel(win) {
                    toplevel.send_close();
                } else if let Some(x11) = state.x11_surfaces.get(&win) {
                    let _ = x11.close();
                }
            });
        }
        self.request_flush();
        Ok(crate::backend::api::CloseResult::Graceful)
    }

    fn get_window_attributes(
        &self,
        win: WindowId,
    ) -> Result<crate::backend::api::WindowAttributes, BackendError> {
        let (viewable, override_redirect) = unsafe {
            self.with_state_mut(|state| {
                (
                    state.mapped_windows.contains(&win),
                    state
                        .x11_surfaces
                        .get(&win)
                        .is_some_and(|surface| surface.is_override_redirect()),
                )
            })
        };
        Ok(crate::backend::api::WindowAttributes {
            override_redirect,
            map_state_viewable: viewable,
        })
    }

    fn get_geometry(&self, win: WindowId) -> Result<crate::backend::api::Geometry, BackendError> {
        let geo = unsafe { self.with_state_mut(|state| state.window_geometry.get(&win).copied()) };
        let mut geo = geo.unwrap_or_default();
        let bw = geo.border as i32;
        geo.x = geo.x - bw;
        geo.y = geo.y - bw;
        Ok(geo)
    }

    fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError> {
        unsafe { Ok(self.with_state_mut(|state| state.window_stack.clone())) }
    }

    fn flush(&self) -> Result<(), BackendError> {
        self.request_flush();
        Ok(())
    }

    fn kill_client(&self, win: WindowId) -> Result<(), BackendError> {
        self.close_window(win).map(|_| ())
    }

    fn apply_window_changes(
        &self,
        win: WindowId,
        changes: crate::backend::api::WindowChanges,
    ) -> Result<(), BackendError> {
        let geo = self.get_geometry(win)?;
        let x = changes.x.unwrap_or(geo.x);
        let y = changes.y.unwrap_or(geo.y);
        let w = changes.width.unwrap_or(geo.w);
        let h = changes.height.unwrap_or(geo.h);
        let border = changes.border_width.unwrap_or(geo.border);
        self.configure(win, x, y, w, h, border)
    }
}

struct WaylandPropertyOps {
    state: SendWrapper<*mut JwmWaylandState>,
    flush_tx: Sender<()>,
    flush_pending: Arc<AtomicBool>,
}

unsafe impl Send for WaylandPropertyOps {}

impl WaylandPropertyOps {
    unsafe fn with_state_mut<R>(&self, f: impl FnOnce(&mut JwmWaylandState) -> R) -> R {
        unsafe { f(&mut *self.state.0) }
    }

    fn request_flush(&self) {
        if !self.flush_pending.swap(true, Ordering::SeqCst) {
            let _ = self.flush_tx.send(());
        }
    }
}

impl PropertyOps for WaylandPropertyOps {
    fn get_title(&self, win: WindowId) -> String {
        unsafe {
            self.with_state_mut(|state| {
                let title = state.window_title.get(&win).cloned().unwrap_or_default();
                if !title.is_empty() {
                    return title;
                }
                let app_id = state.window_app_id.get(&win).cloned().unwrap_or_default();
                if !app_id.is_empty() {
                    return app_id;
                }
                "Wayland Window".to_string()
            })
        }
    }

    fn get_class(&self, win: WindowId) -> (String, String) {
        let app_id = unsafe {
            self.with_state_mut(|state| state.window_app_id.get(&win).cloned().unwrap_or_default())
        };
        let value = if app_id.is_empty() {
            "app".to_string()
        } else {
            app_id
        };
        (value.clone(), value)
    }

    fn get_window_types(&self, win: WindowId) -> Vec<crate::backend::api::WindowType> {
        let (title, app_id, layer_info) = unsafe {
            self.with_state_mut(|state| {
                (
                    state.window_title.get(&win).cloned().unwrap_or_default(),
                    state.window_app_id.get(&win).cloned().unwrap_or_default(),
                    state.window_layer_info.get(&win).copied(),
                )
            })
        };

        // Auto-hidden shell panels and their edge sensors deliberately own
        // no exclusive zone. They remain layer-shell docks, never ordinary
        // application windows in tiling or the task inventory.
        if layer_info.is_some()
            && (title.starts_with("jwm-shell-") || app_id.starts_with("jwm-shell-"))
        {
            return vec![crate::backend::api::WindowType::Dock];
        }

        if let Some(info) = layer_info {
            if info.exclusive_zone != 0 {
                return vec![crate::backend::api::WindowType::Dock];
            }
        }

        let cfg = crate::config::CONFIG.load();
        let bar_name = cfg.status_bar_name();
        if !bar_name.is_empty() && (title == bar_name || app_id == bar_name) {
            return vec![crate::backend::api::WindowType::Dock];
        }

        vec![crate::backend::api::WindowType::Normal]
    }

    fn get_layer_surface_info(
        &self,
        win: WindowId,
    ) -> Option<crate::backend::api::LayerSurfaceInfo> {
        unsafe { self.with_state_mut(|state| state.window_layer_info.get(&win).copied()) }
    }

    fn set_net_wm_state_flag(
        &self,
        win: WindowId,
        state: NetWmState,
        on: bool,
    ) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|wayland_state| wayland_state.set_window_net_state(win, state, on))?
        };
        self.request_flush();
        Ok(())
    }

    fn set_maximized_state(&self, win: WindowId, axes: MaximizeAxes) -> Result<(), BackendError> {
        // Stages xdg state without sending; the configure policy issues next
        // delivers it together with the maximized size.
        unsafe { self.with_state_mut(|s| s.set_window_maximized(win, axes))? };
        self.request_flush();
        Ok(())
    }

    fn is_fullscreen(&self, win: WindowId) -> bool {
        unsafe { self.with_state_mut(|state| state.window_is_fullscreen.get(&win).copied()) }
            .unwrap_or(false)
    }

    fn set_fullscreen_state(&self, win: WindowId, on: bool) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                state.window_is_fullscreen.insert(win, on);
                state.update_foreign_toplevel_fullscreen(win, on);
                if let Some(toplevel) = state.try_lookup_toplevel(win) {
                    toplevel.with_pending_state(|s| {
                        if on {
                            JwmWaylandState::set_toplevel_tiled_state(s, false);
                            s.states.set(xdg_toplevel::State::Fullscreen);
                        } else {
                            s.states.unset(xdg_toplevel::State::Fullscreen);
                            s.fullscreen_output = None;
                        }
                    });
                    toplevel.send_configure();
                } else if let Some(x11) = state.x11_surfaces.get(&win) {
                    let _ = x11.set_fullscreen(on);
                }
            });
        }
        self.request_flush();
        Ok(())
    }

    fn transient_for(&self, win: WindowId) -> Option<WindowId> {
        unsafe {
            self.with_state_mut(|state| {
                let toplevel = state.toplevels.get(&win)?;
                let parent_surface = toplevel.parent()?;
                state.surface_to_window.get(&parent_surface.id()).copied()
            })
        }
    }

    fn get_wm_hints(&self, _win: WindowId) -> Option<crate::backend::api::WmHints> {
        None
    }

    fn set_urgent_hint(&self, _win: WindowId, _urgent: bool) -> Result<(), BackendError> {
        Ok(())
    }

    fn fetch_normal_hints(
        &self,
        _win: WindowId,
    ) -> Result<Option<crate::backend::api::NormalHints>, BackendError> {
        Ok(None)
    }

    fn set_window_strut_top(
        &self,
        _win: WindowId,
        _top: u32,
        _start_x: u32,
        _end_x: u32,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn set_window_type_dock(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    fn clear_window_strut(&self, _win: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    fn get_wm_state(&self, _win: WindowId) -> Result<i64, BackendError> {
        Ok(1)
    }

    fn has_net_wm_state_flag(&self, win: WindowId, flag: NetWmState) -> Result<bool, BackendError> {
        Ok(unsafe { self.with_state_mut(|state| state.has_window_net_state(win, flag)) })
    }

    fn set_wm_state(&self, _win: WindowId, _state: i64) -> Result<(), BackendError> {
        Ok(())
    }

    fn set_client_info_props(
        &self,
        _win: WindowId,
        _tags: u32,
        _monitor_num: u32,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn get_window_pid(&self, win: WindowId) -> Option<u32> {
        unsafe { self.with_state_mut(|state| state.get_window_pid(win)) }
    }
}

// Return an owned event, never a queue guard across a policy callback.
fn pop_pending_event<T>(queue: &Mutex<VecDeque<T>>) -> Option<T> {
    queue.lock_safe().pop_front()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NestedImeSlot {
    AboveParent,
    Legacy,
}

fn nested_ime_parent_slot(
    mapped: bool,
    on_output: bool,
    terminal_exit: bool,
    legacy: bool,
) -> Option<NestedImeSlot> {
    if !mapped || !on_output || terminal_exit {
        return None;
    }
    Some(if legacy {
        NestedImeSlot::Legacy
    } else {
        NestedImeSlot::AboveParent
    })
}

/// The managed toplevel and surface origin used by the last successful submit.
struct NestedImePointerRegion {
    parent: WindowId,
    surface: wayland_server::Weak<WlSurface>,
    origin: Point<i32, Logical>,
    output: Rectangle<i32, Logical>,
}

fn nested_ime_pointer_focus(
    state: &JwmWaylandState,
    shared: &Mutex<SharedState>,
    location: Point<f64, Logical>,
    ordinary_hit: Option<WindowId>,
) -> Option<(WlSurface, Point<f64, Logical>)> {
    let parent = ordinary_hit?;
    let pointer = state.seat.get_pointer()?;
    // Only promote the popup over its own focused managed client. Higher
    // surfaces, an XDG grab, a WM overlay and ordinary drags take precedence.
    if state.session_locked
        || state.point_in_monitor_shade(location)
        || state.active_toplevel != Some(parent)
        || state.popup_grab_toplevel.is_some()
        || state.terminal_exit_visual.is_some()
        || state.popup_surface_under(location).is_some()
        || pointer.is_grabbed()
    {
        return None;
    }
    let shared = shared.lock_safe();
    if shared.system_ui_grab_active {
        return None;
    }
    shared.ime_pointer_regions.iter().find_map(|region| {
        if region.parent != parent || !region.output.to_f64().contains(location) {
            return None;
        }
        let root = region.surface.upgrade().ok()?;
        let (surface, origin) =
            under_from_surface_tree(&root, location, region.origin, WindowSurfaceType::ALL)?;
        Some((surface, origin.to_f64()))
    })
}

fn update_ime_button_capture(
    buttons: &mut HashSet<u32>,
    button: u32,
    pressed: bool,
    start: bool,
    retain_grab: bool,
) -> bool {
    if !pressed {
        return buttons.remove(&button);
    }
    if start || (retain_grab && !buttons.is_empty()) {
        buttons.insert(button);
        true
    } else {
        false
    }
}

pub struct WaylandWinitBackend {
    child_environment: crate::child_environment::ChildEnvironment,
    event_loop: SendWrapper<EventLoop<'static, JwmWaylandState>>,
    state: Box<JwmWaylandState>,
    #[allow(dead_code)]
    socket_name: Option<String>,

    pending_events: Arc<Mutex<VecDeque<BackendEvent>>>,
    flush_tx: Sender<()>,
    flush_pending: Arc<AtomicBool>,

    shared: Arc<Mutex<SharedState>>,
    exit_requested: Arc<AtomicBool>,

    output: Output,
    winit_backend: WinitGraphicsBackend<GlesRenderer>,
    eva_output_probe: crate::backend::eva_x11_output::EvaX11OutputProbe,
    host_surface_presented: bool,
    damage_tracker: OutputDamageTracker,

    surfaces_on_output: HashSet<wayland_server::Weak<WlSurface>>,

    cursor_id: Id,
    /// Stable id of the session-lock shield, so a static locked screen
    /// stays damage-free between frames.
    lock_shield_id: Id,
    cursor_size: i32,

    needs_render: bool,
    dock_preview: Option<crate::backend::wayland::preview::Preview>,
    eva_overlay: crate::backend::wayland::eva::EvaElement,
    companion_node: crate::backend::wayland::eva::CompanionElement,
    preview_edge: xbar_core::BarEdge,
    screenshot_requests: crate::backend::compositor_common::screenshot::ScreenshotQueue,
    background_id: Id,

    window_ops: Box<dyn WindowOps>,
    input_ops: Box<dyn InputOps>,
    property_ops: Box<dyn PropertyOps>,
    output_ops: Box<dyn OutputOps>,
    key_ops: Box<dyn KeyOps>,
    cursor_provider: Box<dyn CursorProvider>,
    color_allocator: Box<dyn ColorAllocator>,

    // NOTE: Field drop order matters.
    // On some EGL stacks (notably NVIDIA + egl-wayland), the EGL display drop path may call
    // `eglUnbindWaylandDisplayWL`, which expects the Wayland `wl_display` to still be alive.
    // Keep `display`/`display_handle` *after* the EGL/GLES renderer (`winit_backend`) so they
    // outlive it; declaring them first previously segfaulted on clean shutdown.
    _display: Rc<RefCell<Display<JwmWaylandState>>>,
    _display_handle: DisplayHandle,
}

unsafe impl Send for WaylandWinitBackend {}

/// Diagnostic only. Return one delay to the half-frame mark, never a repeat
/// interval. A frame that spent its half budget already skips the extra poll.
fn delay_to_midpoint(elapsed: Duration, frame_budget: Duration) -> Option<Duration> {
    let midpoint = frame_budget / 2;
    midpoint
        .checked_sub(elapsed)
        .filter(|delay| !delay.is_zero())
}

/// Compute remaining sleep from the original tick start after the mid-poll
/// attempt, so logging or dispatch cost never moves the target deadline.
fn remainder_to_original_deadline(elapsed: Duration, frame_budget: Duration) -> Duration {
    frame_budget.saturating_sub(elapsed)
}
impl WaylandWinitBackend {
    // Never handle the policy FIFO or render at the diagnostic midpoint. Only
    // flush the protocol immediately when this bounded poll observed a wheel.
    fn diagnostic_midpoint_poll(
        &mut self,
        start: std::time::Instant,
        frame_budget: Duration,
        midpoint_wait: Duration,
    ) -> Result<(), BackendError> {
        wheel_phase_probe::sleep_start();
        std::thread::sleep(midpoint_wait);
        wheel_phase_probe::wake();

        if start.elapsed() < frame_budget && !self.exit_requested.load(Ordering::SeqCst) {
            let prior_wheels = wheel_phase_probe::begin_midpoll();
            let result = self
                .event_loop
                .dispatch(Some(Duration::ZERO), &mut *self.state);
            let saw_wheel = wheel_phase_probe::finish_midpoll(prior_wheels);
            result.map_err(|e| BackendError::Other(Box::new(e)))?;
            if saw_wheel && let Err(err) = self._display.borrow_mut().flush_clients() {
                log::debug!("diagnostic midpoint flush_clients failed: {err:?}");
            }
        }

        let remainder = remainder_to_original_deadline(start.elapsed(), frame_budget);
        if !remainder.is_zero() && !self.exit_requested.load(Ordering::SeqCst) {
            wheel_phase_probe::sleep_start();
            std::thread::sleep(remainder);
            wheel_phase_probe::wake();
        }

        Ok(())
    }

    fn request_flush(&self) {
        if !self.flush_pending.swap(true, Ordering::SeqCst) {
            let _ = self.flush_tx.send(());
        }
    }

    fn update_single_output(&mut self, width: i32, height: i32, emit_events: bool) {
        let mut shared = self.shared.lock_safe();
        let key: u64 = 0;
        let id = if let Some(id) = shared.output_key_to_id.get(&key).copied() {
            id
        } else {
            let raw = shared.next_output_raw;
            shared.next_output_raw = shared.next_output_raw.wrapping_add(1);
            let id = OutputId(raw);
            shared.output_key_to_id.insert(key, id);
            id
        };

        let info = OutputInfo {
            id,
            name: "winit".into(),
            x: 0,
            y: 0,
            width,
            height,
            // The nested compositor output has its own scale, independent of
            // the outer host window's toolkit DPI. Advertise the same value
            // native clients receive through wl_output/xdg-output.
            scale: self.output.current_scale().fractional_scale() as f32,
            refresh_rate: 60_000,
            transform: 0,
            hdr_capable: true,
            hdr_metadata: None,
            identity: crate::backend::api::OutputIdentity::connector_only("winit"),
            physical_width_mm: 0,
            physical_height_mm: 0,
            preferred_width: 0,
            preferred_height: 0,
            preferred_refresh_mhz: 0,
        };

        if emit_events {
            let mut q = self.pending_events.lock_safe();
            if shared.outputs.is_empty() {
                q.push_back(BackendEvent::OutputAdded(info.clone()));
                q.push_back(BackendEvent::ScreenLayoutChanged);
            } else {
                q.push_back(BackendEvent::OutputChanged(info.clone()));
                q.push_back(BackendEvent::ScreenLayoutChanged);
            }
        }

        shared.outputs = vec![info];
    }

    fn render_if_needed(&mut self) -> Result<(), BackendError> {
        if self
            .dock_preview
            .is_some_and(|preview| preview.deadline <= std::time::Instant::now())
        {
            self.dock_preview = None;
            self.needs_render = true;
        }
        if !self.needs_render && !self.state.needs_redraw && !self.eva_overlay.needs_frame() {
            return Ok(());
        }

        let Some(mode) = self.output.current_mode() else {
            return Ok(());
        };

        let out_w = mode.size.w;
        let out_h = mode.size.h;

        let scale = Scale::from(self.output.current_scale().fractional_scale());
        let ox = 0;
        let oy = 0;
        let output_rect_global =
            Rectangle::<i32, Logical>::new((ox, oy).into(), (out_w, out_h).into());

        let mut elements: Vec<WinitRenderElement<GlesRenderer>> = Vec::new();
        #[allow(
            clippy::mutable_key_type,
            reason = "Wayland Weak hashes by stable protocol-object identity; a set is required for frame visibility and output enter/leave differences"
        )]
        let mut visible_surfaces: HashSet<wayland_server::Weak<WlSurface>> = HashSet::new();
        let mut frame_roots: Vec<WlSurface> = Vec::new();

        // Cursor (top-most). Rendered by us.
        {
            let cursor_pos = self
                .state
                .pointer_location
                .to_physical(scale)
                .to_i32_round::<i32>();
            let cursor_geo: Rectangle<i32, Physical> = Rectangle::new(
                (cursor_pos.x - ox, cursor_pos.y - oy).into(),
                (self.cursor_size, self.cursor_size).into(),
            );
            let cursor = SolidColorRenderElement::new(
                self.cursor_id.clone(),
                cursor_geo,
                0usize,
                Color32F::new(0.95, 0.95, 0.95, 1.0),
                Kind::Cursor,
            );
            elements.push(WinitRenderElement::Solid(cursor));
        }

        // Session lock: the lock surface over an opaque shield, in front of
        // every client, exactly as the DRM path draws it. The shield alone
        // covers an output the locker has no surface on yet.
        let locked_epoch = self
            .state
            .session_locked
            .then_some(self.state.session_lock_epoch);
        if locked_epoch.is_none() {
            if let Some(element) = self.companion_node.render(self.winit_backend.renderer()) {
                elements.push(WinitRenderElement::Eva(element));
            }

            if let Some(element) = self
                .eva_overlay
                .render(self.winit_backend.renderer(), (out_w, out_h))
            {
                elements.push(WinitRenderElement::Eva(element));
            }
        }
        if locked_epoch.is_some() {
            let lock_root = self
                .state
                .lock_surfaces
                .get(&self.output.name())
                .filter(|lock_surface| lock_surface.alive())
                .map(|lock_surface| lock_surface.wl_surface().clone());
            if let Some(surface) = lock_root {
                frame_roots.push(surface.clone());
                with_surface_tree_downward(
                    &surface,
                    (),
                    |_, _, _| TraversalAction::DoChildren(()),
                    |child_surface, child_states, _| {
                        let data = child_states
                            .data_map
                            .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                        );
                        let Some(data) = data else {
                            return;
                        };
                        if data.lock_safe().view().is_some() {
                            self.output.enter(child_surface);
                            visible_surfaces.insert(child_surface.downgrade());
                        }
                    },
                    |_, _, _| true,
                );
                let tree = SurfaceTree::from_surface(&surface);
                let lock_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                    AsRenderElements::<GlesRenderer>::render_elements(
                        &tree,
                        self.winit_backend.renderer(),
                        Point::<i32, Physical>::from((0, 0)),
                        scale,
                        1.0,
                    );
                elements.extend(lock_elements.into_iter().map(WinitRenderElement::Surface));
            }
            elements.push(WinitRenderElement::Solid(SolidColorRenderElement::new(
                self.lock_shield_id.clone(),
                Rectangle::<i32, Physical>::from_size((out_w, out_h).into()),
                0usize,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
                Kind::Unspecified,
            )));
        }

        // Layer surfaces above normal windows.
        {
            let map = layer_map_for_output(&self.output);
            for layer in [WlrLayer::Overlay, WlrLayer::Top] {
                for ls in map.layers_on(layer) {
                    let Some(geo) = map.layer_geometry(ls) else {
                        continue;
                    };
                    let rect_global = Rectangle::<i32, Logical>::new(
                        (ox + geo.loc.x, oy + geo.loc.y).into(),
                        geo.size,
                    );
                    if !rect_global.overlaps(output_rect_global) {
                        continue;
                    }

                    let surface = ls.wl_surface().clone();
                    frame_roots.push(surface.clone());

                    with_surface_tree_downward(
                        &surface,
                        (),
                        |_, _, _| TraversalAction::DoChildren(()),
                        |child_surface, child_states, _| {
                            let data = child_states
                                .data_map
                                .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>();
                            let Some(data) = data else {
                                return;
                            };
                            if data.lock_safe().view().is_some() {
                                self.output.enter(child_surface);
                                visible_surfaces.insert(child_surface.downgrade());
                            }
                        },
                        |_, _, _| true,
                    );

                    let location: Point<i32, Physical> = (geo.loc.x, geo.loc.y).into();
                    let tree = SurfaceTree::from_surface(&surface);
                    let layer_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                        AsRenderElements::<GlesRenderer>::render_elements(
                            &tree,
                            self.winit_backend.renderer(),
                            location,
                            scale,
                            1.0,
                        );
                    elements.extend(layer_elements.into_iter().map(WinitRenderElement::Surface));
                }
            }
        }

        if let Some(preview) = self.dock_preview
            && let Some((preview_elements, surface)) = crate::backend::wayland::preview::render(
                self.winit_backend.renderer(),
                &self.state,
                preview,
                out_w,
                out_h,
                self.preview_edge,
            )
        {
            frame_roots.push(surface.clone());
            with_surface_tree_downward(
                &surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |child, _, _| {
                    self.output.enter(child);
                    visible_surfaces.insert(child.downgrade());
                },
                |_, _, _| true,
            );
            elements.extend(
                preview_elements
                    .into_iter()
                    .map(WinitRenderElement::Preview),
            );
        }

        let ime_anchors: Vec<_> = if locked_epoch.is_none() {
            self.state
                .im_popup_positions()
                .into_iter()
                .filter_map(|anchor| {
                    let parent = anchor.parent_window;
                    let legacy = self.state.layer_surfaces.contains_key(&parent)
                        || self.state.x11_surfaces.contains_key(&parent);
                    let bounds = self.state.nested_drawing_geometry(parent).map(|geo| {
                        Rectangle::<i32, Logical>::new(
                            (geo.x, geo.y).into(),
                            (geo.w as i32, geo.h as i32).into(),
                        )
                    });
                    let exit_visual = self
                        .state
                        .terminal_exit_visual
                        .is_some_and(|(id, _)| id == parent);
                    let slot = nested_ime_parent_slot(
                        self.state.mapped_windows.contains(&parent),
                        bounds.is_some_and(|rect| rect.overlaps(output_rect_global)),
                        exit_visual,
                        legacy,
                    )?;
                    Some((anchor, slot))
                })
                .collect()
        } else {
            Vec::new()
        };
        let output = &self.output;
        let mut ime_pointer_regions = Vec::new();
        let render_ime =
            |anchor: &crate::backend::wayland::state::ImPopupAnchor,
             renderer: &mut GlesRenderer,
             frame_roots: &mut Vec<WlSurface>,
             visible_surfaces: &mut HashSet<wayland_server::Weak<WlSurface>>,
             elements: &mut Vec<WinitRenderElement<GlesRenderer>>| {
                let im_surface = anchor.surface.clone();
                frame_roots.push(im_surface.clone());
                with_surface_tree_downward(
                    &im_surface,
                    (),
                    |_, _, _| TraversalAction::DoChildren(()),
                    |child_surface, child_states, _| {
                        let data = child_states
                            .data_map
                            .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                        );
                        let Some(data) = data else {
                            return;
                        };
                        if data.lock_safe().view().is_some() {
                            output.enter(child_surface);
                            visible_surfaces.insert(child_surface.downgrade());
                        }
                    },
                    |_, _, _| true,
                );
                // Flip the candidate box above the cursor on bottom overflow; clamp x.
                let bbox = smithay::desktop::utils::bbox_from_surface_tree(
                    &im_surface,
                    Point::<i32, Logical>::from((0, 0)),
                );
                let pw = bbox.size.w.max(1);
                let ph = bbox.size.h.max(1);
                let bx = (anchor.x + bbox.loc.x)
                    .min(anchor.area_right - pw)
                    .max(anchor.area_left);
                let below_top = anchor.cursor_bottom + bbox.loc.y;
                let by = if below_top + ph <= anchor.area_bottom {
                    below_top
                } else {
                    (anchor.cursor_top - ph).max(anchor.area_top)
                };
                let abs_x = bx - bbox.loc.x;
                let abs_y = by - bbox.loc.y;
                let location: Point<i32, Physical> = (abs_x - ox, abs_y - oy).into();
                let tree = SurfaceTree::from_surface(&im_surface);
                let im_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                    AsRenderElements::<GlesRenderer>::render_elements(
                        &tree, renderer, location, scale, 1.0,
                    );
                let drawable = !im_elements.is_empty();
                elements.extend(im_elements.into_iter().map(WinitRenderElement::Surface));
                drawable.then(|| NestedImePointerRegion {
                    parent: anchor.parent_window,
                    surface: im_surface.downgrade(),
                    origin: (abs_x, abs_y).into(),
                    output: output_rect_global,
                })
            };
        let drawing_order = self.state.nested_drawing_order();
        for win in &drawing_order {
            // Layer surfaces are already composed in their dedicated passes;
            // policy raising a Dock must not paint translucent panels twice.
            if self.state.layer_surfaces.contains_key(win) {
                continue;
            }
            if !self.state.mapped_windows.contains(win) {
                continue;
            }
            let Some(geo) = self.state.nested_drawing_geometry(*win) else {
                continue;
            };
            let Some(surface) = self.state.surface_for_window(*win) else {
                continue;
            };

            // Render popups belonging to this toplevel above it.
            let popup_rects = if self
                .state
                .terminal_exit_visual
                .is_some_and(|(id, _)| id == *win)
            {
                Vec::new()
            } else {
                self.state.popup_rects_for_toplevel(*win)
            };
            for (popup_surface, popup_rect) in popup_rects {
                if !popup_rect.overlaps(output_rect_global) {
                    continue;
                }

                frame_roots.push(popup_surface.clone());

                with_surface_tree_downward(
                    &popup_surface,
                    (),
                    |_, _, _| TraversalAction::DoChildren(()),
                    |child_surface, child_states, _| {
                        let data = child_states
                            .data_map
                            .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                        );
                        let Some(data) = data else {
                            return;
                        };
                        if data.lock_safe().view().is_some() {
                            self.output.enter(child_surface);
                            visible_surfaces.insert(child_surface.downgrade());
                        }
                    },
                    |_, _, _| true,
                );

                let location: Point<i32, Physical> =
                    (popup_rect.loc.x - ox, popup_rect.loc.y - oy).into();
                let tree = SurfaceTree::from_surface(&popup_surface);
                let popup_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                    AsRenderElements::<GlesRenderer>::render_elements(
                        &tree,
                        self.winit_backend.renderer(),
                        location,
                        scale,
                        1.0,
                    );
                elements.extend(popup_elements.into_iter().map(WinitRenderElement::Surface));
            }

            let win_rect = Rectangle::<i32, Logical>::new(
                (geo.x, geo.y).into(),
                (geo.w as i32, geo.h as i32).into(),
            );
            if !win_rect.overlaps(output_rect_global) {
                continue;
            }

            // DamageTracker consumes front-to-back elements. Keep IM popups
            // above their own mapped client, below its xdg popups and higher
            // surfaces; don't promote stale anchors from hidden windows.
            for (anchor, _) in ime_anchors.iter().filter(|(anchor, slot)| {
                *slot == NestedImeSlot::AboveParent && anchor.parent_window == *win
            }) {
                if let Some(region) = render_ime(
                    anchor,
                    self.winit_backend.renderer(),
                    &mut frame_roots,
                    &mut visible_surfaces,
                    &mut elements,
                ) {
                    ime_pointer_regions.push(region);
                }
            }

            frame_roots.push(surface.clone());

            with_surface_tree_downward(
                &surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |child_surface, child_states, _| {
                    let data = child_states
                        .data_map
                        .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                    );
                    let Some(data) = data else {
                        return;
                    };
                    if data.lock_safe().view().is_some() {
                        self.output.enter(child_surface);
                        visible_surfaces.insert(child_surface.downgrade());
                    }
                },
                |_, _, _| true,
            );

            let location: Point<i32, Physical> = (geo.x - ox, geo.y - oy).into();
            let tree = SurfaceTree::from_surface(&surface);
            let win_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                AsRenderElements::<GlesRenderer>::render_elements(
                    &tree,
                    self.winit_backend.renderer(),
                    location,
                    scale,
                    1.0,
                );
            elements.extend(win_elements.into_iter().map(WinitRenderElement::Surface));

            // Server-side borders for tiling WM.
            if geo.border > 0 {
                let bw = geo.border as i32;
                let [cr, cg, cb, ca] = self
                    .state
                    .window_border_color
                    .get(win)
                    .copied()
                    .unwrap_or([0.3, 0.3, 0.35, 1.0]);
                let border_color = Color32F::new(cr, cg, cb, ca);
                let full_geo: Rectangle<i32, Physical> = Rectangle::new(
                    (geo.x - ox - bw, geo.y - oy - bw).into(),
                    (geo.w as i32 + 2 * bw, geo.h as i32 + 2 * bw).into(),
                );
                elements.push(WinitRenderElement::Solid(SolidColorRenderElement::new(
                    Id::new(),
                    full_geo,
                    0usize,
                    border_color,
                    Kind::Unspecified,
                )));
            }
        }

        // Keep known legacy layers/XWayland in their previous position, but
        // require that their real parent surface rendered on this output.
        // Native anchors which did not match a drawn parent never fall back.
        for (anchor, _) in ime_anchors
            .iter()
            .filter(|(_, slot)| *slot == NestedImeSlot::Legacy)
        {
            if !self
                .state
                .surface_for_window(anchor.parent_window)
                .is_some_and(|parent| visible_surfaces.contains(&parent.downgrade()))
            {
                continue;
            }
            let _ = render_ime(
                anchor,
                self.winit_backend.renderer(),
                &mut frame_roots,
                &mut visible_surfaces,
                &mut elements,
            );
        }

        for gone in self.surfaces_on_output.difference(&visible_surfaces) {
            if let Ok(surf) = gone.upgrade() {
                self.output.leave(&surf);
            }
        }
        self.surfaces_on_output.clone_from(&visible_surfaces);

        // No effects compositor owns a wallpaper on this path.
        let bg_geo = Rectangle::<i32, Physical>::from_size((out_w, out_h).into());
        let bg = SolidColorRenderElement::new(
            self.background_id.clone(),
            bg_geo,
            0usize,
            Color32F::new(0.0, 0.0, 0.0, 1.0),
            Kind::Unspecified,
        );
        elements.push(WinitRenderElement::Solid(bg));

        // NOTE: `WinitGraphicsBackend::buffer_age()` is only meaningful *after* binding.
        // Querying it before bind will call `eglQuerySurface` while no surface is current on
        // some drivers (notably NVIDIA), which can spam `EGL_BAD_SURFACE` and break damage logic.
        // Using `age = 0` forces a conservative full redraw.
        let age = 0;

        self.shared.lock_safe().ime_pointer_regions.clear();
        let submit_damage: Option<Vec<Rectangle<i32, Physical>>>;
        {
            let (renderer, mut fb) = self
                .winit_backend
                .bind()
                .map_err(|e| BackendError::Other(Box::new(e)))?;

            let res = self
                .damage_tracker
                .render_output(
                    renderer,
                    &mut fb,
                    age,
                    &elements,
                    Color32F::new(0.0, 0.0, 0.0, 1.0),
                )
                .map_err(|e| BackendError::Other(Box::new(e)))?;

            submit_damage = res.damage.cloned();
            crate::backend::wayland::capture::drain(
                renderer,
                &fb,
                &mut self.screenshot_requests,
                out_w as u32,
                out_h as u32,
            );
        }

        if let Err(err) = self.winit_backend.submit(submit_damage.as_deref()) {
            self.host_surface_presented = false;
            log::warn!("[wayland-winit] submit failed: {err:?}");
            self.needs_render = true;
            return Ok(());
        }

        wheel_phase_probe::note_successful_submit();
        self.host_surface_presented = true;
        self.shared.lock_safe().ime_pointer_regions = ime_pointer_regions;
        // The host presents what was just submitted: a locked frame pays the
        // pending session lock its `locked` confirmation.
        if let Some(epoch) = locked_epoch {
            let output_name = self.output.name();
            self.state.note_locked_frame_presented(&output_name, epoch);
        }

        // Send frame callbacks after a successful submit.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or(std::time::Duration::ZERO);
        let throttle = self.output.current_mode().and_then(|m| {
            if m.refresh > 0 {
                Some(Duration::from_secs_f64(1_000f64 / m.refresh as f64))
            } else {
                None
            }
        });
        let output = self.output.clone();
        #[allow(
            clippy::mutable_key_type,
            reason = "Wayland Weak hashes by stable protocol-object identity; moving the visibility set into the callback preserves constant-time membership checks"
        )]
        let visible = visible_surfaces;
        for root in &frame_roots {
            send_frames_surface_tree(root, &output, now, throttle, |surface, states| {
                let data = states
                    .data_map
                    .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                );
                let Some(data) = data else {
                    return None;
                };
                if data.lock_safe().view().is_none() {
                    return None;
                }
                if visible.contains(&surface.downgrade()) {
                    Some(output.clone())
                } else {
                    None
                }
            });
        }

        self.needs_render = false;
        self.state.needs_redraw = false;
        self.request_flush();
        Ok(())
    }

    pub fn new() -> Result<Self, BackendError> {
        let child_environment = crate::child_environment::ChildEnvironment::for_nested_host();
        let event_loop: EventLoop<'static, JwmWaylandState> =
            EventLoop::try_new().map_err(|e| BackendError::Other(Box::new(e)))?;
        let display = Rc::new(RefCell::new(
            Display::new().map_err(|e| BackendError::Other(Box::new(e)))?,
        ));
        let display_handle = display.borrow().handle();

        let (flush_tx, flush_rx) = channel::channel::<()>();
        let flush_pending = Arc::new(AtomicBool::new(false));
        {
            let display = display.clone();
            let flush_pending = flush_pending.clone();
            event_loop
                .handle()
                .insert_source(flush_rx, move |_, _, _state| {
                    if let Err(err) = display.borrow_mut().flush_clients() {
                        log::debug!("wayland flush_clients failed: {err:?}");
                    }
                    flush_pending.store(false, Ordering::SeqCst);
                })
                .map_err(|e| {
                    BackendError::Message(format!(
                        "calloop insert_source(wayland flush) failed: {e}"
                    ))
                })?;
        }

        let wayland_poll_fd = {
            use std::os::fd::AsFd as _;
            smithay::reexports::rustix::io::dup(display.borrow().as_fd())
                .map_err(|e| BackendError::Other(Box::new(e)))?
        };
        {
            let display = display.clone();
            let flush_tx = flush_tx.clone();
            let flush_pending = flush_pending.clone();
            event_loop
                .handle()
                .insert_source(
                    Generic::new(wayland_poll_fd, Interest::READ, Mode::Level),
                    move |_, _, state| {
                        if let Err(err) = display.borrow_mut().dispatch_clients(state) {
                            log::warn!("wayland dispatch_clients failed: {err:?}");
                        }
                        if !flush_pending.swap(true, Ordering::SeqCst) {
                            let _ = flush_tx.send(());
                        }
                        Ok(PostAction::Continue)
                    },
                )
                .map_err(|e| {
                    BackendError::Message(format!(
                        "calloop insert_source(wayland display) failed: {e}"
                    ))
                })?;
        }

        let shared = Arc::new(Mutex::new(SharedState::default()));
        let pending_events = Arc::new(Mutex::new(VecDeque::<BackendEvent>::new()));

        // Prepare key binding suppression table (like X11 grabs) for the Wayland path.
        {
            let allowed_mods = Mods::SHIFT
                | Mods::CONTROL
                | Mods::ALT
                | Mods::SUPER
                | Mods::MOD2
                | Mods::MOD3
                | Mods::MOD5;

            let key_bindings = CONFIG
                .load()
                .get_keys()
                .into_iter()
                .map(|k| (k.mask & allowed_mods, k.key_sym))
                .collect::<Vec<_>>();

            let mut s = shared.lock_safe();
            s.key_bindings = key_bindings;
        }

        let seat_name = "winit".to_string();
        let (wayland_state, socket_name) = JwmWaylandState::init(
            &display_handle,
            event_loop.handle(),
            pending_events.clone(),
            flush_tx.clone(),
            flush_pending.clone(),
            seat_name,
            true,
            // The nested winit frame loop does not drain the capture queues;
            // do not advertise capture globals clients could never complete.
            false,
        )
        .map_err(|e| BackendError::Message(format!("wayland init failed: {e}")))?;

        // The host process environment remains unchanged while winit creates its host window.
        // winit reads WAYLAND_DISPLAY during init; if we point it at our own newly-created server
        // socket, it may try to connect to itself and no host window will appear.
        let _host_wayland_display = std::env::var_os("WAYLAND_DISPLAY");

        let mut state = Box::new(wayland_state);

        let (mut winit_backend, winit_event_loop): (
            WinitGraphicsBackend<GlesRenderer>,
            WinitEventLoop,
        ) = smithay_winit::init::<GlesRenderer>()
            .map_err(|e| BackendError::Message(format!("winit init failed: {e}")))?;
        winit_backend.window().set_title("JWM (wayland-winit)");

        // Default the nested window to the current monitor's full resolution
        // instead of smithay's hardcoded 1280x800. A plain inner-size request is
        // ignored by Wayland hosts (the compositor owns window sizing), so go
        // borderless-fullscreen on the current monitor; this works on both X11 and
        // Wayland hosts. The WinitEvent::Resized handler picks up the real size.
        winit_backend.window().set_fullscreen(Some(
            smithay::reexports::winit::monitor::Fullscreen::Borderless(None),
        ));

        log::info!(
            "[wayland-winit] host window created (initial size: {:?})",
            winit_backend.window_size()
        );

        if let Some(name) = socket_name.as_deref() {
            child_environment.set("WAYLAND_DISPLAY", name);
        }
        crate::backend::wayland::xwayland::start_nested(
            &display_handle,
            event_loop.handle(),
            child_environment.clone(),
        )?;

        let _ = winit_backend.renderer().bind_wl_display(&display_handle);

        let size = winit_backend.window_size();
        let mode = WlMode {
            size: (size.w, size.h).into(),
            refresh: 60_000,
        };

        let output = Output::new(
            "winit".to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "JWM".into(),
                model: "Winit".into(),
                serial_number: "Unknown".into(),
            },
        );
        let _global = output.create_global::<JwmWaylandState>(&display_handle);
        // Smithay's winit backend renders into an OpenGL surface with inverted coordinate system.
        // Following Anvil, mark the output as Flipped180 so rendering matches compositor coordinates.
        output.change_current_state(
            Some(mode),
            Some(Transform::Flipped180),
            None,
            Some((0, 0).into()),
        );
        output.set_preferred(mode);

        state.outputs = vec![output.clone()];
        state.output_rects = vec![smithay::utils::Rectangle::new(
            (0, 0).into(),
            (mode.size.w, mode.size.h).into(),
        )];
        state.needs_redraw = true;

        let exit_requested = Arc::new(AtomicBool::new(false));
        {
            let exit_requested = exit_requested.clone();
            let shared = shared.clone();
            let pending_events = pending_events.clone();
            let flush_tx = flush_tx.clone();
            let flush_pending = flush_pending.clone();
            let output_clone = output.clone();

            event_loop
                .handle()
                .insert_source(winit_event_loop, move |event, _, state| {
                    match event {
                        WinitEvent::Focus(focused) => {
                            shared.lock_safe().host_focused=focused;
                            let debug_keys = std::env::var("JWM_DEBUG_KEYS")
                                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                                .unwrap_or(false);

                            if !focused {
                                let serial = SCOUNTER.next_serial();
                                if let Some(kbd) = state.seat.get_keyboard() {
                                    if debug_keys {
                                        let pressed = kbd.pressed_keys();
                                        let mods = kbd.modifier_state();
                                        let cached_mods = shared.lock().ok().map(|s| s.mods_state);
                                        log::info!(
                                            "[winit] focus_lost: pressed_keys={} smithay_mods={:?} cached_mods=0x{:x}",
                                            pressed.len(),
                                            mods,
                                            cached_mods.unwrap_or(0)
                                        );
                                    }

                                    // Drop focus so nothing receives synthetic releases.
                                    kbd.set_focus(state, None, serial);

                                    // Release any keys Smithay still considers pressed.
                                    let pressed = kbd.pressed_keys();
                                    for key in pressed {
                                        kbd.input(
                                            state,
                                            key,
                                            smithay::backend::input::KeyState::Released,
                                            serial,
                                            InputTime::from_millis(0),
                                            |_, _, _| FilterResult::<()>::Forward,
                                        );
                                    }

                                    // And explicitly reset modifiers.
                                    let _ = kbd.set_modifier_state(ModifiersState::default());
                                }

                                if let Ok(mut s) = shared.lock() {
                                    s.mods_state = 0;
                                    s.suppressed_keycodes.clear();
                                }
                            } else {
                                if let Ok(mut s) = shared.lock() {
                                    s.suppressed_keycodes.clear();
                                }

                                if debug_keys {
                                    if let Some(kbd) = state.seat.get_keyboard() {
                                        let mods = kbd.modifier_state();
                                        let cached_mods = shared.lock().ok().map(|s| s.mods_state);
                                        log::info!(
                                            "[winit] focus_gained: smithay_mods={:?} cached_mods=0x{:x}",
                                            mods,
                                            cached_mods.unwrap_or(0)
                                        );
                                    }
                                }
                            }
                        }
                        WinitEvent::CloseRequested => {
                            exit_requested.store(true, Ordering::SeqCst);
                        }
                        WinitEvent::Resized { size, .. } => {
                            let mode = WlMode {
                                size: (size.w, size.h).into(),
                                refresh: 60_000,
                            };
                            if let Some(old) = output_clone.current_mode() {
                                output_clone.delete_mode(old);
                            }
                            output_clone.change_current_state(
                                Some(mode),
                                Some(Transform::Flipped180),
                                None,
                                Some((0, 0).into()),
                            );
                            output_clone.set_preferred(mode);

                            state.output_rects = vec![smithay::utils::Rectangle::new(
                                (0, 0).into(),
                                (mode.size.w, mode.size.h).into(),
                            )];
                            state.needs_redraw = true;
                            // Lock surfaces take the new window size.
                            state.refresh_output_dependent_state();

                            let id = {
                                let mut s = shared.lock_safe();
                                if let Some(id) = s.output_key_to_id.get(&0).copied() {
                                    id
                                } else {
                                    let raw = s.next_output_raw;
                                    s.next_output_raw = s.next_output_raw.wrapping_add(1);
                                    let id = OutputId(raw);
                                    s.output_key_to_id.insert(0, id);
                                    id
                                }
                            };

                            let info = OutputInfo {
                                id,
                                name: "winit".into(),
                                x: 0,
                                y: 0,
                                width: mode.size.w,
                                height: mode.size.h,
                                scale: output_clone.current_scale().fractional_scale() as f32,
                                refresh_rate: 60_000,
                                transform: 0,
                                hdr_capable: true,
                                hdr_metadata: None,
                                identity: crate::backend::api::OutputIdentity::connector_only(
                                    "winit",
                                ),
                                physical_width_mm: 0,
                                physical_height_mm: 0,
                                preferred_width: 0,
                                preferred_height: 0,
                                preferred_refresh_mhz: 0,
                            };
                            {
                                let mut s = shared.lock_safe();
                                s.outputs = vec![info.clone()];
                            }
                            let mut q = pending_events.lock_safe();
                            q.push_back(BackendEvent::OutputChanged(info));
                            q.push_back(BackendEvent::ScreenLayoutChanged);
                        }
                        WinitEvent::Redraw => {
                            state.needs_redraw = true;
                        }
                        WinitEvent::Input { 0: event } => {
                            process_input_event_windowed(event, state, &shared, &pending_events);

                            // Input events can enqueue Wayland protocol messages; flush them promptly.
                            if !flush_pending.swap(true, Ordering::SeqCst) {
                                let _ = flush_tx.send(());
                            }
                        }
                    }
                    ()
                })
                .map_err(|e| BackendError::Message(format!("calloop insert_source(winit) failed: {e}")))?;
        }

        let mut backend = Self {
            child_environment,
            _display: display,
            _display_handle: display_handle,
            event_loop: SendWrapper(event_loop),
            state,
            socket_name,

            pending_events,
            flush_tx,
            flush_pending,

            shared,
            exit_requested,

            output: output.clone(),
            winit_backend,
            eva_output_probe: crate::backend::eva_x11_output::EvaX11OutputProbe::new(),
            host_surface_presented: false,
            damage_tracker: OutputDamageTracker::from_output(&output),

            surfaces_on_output: HashSet::new(),

            cursor_id: Id::new(),
            lock_shield_id: Id::new(),
            // Nested backend draws a simple solid-square pointer; honor the
            // configured size so it tracks the [appearance] cursor_size setting.
            cursor_size: crate::config::CONFIG.load().resolved_cursor().1 as i32,

            needs_render: true,
            dock_preview: None,
            eva_overlay: Default::default(),
            companion_node: Default::default(),
            preview_edge: xbar_core::BarEdge::Top,
            screenshot_requests: Default::default(),
            background_id: Id::new(),

            window_ops: Box::new(wayland_dummy_ops::DummyWindowOps),
            input_ops: Box::new(wayland_dummy_ops::DummyInputOps),
            property_ops: Box::new(wayland_dummy_ops::DummyPropertyOps),
            output_ops: Box::new(wayland_dummy_ops::DummyOutputOps),
            key_ops: Box::new(wayland_dummy_ops::DummyKeyOps),
            cursor_provider: Box::new(wayland_dummy_ops::DummyCursorProvider),
            color_allocator: Box::new(wayland_dummy_ops::DummyColorAllocator),
        };

        backend.update_single_output(mode.size.w, mode.size.h, true);
        backend.output_ops = Box::new(WaylandOutputOps {
            shared: backend.shared.clone(),
        });

        // Answer the pointer/modifier query from the state the input handler
        // already keeps, the way `UdevInputOps` does. A zero modifier mask
        // reads to `Jwm::window_switcher` as "nothing held", which commits
        // Alt+Tab in the same call that opens it.
        backend.input_ops = Box::new(wayland_dummy_ops::SharedInputOps::new({
            let shared = backend.shared.clone();
            move || {
                let s = shared.lock_safe();
                wayland_dummy_ops::SharedInputSnapshot {
                    pointer_x: s.pointer_x,
                    pointer_y: s.pointer_y,
                    mods: s.mods_state,
                }
            }
        }));

        backend.key_ops = Box::new(wayland_key_ops::BindingAwareKeyOps::new(
            Box::new(wayland_key_ops::UdevKeyOps::new()?),
            {
                let shared = backend.shared.clone();
                move |bindings| shared.lock_safe().replace_key_bindings(bindings)
            },
        ));
        // Suppression must use the exact unmodified keymap policy uses, including
        // non-Latin configured layouts, rather than the current modified symbol.
        {
            let mut shared = backend.shared.lock_safe();
            for keycode in u8::MIN..=u8::MAX {
                shared.keysym_table[keycode as usize] =
                    backend.key_ops.keysym_from_keycode(keycode)?;
            }
        }

        let state_ptr: *mut JwmWaylandState = &mut *backend.state;
        backend.window_ops = Box::new(WaylandWindowOps {
            state: SendWrapper(state_ptr),
            flush_tx: backend.flush_tx.clone(),
            flush_pending: backend.flush_pending.clone(),
        });

        backend.property_ops = Box::new(WaylandPropertyOps {
            state: SendWrapper(state_ptr),
            flush_tx: backend.flush_tx.clone(),
            flush_pending: backend.flush_pending.clone(),
        });

        // We render our own cursor; hide host cursor.
        backend.winit_backend.window().set_cursor_visible(false);

        Ok(backend)
    }
}

fn process_input_event_windowed<B: InputBackend>(
    event: InputEvent<B>,
    state: &mut JwmWaylandState,
    shared: &Arc<Mutex<SharedState>>,
    pending_events: &Arc<Mutex<VecDeque<BackendEvent>>>,
) {
    crate::backend::wayland_udev::remote_keyboard::revoke(
        state,
        crate::backend::wayland_udev::remote_keyboard::LOCAL,
    );
    match event {
        InputEvent::PointerMotion { event, .. } => {
            let delta = event.delta();
            let time = event.time();
            let (x, y, output) = {
                let mut s = shared.lock_safe();
                s.pointer_x += delta.x;
                // Keep compositor pointer coordinates Y-down (top-left origin).
                // With the output set to Transform::Flipped180, we should *not* invert input here.
                s.pointer_y += delta.y;
                let x = s.pointer_x;
                let y = s.pointer_y;
                let output = s
                    .outputs
                    .iter()
                    .find(|o| {
                        (x as i32) >= o.x
                            && (y as i32) >= o.y
                            && (x as i32) < (o.x + o.width)
                            && (y as i32) < (o.y + o.height)
                    })
                    .map(|o| o.id);
                (x, y, output)
            };

            let location: Point<f64, Logical> = (x, y).into();
            state.pointer_location = location;
            state.needs_redraw = true;

            if let Some(grab_win) = state.popup_grab_toplevel {
                if let Some(area) = state.popup_grab_area(grab_win) {
                    let px = location.x.round() as i32;
                    let py = location.y.round() as i32;
                    let inside = px >= area.loc.x
                        && py >= area.loc.y
                        && px < area.loc.x + area.size.w
                        && py < area.loc.y + area.size.h;
                    if !inside {
                        state.dismiss_popups_for_toplevel(grab_win);
                        state.needs_redraw = true;
                    }
                }
            }

            let under = state.surface_under(location);
            let hit = under
                .as_ref()
                .and_then(|(win, _, _)| win.map(HitTarget::Surface));
            let ime_focus = nested_ime_pointer_focus(
                state,
                shared,
                location,
                under.as_ref().and_then(|(win, _, _)| *win),
            );
            let over_ime = ime_focus.is_some()
                || (!state.session_locked
                    && !state.point_in_monitor_shade(location)
                    && state
                        .seat
                        .get_pointer()
                        .is_some_and(|pointer| pointer.is_grabbed())
                    && !shared.lock_safe().ime_pressed_buttons.is_empty());
            let focus =
                ime_focus.or_else(|| under.map(|(_win, surface, origin)| (surface, origin)));

            if let Some(pointer) = state.seat.get_pointer() {
                crate::backend::wayland_scroll::motion(
                    &pointer,
                    state,
                    focus,
                    &MotionEvent {
                        location,
                        serial: SCOUNTER.next_serial(),
                        time,
                    },
                );
                pointer.frame(state);
            }

            if over_ime {
                return;
            }
            pending_events
                .lock()
                .unwrap()
                .push_back(BackendEvent::MotionNotify {
                    target: hit.unwrap_or(HitTarget::Background { output }),
                    root_x: x,
                    root_y: y,
                    time: time.millis(),
                });
        }

        InputEvent::PointerMotionAbsolute { event, .. } => {
            let time = event.time();
            let (x, y, output) = {
                let mut s = shared.lock_safe();
                let (w, h, origin_x, origin_y, output) = if let Some(first) = s.outputs.first() {
                    (
                        first.width.max(1) as i32,
                        first.height.max(1) as i32,
                        first.x,
                        first.y,
                        Some(first.id),
                    )
                } else {
                    (1280, 720, 0, 0, None)
                };
                let pos = event.position_transformed(smithay::utils::Size::from((w, h)));
                s.pointer_x = origin_x as f64 + pos.x;
                s.pointer_y = origin_y as f64 + pos.y;
                (s.pointer_x, s.pointer_y, output)
            };

            let location: Point<f64, Logical> = (x, y).into();
            state.pointer_location = location;
            state.needs_redraw = true;

            if let Some(grab_win) = state.popup_grab_toplevel {
                if let Some(area) = state.popup_grab_area(grab_win) {
                    let px = location.x.round() as i32;
                    let py = location.y.round() as i32;
                    let inside = px >= area.loc.x
                        && py >= area.loc.y
                        && px < area.loc.x + area.size.w
                        && py < area.loc.y + area.size.h;
                    if !inside {
                        state.dismiss_popups_for_toplevel(grab_win);
                        state.needs_redraw = true;
                    }
                }
            }

            let under = state.surface_under(location);
            let hit = under
                .as_ref()
                .and_then(|(win, _, _)| win.map(HitTarget::Surface));
            let ime_focus = nested_ime_pointer_focus(
                state,
                shared,
                location,
                under.as_ref().and_then(|(win, _, _)| *win),
            );
            let over_ime = ime_focus.is_some()
                || (!state.session_locked
                    && !state.point_in_monitor_shade(location)
                    && state
                        .seat
                        .get_pointer()
                        .is_some_and(|pointer| pointer.is_grabbed())
                    && !shared.lock_safe().ime_pressed_buttons.is_empty());
            let focus =
                ime_focus.or_else(|| under.map(|(_win, surface, origin)| (surface, origin)));

            if let Some(pointer) = state.seat.get_pointer() {
                crate::backend::wayland_scroll::motion(
                    &pointer,
                    state,
                    focus,
                    &MotionEvent {
                        location,
                        serial: SCOUNTER.next_serial(),
                        time,
                    },
                );
                pointer.frame(state);
            }

            if over_ime {
                return;
            }
            pending_events
                .lock()
                .unwrap()
                .push_back(BackendEvent::MotionNotify {
                    target: hit.unwrap_or(HitTarget::Background { output }),
                    root_x: x,
                    root_y: y,
                    time: time.millis(),
                });
        }

        InputEvent::PointerButton { event, .. } => {
            let time = event.time();
            let button_code = event.button_code();
            let pressed = matches!(event.state(), smithay::backend::input::ButtonState::Pressed);

            let (x, y, output, mods_state) = {
                let s = shared.lock_safe();
                let x = s.pointer_x;
                let y = s.pointer_y;
                let output = s
                    .outputs
                    .iter()
                    .find(|o| {
                        (x as i32) >= o.x
                            && (y as i32) >= o.y
                            && (x as i32) < (o.x + o.width)
                            && (y as i32) < (o.y + o.height)
                    })
                    .map(|o| o.id);
                (x, y, output, s.mods_state)
            };

            let location: Point<f64, Logical> = (x, y).into();

            if pressed {
                if let Some(grab_win) = state.popup_grab_toplevel {
                    let in_any_popup =
                        state
                            .popup_rects_for_toplevel(grab_win)
                            .iter()
                            .any(|(_surf, rect)| {
                                let x0 = rect.loc.x as f64;
                                let y0 = rect.loc.y as f64;
                                let x1 = x0 + rect.size.w as f64;
                                let y1 = y0 + rect.size.h as f64;
                                location.x >= x0
                                    && location.y >= y0
                                    && location.x < x1
                                    && location.y < y1
                            });

                    if !in_any_popup {
                        state.dismiss_popups_for_toplevel(grab_win);
                        state.needs_redraw = true;
                    }
                }
            }

            let under = state.surface_under(location);
            let hit = under
                .as_ref()
                .and_then(|(win, _, _)| win.map(HitTarget::Surface));
            let ime_focus = if pressed {
                nested_ime_pointer_focus(
                    state,
                    shared,
                    location,
                    under.as_ref().and_then(|(win, _, _)| *win),
                )
            } else {
                None
            };
            let grabbed = state
                .seat
                .get_pointer()
                .is_some_and(|pointer| pointer.is_grabbed());
            let retain_grab =
                grabbed && !state.session_locked && !state.point_in_monitor_shade(location);
            let for_ime = update_ime_button_capture(
                &mut shared.lock_safe().ime_pressed_buttons,
                button_code,
                pressed,
                ime_focus.is_some(),
                retain_grab,
            );
            // A lock (or a cancelled grab) must not turn a captured release
            // into input for another client. Still retire Smithay's pressed
            // button with no focus, or its next ordinary grab can stick.
            let locked_ime_release = for_ime
                && !pressed
                && (state.session_locked || state.point_in_monitor_shade(location));
            let focus =
                ime_focus.or_else(|| under.map(|(_win, surface, origin)| (surface, origin)));

            if let Some(pointer) = state.seat.get_pointer() {
                if locked_ime_release && pointer.is_grabbed() {
                    pointer.unset_grab(state, SCOUNTER.next_serial(), time);
                }
                let focus = if for_ime && !pressed && (locked_ime_release || !pointer.is_grabbed())
                {
                    None
                } else {
                    focus
                };
                crate::backend::wayland_scroll::motion(
                    &pointer,
                    state,
                    focus,
                    &MotionEvent {
                        location,
                        serial: SCOUNTER.next_serial(),
                        time,
                    },
                );

                pointer.button(
                    state,
                    &ButtonEvent {
                        serial: SCOUNTER.next_serial(),
                        time,
                        button: button_code,
                        state: if pressed {
                            smithay::backend::input::ButtonState::Pressed
                        } else {
                            smithay::backend::input::ButtonState::Released
                        },
                    },
                );
                pointer.frame(state);
            }

            if for_ime {
                return;
            }

            if pressed {
                if let Some(kbd) = state.seat.get_keyboard() {
                    if let Some((_win, surface, _origin)) = state.surface_under(location) {
                        let layer_interactivity = state
                            .layer_shell_state
                            .layer_surfaces()
                            .find(|l| l.wl_surface().id() == surface.id())
                            .map(|l| l.with_cached_state(|d| d.keyboard_interactivity));

                        let should_focus = match layer_interactivity {
                            Some(smithay::wayland::shell::wlr_layer::KeyboardInteractivity::None) => false,
                            Some(smithay::wayland::shell::wlr_layer::KeyboardInteractivity::OnDemand) => true,
                            Some(smithay::wayland::shell::wlr_layer::KeyboardInteractivity::Exclusive) => true,
                            None => true,
                        };

                        if should_focus {
                            let win = state.surface_to_window.get(&surface.id()).copied();
                            kbd.set_focus(state, Some(surface.clone()), SCOUNTER.next_serial());
                            state.set_active_toplevel(win);
                        }
                    }
                }
            }

            let detail_btn = pointer_button_detail(button_code);

            if pressed {
                pending_events
                    .lock()
                    .unwrap()
                    .push_back(BackendEvent::ButtonPress {
                        target: hit.unwrap_or(HitTarget::Background { output }),
                        state: mods_state,
                        detail: detail_btn,
                        time: time.millis(),
                        root_x: x,
                        root_y: y,
                    });
            } else {
                pending_events
                    .lock()
                    .unwrap()
                    .push_back(BackendEvent::ButtonRelease {
                        target: hit.unwrap_or(HitTarget::Background { output }),
                        detail: detail_btn,
                        time: time.millis(),
                        root_x: x,
                        root_y: y,
                    });
            }
        }

        InputEvent::Keyboard { event, .. } => {
            let time = InputEventExt::time(&event);
            let keycode = event.key_code();
            let state_key = event.state();
            let serial = SCOUNTER.next_serial();
            let pressed = matches!(state_key, smithay::backend::input::KeyState::Pressed);
            if state.route_locked_keyboard_input(keycode, state_key, serial, time) {
                let mut s = shared.lock_safe();
                s.suppressed_keycodes.clear();
                if let Some(keyboard) = state.seat.get_keyboard() {
                    s.mods_state = mods_from_smithay(&keyboard.modifier_state()).bits();
                }
                drop(s);
                return;
            }

            if let Some(kbd) = state.seat.get_keyboard() {
                if kbd.current_focus().is_none() {
                    let under = state.surface_under(state.pointer_location);
                    if let Some((_win, surface, _origin)) = under {
                        kbd.set_focus(state, Some(surface), serial);
                    }
                }

                let cfg = crate::config::CONFIG.load();
                let bar_name = cfg.status_bar_name();
                let exclusive_surface = state
                    .layer_shell_state
                    .layer_surfaces()
                    .rev()
                    .find_map(|layer| {
                        if !bar_name.is_empty() {
                            if let Some(win) = state
                                .surface_to_window
                                .get(&layer.wl_surface().id())
                                .copied()
                            {
                                let title = state
                                    .window_title
                                    .get(&win)
                                    .map(|s| s.as_str())
                                    .unwrap_or("");
                                let app_id = state
                                    .window_app_id
                                    .get(&win)
                                    .map(|s| s.as_str())
                                    .unwrap_or("");
                                if title == bar_name || app_id == bar_name {
                                    return None;
                                }
                            }
                        }

                        let exclusive = layer.with_cached_state(|data| {
                            let exclusive_zone: i32 = data.exclusive_zone.into();
                            data.keyboard_interactivity
                                == smithay::wayland::shell::wlr_layer::KeyboardInteractivity::Exclusive
                                && (data.layer == WlrLayer::Top || data.layer == WlrLayer::Overlay)
                                && exclusive_zone != 0
                        });
                        if exclusive {
                            Some(layer.wl_surface().clone())
                        } else {
                            None
                        }
                    });

                if let Some(surface) = exclusive_surface {
                    state.focus_keyboard_layer(surface, serial);
                }

                state.keyboard_input_for_popup(
                    keycode,
                    state_key,
                    serial,
                    time,
                    |_, modifiers, _keysym_handle| {
                        let keycode_u32 = u32::from(keycode);
                        let xkb_keycode_u8 = u8::try_from(keycode_u32).unwrap_or(0);

                        let mods_bits = mods_from_smithay(modifiers).bits();
                        if let Some(mut s) = shared.lock().ok() {
                            s.mods_state = mods_bits;
                        }

                        if !pressed {
                            if let Ok(mut s) = shared.lock() {
                                if s.suppressed_keycodes.remove(&xkb_keycode_u8) {
                                    return FilterResult::Intercept(());
                                }
                            }
                            return FilterResult::Forward;
                        }

                        let allowed_mods = Mods::SHIFT
                            | Mods::CONTROL
                            | Mods::ALT
                            | Mods::SUPER
                            | Mods::MOD2
                            | Mods::MOD3
                            | Mods::MOD5;
                        let clean_mods = mods_from_smithay(modifiers) & allowed_mods;

                        let should_suppress = if let Ok(s) = shared.lock() {
                            // Use the same base keysym policy resolves for this keycode.
                            // Modified symbols (Shift/Caps) must not leak WM shortcuts.
                            s.suppresses_key_binding(xkb_keycode_u8, clean_mods)
                        } else {
                            false
                        };

                        if should_suppress {
                            if let Ok(mut s) = shared.lock() {
                                s.suppressed_keycodes.insert(xkb_keycode_u8);
                            }
                            FilterResult::Intercept(())
                        } else {
                            FilterResult::Forward
                        }
                    },
                );

                if pressed {
                    let keycode_u32 = u32::from(keycode);
                    let keycode_u8 = u8::try_from(keycode_u32).unwrap_or(0);
                    let mods_state = shared.lock_safe().mods_state;
                    pending_events
                        .lock()
                        .unwrap()
                        .push_back(BackendEvent::KeyPress {
                            keycode: keycode_u8,
                            state: mods_state,
                            time: time.millis(),
                            repeat: false,
                        });
                }

                // ...except the Alt+Tab switcher, which ends when the modifier
                // it opened on goes back up. That release belongs to a key
                // whose press predates the overlay, so no binding match can
                // carry it: mirror every release while the overlay is up.
                let (system_ui_grab_active, mods_state) = {
                    let s = shared.lock_safe();
                    (s.system_ui_grab_active, s.mods_state)
                };
                if wayland_dummy_ops::mirrors_key_release_to_wm(pressed, system_ui_grab_active) {
                    let keycode_u8 = u8::try_from(u32::from(keycode)).unwrap_or(0);
                    pending_events
                        .lock_safe()
                        .push_back(BackendEvent::KeyRelease {
                            keycode: keycode_u8,
                            state_after: Some(mods_state),
                            time: time.millis(),
                        });
                }
            }
        }

        InputEvent::PointerAxis { event, .. } => {
            let phase_receipt = wheel_phase_probe::axis_arrived(event.time().millis());
            let (mode, x, y, output, mods) = {
                let s = shared.lock_safe();
                let mode = if state.session_locked {
                    crate::backend::scroll::ScrollMode::Locked(state.session_lock_epoch)
                } else if s.system_ui_grab_active {
                    crate::backend::scroll::ScrollMode::SystemUi
                } else {
                    crate::backend::scroll::ScrollMode::Client
                };
                let (x, y) = (s.pointer_x, s.pointer_y);
                let output = s
                    .outputs
                    .iter()
                    .find(|o| {
                        x >= o.x as f64
                            && y >= o.y as f64
                            && x < (o.x + o.width) as f64
                            && y < (o.y + o.height) as f64
                    })
                    .map(|o| o.id);
                (mode, x, y, output, s.mods_state)
            };
            crate::backend::wayland_scroll::axis(
                state,
                &event,
                mode,
                false,
                pending_events,
                HitTarget::Background { output },
                mods,
                x,
                y,
            );
            if let Some(receipt) = phase_receipt {
                receipt.emit();
            }
        }

        _ => {}
    }
    state.discard_locked_wm_input();
}

impl CompositorBenchmark for WaylandWinitBackend {}
impl BackendDiagnostics for WaylandWinitBackend {}
impl CompositorControl for WaylandWinitBackend {}
impl CompositorMedia for WaylandWinitBackend {
    fn take_screenshot_to_file(&mut self, path: &std::path::Path) -> Result<bool, BackendError> {
        self.screenshot_requests
            .request_full(path.to_path_buf().into())
            .map_err(|error| BackendError::Message(error.to_string()))?;
        self.needs_render = true;
        Ok(true)
    }
    fn take_screenshot_region_to_file(
        &mut self,
        path: &std::path::Path,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Result<bool, BackendError> {
        self.screenshot_requests
            .request_region(path.to_path_buf().into(), x, y, width, height)
            .map_err(|error| BackendError::Message(error.to_string()))?;
        self.needs_render = true;
        Ok(true)
    }
    fn take_screenshot_to_memory(
        &mut self,
        target: crate::backend::compositor_common::screenshot::ScreenshotMemorySender,
    ) -> Result<bool, BackendError> {
        self.screenshot_requests
            .request_full(
                crate::backend::compositor_common::screenshot::ScreenshotDestination::Memory(
                    target,
                ),
            )
            .map_err(|error| BackendError::Message(error.to_string()))?;
        self.needs_render = true;
        Ok(true)
    }
}
impl CompositorWorkspaceEffects for WaylandWinitBackend {
    fn compositor_supports_eva_overlay(&self) -> bool {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let window = self.winit_backend.window();
        let size = self.winit_backend.window_size();
        let host = window
            .window_handle()
            .ok()
            .is_some_and(|handle| match handle.as_raw() {
                RawWindowHandle::Xlib(handle) => u32::try_from(handle.window)
                    .ok()
                    .is_some_and(|xid| self.eva_output_probe.visible(Some(xid))),
                RawWindowHandle::Xcb(handle) => {
                    self.eva_output_probe.visible(Some(handle.window.get()))
                }
                // Wayland deliberately does not expose global DPMS or minimized
                // state. A configured, submitted and keyboard-focused host is
                // locally presentable; loss of focus revokes this evidence.
                RawWindowHandle::Wayland(_) => self.shared.lock_safe().host_focused,
                _ => false,
            });
        !self.exit_requested.load(Ordering::SeqCst)
            && !self.state.session_locked
            && !self
                .state
                .soft_disabled_outputs
                .contains(&self.output.name())
            && host
            && crate::backend::compositor_common::eva_overlay::eva_nested_host_presentable(
                window.is_visible(),
                window.is_minimized(),
                self.host_surface_presented,
                self.shared.lock_safe().host_focused,
            )
            && crate::backend::compositor_common::eva_overlay::eva_output_presentable(
                true,
                true,
                [0.0, 0.0, size.w as f32, size.h as f32],
            )
            && self.output.current_mode().is_some()
    }
    fn compositor_eva_viewport_visible(&self, viewport: [f32; 4]) -> bool {
        let size = self.winit_backend.window_size();
        self.compositor_supports_eva_overlay()
            && crate::backend::compositor_common::eva_overlay::eva_viewport_on_output(
                viewport,
                [0.0, 0.0, size.w as f32, size.h as f32],
            )
    }

    fn compositor_set_companion_node(
        &mut self,
        node: Option<
            std::sync::Arc<crate::backend::compositor_common::companion_scene::RasterNode>,
        >,
    ) {
        if self.companion_node.update(node) {
            self.needs_render = true;
            self.state.needs_redraw = true;
        }
    }
    fn compositor_set_eva_overlay(&mut self, snapshot: serde_json::Value) {
        if self.eva_overlay.update(&snapshot) {
            self.needs_render = true;
            self.request_flush();
        }
    }

    fn compositor_scroll_epoch(&self) -> u64 {
        self.state.scroll_routes.epoch()
    }

    fn compositor_cancel_scroll(&mut self) {
        crate::backend::wayland_scroll::cancel(&mut self.state);
    }

    /// The nested backend has no system-UI renderer, but the flag is not
    /// about drawing: while a panel is up the WM is the keyboard's owner, and
    /// `Jwm::on_key_release` — the only way the held-modifier switcher can
    /// commit — never runs unless releases are queued for it.
    fn compositor_set_system_ui(&mut self, overlay: Option<SystemUiOverlay>) {
        // Same rule the udev backend applies: a press queued before the lock
        // card went up must not be handled as a shortcut behind it.
        if overlay.as_ref().is_some_and(|overlay| overlay.locked) {
            self.pending_events
                .lock_safe()
                .retain(|event| !matches!(event, BackendEvent::KeyPress { .. }));
        }
        let mut shared = self.shared.lock_safe();
        shared.system_ui_grab_active = overlay.is_some();
        let mode = if self.state.session_locked {
            crate::backend::scroll::ScrollMode::Locked(self.state.session_lock_epoch)
        } else if shared.system_ui_grab_active {
            crate::backend::scroll::ScrollMode::SystemUi
        } else {
            crate::backend::scroll::ScrollMode::Client
        };
        drop(shared);
        crate::backend::wayland_scroll::set_mode(&mut self.state, mode);
    }

    /// No compositor draws per-monitor effects here, but taskbars bound to
    /// ext-workspace still follow the monitors and their active tags.
    fn compositor_set_monitors(&mut self, monitors: &[(u32, i32, i32, u32, u32, u32)]) {
        self.state.sync_workspace_monitors(monitors);
    }
}
impl CompositorWindowEffects for WaylandWinitBackend {
    fn compositor_set_minimized_window_preview(
        &mut self,
        window: Option<WindowId>,
        anchor: Option<crate::backend::api::CompositorRect>,
    ) {
        self.dock_preview = window
            .zip(anchor.and_then(|anchor| anchor.normalized()))
            .map(
                |(window, anchor)| crate::backend::wayland::preview::Preview {
                    window,
                    anchor,
                    deadline: std::time::Instant::now() + Duration::from_secs(4),
                },
            );
        self.needs_render = true;
    }
    fn compositor_set_minimized_preview_edge(&mut self, edge: xbar_core::BarEdge) {
        self.preview_edge = edge;
        self.needs_render = true;
    }
}
impl CompositorAnnotation for WaylandWinitBackend {}
impl DisplayControl for WaylandWinitBackend {}
impl RenderScheduler for WaylandWinitBackend {
    fn request_render(&mut self) {
        self.needs_render = true;
        self.request_flush();
    }
}

impl Backend for WaylandWinitBackend {
    fn set_terminal_exit_visual(
        &mut self,
        visual: Option<(WindowId, crate::backend::api::Geometry)>,
    ) -> bool {
        if self.state.set_nested_terminal_exit(visual) {
            self.request_flush();
        }
        true
    }

    fn present_terminal_exit_visual(&mut self) -> Result<(), BackendError> {
        if self.state.terminal_exit_visual.is_some() {
            self.render_if_needed()?;
        }
        Ok(())
    }

    fn child_environment(&self) -> crate::child_environment::ChildEnvironment {
        self.child_environment.clone()
    }

    fn set_clipboard_text(&mut self, text: &str) -> bool {
        self.state.offer_clipboard_text(text)
    }

    fn offer_clipboard_with_receipt(
        &mut self,
        offer: crate::backend::clipboard_offer::CapturedClipboard,
    ) -> Option<crate::backend::clipboard_offer::ClipboardReceipt> {
        use crate::backend::clipboard_offer::{
            CapturedClipboard, ClipboardReceipt, MAX_IMAGE_HISTORY_BYTES, MAX_TEXT_BYTES,
        };
        let receipt = ClipboardReceipt::pending();
        let owned = match offer {
            CapturedClipboard::Text(text) if text.len() <= MAX_TEXT_BYTES => {
                self.state.offer_clipboard_text(&text)
            }
            CapturedClipboard::Png(png) if png.len() <= MAX_IMAGE_HISTORY_BYTES => {
                self.state.offer_clipboard_png(png)
            }
            _ => false,
        };
        receipt.complete(owned);
        Some(receipt)
    }

    fn set_clipboard_png(&mut self, png: &[u8]) -> bool {
        self.state.offer_clipboard_png(png.to_vec())
    }

    fn drain_clipboard(&mut self) -> Vec<crate::backend::clipboard_offer::CapturedClipboard> {
        self.state.drain_clipboard_captured()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_warp_pointer: false,
            supports_client_list: false,
        }
    }

    fn root_window(&self) -> Option<WindowId> {
        Some(WindowId::from_raw(0))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn check_existing_wm(&self) -> Result<(), BackendError> {
        Ok(())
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

    fn on_focused_client_changed(&mut self, win: Option<WindowId>) -> Result<(), BackendError> {
        match win {
            Some(w) => self.window_ops.set_input_focus(w)?,
            None => self.window_ops.set_input_focus_root()?,
        }
        self.state.set_active_toplevel(win);
        self.state.needs_redraw = true;
        self.needs_render = true;
        self.request_flush();
        Ok(())
    }

    fn run(&mut self, handler: &mut dyn EventHandler) -> Result<(), BackendError> {
        // The winit host connection is registered as a calloop source, and its fd
        // can stay perpetually readable with host protocol traffic we don't forward
        // (frame/sync events on queues winit drains but surfaces nothing for). That
        // means EventLoop::dispatch never actually blocks, so a plain
        // `dispatch(Some(16ms))` here busy-spins a CPU core at tens of thousands of
        // iterations per second. Instead we drain ready events non-blocking each
        // tick and sleep out the rest of the frame budget to cap the loop at the
        // output refresh rate.
        let frame_budget = self
            .output
            .current_mode()
            .and_then(|m| (m.refresh > 0).then_some(m.refresh))
            .map(|refresh| Duration::from_secs_f64(1_000f64 / refresh as f64))
            .unwrap_or_else(|| Duration::from_millis(16));

        wheel_phase_probe::configure();
        let diagnostic_midpoint = wheel_phase_probe::enabled()
            && std::env::var_os("JWM_DIAGNOSTIC_WHEEL_MIDPOLL").as_deref()
                == Some(std::ffi::OsStr::new("1"));
        loop {
            let frame_start = std::time::Instant::now();

            // Ready input reaches policy before this tick's render and sleep,
            // rather than waiting through the remaining frame budget.
            wheel_phase_probe::dispatch_start();
            self.event_loop
                .dispatch(Some(Duration::ZERO), &mut *self.state)
                .map_err(|e| BackendError::Other(Box::new(e)))?;
            wheel_phase_probe::dispatch_end();

            loop {
                let next = pop_pending_event(&self.pending_events);
                let Some(ev) = next else { break };
                handler.handle_event(self, ev)?;
            }
            // Policy has now seen every queued set/unset_maximized; answer the
            // ones it dropped so no xdg client waits on a missing configure.
            if self.state.flush_owed_xdg_state_replies() {
                self.request_flush();
            }
            // Taskbar handles follow each window to the output it is on.
            if self.state.sync_foreign_toplevel_outputs() {
                self.request_flush();
            }

            handler.update(self)?;
            self.render_if_needed()?;

            if handler.should_exit() || self.exit_requested.load(Ordering::SeqCst) {
                break;
            }

            // Policy/render can produce focus/configure/frame output after
            // dispatch. Flush it before sleep, without collecting more input.
            if self.flush_pending.load(Ordering::SeqCst)
                && let Err(err) = self._display.borrow_mut().flush_clients()
            {
                log::debug!("wayland flush_clients failed: {err:?}");
            }
            // Keep the original flag/token: next dispatch consumes it normally.
            // Coalesced requests retain a wakeup; at most one extra flush occurs.
            let elapsed = frame_start.elapsed();
            let diagnostic_wait = if diagnostic_midpoint {
                delay_to_midpoint(elapsed, frame_budget)
            } else {
                None
            };
            if let Some(wait) = diagnostic_wait {
                self.diagnostic_midpoint_poll(frame_start, frame_budget, wait)?;
            } else if elapsed < frame_budget {
                wheel_phase_probe::sleep_start();
                std::thread::sleep(frame_budget - elapsed);
                wheel_phase_probe::wake();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod nested_input_tests {
    #[test]
    fn nested_ime_paints_only_live_on_output_parents_in_their_policy_slot() {
        use super::{NestedImeSlot, nested_ime_parent_slot};
        assert_eq!(
            nested_ime_parent_slot(true, true, false, false),
            Some(NestedImeSlot::AboveParent)
        );
        assert_eq!(
            nested_ime_parent_slot(true, true, false, true),
            Some(NestedImeSlot::Legacy)
        );
        for legacy in [false, true] {
            assert_eq!(nested_ime_parent_slot(false, true, false, legacy), None);
            assert_eq!(nested_ime_parent_slot(true, false, false, legacy), None);
            assert_eq!(nested_ime_parent_slot(true, true, true, legacy), None);
        }
    }

    use super::*;

    // Control-flow contracts are not live Winit timing measurements.
    fn run_source() -> &'static str {
        include_str!("backend.rs")
            .split_once("    fn run(&mut self, handler: &mut dyn EventHandler)")
            .unwrap()
            .1
            .split_once("\n#[cfg(test)]")
            .unwrap()
            .0
    }

    #[test]
    fn scoped_fifo_pop_releases_lock_before_reentrant_enqueue() {
        let queue = Mutex::new(VecDeque::from([1, 2]));
        let mut handled = Vec::new();
        loop {
            let next = pop_pending_event(&queue);
            let Some(event) = next else { break };
            handled.push(event);
            if event == 1 {
                queue
                    .try_lock()
                    .expect("policy callback must not inherit queue guard")
                    .push_back(3);
            }
        }
        assert_eq!(handled, [1, 2, 3]);
    }

    #[test]
    fn ready_input_policy_output_and_sleep_keep_single_tick_order() {
        let source = run_source();
        let stages = [
            "let frame_start = std::time::Instant::now()",
            ".dispatch(Some(Duration::ZERO)",
            "let next = pop_pending_event(&self.pending_events)",
            "handler.handle_event(self, ev)?",
            "self.state.flush_owed_xdg_state_replies()",
            "self.state.sync_foreign_toplevel_outputs()",
            "handler.update(self)?",
            "self.render_if_needed()?",
            "handler.should_exit() || self.exit_requested.load(Ordering::SeqCst)",
            "if self.flush_pending.load(Ordering::SeqCst)",
            "self._display.borrow_mut().flush_clients()",
            "let elapsed = frame_start.elapsed()",
            "std::thread::sleep(frame_budget - elapsed)",
        ];
        let positions: Vec<_> = stages
            .iter()
            .map(|stage| source.find(stage).unwrap())
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(source.matches(".dispatch(Some(Duration::ZERO)").count(), 1);
        assert_eq!(source.matches("handler.update(self)?").count(), 1);
        assert_eq!(source.matches("self.render_if_needed()?").count(), 1);
        assert_eq!(source.matches("std::thread::sleep(").count(), 1);
    }

    #[test]
    fn host_close_errors_and_protocol_flush_preserve_bounded_exit() {
        let source = run_source();
        assert!(source.contains(".map_err(|e| BackendError::Other(Box::new(e)))?"));
        assert!(source.contains("Duration::from_secs_f64(1_000f64 / refresh as f64)"));
        assert!(source.contains("if elapsed < frame_budget"));
        let exit = source.find("handler.should_exit()").unwrap();
        let flush = source
            .find("if self.flush_pending.load(Ordering::SeqCst)")
            .unwrap();
        assert!(source[exit..flush].contains("break;"));
        assert!(!source[flush..].contains("flush_pending.store("));
        assert!(!source[flush..].contains("flush_pending.swap("));
        assert!(source[flush..].contains("log::debug!"));
        // Callback must still set the flag that the same tick observes.
        let callbacks = include_str!("backend.rs")
            .split_once("    fn run(&mut self, handler:")
            .unwrap()
            .0;
        assert!(callbacks.contains("WinitEvent::CloseRequested => {\n                            exit_requested.store(true, Ordering::SeqCst);"));
    }

    #[test]
    fn winit_ime_consumes_only_buttons_covered_by_its_own_grab() {
        let mut buttons = HashSet::new();
        assert!(!update_ime_button_capture(
            &mut buttons,
            272,
            true,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            272,
            true,
            true,
            false
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            273,
            true,
            false,
            false
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            273,
            true,
            false,
            true
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            274,
            false,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            272,
            false,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            273,
            false,
            false,
            false
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            273,
            false,
            false,
            false
        ));
        assert!(buttons.is_empty());
    }

    #[test]
    fn pointer_buttons_use_policy_numbers() {
        for (evdev, expected) in [(272, 1), (273, 3), (274, 2), (275, 8), (276, 9)] {
            assert_eq!(pointer_button_detail(evdev), expected);
        }
        assert_eq!(
            pointer_button_detail(300),
            44,
            "retain the fallback for unknown buttons"
        );
    }

    #[test]
    fn shifted_and_caps_locked_shortcuts_use_the_policy_base_symbol() {
        let mut shared = SharedState::default();
        shared.keysym_table[56] = b'b' as KeySym;
        shared.key_bindings = vec![(Mods::ALT | Mods::SHIFT, b'b' as KeySym)];
        // Shift can make the delivered symbol B, but policy resolves base b.
        assert!(shared.suppresses_key_binding(56, Mods::ALT | Mods::SHIFT));
        shared.key_bindings = vec![(Mods::ALT, b'b' as KeySym)];
        // Caps is removed by the input handler's clean modifier mask.
        assert!(shared.suppresses_key_binding(56, Mods::ALT));
        assert!(!shared.suppresses_key_binding(56, Mods::empty()));
        assert!(!shared.suppresses_key_binding(57, Mods::ALT));
    }

    #[test]
    fn configured_non_latin_base_symbols_are_not_replaced_with_latin() {
        let mut shared = SharedState::default();
        let cyrillic_be: KeySym = 0x06c2;
        shared.keysym_table[56] = cyrillic_be;
        shared.key_bindings = vec![(Mods::ALT | Mods::SHIFT, cyrillic_be)];
        assert!(shared.suppresses_key_binding(56, Mods::ALT | Mods::SHIFT));
        shared.key_bindings[0].1 = b'b' as KeySym;
        assert!(!shared.suppresses_key_binding(56, Mods::ALT | Mods::SHIFT));
    }

    #[test]
    fn reloaded_bindings_replace_old_shortcuts_without_losing_held_releases() {
        let mut shared = SharedState::default();
        shared.keysym_table[56] = b'b' as KeySym;
        shared.keysym_table[57] = b'c' as KeySym;
        shared.replace_key_bindings(&[(Mods::ALT, b'b' as KeySym)]);
        shared.suppressed_keycodes.insert(56);
        assert!(shared.suppresses_key_binding(56, Mods::ALT));
        shared.replace_key_bindings(&[(Mods::ALT | Mods::CAPS, b'c' as KeySym)]);
        assert!(!shared.suppresses_key_binding(56, Mods::ALT));
        assert!(shared.suppresses_key_binding(57, Mods::ALT));
        assert!(shared.suppressed_keycodes.contains(&56));
        shared.replace_key_bindings(&[]);
        assert!(!shared.suppresses_key_binding(57, Mods::ALT));
    }

    #[test]
    fn input_suppression_is_seeded_from_the_same_keymap_as_policy() {
        let source = include_str!("backend.rs")
            .split("\n#[cfg(test)]")
            .next()
            .unwrap();
        assert!(source.contains("backend.key_ops.keysym_from_keycode(keycode)?"));
        assert!(source.contains("wayland_key_ops::BindingAwareKeyOps::new("));
        assert!(
            source.contains("move |bindings| shared.lock_safe().replace_key_bindings(bindings)")
        );
        assert!(source.contains("s.suppresses_key_binding(xkb_keycode_u8, clean_mods)"));
        assert!(source.contains("let detail_btn = pointer_button_detail(button_code);"));
        let input = source
            .split("fn process_input_event_windowed")
            .nth(1)
            .unwrap();
        assert!(!input.contains("modified_sym()"));
        assert!(!input.contains("raw_latin_sym_or_raw_current_sym()"));
    }
}
