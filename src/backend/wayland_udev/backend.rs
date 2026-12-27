use crate::backend::wayland::state::JwmWaylandState;
use crate::backend::wayland_dummy_ops::*;
use crate::backend::wayland_key_ops::{
    UdevKeyOps, mods_from_smithay, pointer_button_detail, pointer_button_mask,
};
use crate::backend::wayland_udev::color_management::ParametricParams;
use crate::backend::wayland_udev::color_pipeline::ColorTransform;
use crate::sync_ext::MutexExt;

#[path = "../fbo_presentation.rs"]
pub(crate) mod fbo_presentation;
#[path = "../udev_kms.rs"]
mod kms;
#[path = "pointer_input.rs"]
mod pointer_input;
#[path = "surface_texture.rs"]
mod surface_texture;
#[path = "vt.rs"]
mod vt;
use self::kms::KmsState;

use super::compositor::{CompositorOutputTextureOwnership, WaylandCompositor};
use super::output_management::{position_changes, proposed_output_framebuffer_size};
use crate::backend::api::{
    Backend, BackendDiagnostics, BackendEvent, Capabilities, ColorAllocator, CompositorAnnotation,
    CompositorBenchmark, CompositorControl, CompositorMedia, CompositorRect,
    CompositorWindowEffects, CompositorWorkspaceEffects, CursorProvider, DisplayControl,
    EventHandler, ExposeNavDirection, HitTarget, InputOps, KeyOps, MaximizeAxes, NetWmState,
    OutputConfigChange, OutputInfo, OutputOps, OutputPlacement, PropertyOps, RenderScheduler,
    ResizeEdge, ScreenInfo, SystemUiOverlay, WindowOps, WindowType,
};
use crate::backend::common_define::{KeySym, Mods, OutputId, StdCursorKind, WindowId};
use crate::backend::compositor_common::minimized_thumbnail::MinimizedSnapshot;
use crate::backend::error::{BackendContextExt, BackendError, ErrorBoundary};
use crate::backend::wayland::properties::is_shell_layer;
use crate::config::{CONFIG, Config};

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use smithay::reexports::drm;
use smithay::reexports::drm::control::{ModeTypeFlags, connector};

use smithay::backend::renderer::gles::GlesTexture;
use smithay::backend::renderer::utils::{RendererSurfaceStateUserData, import_surface_tree};
use smithay::backend::renderer::{BufferType, Renderer, Texture, buffer_has_alpha, buffer_type};
use smithay::utils::Rectangle;
use smithay::wayland::compositor::{
    RectangleKind, RegionAttributes, SurfaceAttributes, TraversalAction, get_children, with_states,
    with_surface_tree_downward,
};
use smithay::wayland::shell::xdg::SurfaceCachedState;
use smithay::wayland::viewporter::ViewportCachedState;

use super::xwayland_feedback::XWaylandFeedback;
use smithay::backend::drm::{DrmNode, NodeType};
use smithay::backend::input::{
    AbsolutePositionEvent, Event as InputEventExt, GestureBeginEvent as GestureBeginEventTrait,
    GestureEndEvent as GestureEndEventTrait,
    GesturePinchUpdateEvent as GesturePinchUpdateEventTrait,
    GestureSwipeUpdateEvent as GestureSwipeUpdateEventTrait, InputEvent, KeyboardKeyEvent,
    PointerButtonEvent, PointerMotionEvent, TouchEvent as TouchEventTrait,
};
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::session::Event as SessionEvent;
use smithay::backend::session::Session;
use smithay::backend::session::libseat::{LibSeatSession, LibSeatSessionNotifier};
use smithay::backend::udev::{UdevBackend as SmithayUdevBackend, UdevEvent, primary_gpu};
use smithay::desktop::layer_map_for_output;
use smithay::input::keyboard::FilterResult;
use smithay::input::pointer::{ButtonEvent, MotionEvent, RelativeMotionEvent};
use smithay::reexports::calloop::channel::{self, Sender};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{EventLoop, Interest, Mode, PostAction};
use smithay::reexports::input::Libinput;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Logical, Point, SERIAL_COUNTER as SCOUNTER};
use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat;
use smithay::wayland::shell::wlr_layer::{KeyboardInteractivity, Layer as WlrLayer};
use smithay::xwayland::{X11Wm, XWayland, XWaylandEvent};

fn allowed_shortcut_mods() -> Mods {
    Mods::SHIFT | Mods::CONTROL | Mods::ALT | Mods::SUPER | Mods::MOD2 | Mods::MOD3 | Mods::MOD5
}

/// Result of the real Smithay route used by the explicit local viewer handoff.
/// A lock binding is returned to the WM only after input was intercepted and
/// handoff authority was ended. Ordinary forwarded input never becomes a WM key.
#[derive(Debug, Default)]
pub(crate) struct HandoffKeyOutcome {
    pub(crate) wm_key: Option<(u8, u16)>,
    pub(crate) mods: u16,
}

/// Revalidate local handoff before physical pointer delivery. A queued button
/// or wheel must not use stale focus after the scene moved under a still cursor.
pub(crate) fn refresh_viewer_handoff_pointer_input(state: &mut JwmWaylandState) {
    super::viewer_handoff::refresh_before_input(state);
}

/// Route through the actual physical keyboard state before best-effort focus
/// selection. In particular, quarantined releases cannot create a new local
/// focus and replay the old remote chord through wl_keyboard.enter's held list.
#[allow(clippy::too_many_arguments)]
pub(crate) fn route_viewer_handoff_keyboard(
    state: &mut JwmWaylandState,
    keycode: smithay::input::keyboard::Keycode,
    key_state: smithay::backend::input::KeyState,
    serial: smithay::utils::Serial,
    time: smithay::backend::input::InputTime,
    config: &Config,
    suppressed: &mut HashSet<u8>,
) -> Option<HandoffKeyOutcome> {
    use super::viewer_handoff;
    viewer_handoff::refresh_before_input(state);
    let inhibited = viewer_handoff::inhibits(state);
    let quarantine = viewer_handoff::quarantined(state);
    if state.session_locked || (!inhibited && !quarantine) {
        return None;
    }
    let keyboard = state.seat.get_keyboard()?;
    let pressed = key_state == smithay::backend::input::KeyState::Pressed;
    let code = u8::try_from(u32::from(keycode)).ok();
    let lock_shortcuts = config.reserved_lock_shortcuts();
    let mut outcome = HandoffKeyOutcome::default();
    let mut release_handoff = false;
    keyboard.input::<(), _>(
        state,
        keycode,
        key_state,
        serial,
        time,
        |_, modifiers, handle| {
            outcome.mods = mods_from_smithay(modifiers).bits();
            if !pressed {
                let was_suppressed = code.is_some_and(|code| suppressed.remove(&code));
                return if quarantine || was_suppressed {
                    FilterResult::Intercept(())
                } else {
                    FilterResult::Forward
                };
            }
            let mods = Mods::from_bits_truncate(outcome.mods) & allowed_shortcut_mods();
            let symbols = handle.raw_syms();
            let emergency = mods == (Mods::CONTROL | Mods::SUPER)
                && symbols
                    .iter()
                    .any(|sym| sym.raw() == crate::backend::common_define::keys::KEY_F12);
            let lock = lock_shortcuts.iter().any(|(mask, key_sym)| {
                *mask & allowed_shortcut_mods() == mods
                    && symbols.iter().any(|sym| sym.raw() == *key_sym)
            });
            if emergency || lock {
                release_handoff = true;
                if let Some(code) = code {
                    suppressed.insert(code);
                    if lock && !emergency {
                        outcome.wm_key = Some((code, outcome.mods));
                    }
                }
                FilterResult::Intercept(())
            } else if quarantine {
                if let Some(code) = code {
                    suppressed.insert(code);
                }
                FilterResult::Intercept(())
            } else {
                FilterResult::Forward
            }
        },
    );
    // Duplicate physical edges can be absorbed before the filter. Keep the
    // backend modifier projection accurate even when the filter did not run.
    outcome.mods = mods_from_smithay(&keyboard.modifier_state()).bits();
    // Keyboard input filters run under Smithay's keyboard lock. Never reenter
    // that lock with focus changes or physical-state queries from the filter.
    if release_handoff {
        viewer_handoff::escape(state);
    }
    viewer_handoff::quarantine_key_finished(state);
    Some(outcome)
}

/// Client buffers acknowledge the configured size, independently of the
/// interpolated rectangle used to draw a layout transition.
fn viewport_resize_pending(
    committed: (u32, u32),
    configured: Option<&crate::backend::api::Geometry>,
) -> bool {
    configured.is_some_and(|geometry| {
        committed.0.abs_diff(geometry.w.max(1)) > 4 || committed.1.abs_diff(geometry.h.max(1)) > 4
    })
}

fn gesture_swipe_should_intercept(
    fingers: u32,
    bindings: &[crate::config::GestureSwipeConfig],
) -> bool {
    bindings.iter().any(|binding| {
        binding.fingers == fingers && crate::config::gesture_swipe_binding_is_valid(binding)
    })
}

/// Revoke one sequence once, then swallow its remaining device events. A
/// modal takeover must not turn a compositor-owned Update into a client event.
fn cancel_native_swipe(state: &mut JwmWaylandState) {
    use crate::backend::gesture_swipe::SwipeInput;
    if state.gesture_swipe_id != 0 {
        state
            .pending_events
            .lock_safe()
            .push_back(BackendEvent::GestureSwipe(SwipeInput::End {
                id: state.gesture_swipe_id,
                cancelled: true,
                time: 0,
            }));
        state.gesture_swipe_id = 0;
    } else if state.gesture_swipe_device.is_some() && !state.gesture_swipe.intercept {
        if let Some(pointer) = state.seat.get_pointer() {
            pointer.gesture_swipe_end(
                state,
                &smithay::input::pointer::GestureSwipeEndEvent {
                    serial: SCOUNTER.next_serial(),
                    time: smithay::backend::input::InputTime::from_millis(0),
                    cancelled: true,
                },
            );
        }
    }
    state.gesture_swipe.intercept = true;
    if let Some(pointer) = state.seat.get_pointer() {
        if state.gesture_pinch_device.take().is_some() {
            pointer.gesture_pinch_end(
                state,
                &smithay::input::pointer::GesturePinchEndEvent {
                    serial: SCOUNTER.next_serial(),
                    time: smithay::backend::input::InputTime::from_millis(0),
                    cancelled: true,
                },
            );
        }
        if state.gesture_hold_device.take().is_some() {
            pointer.gesture_hold_end(
                state,
                &smithay::input::pointer::GestureHoldEndEvent {
                    serial: SCOUNTER.next_serial(),
                    time: smithay::backend::input::InputTime::from_millis(0),
                    cancelled: true,
                },
            );
        }
    }
    state.request_client_flush();
}

fn native_gesture_has_other_device(state: &JwmWaylandState, device: &str) -> bool {
    [
        &state.gesture_swipe_device,
        &state.gesture_pinch_device,
        &state.gesture_hold_device,
    ]
    .into_iter()
    .any(|owner| owner.as_deref().is_some_and(|owner| owner != device))
}

/// Build the per-surface color plan for the frame's actual render target.
///
/// A live scene-linear target has one canonical linear-sRGB domain. Its
/// surface plan is therefore source-owned and deliberately independent of the
/// window rectangle, output ordering and CRTC offload state. The encoded
/// fallback retains the historical largest-overlap output policy.
fn plan_frame_surface_color_transform(
    surface: &ParametricParams,
    scene_linear_active: bool,
    window_rect: Rectangle<i32, Logical>,
    output_targets: &[(Rectangle<i32, Logical>, ParametricParams)],
) -> Option<ColorTransform> {
    if scene_linear_active {
        return Some(ColorTransform::build_to_linear_srgb(surface));
    }

    output_targets
        .iter()
        .filter_map(|(rect, output)| {
            let overlap = rect.intersection(window_rect).map_or(0, |intersection| {
                i64::from(intersection.size.w.max(0)) * i64::from(intersection.size.h.max(0))
            });
            (overlap > 0).then_some((overlap, output))
        })
        .max_by_key(|(overlap, _)| *overlap)
        .and_then(|(_, output)| ColorTransform::build(surface, output))
}

/// Per-output aggregation of this frame's source peaks: the maximum
/// working-space peak among the window rectangles intersecting each output,
/// floored at the SDR reference (1.0). The delivery plan derives its tone-map
/// policy from this channel (`OutputToneMapPlan::for_output`); a floor of 1.0
/// means an all-SDR output always selects the pass-through policy, which is
/// the exact pre-tone-map behavior. Windows without a committed image
/// description, and every compositor-owned or staged-external element, are
/// SDR by convention and contribute the floor.
///
/// Aggregation uses visible scene rectangles only: parked minimized-capture
/// geometry is not a placement and must not raise an output's peak.
fn aggregate_output_source_peaks(
    windows: impl Iterator<Item = (Rectangle<i32, Logical>, f32)>,
    outputs: &[(String, Rectangle<i32, Logical>)],
) -> HashMap<String, f32> {
    let windows: Vec<(Rectangle<i32, Logical>, f32)> = windows.collect();
    outputs
        .iter()
        .map(|(name, output_rect)| {
            let peak = windows
                .iter()
                .filter(|(rect, _)| {
                    rect.intersection(*output_rect)
                        .is_some_and(|overlap| overlap.size.w > 0 && overlap.size.h > 0)
                })
                // f32::max keeps the accumulator defined if a peak were NaN
                // (working_space_scale never produces one; the fold stays
                // total regardless).
                .fold(1.0_f32, |acc, (_, peak)| acc.max(*peak));
            (name.clone(), peak)
        })
        .collect()
}

fn region_fully_covers_rect(region: &RegionAttributes, target: Rectangle<i32, Logical>) -> bool {
    if target.size.w <= 0 || target.size.h <= 0 {
        return false;
    }

    let mut covered = Vec::new();
    for &(kind, rect) in &region.rects {
        let Some(rect) = rect.intersection(target) else {
            continue;
        };
        match kind {
            RectangleKind::Add => covered.push(rect),
            RectangleKind::Subtract => {
                covered = Rectangle::subtract_rects_many_in_place(covered, [rect]);
            }
        }
    }

    target.subtract_rects(covered).is_empty()
}

fn surface_declares_opaque_rect(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    target: Rectangle<i32, Logical>,
) -> bool {
    with_states(surface, |states| {
        let mut cached = states.cached_state.get::<SurfaceAttributes>();
        let current = cached.current();
        let Some(region) = current.opaque_region.as_ref() else {
            return false;
        };
        region_fully_covers_rect(region, target)
    })
}

fn surface_tree_has_committed_buffer(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> bool {
    let mut has_buffer = false;
    with_surface_tree_downward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_, states, _| {
            if has_buffer {
                return;
            }
            has_buffer = states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .is_some_and(|data| data.lock_safe().buffer().is_some());
        },
        |_, _, _| true,
    );
    has_buffer
}

// libinput/evdev does not generate key repeat events for us (X11 does).
// Emulate the common behavior for WM shortcuts.
const KEY_REPEAT_DELAY: Duration = Duration::from_millis(400);
const KEY_REPEAT_INTERVAL: Duration = Duration::from_millis(50);

fn handler_wakeup_timeout(can_present: bool, next_wakeup: Option<Duration>) -> Option<Duration> {
    if can_present { next_wakeup } else { None }
}

/// True when a pointer press at `(x, y)` lands on one of the toast cards the
/// compositor drew last frame — card body or action chip, the same geometry
/// the window manager's own intercept resolves the click against.
fn press_hits_toast(
    cards: &[crate::backend::compositor_common::toast::ToastRects],
    x: f64,
    y: f64,
) -> bool {
    cards.iter().any(|card| {
        crate::backend::compositor_common::toast::hit_test(card, x as f32, y as f32).is_some()
    })
}

/// Whether one pointer button event must be kept away from Wayland clients
/// because it belongs to a toast card, remembering a swallowed press so its
/// release is swallowed with it.
///
/// A release whose press was delivered is always delivered too: no client is
/// ever left holding a press that never ends. The window manager still gets
/// the event — it is the actor that dismisses the card and invokes the
/// action — this only stops the client under the card from also getting it.
///
/// The wheel (X11 details 4-7, reached through the `button_code & 0xFF`
/// fallback for BTN_4..BTN_7) is exempt: the WM's own toast rule
/// (`toast_press` in input_handler.rs) ignores it because a wheel rotation
/// is not a click and never dismisses a notification, so keeping it from
/// the client as well would make it dead input. Such a press is treated as
/// one that missed every card — delivered, never latched, its release
/// delivered with it.
///
/// The press is the only event that decides a button's fate, so it also
/// discards whatever the previous press left behind. A release can be lost
/// before it ever reaches this dispatcher — `SessionEvent::PauseSession`
/// calls `libinput.suspend()`, which drops every device without synthesising
/// releases for the buttons that were down, and unplugging a mouse mid-click
/// does the same. Latching the code until *some* release arrives would then
/// swallow the release of the next, delivered press and leave the client
/// holding a button that never comes up.
fn swallow_toast_button(
    swallowed: &mut HashSet<u32>,
    button_code: u32,
    detail: u8,
    pressed: bool,
    on_card: bool,
) -> bool {
    let on_card = on_card && !matches!(detail, 4..=7);
    if pressed {
        if on_card {
            swallowed.insert(button_code);
        } else {
            swallowed.remove(&button_code);
        }
        on_card
    } else {
        swallowed.remove(&button_code)
    }
}

/// Whether an `xdg_popup` under the pointer keeps one button event from the
/// window manager.
///
/// A press inside a client's popup belongs to that client alone: handing it to
/// the WM as well would focus, restack or hit-test the tab strip behind the
/// open menu. A toast card is the exception, because it is drawn *above* every
/// client surface including their popups: the press has already been kept from
/// the client by [`swallow_toast_button`], so the WM is the only consumer
/// left. Suppressing it there would leave the click with no consumer at all
/// and the card with no way to be dismissed.
/// Claim the divider before the first physical button reaches Smithay.
/// The retained physical hold outlives Escape cancellation so its trailing
/// release cannot become an application click.
fn divider_button_route(
    shared: &mut SharedState,
    button: u32,
    pressed: bool,
    state_locked: bool,
    pointer_busy: bool,
    popup_active: bool,
) -> bool {
    if shared.pair_divider_held {
        if button == 0x110 && !pressed {
            shared.pair_divider_held = false;
        }
        return true;
    }
    if !matches!(button, 0x110 | 0x111)
        || !pressed
        || state_locked
        || !shared.session_active
        || shared.system_ui_grab_active
        || shared.screenshot_grab_active
        || pointer_busy
        || popup_active
        || !shared.button_routes.buttons.is_empty()
    {
        return false;
    }
    let mask = Mods::SHIFT
        | Mods::CONTROL
        | Mods::ALT
        | Mods::SUPER
        | Mods::MOD2
        | Mods::MOD3
        | Mods::MOD5;
    let mods = Mods::from_bits_truncate(shared.mods_state) & mask;
    if !mods.is_empty() && mods != Mods::ALT {
        return false;
    }
    let Some(geometry) = shared
        .pair_divider
        .as_ref()
        .and_then(crate::backend::compositor_common::pair_divider::geometry)
    else {
        return false;
    };
    let [x, y, w, h] = geometry.hit;
    let (px, py) = (shared.pointer_x, shared.pointer_y);
    if px >= f64::from(x) && py >= f64::from(y) && px < f64::from(x + w) && py < f64::from(y + h) {
        // A right press opens a modal palette. Its physical release is
        // fenced by ButtonRoutes and must not leave a left-drag owner.
        shared.pair_divider_held = button == 0x110;
        true
    } else {
        false
    }
}

fn wm_button_hidden_by_popup(popup_hit: bool, on_toast: bool) -> bool {
    popup_hit && !on_toast
}

/// True when at least one output has VRR enabled in KMS.
fn any_output_vrr_active(statuses: impl IntoIterator<Item = bool>) -> bool {
    statuses.into_iter().any(|enabled| enabled)
}

fn should_run_handler_update(
    can_present: bool,
    handled_any: bool,
    handler_needs_tick: bool,
    state_needs_redraw: bool,
    compositor_pending: bool,
) -> bool {
    can_present && (handled_any || handler_needs_tick || state_needs_redraw || compositor_pending)
}

/// What to do with the handler's level-triggered update-readiness source
/// (IPC listener and clients, worker completions) after this loop turn.
///
/// The fd stays readable until `update` drains the work behind it, and
/// `update` only runs while a frame can be presented. Parking the source while
/// presentation is unavailable keeps a readable fd from turning every
/// dispatch into a non-blocking poll; it resumes as soon as presentation does,
/// and being level-triggered it fires again for whatever is still waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadinessSourceAction {
    Keep,
    Park,
    Resume,
}

fn readiness_source_action(
    can_present: bool,
    update_requested: bool,
    parked: bool,
) -> ReadinessSourceAction {
    match (can_present, parked) {
        (true, true) => ReadinessSourceAction::Resume,
        (false, false) if update_requested => ReadinessSourceAction::Park,
        _ => ReadinessSourceAction::Keep,
    }
}

fn render_work_is_pending(
    can_present: bool,
    handler_needs_tick: bool,
    kms_pending: bool,
    state_needs_redraw: bool,
    compositor_pending: bool,
) -> bool {
    can_present && (handler_needs_tick || kms_pending || state_needs_redraw || compositor_pending)
}

fn event_loop_timeout(
    has_pending_events: bool,
    poll_session_activation: bool,
    render_wakeup: Option<Duration>,
    handler_wakeup: Option<Duration>,
    compositor_wakeup: Option<Duration>,
    frame_watchdog_wakeup: Option<Duration>,
) -> Option<Duration> {
    [
        has_pending_events.then_some(Duration::ZERO),
        poll_session_activation.then_some(Duration::from_millis(100)),
        render_wakeup,
        handler_wakeup,
        compositor_wakeup,
        frame_watchdog_wakeup,
    ]
    .into_iter()
    .flatten()
    .min()
}

#[derive(Clone, Copy, Debug)]
struct RepeatState {
    generation: u64,
    session_lock_epoch: u64,
    keycode: u8,
    mods_raw: u16,
    required_mods: Mods,
    press_time: u32,
    pressed_at: Instant,
    timer_token: Option<smithay::reexports::calloop::RegistrationToken>,
}

#[derive(Clone, Copy, Debug)]
struct ShortcutBinding {
    mods: Mods,
    keysym: KeySym,
    repeatable: bool,
}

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

/// Physical contacts outlive a modal transition. Cancel their client sequence,
/// but do not let its motion/up resume when the modal closes mid-contact.
#[derive(Debug, Default)]
struct TouchRoutes {
    slots: HashMap<smithay::backend::input::TouchSlot, bool>,
    modal: bool,
    owner_epoch: (bool, u64),
    cancel_pending: bool,
    frame_pending: bool,
}

impl TouchRoutes {
    fn cancel_delivered(&mut self) {
        self.cancel_pending |= self.frame_pending || self.slots.values().any(|sent| *sent);
        for sent in self.slots.values_mut() {
            *sent = false;
        }
        self.frame_pending = false;
    }

    fn set_modal(&mut self, modal: bool) {
        if modal && !self.modal {
            self.cancel_delivered();
        }
        self.modal = modal;
    }

    fn set_owner_epoch(&mut self, epoch: (bool, u64)) {
        if self.owner_epoch != epoch {
            self.cancel_delivered();
        }
        self.owner_epoch = epoch;
    }

    fn down(&mut self, slot: smithay::backend::input::TouchSlot) -> bool {
        if self.slots.contains_key(&slot) {
            return false;
        }
        let sent = !self.modal;
        self.slots.insert(slot, sent);
        self.frame_pending |= sent;
        sent
    }

    fn motion(&mut self, slot: smithay::backend::input::TouchSlot) -> bool {
        let sent = self.slots.get(&slot).copied().unwrap_or(false);
        self.frame_pending |= sent;
        sent
    }

    fn up(&mut self, slot: smithay::backend::input::TouchSlot) -> bool {
        let sent = self.slots.remove(&slot).unwrap_or(false);
        self.frame_pending |= sent;
        sent
    }

    fn frame(&mut self) -> bool {
        std::mem::take(&mut self.frame_pending)
    }

    fn cancel(&mut self) {
        self.slots.clear();
        self.cancel_pending = false;
        self.frame_pending = false;
    }
}

/// Track physical button sequences across modal ownership changes. A modal
/// must not strand a delivered press or expose its own press's later release.
#[derive(Debug, Default)]
struct ButtonRoutes {
    buttons: HashMap<u32, bool>,
    shortcut: Option<pointer_input::ShortcutGrab>,
    /// Extra clicks in an active grab, popup and candidate presses have no
    /// policy press. Their matching up cannot finish a later WM interaction.
    skip_wm_release: HashSet<u32>,
    modal: bool,
    owner_epoch: (bool, u64),
    releases_pending: HashSet<u32>,
    discard_focus: bool,
}

impl ButtonRoutes {
    /// The WM's drag watchdog uses QueryPointer button bits. A modal
    /// takeover changes delivery, but only the physical up ends the hold.
    fn pressed_mask(&self) -> u16 {
        self.buttons
            .keys()
            .fold(0, |mask, &code| mask | pointer_button_mask(code))
    }

    fn cancel_delivered(&mut self) {
        self.shortcut = None;
        for (&button, delivered) in &mut self.buttons {
            if std::mem::replace(delivered, false) {
                self.releases_pending.insert(button);
            }
        }
    }

    fn set_modal(&mut self, modal: bool) {
        if modal && !self.modal {
            self.cancel_delivered();
        }
        self.modal = modal;
    }

    fn set_owner_epoch(&mut self, epoch: (bool, u64)) {
        if self.owner_epoch != epoch {
            self.cancel_delivered();
            // Old button releases must never reach the new lock owner.
            self.discard_focus |= !self.releases_pending.is_empty();
        }
        self.owner_epoch = epoch;
    }

    fn button(&mut self, code: u32, pressed: bool, allow_press: bool) -> bool {
        if pressed {
            let delivered = !self.modal && allow_press;
            if self.buttons.insert(code, delivered) == Some(true) {
                // A lost physical release must not duplicate Smithay's down list.
                self.releases_pending.insert(code);
            }
            delivered
        } else {
            self.buttons.remove(&code).unwrap_or(false)
        }
    }

    fn take_releases(&mut self) -> (Vec<u32>, bool) {
        let mut releases: Vec<_> = self.releases_pending.drain().collect();
        releases.sort_unstable();
        (releases, std::mem::take(&mut self.discard_focus))
    }
}

fn reconcile_button_routes(state: &mut JwmWaylandState, shared: &Arc<Mutex<SharedState>>) {
    let (releases, discard_focus) = {
        let mut shared = shared.lock_safe();
        let modal = !shared.session_active
            || (!state.session_locked
                && (shared.screenshot_grab_active || shared.system_ui_grab_active));
        shared.button_routes.set_modal(modal);
        if !shared.session_active || state.session_locked {
            shared.pair_divider_held = false;
        }
        shared
            .button_routes
            .set_owner_epoch((state.session_locked, state.session_lock_epoch));
        shared.button_routes.take_releases()
    };
    if releases.is_empty() {
        return;
    }
    for code in &releases {
        state.ime_pressed_buttons.remove(code);
    }
    if let Some(pointer) = state.seat.get_pointer() {
        let serial = SCOUNTER.next_serial();
        let time = smithay::backend::input::InputTime::from_millis(0);
        if discard_focus {
            let location = state.pointer_location;
            pointer.unset_grab(state, serial, time);
            crate::backend::wayland_scroll::motion(
                &pointer,
                state,
                None,
                &MotionEvent {
                    location,
                    serial,
                    time,
                },
            );
        }
        for button in releases {
            pointer.button(
                state,
                &ButtonEvent {
                    serial: SCOUNTER.next_serial(),
                    time,
                    button,
                    state: smithay::backend::input::ButtonState::Released,
                },
            );
        }
        pointer.frame(state);
        state.request_client_flush();
    }
}

fn scroll_mode(
    state: &JwmWaylandState,
    shared: &SharedState,
) -> crate::backend::scroll::ScrollMode {
    use crate::backend::scroll::ScrollMode;
    if !shared.session_active {
        ScrollMode::Suspended
    } else if state.session_locked {
        ScrollMode::Locked(state.session_lock_epoch)
    } else if shared.screenshot_grab_active {
        ScrollMode::Capture
    } else if shared.button_routes.shortcut.is_some() {
        // A synthetic wheel release must not finish the physical drag.
        ScrollMode::Suspended
    } else if shared.system_ui_grab_active || shared.pair_divider_held {
        ScrollMode::SystemUi
    } else if shared.scroll_capture_active {
        ScrollMode::Passthrough
    } else {
        ScrollMode::Client
    }
}

fn reconcile_touch_routes(state: &mut JwmWaylandState, shared: &Arc<Mutex<SharedState>>) {
    let mode = scroll_mode(state, &shared.lock_safe());
    crate::backend::wayland_scroll::set_mode(state, mode);
    reconcile_button_routes(state, shared);
    let cancel = {
        let mut shared = shared.lock_safe();
        let modal =
            shared.screenshot_grab_active || shared.system_ui_grab_active || !shared.session_active;
        shared.touch_routes.set_modal(modal);
        shared
            .touch_routes
            .set_owner_epoch((state.session_locked, state.session_lock_epoch));
        std::mem::take(&mut shared.touch_routes.cancel_pending)
    };
    if cancel && let Some(touch) = state.seat.get_touch() {
        touch.unset_grab(state);
        // Requires the pinned Smithay cancel backport: cancellation must work
        // after frame and retire up-pending owners without fabricated input.
        touch.cancel(state);
        state.request_client_flush();
    }
}

struct SharedState {
    pointer_x: f64,
    pointer_y: f64,
    mods_state: u16,
    cursor_kind: StdCursorKind,
    cursor_dirty: bool,
    /// Cached key bindings (mods, keysym) for key event suppression.
    key_bindings: Vec<ShortcutBinding>,
    /// Exact config allocation those bindings came from. Arc identity makes
    /// the common keyboard-event check allocation-free.
    binding_config: Option<Arc<Config>>,
    /// Policy's actual grabs, including temporary remote passthrough and the
    /// chord leader. None until policy has installed its first binding set.
    active_key_grabs: Option<Vec<(Mods, KeySym)>>,
    /// xkb keycode (0..=255) -> base (unmodified) keysym.
    keysym_table: Vec<crate::backend::common_define::KeySym>,
    /// xkb keycodes that were intercepted on press and should be intercepted on release.
    suppressed_keycodes: HashSet<u8>,
    vt_keys: HashSet<u8>,
    vt_handoff: vt::Handoff,

    repeat: Option<RepeatState>,
    repeat_generation: u64,
    /// Every connected head, with the geometry KMS scans it out at.
    outputs: Vec<OutputInfo>,
    /// Names in `outputs` soft-disabled through wlr-output-management, as
    /// last published to policy. They stay in `outputs` (their identity and
    /// position seed the next KMS rebuild) but are not a monitor to policy.
    disabled_outputs: HashSet<String>,
    output_key_to_id: HashMap<u64, OutputId>,
    next_output_raw: u64,
    device_paths: HashMap<u64, PathBuf>,
    preferred_device_id: Option<u64>,

    kms_needs_reinit: bool,
    kms_connectors_need_probe: bool,
    kms_pause_pending: bool,
    removed_drm_devices: HashSet<u64>,
    session_active: bool,

    /// True while the WM screenshot region-select grab is active.
    /// Suppresses pointer/keyboard events from reaching Wayland clients.
    screenshot_grab_active: bool,
    /// Long screenshots release pointer input but retain capture keys.
    scroll_capture_active: bool,
    /// True while JWM's built-in launcher or lock screen owns all input.
    system_ui_grab_active: bool,
    switcher_active: bool,
    pair_palette_active: bool,
    pair_divider: Option<crate::backend::api::PairDivider>,
    pair_divider_held: bool,
    wm_swipe_panel: Option<u64>,
    expose_gestures: bool,
    touch_routes: TouchRoutes,
    button_routes: ButtonRoutes,
    /// The toast cards the compositor drew on the last composited frame, in
    /// the same coordinates as the pointer. A press that lands on one belongs
    /// to the card, not to the client it is drawn over.
    toast_rects: Vec<crate::backend::compositor_common::toast::ToastRects>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            pointer_x: 0.0,
            pointer_y: 0.0,
            mods_state: 0,
            cursor_kind: StdCursorKind::LeftPtr,
            cursor_dirty: false,
            key_bindings: Vec::new(),
            binding_config: None,
            active_key_grabs: None,
            keysym_table: vec![0; 256],
            suppressed_keycodes: HashSet::new(),
            vt_keys: HashSet::new(),
            vt_handoff: vt::Handoff::default(),

            repeat: None,
            repeat_generation: 0,
            outputs: Vec::new(),
            disabled_outputs: HashSet::new(),
            output_key_to_id: HashMap::new(),
            next_output_raw: 0,
            device_paths: HashMap::new(),
            preferred_device_id: None,

            kms_needs_reinit: false,
            kms_connectors_need_probe: false,
            kms_pause_pending: false,
            removed_drm_devices: HashSet::new(),
            session_active: true,
            screenshot_grab_active: false,
            scroll_capture_active: false,
            system_ui_grab_active: false,
            switcher_active: false,
            pair_palette_active: false,
            pair_divider: None,
            pair_divider_held: false,
            wm_swipe_panel: None,
            expose_gestures: false,
            touch_routes: TouchRoutes::default(),
            button_routes: ButtonRoutes::default(),
            toast_rects: Vec::new(),
        }
    }
}

impl SharedState {
    fn cursor_override(&self) -> Option<StdCursorKind> {
        (self.cursor_kind != StdCursorKind::LeftPtr
            || self.system_ui_grab_active
            || self.screenshot_grab_active
            || self.scroll_capture_active)
            .then_some(self.cursor_kind)
    }

    /// A panel may retain exactly the WM sequence that drew it. Expose owns
    /// four-finger navigation; every other modal keeps all swipe tails out.
    fn allows_wm_swipe(&self, id: u64, fingers: u32) -> bool {
        self.session_active
            && self.button_routes.shortcut.is_none()
            && !self.scroll_capture_active
            && if self.system_ui_grab_active {
                !self.screenshot_grab_active && id != 0 && self.wm_swipe_panel == Some(id)
            } else {
                !self.screenshot_grab_active || (self.expose_gestures && fingers == 4)
            }
    }
}

fn shortcut_bindings_from_config(config: &Config) -> Vec<ShortcutBinding> {
    config
        .get_keys()
        .into_iter()
        .map(|key| ShortcutBinding {
            mods: key.mask & allowed_shortcut_mods(),
            keysym: key.key_sym,
            repeatable: key.repeatable,
        })
        .collect()
}

impl SharedState {
    fn refresh_key_bindings(&mut self, config: Arc<Config>) {
        let configured = shortcut_bindings_from_config(&config);
        self.key_bindings = if let Some(grabs) = &self.active_key_grabs {
            grabs
                .iter()
                .map(|&(mods, keysym)| {
                    let mods = mods & allowed_shortcut_mods();
                    let repeatable = configured
                        .iter()
                        .find(|binding| binding.mods == mods && binding.keysym == keysym)
                        .is_some_and(|binding| binding.repeatable);
                    ShortcutBinding {
                        mods,
                        keysym,
                        repeatable,
                    }
                })
                .collect()
        } else {
            configured
        };
        self.binding_config = Some(config);
    }

    fn set_system_ui_grab(&mut self, active: bool, switcher: bool) {
        if self.system_ui_grab_active && (!active || self.switcher_active != switcher) {
            // A panel can close by pointer while an arrow is still down.
            // Its timer must not survive into desktop bindings or a new panel.
            self.repeat = None;
        }
        self.system_ui_grab_active = active;
        self.switcher_active = switcher;
    }

    fn repeatable_key(&self, keysym: KeySym, mods: Mods) -> bool {
        use crate::backend::common_define::keys;
        // libinput supplies only physical edges. JWM's panel navigation
        // and text editing expect X11-style repeats even for unbound keys.
        if self.system_ui_grab_active
            && !self.pair_palette_active
            && (mods.is_empty() || self.switcher_active)
        {
            // The switcher's activation modifier stays down while browsing.
            match keysym {
                keys::KEY_Up
                | keys::KEY_Down
                | keys::KEY_Left
                | keys::KEY_Right
                | keys::KEY_Page_Up
                | keys::KEY_Page_Down
                | keys::KEY_BackSpace => return true,
                keys::KEY_Tab | keys::KEY_ISO_Left_Tab if self.switcher_active => return true,
                _ => {}
            }
        }
        self.key_bindings
            .iter()
            .find(|binding| binding.keysym == keysym && binding.mods == mods)
            .is_some_and(|binding| binding.repeatable)
    }

    fn owns_key_repeat(&self, state: &JwmWaylandState) -> bool {
        // Inhibitors, a new exclusive layer and viewer handoff can take
        // effect without any further physical event to cancel the timer.
        self.session_active
            && !state.session_locked
            && (self.system_ui_grab_active
                || self.screenshot_grab_active
                || self.scroll_capture_active
                || (!state.seat.keyboard_shortcuts_inhibited()
                    && state.exclusive_keyboard_layer().is_none()
                    && !super::viewer_handoff::inhibits(state)
                    && !super::viewer_handoff::quarantined(state)))
    }

    fn next_key_repeat(
        &mut self,
        state: &JwmWaylandState,
        generation: u64,
        now: Instant,
    ) -> Option<BackendEvent> {
        let config = CONFIG.load();
        let allowed = self.owns_key_repeat(state)
            && self
                .binding_config
                .as_ref()
                .is_some_and(|snapshot| Arc::ptr_eq(snapshot, &config));
        advance_key_repeat(
            &mut self.repeat,
            generation,
            self.mods_state,
            allowed,
            state.session_lock_epoch,
            now,
        )
    }

    fn replace_key_grabs(&mut self, grabs: &[(Mods, KeySym)]) {
        self.active_key_grabs = Some(grabs.to_vec());
        self.refresh_key_bindings(CONFIG.load_full());
        // The existing timer will drop on its next callback. Suppressed
        // releases retain ownership until the corresponding physical keyup.
        self.repeat = None;
    }
}

fn refresh_shortcut_snapshot(
    shared: &mut SharedState,
) -> (bool, Option<smithay::reexports::calloop::RegistrationToken>) {
    let config = CONFIG.load_full();
    if shared
        .binding_config
        .as_ref()
        .is_some_and(|snapshot| Arc::ptr_eq(snapshot, &config))
    {
        return (false, None);
    }
    shared.refresh_key_bindings(config);
    // Keep suppressed_keycodes until their physical releases, but stop a
    // repeat whose action/repeatability may have changed under it.
    (
        true,
        shared.repeat.take().and_then(|repeat| repeat.timer_token),
    )
}

fn advance_key_repeat(
    repeat: &mut Option<RepeatState>,
    generation: u64,
    mods_raw: u16,
    repeat_allowed: bool,
    session_lock_epoch: u64,
    now: Instant,
) -> Option<BackendEvent> {
    let Some(mut state) = *repeat else {
        return None;
    };
    // A newer key press owns a different timer. The stale callback must not
    // cancel or mutate it when it finally wakes.
    if state.generation != generation {
        return None;
    }

    let current_mods = Mods::from_bits_truncate(mods_raw) & allowed_shortcut_mods();
    if !repeat_allowed
        || state.session_lock_epoch != session_lock_epoch
        || current_mods != state.required_mods
    {
        *repeat = None;
        return None;
    }

    state.mods_raw = mods_raw;
    let modulus = u128::from(u32::MAX) + 1;
    let elapsed_ms =
        u32::try_from(now.saturating_duration_since(state.pressed_at).as_millis() % modulus)
            .expect("elapsed milliseconds were reduced to the u32 range");
    let event_time = state.press_time.wrapping_add(elapsed_ms);
    *repeat = Some(state);
    Some(BackendEvent::KeyPress {
        keycode: state.keycode,
        state: state.mods_raw,
        time: event_time,
        repeat: true,
    })
}

fn arm_key_repeat_timer(
    handle: &smithay::reexports::calloop::LoopHandle<'static, JwmWaylandState>,
    shared: Arc<Mutex<SharedState>>,
    pending_events: Arc<Mutex<VecDeque<BackendEvent>>>,
    generation: u64,
) -> Result<smithay::reexports::calloop::RegistrationToken, String> {
    let timer = Timer::from_duration(KEY_REPEAT_DELAY);
    handle
        .insert_source(timer, move |_, _, state| {
            let event = shared
                .lock_safe()
                .next_key_repeat(state, generation, Instant::now());
            let Some(event) = event else {
                return TimeoutAction::Drop;
            };
            pending_events.lock_safe().push_back(event);
            TimeoutAction::ToDuration(KEY_REPEAT_INTERVAL)
        })
        .map_err(|error| error.to_string())
}

fn cancel_key_repeat_timer(
    handle: &smithay::reexports::calloop::LoopHandle<'static, JwmWaylandState>,
    shared: &Arc<Mutex<SharedState>>,
) {
    let token = shared
        .lock_safe()
        .repeat
        .take()
        .and_then(|repeat| repeat.timer_token);
    if let Some(token) = token {
        handle.remove(token);
    }
}

struct UdevOutputOps {
    shared: Arc<Mutex<SharedState>>,
}

impl SharedState {
    /// The outputs policy manages: every head except the soft-disabled ones.
    fn enabled_outputs(&self) -> impl Iterator<Item = &OutputInfo> {
        self.outputs
            .iter()
            .filter(|output| !self.disabled_outputs.contains(&output.name))
    }
}

impl OutputOps for UdevOutputOps {
    fn enumerate_outputs_with_provenance(&self) -> (Vec<OutputInfo>, bool) {
        // Discovery is private until reconciliation with live DRM heads.
        // Each published id was assigned to a device and connector pair.
        (self.enumerate_outputs(), true)
    }

    fn enumerate_outputs(&self) -> Vec<OutputInfo> {
        self.shared.lock_safe().enabled_outputs().cloned().collect()
    }

    fn screen_info(&self) -> ScreenInfo {
        let shared = self.shared.lock_safe();
        let mut w = 0i32;
        let mut h = 0i32;
        for o in shared.enabled_outputs() {
            w = w.max(o.x + o.width);
            h = h.max(o.y + o.height);
        }
        if w == 0 {
            w = 1920;
        }
        if h == 0 {
            h = 1080;
        }
        ScreenInfo {
            width: w,
            height: h,
        }
    }

    fn output_at(&self, x: i32, y: i32) -> Option<OutputId> {
        let shared = self.shared.lock_safe();
        shared
            .enabled_outputs()
            .find(|o| x >= o.x && y >= o.y && x < (o.x + o.width) && y < (o.y + o.height))
            .map(|o| o.id)
    }
}

struct UdevInputOps {
    shared: Arc<Mutex<SharedState>>,
}

impl InputOps for UdevInputOps {
    fn set_cursor(
        &self,
        kind: crate::backend::common_define::StdCursorKind,
    ) -> Result<(), BackendError> {
        let mut shared = self.shared.lock_safe();
        if shared.cursor_kind != kind {
            shared.cursor_kind = kind;
            shared.cursor_dirty = true;
        }
        Ok(())
    }

    fn get_pointer_position(&self) -> Result<(f64, f64), BackendError> {
        let shared = self.shared.lock_safe();
        Ok((shared.pointer_x, shared.pointer_y))
    }

    fn grab_pointer(&self, mask: u32, _cursor: Option<u64>) -> Result<bool, BackendError> {
        if mask != 0 {
            // Non-zero mask → screenshot region-select grab.
            // Suppress events reaching Wayland clients. Keep the current cursor:
            // changing to a cursor-theme bitmap here routes through Smithay's
            // cursor renderer immediately after our raw GLES frame, and some
            // drivers are sensitive to inherited VAO/VBO state during that path.
            let mut shared = self.shared.lock_safe();
            shared.screenshot_grab_active = true;
            shared.touch_routes.set_modal(true);
            if !shared.button_routes.owner_epoch.0 {
                shared.button_routes.set_modal(true);
            }
        }
        Ok(true)
    }

    fn ungrab_pointer(&self) -> Result<(), BackendError> {
        let mut shared = self.shared.lock_safe();
        shared.screenshot_grab_active = false;
        let modal = shared.system_ui_grab_active || !shared.session_active;
        shared.touch_routes.set_modal(modal);
        let button_modal = !shared.session_active || (modal && !shared.button_routes.owner_epoch.0);
        shared.button_routes.set_modal(button_modal);
        if shared.cursor_kind != StdCursorKind::LeftPtr {
            shared.cursor_kind = StdCursorKind::LeftPtr;
            shared.cursor_dirty = true;
        }
        Ok(())
    }

    fn query_pointer_root(&self) -> Result<(i32, i32, u16, u16), BackendError> {
        let shared = self.shared.lock_safe();
        Ok((
            shared.pointer_x.floor() as i32,
            shared.pointer_y.floor() as i32,
            shared.mods_state | shared.button_routes.pressed_mask(),
            0,
        ))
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
        // Safety: We only ever call this from the compositor thread.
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
        unsafe { self.with_state_mut(|state| state.position_window(win, x, y)) };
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
        let geometry = crate::backend::api::Geometry { x, y, w, h, border };
        unsafe { self.with_state_mut(|state| state.configure_policy_window(win, geometry, false)) };
        Ok(())
    }

    fn set_decoration_style(
        &self,
        win: WindowId,
        border_width: u32,
        border_color: crate::backend::common_define::Pixel,
    ) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| {
                state.set_policy_decoration(win, border_width, border_color);
            });
        }
        self.request_flush();
        Ok(())
    }

    fn raise_window(&self, _win: WindowId) -> Result<(), BackendError> {
        unsafe { self.with_state_mut(|state| state.raise_window(_win))? };
        self.request_flush();
        Ok(())
    }
    fn map_window(&self, win: WindowId) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| state.set_manager_window_mapped(win, true));
        }
        self.request_flush();
        Ok(())
    }
    fn unmap_window(&self, win: WindowId) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| state.set_manager_window_mapped(win, false));
        }
        self.request_flush();
        Ok(())
    }
    fn close_window(
        &self,
        win: WindowId,
    ) -> Result<crate::backend::api::CloseResult, BackendError> {
        unsafe { self.with_state_mut(|state| state.close_policy_window(win, false)) }
    }
    fn get_window_shaped(&self, win: WindowId) -> bool {
        unsafe { self.with_state_mut(|state| state.bounding_shape(win).is_some()) }
    }

    fn supports_take_focus(&self, win: WindowId) -> Result<bool, BackendError> {
        Ok(unsafe { self.with_state_mut(|state| state.x11_supports_take_focus(win)) })
    }

    fn set_input_focus(&self, win: WindowId) -> Result<(), BackendError> {
        unsafe { self.with_state_mut(|state| state.focus_policy_window(Some(win))) };
        self.request_flush();
        Ok(())
    }
    fn set_input_focus_root(&self) -> Result<(), BackendError> {
        unsafe { self.with_state_mut(|state| state.focus_policy_window(None)) };
        self.request_flush();
        Ok(())
    }
    fn get_window_attributes(
        &self,
        _win: WindowId,
    ) -> Result<crate::backend::api::WindowAttributes, BackendError> {
        let (viewable, or) = unsafe {
            self.with_state_mut(|state| {
                let viewable = state.mapped_windows.contains(&_win);
                let or = state
                    .x11_surfaces
                    .get(&_win)
                    .map(|x| x.is_override_redirect())
                    .unwrap_or(false);
                (viewable, or)
            })
        };
        Ok(crate::backend::api::WindowAttributes {
            override_redirect: or,
            map_state_viewable: viewable,
        })
    }
    fn get_geometry(&self, _win: WindowId) -> Result<crate::backend::api::Geometry, BackendError> {
        let geo = unsafe { self.with_state_mut(|state| state.window_geometry.get(&_win).copied()) };
        let mut geo = geo.unwrap_or_default();
        let bw = geo.border as i32;
        geo.x = geo.x - bw;
        geo.y = geo.y - bw;
        Ok(geo)
    }
    fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError> {
        let wins = unsafe { self.with_state_mut(|state| state.window_stack.clone()) };
        Ok(wins)
    }
    fn flush(&self) -> Result<(), BackendError> {
        self.request_flush();
        Ok(())
    }
    fn kill_client(&self, win: WindowId) -> Result<(), BackendError> {
        unsafe {
            self.with_state_mut(|state| state.close_policy_window(win, true))
                .map(|_| ())
        }
    }
    fn restack_windows(&self, windows: &[WindowId]) -> Result<(), BackendError> {
        unsafe { self.with_state_mut(|state| state.restack_policy_windows(windows)) }
    }

    fn apply_window_changes(
        &self,
        win: WindowId,
        changes: crate::backend::api::WindowChanges,
    ) -> Result<(), BackendError> {
        unsafe { self.with_state_mut(|state| state.apply_policy_changes(win, changes, false)) }
    }
}

struct WaylandPropertyOps {
    state: SendWrapper<*mut JwmWaylandState>,

    flush_tx: Sender<()>,
    flush_pending: Arc<AtomicBool>,
}

unsafe impl Send for WaylandPropertyOps {}

impl WaylandPropertyOps {
    fn with_property_state<R>(&self, f: impl FnOnce(&JwmWaylandState) -> R) -> R {
        // Same event-thread-only state as window_ops. Property reads and
        // XWM publications need no mutable borrow of the Wayland state.
        unsafe { f(&*self.state.0) }
    }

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
    fn is_explicit_native_modeless_dialog(&self, win: WindowId) -> bool {
        unsafe { self.with_state_mut(|state| state.is_explicit_native_modeless_dialog(win)) }
    }

    crate::backend::wayland::properties::delegate_surface_properties!();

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
            self.with_state_mut(|state| state.set_window_fullscreen(win, on));
        }
        self.request_flush();
        Ok(())
    }

    fn send_ping(&self, win: WindowId, timestamp: u32) -> Result<bool, BackendError> {
        unsafe { self.with_state_mut(|state| state.ping_client(win, timestamp)) }
    }

    fn get_window_pid(&self, win: WindowId) -> Option<u32> {
        unsafe { self.with_state_mut(|state| state.get_window_pid(win)) }
    }
}

#[derive(Debug, Default)]
struct CompositorDesiredState {
    monitors: Vec<(u32, i32, i32, u32, u32, u32)>,
    monitor_identities: Vec<u64>,
    minimized_windows: HashSet<u64>,
    // Only the physical X11 frame depends on the currently installed
    // compositor. A hidden window can stay managed across an EGL rebuild.
    pending_iconify: HashSet<WindowId>,
    // Arc-backed CPU owners keep pixels alive across GPU resets until a
    // checked frame remap succeeds. The cache shares the same allocation.
    iconic_frames: HashMap<WindowId, MinimizedSnapshot>,
    dock_targets: HashMap<u64, CompositorRect>,
    // Policy snapshots outlive GPU owners, including failed reconstruction.
    system_ui: Option<SystemUiOverlay>,
    restore_after_reinit: bool,
    system_ui_needs_frame: bool,
}

impl CompositorDesiredState {
    fn monitor_refresh_rates(
        &self,
        shared: &SharedState,
        power: &super::output_power::OutputPowerState,
    ) -> Vec<(u32, u32)> {
        use crate::backend::compositor_common::frame_clock::refresh_millihz_to_hz;
        self.monitors
            .iter()
            .map(|&(id, x, y, _, _, _)| {
                let hz = shared
                    .enabled_outputs()
                    .filter(|output| output.x == x && output.y == y && !power.is_off(&output.name))
                    .map(|output| refresh_millihz_to_hz(output.refresh_rate))
                    .max()
                    .unwrap_or(0);
                (id, hz)
            })
            .collect()
    }

    /// Report lock transitions even when another head completes the shield
    /// before a deferred frame gets its next readiness check.
    fn set_system_ui(&mut self, overlay: Option<SystemUiOverlay>) -> bool {
        let was_locked = self.builtin_session_locked();
        self.system_ui = overlay;
        self.system_ui_needs_frame = self.builtin_session_locked();
        was_locked != self.system_ui_needs_frame
    }

    fn begin_rebuild(&mut self, compositor_present: bool) -> bool {
        self.restore_after_reinit |= compositor_present;
        self.restore_after_reinit
    }

    fn installed(&mut self) {
        self.restore_after_reinit = false;
        self.system_ui_needs_frame = self.builtin_session_locked();
    }

    fn frame_completed(&mut self) {
        self.system_ui_needs_frame = false;
    }

    fn needs_lock_shield(&self, compositor_present: bool) -> bool {
        self.builtin_session_locked() && (!compositor_present || self.system_ui_needs_frame)
    }

    fn builtin_session_locked(&self) -> bool {
        self.system_ui
            .as_ref()
            .is_some_and(|overlay| overlay.locked && !overlay.monitor_lock)
    }

    fn set_minimized(&mut self, window_id: u64, minimized: bool) {
        if minimized {
            self.minimized_windows.insert(window_id);
        } else {
            self.minimized_windows.remove(&window_id);
            self.dock_targets.remove(&window_id);
        }
    }

    fn set_dock_target(&mut self, window_id: u64, target: Option<CompositorRect>) {
        match target.and_then(CompositorRect::normalized) {
            Some(target) => {
                self.dock_targets.insert(window_id, target);
            }
            None => {
                self.dock_targets.remove(&window_id);
            }
        }
    }

    fn ensure_minimized(&mut self, window_id: u64) {
        self.minimized_windows.insert(window_id);
    }

    fn retire_window(&mut self, window_id: u64) {
        self.minimized_windows.remove(&window_id);
        self.dock_targets.remove(&window_id);
        let win = WindowId::from_raw(window_id);
        self.pending_iconify.remove(&win);
        self.iconic_frames.remove(&win);
    }
}

const MAX_MINIMIZED_CAPTURE_BACKOFF_SHIFT: u8 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MinimizedCaptureAttemptResult {
    /// The surface tree has not committed a usable buffer. A known commit
    /// epoch makes this terminal for that epoch; an unknown epoch falls back
    /// to bounded exponential polling.
    AwaitSurfaceCommit,
    /// Import/render failed despite a committed buffer. Retry with bounded
    /// exponential backoff because fence readiness and GPU pressure can clear
    /// without another client commit.
    TransientFailure,
    /// The compositor received a usable strong texture owner.
    Success,
}

#[derive(Debug, Clone, Copy)]
struct MinimizedCaptureAttempt {
    commit_epoch: Option<u64>,
    next_attempt_frame: u64,
    transient_failures: u8,
    waiting_for_commit: bool,
}

#[derive(Debug, Default)]
struct MinimizedCaptureAttemptGate {
    windows: HashMap<u64, MinimizedCaptureAttempt>,
}

impl MinimizedCaptureAttemptGate {
    fn begin_attempt(&mut self, window_id: u64, commit_epoch: Option<u64>, frame: u64) -> bool {
        match self.windows.entry(window_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(MinimizedCaptureAttempt {
                    commit_epoch,
                    next_attempt_frame: frame.saturating_add(1),
                    transient_failures: 0,
                    waiting_for_commit: false,
                });
                true
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let attempt = entry.get_mut();
                if attempt.commit_epoch != commit_epoch {
                    *attempt = MinimizedCaptureAttempt {
                        commit_epoch,
                        next_attempt_frame: frame.saturating_add(1),
                        transient_failures: 0,
                        waiting_for_commit: false,
                    };
                    return true;
                }
                if attempt.waiting_for_commit || frame < attempt.next_attempt_frame {
                    return false;
                }
                // Prevent a duplicate begin in the same frame even if a
                // caller exits before recording the result.
                attempt.next_attempt_frame = frame.saturating_add(1);
                true
            }
        }
    }

    fn finish_attempt(
        &mut self,
        window_id: u64,
        frame: u64,
        result: MinimizedCaptureAttemptResult,
    ) {
        if result == MinimizedCaptureAttemptResult::Success {
            self.windows.remove(&window_id);
            return;
        }
        let Some(attempt) = self.windows.get_mut(&window_id) else {
            return;
        };
        if result == MinimizedCaptureAttemptResult::AwaitSurfaceCommit
            && attempt.commit_epoch.is_some()
        {
            attempt.waiting_for_commit = true;
            return;
        }

        attempt.waiting_for_commit = false;
        attempt.transient_failures = attempt
            .transient_failures
            .saturating_add(1)
            .min(MAX_MINIMIZED_CAPTURE_BACKOFF_SHIFT);
        let delay = 1u64 << attempt.transient_failures;
        attempt.next_attempt_frame = frame.saturating_add(delay);
    }

    fn withdraw(&mut self, window_id: u64) {
        self.windows.remove(&window_id);
    }

    fn clear(&mut self) {
        self.windows.clear();
    }
}

const fn should_release_minimized_offscreen_owner(
    desired_minimized: bool,
    texture_capture_pending: bool,
    in_drawable_scene: bool,
) -> bool {
    desired_minimized && !texture_capture_pending && !in_drawable_scene
}

pub struct UdevBackend {
    child_environment: crate::child_environment::ChildEnvironment,
    display_handle: DisplayHandle,
    /// `--benchmark` asked the session to print its report and exit once the
    /// compositor's harness completes.
    benchmark_auto_exit: bool,
    event_loop: SendWrapper<EventLoop<'static, JwmWaylandState>>,
    state: Box<JwmWaylandState>,
    #[allow(dead_code)]
    socket_name: Option<String>,
    pending_events: Arc<Mutex<VecDeque<BackendEvent>>>,

    flush_tx: Sender<()>,
    flush_pending: Arc<AtomicBool>,

    shared: Arc<Mutex<SharedState>>,
    session: LibSeatSession,
    libinput_context: Libinput,
    input_resume: vt::InputResume,
    input_devices: Rc<RefCell<super::input_config::InputDevices>>,

    kms: Option<Rc<RefCell<KmsState>>>,
    /// A probe may see more cards and connectors than KMS can actually drive.
    /// Keep that inventory private until the new master has working CRTCs.
    pending_kms_inventory: Option<OutputInventory>,

    window_ops: Box<dyn WindowOps>,
    input_ops: Box<dyn InputOps>,
    property_ops: Box<dyn PropertyOps>,
    output_ops: Box<dyn OutputOps>,
    key_ops: Box<dyn KeyOps>,
    cursor_provider: Box<dyn CursorProvider>,

    compositor: Option<WaylandCompositor>,
    deferred_fbo_presentation: Option<fbo_presentation::Prepared>,
    last_fbo_presentation_window: Option<u64>,
    // JWM is constructed and performs its initial arrange before Backend::run
    // creates the GL compositor. Keep the durable part of that command stream
    // here so initial creation, hot enable, and KMS-context recreation all
    // converge on the same monitor/minimize state.
    compositor_desired: CompositorDesiredState,
    /// Kept across a busy CRTC. Policy still processes every motion.
    cursor_motion: bool,
    drag: Option<UdevDragState>,
    last_inactive_session_log: Option<Instant>,
    output_management_tx_seq: u64,
    last_output_management_tx: Option<crate::backend::api::OutputManagementTransactionStatus>,
    /// Backoff for a KMS rebuild that failed, and the timer re-queueing it.
    kms_reinit_retry: KmsReinitRetry,
    kms_reinit_retry_timer: Option<smithay::reexports::calloop::RegistrationToken>,
    /// Device fds of replaced KMS states. The session opened them, and only
    /// `Session::close` returns them to libseat (seatd's reference, logind's
    /// taken device); that needs sole ownership, so each waits here until its
    /// last DRM/GBM/EGL user is gone.
    retired_kms_devices: Vec<smithay::utils::DeviceFd>,

    // Reusable per-frame scratch buffers (cleared+refilled each frame) to avoid
    // heap allocations in compositor_render_frame.
    scratch_tex_updates: Vec<surface_texture::TextureUpdate>,
    scratch_texture_scene: Vec<(u64, i32, i32, u32, u32)>,
    scratch_full_scene: Vec<(u64, i32, i32, u32, u32)>,

    // Per-window offscreen textures used to composite subsurface-based clients
    // (e.g. Electron/CEF apps like feishu) into a single texture. Persisted
    // across frames and reused while the window size is unchanged. Tuple is
    // (texture, width, height).
    offscreen_window_textures: surface_texture::OffscreenCache,

    /// Retry state for one-shot imports of minimized clients that are absent
    /// from the drawable scene. Normal visible-window imports never consult
    /// this gate.
    minimized_capture_attempts: MinimizedCaptureAttemptGate,
    minimized_capture_frame: u64,
    /// The shared input state currently carries toast card geometry. Lets an
    /// idle session (the common case: no notification on screen) skip the
    /// lock entirely instead of publishing an empty list every frame.
    toast_rects_published: bool,
}

// NOTE: smithay state + calloop handle types are not thread-safe.
// JWM runs the backend on the main thread only, so this is acceptable as long as
// `UdevBackend` is never moved across threads.
unsafe impl Send for UdevBackend {}

fn env_flag(name: &str) -> bool {
    std::env::var_os(name).as_deref() == Some(std::ffi::OsStr::new("1"))
}

const ENV_IMPORT_TIMEOUT: Duration = Duration::from_secs(5);

fn run_env_import_command(
    command: &str,
    args: &[&str],
    timeout: Duration,
    environment: &crate::child_environment::ChildEnvironment,
) -> io::Result<std::process::ExitStatus> {
    crate::external_command::status_with_environment(command, args, timeout, environment)
}

fn sync_env_import(vars: &[&str], environment: &crate::child_environment::ChildEnvironment) {
    // Activated children may be launched immediately after backend setup (or
    // XWayland readiness), so the import must finish before the caller
    // continues. Each optional helper retains its own hard deadline.
    sync_env_import_with(vars, |command, args| {
        run_env_import_command(command, args, ENV_IMPORT_TIMEOUT, environment)
    });
}

fn sync_env_import_with(
    vars: &[&str],
    mut run: impl FnMut(&str, &[&str]) -> io::Result<std::process::ExitStatus>,
) {
    if vars.is_empty() {
        return;
    }

    let mut dbus_args = Vec::with_capacity(vars.len() + 1);
    dbus_args.push("--systemd");
    dbus_args.extend_from_slice(vars);
    match run("dbus-update-activation-environment", &dbus_args) {
        Ok(status) if status.success() => {}
        Ok(status) => {
            log::debug!("[env] dbus-update-activation-environment exited with {status}");
        }
        Err(err) => {
            log::debug!("[env] dbus-update-activation-environment failed: {err}");
        }
    }

    let mut systemctl_args = Vec::with_capacity(vars.len() + 2);
    systemctl_args.extend(["--user", "import-environment"]);
    systemctl_args.extend_from_slice(vars);
    match run("systemctl", &systemctl_args) {
        Ok(status) if status.success() => {}
        Ok(status) => {
            log::debug!("[env] systemctl --user import-environment exited with {status}");
        }
        Err(err) => {
            log::debug!("[env] systemctl --user import-environment failed: {err}");
        }
    }
}

fn path_has_executable(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(bin);
        candidate.is_file()
            && std::fs::metadata(&candidate)
                .map(|m| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        m.permissions().mode() & 0o111 != 0
                    }
                    #[cfg(not(unix))]
                    {
                        true
                    }
                })
                .unwrap_or(false)
    })
}

fn ensure_fcitx_env_for_primary_session(
    nested: bool,
    environment: &crate::child_environment::ChildEnvironment,
) {
    if nested || !path_has_executable("fcitx5") {
        return;
    }
    // Do not override an explicit user choice. These defaults make systemd/D-Bus
    // activated XWayland and toolkit helper processes pick up fcitx5 after an
    // exec restart even when the login environment was sparse.
    if environment.var_os("GTK_IM_MODULE").is_none() {
        environment.set("GTK_IM_MODULE", "fcitx");
    }
    if environment.var_os("QT_IM_MODULE").is_none() {
        environment.set("QT_IM_MODULE", "fcitx");
    }
    if environment.var_os("XMODIFIERS").is_none() {
        environment.set("XMODIFIERS", "@im=fcitx");
    }
    if environment.var_os("SDL_IM_MODULE").is_none() {
        environment.set("SDL_IM_MODULE", "fcitx");
    }
}

fn open_active_libseat_session() -> Result<(LibSeatSession, LibSeatSessionNotifier), BackendError> {
    let timeout = std::env::var("JWM_LIBSEAT_ACTIVE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_secs(5));
    let retry_interval = Duration::from_millis(100);
    let deadline = Instant::now() + timeout;
    let mut attempts = 0usize;

    loop {
        let (session, notifier) =
            LibSeatSession::new().map_err(|err| BackendError::Other(Box::new(err)))?;
        if session.is_active() {
            if attempts > 0 {
                log::info!("[udev] libseat session became active after {attempts} retries");
            }
            return Ok((session, notifier));
        }

        attempts += 1;
        if attempts == 1 {
            log::warn!(
                "[udev] libseat session is inactive at startup; waiting up to {}ms before opening KMS/input",
                timeout.as_millis()
            );
        }

        if Instant::now() >= deadline {
            return Err(BackendError::Message(format!(
                "libseat session stayed inactive for {}ms; refusing to start half-active wayland-udev session",
                timeout.as_millis()
            )));
        }

        drop(notifier);
        drop(session);
        std::thread::sleep(retry_interval);
    }
}

#[derive(Debug, Clone, Copy)]
enum UdevDragAction {
    Move,
    Resize(ResizeEdge),
    /// Grab-and-report only: the WM watches the pointer (drag threshold,
    /// tiled reorder) and no window is moved by the backend.
    Track,
}

#[derive(Debug, Clone, Copy)]
struct UdevDragState {
    win: WindowId,
    start_geom: crate::backend::api::Geometry,
    start_root_x: f64,
    start_root_y: f64,
    action: UdevDragAction,
}

impl UdevBackend {
    fn presentation_pacing(&self) -> kms::Pacing {
        self.kms.as_ref().map_or_else(kms::Pacing::default, |kms| {
            kms.borrow().pacing(
                &self.state,
                self.compositor
                    .as_ref()
                    .is_some_and(|c| c.recording_requires_composition())
                    || self
                        .compositor_desired
                        .needs_lock_shield(self.compositor.is_some()),
            )
        })
    }

    /// The two frame-shaped facts the HDR gate reads, built exactly as the
    /// render loop builds them.
    ///
    /// `linear_tail_safe` is the compositor's tail verdict **and** the
    /// external-element plan. Omitting the second half made the report
    /// disagree with the frame loop in the ordinary case; taking the *raw*
    /// plan made it disagree in the opposite direction, which is what this
    /// reads. The loop stages the migratable classes (cursor, drag icon,
    /// top/overlay layer trees) into the common-linear target before deciding
    /// and reads the committed plan, where an ordinary desktop cursor is
    /// `Internalized`. Reading the pre-staging plan here classified that same
    /// cursor as `ExternalAssembly`, so the report said `linear_tail_unsafe`
    /// for every output at the same moment the connector was signalling PQ —
    /// and, because that refusal precedes them, masked every momentary reason
    /// the previous round made nameable. The point of one policy function is
    /// that the gate and the frame loop cannot drift apart; they can still
    /// drift if they are handed different evidence.
    ///
    /// The mirroring assumes the staging pass succeeds. It usually does, and
    /// when it does not the next frame's `record_color_delivery_attempt`
    /// reports the import-blocked class — which
    /// [`kms::hdr_gate_linear_tail_safe`] already answers `false` for,
    /// because an import-blocked tree is not migratable.
    fn hdr_gate_frame_evidence(&self) -> (bool, bool) {
        let Some(compositor) = self.compositor.as_ref() else {
            return (false, false);
        };
        let scene_linear_active = compositor.scene_linear_color_path_active();
        let compositor_tail_safe = compositor.linear_tail_status().linear_tail_safe();
        let Some(kms) = self.kms.as_ref() else {
            return (false, scene_linear_active);
        };
        let plan = kms
            .borrow()
            .external_element_color_plan(&self.state, self.shared.lock_safe().cursor_override());
        (
            kms::hdr_gate_linear_tail_safe(
                compositor_tail_safe,
                scene_linear_active,
                plan.is_safe(),
                plan.internalization_could_make_safe(),
            ),
            scene_linear_active,
        )
    }

    fn request_flush(&self) {
        if !self.flush_pending.swap(true, Ordering::SeqCst) {
            let _ = self.flush_tx.send(());
        }
    }

    /// KMS can skip a connector or retain a different order after hotplug.
    /// Resolve the current monitor by name on the selected card, never by
    /// its position in the policy snapshot.
    fn kms_output_index(&self, output: OutputId) -> Option<usize> {
        let shared = self.shared.lock_safe();
        let info = shared
            .enabled_outputs()
            .find(|candidate| candidate.id == output)?;
        self.kms.as_ref()?.borrow().output_index_by_name(&info.name)
    }

    fn desired_monitor_refresh_rates(&self) -> Vec<(u32, u32)> {
        // The confirmed DPMS snapshot is also available while the renderer
        // holds a mutable borrow of KMS during compositor reconstruction.
        self.compositor_desired
            .monitor_refresh_rates(&self.shared.lock_safe(), &self.state.output_power)
    }

    fn replay_compositor_desired_state(&mut self) {
        let monitors = self.compositor_desired.monitors.clone();
        let refresh_rates = self.desired_monitor_refresh_rates();
        let mut dock_targets = self
            .compositor_desired
            .dock_targets
            .iter()
            .map(|(&window_id, &target)| (window_id, target))
            .collect::<Vec<_>>();
        dock_targets.sort_unstable_by_key(|(window_id, _)| *window_id);
        let mut minimized_windows = self
            .compositor_desired
            .minimized_windows
            .iter()
            .copied()
            .collect::<Vec<_>>();
        minimized_windows.sort_unstable();
        let outputs = self.output_ops.enumerate_outputs();

        let Some(compositor) = self.compositor.as_mut() else {
            return;
        };
        // Restore the opaque session UI before the first render is scheduled.
        compositor.set_system_ui(self.compositor_desired.system_ui.clone());
        compositor.set_monitor_identities(&self.compositor_desired.monitor_identities);
        compositor.set_monitors(&monitors);
        compositor
            .celestial
            .set_astronomy_output_identities(&outputs);
        compositor.apply_per_monitor_refresh_rates(&refresh_rates);
        // Recreated compositors have no trustworthy live source geometry.
        // Publish addressable targets first, then adopt minimized markers
        // statically; target-less overflow/bar-hidden entries remain known but
        // do not consume a one-shot texture import until geometry returns.
        for (window_id, target) in dock_targets {
            compositor.set_window_dock_geometry(window_id, Some(target));
        }
        for window_id in minimized_windows {
            compositor.ensure_minimized_window_visual(window_id);
        }
    }

    /// A real compositor pass either admitted the current generation or
    /// left the client parked. A discarded color plan needs a live source
    /// for recapture, even when the frame was previously iconified.
    fn service_xwayland_iconify(&mut self) {
        let Some(compositor) = self.compositor.as_mut() else {
            return;
        };
        for (id, generation) in compositor.take_invalidated_iconic() {
            let win = WindowId::from_raw(id);
            if self
                .compositor_desired
                .iconic_frames
                .get(&win)
                .is_some_and(|snapshot| snapshot.generation() == generation)
            {
                match self.compositor_cancel_window_iconify(win) {
                    Ok(()) => {
                        self.compositor_desired.pending_iconify.insert(win);
                        if let Some(compositor) = self.compositor.as_mut() {
                            compositor.request_iconic_snapshot(id);
                        }
                    }
                    Err(error) => log::warn!("[xwayland] remapping {win:?} for recapture: {error}"),
                }
            }
        }
        let desired = &mut self.compositor_desired;
        let Some(compositor) = self
            .compositor
            .as_mut()
            .filter(|_| !desired.pending_iconify.is_empty())
        else {
            return;
        };
        desired.pending_iconify.retain(|&win| {
            let Some(surface) = self.state.x11_surfaces.get(&win) else {
                return false;
            };
            if !desired.minimized_windows.contains(&win.raw()) || !surface.is_hidden() {
                return false;
            }
            let Some(snapshot) = compositor.reserve_iconic_snapshot(win.raw()) else {
                return true;
            };
            match surface.set_frame_iconified(true) {
                Ok(true) => {
                    desired.iconic_frames.insert(win, snapshot);
                }
                result => {
                    compositor.release_iconic_snapshot(win.raw(), snapshot.generation());
                    log::warn!("[xwayland] could not hide frame for {win:?}: {result:?}");
                }
            }
            false
        });
    }

    // A runtime disable or KMS rebuild will destroy the snapshot cache.
    // Restore the parked frames first, then rearm capture on the next GPU.
    fn remap_iconic_frames(&mut self) -> Result<(), BackendError> {
        let frames = self
            .compositor_desired
            .iconic_frames
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let mut failure = None;
        for win in frames {
            match self.compositor_cancel_window_iconify(win) {
                Ok(()) => {
                    self.compositor_desired.pending_iconify.insert(win);
                }
                Err(error) => failure = Some(error),
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn retire_queued_compositor_dead_windows(&mut self) {
        let dead_windows = std::mem::take(&mut self.state.compositor_dead_windows);
        for dead in dead_windows {
            self.compositor_desired.retire_window(dead);
            self.minimized_capture_attempts.withdraw(dead);
            // Retire first: WaylandCompositor retains the strong GlesTexture
            // owner needed by close-fade rendering. Only then may the backend
            // release its offscreen owner.
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.remove_window(dead);
            }
            self.offscreen_window_textures.remove(&dead);
        }
    }

    fn install_compositor(&mut self, mut compositor: WaylandCompositor) {
        crate::backend::compositor_common::companion_scene::presentation_route(
            self.state
                .outputs
                .iter()
                .map(|output| output.name())
                .collect(),
            self.kms
                .as_ref()
                .is_some_and(|kms| kms.borrow().native_presentation_supported()),
        );
        if let Some(kms) = self.kms.as_ref() {
            let signal = self.event_loop.get_signal();
            compositor.waterlily.set_event_loop_signal(signal.clone());
            compositor.waterlily.bind();
            let result = kms
                .borrow_mut()
                .with_renderer(|gl| unsafe { compositor.initialize_desktop_visual(gl, signal) });
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => log::warn!("[wayland/DVR] unavailable: {error}"),
                Err(error) => log::warn!("[wayland/DVR] GL context unavailable: {error:?}"),
            }
        }
        // new deliberately constructs a conservative all-off baseline.
        // Apply live config before replaying state-dependent commands.
        compositor.apply_config();
        // A disabled compositor cannot receive render callbacks, so consume
        // destruction notifications before replaying the cached command set.
        self.retire_queued_compositor_dead_windows();
        self.minimized_capture_attempts.clear();
        self.compositor = Some(compositor);
        self.compositor_desired.installed();
        self.replay_compositor_desired_state();
        if let Some(kms) = self.kms.as_ref() {
            kms.borrow_mut().reload_cursor_config();
        }
        RenderScheduler::request_render(self);
    }

    fn drop_kms(&mut self) {
        if let Some(old) = self.kms.take() {
            self.state.invalidate_presentation_generation();
            // A fresh EGL context can reuse the old raw texture name. A
            // deferred import receipt cannot survive that context boundary.
            self.deferred_fbo_presentation = None;
            // A retained device/reference must not retain pending capture replies.
            old.borrow_mut().cancel_routed_screenshots();
            old.borrow_mut().withdraw_all_surfaces(&self.state);
            old.borrow_mut()
                .unregister_cards(&self.event_loop.handle(), &mut self.retired_kms_devices);
            drop(old);
            self.request_flush();
        }
    }

    /// Return every replaced KMS device nobody holds any more to the seat.
    fn release_retired_kms_devices(&mut self) {
        if self.retired_kms_devices.is_empty() {
            return;
        }
        let session = &mut self.session;
        let released = release_unshared_device_fds(&mut self.retired_kms_devices, |fd| {
            if let Err(error) = session.close(fd) {
                log::warn!("[udev] failed to return a replaced DRM device to the seat: {error}");
            }
        });
        if released > 0 {
            log::debug!("[udev] returned {released} replaced DRM device(s) to the seat");
        }
    }

    fn schedule_kms_reinit_retry(&mut self, delay: Duration) {
        self.schedule_kms_retry(delay, false);
    }

    fn schedule_kms_retry(&mut self, delay: Duration, reprobe: bool) {
        let shared = self.shared.clone();
        match self.event_loop.handle().insert_source(
            Timer::from_duration(delay),
            move |_, _, _state| {
                if reprobe {
                    shared.lock_safe().kms_connectors_need_probe = true;
                } else {
                    queue_kms_reinit(&shared);
                }
                TimeoutAction::Drop
            },
        ) {
            Ok(token) => self.kms_reinit_retry_timer = Some(token),
            Err(error) => {
                log::warn!("[udev] failed to arm the KMS re-init retry: {error}");
            }
        }
    }

    fn sync_wayland_state_from_kms(&mut self, resize_compositor: bool) {
        let previous_outputs = std::mem::take(&mut self.state.outputs);
        let Some(kms) = self.kms.as_ref() else {
            self.state.gamma_sizes.clear();
            if self.state.output_power.sync(std::iter::empty()) {
                self.request_flush();
            }
            self.state.reconcile_layer_outputs(&previous_outputs);
            self.state.refresh_output_dependent_state();
            if stop_capture_sessions_of_departed_outputs(&previous_outputs, &self.state.outputs) {
                self.request_flush();
            }
            return;
        };

        self.state.outputs = kms.borrow().outputs();
        if !self.state.soft_disabled_outputs.is_empty() {
            kms.borrow_mut().withdraw_disabled_surfaces(&self.state);
        }
        self.state.reconcile_layer_outputs(&previous_outputs);
        self.state.gamma_sizes = kms.borrow_mut().gamma_sizes().into_iter().collect();
        if self
            .state
            .output_power
            .sync(kms.borrow().output_power_modes())
        {
            self.request_flush();
        }
        // Gamma controls of a replaced or resized output learn it now, lock
        // surfaces follow a changed output size, and a pending session lock
        // stops waiting on an unplugged output.
        self.state.refresh_output_dependent_state();
        // Screencasts of an unplugged or rebuilt-away output end now, not on
        // the client's next frame request: an idle stream would otherwise
        // wait for frames of an output nothing renders again.
        if stop_capture_sessions_of_departed_outputs(&previous_outputs, &self.state.outputs) {
            self.request_flush();
        }
        attach_edid_caps_to_outputs(
            &self.state.outputs,
            &self.shared.lock_safe().outputs,
            self.state.color_manager.as_ref(),
        );
        kms.borrow_mut().refresh_output_color_targets();
        if resize_compositor && let Some(compositor) = self.compositor.as_mut() {
            let (width, height) = kms.borrow().total_screen_size();
            match kms
                .borrow_mut()
                .with_renderer(|gl| unsafe { compositor.resize(gl, width, height) })
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    log::error!(
                        "[udev/compositor] rejected output-target resize after layout change: {error}"
                    );
                    compositor.force_full_redraw();
                    self.state.needs_redraw = true;
                }
                Err(error) => {
                    log::error!(
                        "[udev/compositor] failed to access GL for output-target resize after layout change: {error:?}"
                    );
                    compositor.force_full_redraw();
                    self.state.needs_redraw = true;
                }
            }
        }

        if env_flag("JWM_DMABUF") {
            let kms_ref = kms.borrow();
            let render_formats = kms_ref.dmabuf_render_formats();
            let scanout_formats = kms_ref.dmabuf_render_formats();
            let main_device = kms_ref.dev_t();
            drop(kms_ref);
            if env_flag("JWM_DMABUF_FEEDBACK") {
                self.state.ensure_dmabuf_global_with_feedback(
                    &self.display_handle,
                    render_formats,
                    scanout_formats,
                    main_device,
                );
            } else {
                self.state.dmabuf_main_device = Some(main_device);
                self.state.dmabuf_render_formats = render_formats.clone();
                self.state
                    .ensure_dmabuf_global(&self.display_handle, render_formats);
                log::info!(
                    "[udev/wayland] dmabuf feedback disabled (set JWM_DMABUF_FEEDBACK=1 to enable)"
                );
            }
        } else {
            self.state.dmabuf_main_device = None;
            self.state.dmabuf_render_formats.clear();
            log::info!("[udev/wayland] linux-dmabuf disabled (set JWM_DMABUF=1 to enable)");
        }

        if let Some(ref screencopy_queue) = self.state.screencopy_pending {
            kms.borrow_mut()
                .set_screencopy_pending(screencopy_queue.clone());
        }
        if let Some(ref image_capture_queue) = self.state.image_capture_pending {
            kms.borrow_mut()
                .set_image_capture_pending(image_capture_queue.clone());
        }
        kms.borrow_mut()
            .set_capture_counters(self.state.capture_counters.clone());
    }

    /// One transaction for the local layout editor and wlr-output-management.
    /// Protocol acknowledgements remain in the event arm so a local edit can
    /// never consume another client's pending reply.
    fn apply_output_configuration(
        &mut self,
        changes: Vec<OutputConfigChange>,
    ) -> Result<(), BackendError> {
        if !self.kms_session_active() {
            return Err(BackendError::Unsupported("KMS session is suspended"));
        }
        let mut all_ok = true;
        self.output_management_tx_seq = self.output_management_tx_seq.saturating_add(1);
        let tx_id = self.output_management_tx_seq;
        let requested_at_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let soft_disabled_before = self.state.soft_disabled_outputs.clone();
        let outputs_before =
            output_management_snapshot(&self.shared.lock_safe().outputs, &soft_disabled_before);
        let mut failed_outputs = Vec::new();
        let mut output_mutation_attempted = false;
        let mut touched_outputs = Vec::new();
        let mut configuration_before = None;
        // An IPC command or connector reprobe can change eligibility without
        // changing the advertised bit or manager serial. Recheck every echo.
        if let Some(kms) = &self.kms {
            let kms = kms.borrow();
            for change in &changes {
                if let Some(value) = change.adaptive_sync
                    && !kms.accepts_vrr_echo(
                        &change.name,
                        value,
                        change.mode.is_none(),
                        &self.state,
                    )
                {
                    failed_outputs.push(crate::backend::api::OutputManagementFailure {
                        output_name: change.name.clone(),
                        reason: "adaptive sync is no longer a verified no-op".into(),
                        field: Some("adaptive_sync".into()),
                        drm_property: Some("VRR_ENABLED".into()),
                        requested_value: Some(value.to_string()),
                    });
                    all_ok = false;
                    break;
                }
            }
        }
        // Prepare the complete GL chain before the first DRM or
        // advertised-state mutation. The existing explicit
        // modeset opt-in gates physical envelope changes too.
        let mut planned_framebuffer_size = None;
        if all_ok
            && let (Some(compositor), Some(kms)) = (self.compositor.as_mut(), self.kms.as_ref())
        {
            let preflight = {
                let kms = kms.borrow();
                let current_size = kms.total_screen_size();
                let current_layout = kms
                    .outputs()
                    .into_iter()
                    .map(|output| {
                        let mode = output.current_mode().ok_or_else(|| format!(
                        "cannot validate framebuffer envelope: output '{}' has no current mode",
                        output.name()
                    ))?;
                        let location = output.current_location();
                        Ok((
                            output.name(),
                            (location.x, location.y),
                            (mode.size.w, mode.size.h),
                        ))
                    })
                    .collect::<Result<Vec<_>, String>>();
                current_layout.and_then(|layout| {
                    let proposed = proposed_output_framebuffer_size(&layout, &changes)?;
                    if proposed != current_size && !crate::config::CONFIG.load().behavior().wlr_output_mgmt_allow_modeset {
                        return Err("framebuffer envelope resize requires behavior.wlr_output_mgmt_allow_modeset=true".into());
                    }
                    Ok(proposed)
                })
            };
            let prepared = preflight.and_then(|(width, height)| {
                kms.borrow_mut()
                    .with_renderer(|gl| unsafe { compositor.prepare_resize(gl, width, height) })
                    .map_err(|error| format!("cannot prepare output GL context: {error:?}"))??;
                planned_framebuffer_size = Some((width, height));
                Ok(())
            });
            if let Err(error) = prepared {
                let mut failure = output_management_failure("*", error);
                failure.field = Some("layout_extent".into());
                failed_outputs.push(failure);
                all_ok = false;
            }
        }

        // Capture all requested outputs after the allocation/
        // extent preflight but before the first DPMS, modeset,
        // or advertised-state mutation. A snapshot failure is
        // therefore a side-effect-free transaction rejection.
        if all_ok {
            if let Some(ref kms) = self.kms {
                let output_names: Vec<_> =
                    changes.iter().map(|change| change.name.clone()).collect();
                match kms.borrow().snapshot_output_configuration(&output_names) {
                    Ok(snapshot) => configuration_before = Some(snapshot),
                    Err(error) => {
                        log::warn!("[output-mgmt] transaction {tx_id} snapshot failed: {error}");
                        failed_outputs.push(output_management_failure("*", error));
                        all_ok = false;
                    }
                }
            } else {
                failed_outputs.push(output_management_failure(
                    "*",
                    "no KMS backend available".into(),
                ));
                all_ok = false;
            }
        }

        if all_ok && let Some(ref kms) = self.kms {
            let mut kms = kms.borrow_mut();
            for change in &changes {
                output_mutation_attempted = true;
                touched_outputs.push(change.name.clone());
                if !change.enabled {
                    // Keep the DrmOutput object for a later
                    // re-enable, but physically blank the CRTC.
                    // Merely skipping submission would leave a
                    // frozen common-linear buffer visible after
                    // its LUT/CTM had been removed.
                    log::info!("[output-mgmt] soft-disabling output '{}'", change.name);
                    let result = kms
                        .output_index_by_name(&change.name)
                        .ok_or_else(|| format!("unknown output '{}'", change.name))
                        .and_then(|index| {
                            kms.set_dpms_for_output(index, false, self.state.color_manager.as_ref())
                        });
                    if let Err(error) = result {
                        log::warn!("[output-mgmt] '{}': {error}", change.name);
                        failed_outputs.push(output_management_failure(change.name.clone(), error));
                        all_ok = false;
                        break;
                    } else {
                        self.state.soft_disabled_outputs.insert(change.name.clone());
                    }
                    continue;
                }
                // Re-enabling powers the retained DrmOutput on
                // before applying its requested geometry.
                let was_soft_disabled = self.state.soft_disabled_outputs.remove(&change.name);
                if was_soft_disabled {
                    let result = kms
                        .output_index_by_name(&change.name)
                        .ok_or_else(|| format!("unknown output '{}'", change.name))
                        .and_then(|index| {
                            kms.set_dpms_for_output(index, true, self.state.color_manager.as_ref())
                        });
                    if let Err(error) = result {
                        log::warn!("[output-mgmt] '{}': {error}", change.name);
                        failed_outputs.push(output_management_failure(change.name.clone(), error));
                        all_ok = false;
                        break;
                    }
                }
                if let Err(e) = kms
                    .configure_output(
                        &change.name,
                        change.mode,
                        change.position,
                        change.transform,
                        change.scale,
                    )
                    .backend_context("wayland-udev", ErrorBoundary::Device, "configure output")
                {
                    log::warn!("[output-mgmt] '{}': {e}", change.name);
                    let mut failure = output_management_failure(change.name.clone(), e.to_string());
                    if let Some((w, h, refresh)) = change.mode {
                        failure.requested_value = Some(format!("{w}x{h}@{refresh}"));
                    } else if let Some(scale) = change.scale {
                        failure.requested_value = Some(scale.to_string());
                    } else if let Some(transform) = change.transform {
                        failure.requested_value = Some(transform.to_string());
                    }
                    failed_outputs.push(failure);
                    all_ok = false;
                    break;
                }
            }
        }
        // A successfully applied topology must match the plan
        // before storage publication. Context acquisition or a
        // stale candidate is a transaction failure, and uses
        // the same reverse KMS rollback as modeset failure.
        if all_ok
            && let (Some(compositor), Some(kms), Some(expected)) = (
                self.compositor.as_mut(),
                self.kms.as_ref(),
                planned_framebuffer_size,
            )
        {
            let actual = kms.borrow().total_screen_size();
            let installed = if actual != expected {
                Err(format!(
                    "output topology changed during transaction: expected {expected:?}, observed {actual:?}"
                ))
            } else {
                kms.borrow_mut()
                    .with_renderer(|gl| unsafe { compositor.commit_prepared_resize(gl) })
                    .map_err(|error| format!("cannot publish prepared output targets: {error:?}"))
                    .and_then(|result| result)
            };
            if let Err(error) = installed {
                failed_outputs.push(output_management_failure("*", error));
                all_ok = false;
            }
        }
        if !all_ok
            && let (Some(compositor), Some(kms)) = (self.compositor.as_mut(), self.kms.as_ref())
        {
            // If context acquisition itself fails the candidate
            // remains owned by the compositor for later cleanup.
            if let Err(error) = kms
                .borrow_mut()
                .with_renderer(|gl| unsafe { compositor.discard_prepared_resize(gl) })
            {
                log::warn!("[output-mgmt] candidate cleanup deferred: {error:?}");
            }
        }
        let mut rollback_attempted = false;
        let mut rollback_succeeded = true;
        let mut rollback_reason = None;
        if !all_ok && output_mutation_attempted {
            rollback_attempted = true;
            self.state.soft_disabled_outputs = soft_disabled_before;
            match (self.kms.as_ref(), configuration_before.as_ref()) {
                (Some(kms), Some(snapshot)) => {
                    match kms.borrow_mut().rollback_output_configuration(
                        snapshot,
                        &touched_outputs,
                        self.state.color_manager.as_ref(),
                    ) {
                        Ok(restored) => {
                            rollback_reason = Some(format!(
                                "restored soft-disabled membership and mode/refresh/position/scale/transform/DPMS for {restored} touched output(s) in reverse order"
                            ));
                        }
                        Err(error) => {
                            rollback_succeeded = false;
                            rollback_reason = Some(format!(
                                "restored soft-disabled membership; KMS rollback incomplete: {error}"
                            ));
                        }
                    }
                }
                _ => {
                    rollback_succeeded = false;
                    rollback_reason = Some(
                        "restored soft-disabled membership; pre-mutation KMS snapshot unavailable"
                            .to_string(),
                    );
                }
            }
        }
        if rollback_attempted && !rollback_succeeded {
            log::warn!(
                "[output-mgmt] transaction {tx_id} rollback failed: {:?}",
                rollback_reason
            );
        }
        // Refresh advertised outputs, publish the resulting
        // layout to policy and trigger a relayout.
        self.sync_wayland_state_from_kms(true);
        let layout_changed = self.publish_kms_output_layout();
        if rollback_attempted || layout_changed {
            // A rollback may restore the same advertised
            // geometry after briefly retiring a scanout.
            self.state.invalidate_presentation_generation();
        }
        let outputs_after = output_management_snapshot(
            &self.shared.lock_safe().outputs,
            &self.state.soft_disabled_outputs,
        );
        let result = if all_ok {
            Ok(())
        } else {
            let reason = failed_outputs
                .first()
                .map_or("Display configuration failed", |failure| {
                    failure.reason.as_str()
                });
            let message = if rollback_attempted && !rollback_succeeded {
                format!("Display rollback incomplete. {reason}")
            } else {
                reason.to_owned()
            };
            Err(BackendError::Message(message))
        };
        self.last_output_management_tx =
            Some(crate::backend::api::OutputManagementTransactionStatus {
                id: tx_id,
                requested_at_unix_ms,
                success: all_ok,
                changes,
                outputs_before,
                outputs_after,
                failed_outputs,
                rollback_attempted,
                rollback_succeeded,
                rollback_reason,
            });
        self.state.needs_redraw = true;
        self.state
            .pending_events
            .lock_safe()
            .push_back(BackendEvent::ScreenLayoutChanged);
        result
    }

    /// Publish the layout KMS now scans out to the WM-facing output list and
    /// queue the per-output events policy needs for it. Returns whether
    /// anything policy sees changed; the caller then owes a
    /// `ScreenLayoutChanged`.
    fn publish_kms_output_layout(&mut self) -> bool {
        let heads: Vec<KmsOutputGeometry> = self
            .state
            .outputs
            .iter()
            .filter_map(KmsOutputGeometry::of)
            .collect();
        let events = {
            let mut shared = self.shared.lock_safe();
            let shared = &mut *shared;
            let disabled_after = self.state.soft_disabled_outputs.clone();
            let events = write_back_kms_output_geometry(
                &mut shared.outputs,
                &heads,
                &shared.disabled_outputs,
                &disabled_after,
            );
            shared.disabled_outputs = disabled_after;
            events
        };
        if events.is_empty() {
            return false;
        }
        self.pending_events.lock_safe().extend(events);
        sync_output_rects(&mut self.state, &self.shared);
        self.state.sync_layer_visibility();
        if let Some(grab_win) = self.state.popup_grab_toplevel {
            self.state.reconstrain_popups_for_toplevel(grab_win);
        }
        true
    }

    /// Hand the input dispatcher the toast card geometry of the frame just
    /// drawn. Without it the client under a card sees the press, the release
    /// and the keyboard focus before the window manager's intercept ever
    /// runs — clicking a notification's action chip also clicked the browser
    /// underneath. The dispatcher's only other swallow guard is the
    /// screenshot / system-UI grab, which a toast never takes.
    fn publish_toast_hit_rects(&mut self) {
        let published = self.toast_rects_published;
        let Some(compositor) = self.compositor.as_ref() else {
            if published {
                self.shared.lock_safe().toast_rects.clear();
                self.toast_rects_published = false;
            }
            return;
        };
        let cards = compositor.toast_hit_rects();
        if cards.is_empty() && !published {
            return;
        }
        {
            let mut shared = self.shared.lock_safe();
            shared.toast_rects.clear();
            shared.toast_rects.extend(cards.iter().cloned());
        }
        self.toast_rects_published = !cards.is_empty();
    }

    /// Read the VRR the hardware actually ran back from KMS, so the HUD row
    /// and `get_metrics().vrr_active` report the programmed state instead of
    /// the focused window's class.
    fn refresh_output_vrr_metric(&mut self) {
        // No polling timer or compositor dependency. The last flip before
        // idle may be the only wakeup after a transition.
        let active = self.kms.as_ref().is_some_and(|kms| {
            let kms = kms.borrow();
            kms.publish_adaptive_sync(&self.state);
            any_output_vrr_active(kms.presentation_vrr_states(&self.state))
        });
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_output_vrr_active(active);
        }
    }

    fn recreate_compositor_for_current_kms(&mut self) -> bool {
        // These backend-owned textures were allocated by the same old EGL
        // context as the compositor. Reusing a same-sized offscreen entry with
        // the fresh renderer would make late minimized capture fail forever.
        self.scratch_tex_updates.clear();
        self.offscreen_window_textures.clear();
        self.minimized_capture_attempts.clear();
        if !self
            .compositor_desired
            .begin_rebuild(self.compositor.is_some())
        {
            return true;
        }
        if let Err(error) = self.remap_iconic_frames() {
            log::warn!("[xwayland] remapping before KMS rebuild failed: {error}");
        }
        let benchmark = self.compositor.take().map(|mut old| old.take_benchmark());
        self.publish_toast_hit_rects();
        let recreated = if let Some(kms) = &self.kms {
            let mut kms_ref = kms.borrow_mut();
            let (w, h) = kms_ref.total_screen_size();
            let hdr_10bit = kms_ref.supports_10bit();
            match kms_ref.with_renderer(|gl| unsafe { WaylandCompositor::new(gl, w, h, hdr_10bit) })
            {
                Ok(Ok(compositor)) => Some(compositor),
                Ok(Err(e)) => {
                    log::error!("[udev] compositor recreate after KMS reinit failed: {e}");
                    None
                }
                Err(e) => {
                    log::error!("[udev] GL access for compositor recreate failed: {e:?}");
                    None
                }
            }
        } else {
            None
        };
        if let Some(mut compositor) = recreated {
            if let Some(benchmark) = benchmark {
                compositor.adopt_benchmark(benchmark);
            }
            self.install_compositor(compositor);
            true
        } else {
            false
        }
    }

    fn reprobe_connectors(&mut self, master_removed: bool) -> Result<(), BackendError> {
        // Other devices on a removed render GPU's desktop may become
        // the next render card. Return their seat handles before probing.
        if master_removed {
            self.drop_kms();
            self.state.soft_disabled_outputs.clear();
            let mut retired = OutputInventory::published(&self.shared);
            retired.outputs.clear();
            let changed =
                retired.publish(&self.shared, &self.pending_events, Some(&HashSet::new()));
            self.sync_wayland_state_from_kms(false);
            if changed {
                self.notify_connector_change(false);
            }
            self.release_retired_kms_devices();
        }
        let live = self.kms.clone().filter(|kms| {
            let shared = self.shared.lock_safe();
            !shared.kms_needs_reinit && shared.device_paths.contains_key(&kms.borrow().dev_t())
        });
        let resuming = live
            .as_ref()
            .is_some_and(|kms| kms.borrow().session_suspended());
        if resuming && let Some(kms) = &live {
            kms.borrow_mut()
                .reactivate_device()
                .map_err(|error| BackendError::Message(error.to_string()))?;
        }
        let failed = live
            .as_ref()
            .map(|kms| {
                kms.borrow_mut().remove_failed_cards(
                    &self.state,
                    &self.event_loop.handle(),
                    &mut self.retired_kms_devices,
                )
            })
            .unwrap_or_default();
        self.release_retired_kms_devices();
        let mut scan = OutputInventory::discover(
            &self.shared,
            &mut self.session,
            live.as_ref().map(|kms| kms.borrow()).as_deref(),
        )?;
        // Keep the rendering context and all unaffected CRTCs when only
        // scanout moves. The last connected head can be on another card.
        let same_device = live.filter(|kms| {
            let kms = kms.borrow();
            self.shared
                .lock_safe()
                .device_paths
                .get(&kms.dev_t())
                .is_some_and(|path| kms.active_card(kms.dev_t(), path).is_some())
        });
        let Some(kms) = same_device else {
            self.pending_kms_inventory = Some(scan);
            queue_kms_reinit(&self.shared);
            return Ok(());
        };

        self.pending_kms_inventory = None;
        let mut paths = self.shared.lock_safe().device_paths.clone();
        paths.retain(|id, _| !failed.contains(id));
        KmsState::join_cards(
            &kms,
            &mut self.session,
            &paths,
            &mut scan,
            &self.event_loop.handle(),
        );
        let previous = self.shared.lock_safe().outputs.clone();
        let replaced = replaced_panels(&previous, &scan.outputs);
        let connector_info = scan.connector_info();
        let mut result = kms.borrow_mut().refresh_connectors(
            &connector_info,
            &replaced,
            &self.state,
            self.event_loop.handle(),
        );
        kms.borrow_mut()
            .release_unused_cards(&mut self.session, &self.event_loop.handle());
        if resuming && result.is_ok() {
            result = kms.borrow_mut().resume_session().map(|()| true);
        }
        let current = kms.borrow().outputs();
        let topology_changed = self.state.outputs != current;
        if result.is_err() && !topology_changed {
            // A failed probe or addition has left all advertised heads intact.
            return result
                .map(|_| ())
                .map_err(|error| BackendError::Message(error.to_string()));
        }
        // A failed replacement can still have retired a disconnected head.
        // Never announce an uninitialized output or a scan's preferred size
        // instead of the mode actually being driven by the surviving CRTC.
        scan.reconcile(&current);
        self.state.soft_disabled_outputs.retain(|name| {
            current
                .iter()
                .any(|output| output.name() == *name && self.state.outputs.contains(output))
        });
        let disabled = &self.state.soft_disabled_outputs;
        let changed = scan.publish(&self.shared, &self.pending_events, Some(disabled));
        if topology_changed || changed || (resuming && result.is_ok()) {
            self.notify_connector_change(true);
        } else if !disabled.is_empty() {
            // Disabled heads are absent from output_changes. Keep their
            // probe data current for the next enable without publishing an
            // image description or requesting HDR on a dark connector.
            attach_edid_caps_to_outputs(&current, &self.shared.lock_safe().outputs, None);
        }
        result
            .map(|_| ())
            .map_err(|error| BackendError::Message(error.to_string()))
    }

    fn notify_connector_change(&mut self, live: bool) {
        self.state.invalidate_presentation_generation();
        self.deferred_fbo_presentation = None;
        if live {
            self.state.needs_redraw = true;
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.force_full_redraw();
            }
            self.sync_wayland_state_from_kms(true);
            self.request_flush();
        }
        sync_output_rects(&mut self.state, &self.shared);
        self.state.sync_layer_visibility();
        if let Some(grab_win) = self.state.popup_grab_toplevel {
            self.state.reconstrain_popups_for_toplevel(grab_win);
        }
        self.pending_events
            .lock_safe()
            .push_back(BackendEvent::ScreenLayoutChanged);
    }

    fn kms_session_active(&self) -> bool {
        self.shared.lock_safe().session_active
            && !self
                .kms
                .as_ref()
                .is_some_and(|kms| kms.borrow().session_suspended())
    }

    fn suspend_pending_kms(&mut self) {
        let paused = std::mem::take(&mut self.shared.lock_safe().kms_pause_pending);
        if paused {
            self.input_resume.suspend(Instant::now());
            self.kms_reinit_retry.reset();
            self.deferred_fbo_presentation = None;
            if let Some(kms) = &self.kms {
                kms.borrow_mut()
                    .suspend_session(self.state.color_manager.as_ref());
            }
        }
    }

    fn resume_input_if_due(&mut self) {
        let active = self.shared.lock_safe().session_active;
        if self.input_resume.retry(active, Instant::now(), || {
            if let Err(error) = self.libinput_context.resume() {
                log::warn!("[udev] libinput resume failed, retrying: {error:?}");
                return false;
            }
            true
        }) {
            let mut devices = self.input_devices.borrow_mut();
            devices.set_active(true);
            devices.apply_config(crate::config::CONFIG.load().input());
        }
    }

    fn maybe_reinit_kms(&mut self) {
        self.release_retired_kms_devices();
        if !self.shared.lock_safe().session_active {
            return;
        }
        // A second VT switch may already have revoked the seat after
        // ActivateSession. Leave probe and removal requests intact until
        // the notifier delivers the new pause and subsequent activation.
        if self
            .kms
            .as_ref()
            .is_some_and(|kms| kms.borrow().session_suspended())
            && self.session.poll_pause_pending()
        {
            return;
        }

        let removed = std::mem::take(&mut self.shared.lock_safe().removed_drm_devices);
        let master_removed = !removed.is_empty()
            && self
                .kms
                .as_ref()
                .is_some_and(|kms| removed.contains(&kms.borrow().dev_t()));
        if let Some(kms) = &self.kms {
            for &id in &removed {
                kms.borrow_mut().remove_card(
                    id,
                    &self.state,
                    &self.event_loop.handle(),
                    &mut self.retired_kms_devices,
                );
            }
        }
        self.release_retired_kms_devices();
        if master_removed {
            // A replacement GPU can have the same /dev path and dev_t.
            queue_kms_reinit(&self.shared);
        }
        let probe = std::mem::take(&mut self.shared.lock_safe().kms_connectors_need_probe)
            || self
                .kms
                .as_ref()
                .is_some_and(|kms| kms.borrow().has_failed_cards());
        if probe {
            if let Some(token) = self.kms_reinit_retry_timer.take() {
                self.event_loop.handle().remove(token);
            }
            match self.reprobe_connectors(master_removed) {
                Ok(()) => self.kms_reinit_retry.reset(),
                Err(error) => {
                    let resuming = self
                        .kms
                        .as_ref()
                        .is_some_and(|kms| kms.borrow().session_suspended());
                    if let Some(delay) = self.kms_reinit_retry.on_probe_failure(resuming) {
                        log::warn!(
                            "[udev] connector refresh failed, retrying in {delay:?}: {error}"
                        );
                        self.schedule_kms_retry(delay, true);
                    } else {
                        log::warn!(
                            "[udev] connector refresh failed after bounded retries: {error}"
                        );
                    }
                }
            }
        }

        let should = {
            let mut s = self.shared.lock_safe();
            if s.kms_needs_reinit {
                s.kms_needs_reinit = false;
                true
            } else {
                false
            }
        };
        if !should {
            return;
        }
        // This attempt supersedes a pending retry of an earlier failure.
        if let Some(token) = self.kms_reinit_retry_timer.take() {
            self.event_loop.handle().remove(token);
        }

        let mut scan = self
            .pending_kms_inventory
            .take()
            .unwrap_or_else(|| OutputInventory::published(&self.shared));
        let selected = scan.select_device(&self.shared);

        let Some((dev_id, dev_path)) = selected else {
            scan.outputs.clear();
            self.kms_reinit_retry.reset();
            self.drop_kms();
            self.state.soft_disabled_outputs.clear();
            if scan.publish(&self.shared, &self.pending_events, Some(&HashSet::new())) {
                self.notify_connector_change(false);
            }
            // The last DRM device is gone (unplugged dock or eGPU). Its
            // outputs leave `state.outputs` with it: screencasts of them are
            // stopped instead of waiting for frames nothing renders, gamma
            // controls fail, and taskbars drop their workspace groups.
            self.sync_wayland_state_from_kms(false);
            self.release_retired_kms_devices();
            return;
        };

        let display_handle = self.display_handle.clone();
        match KmsState::new(
            &mut self.session,
            &dev_path,
            dev_id,
            &mut scan,
            &display_handle,
            self.flush_tx.clone(),
            self.flush_pending.clone(),
            self.event_loop.handle(),
        ) {
            Ok(new_kms) => {
                // Connector names are local to a DRM card. A same-named panel
                // on another card must not inherit gamma, VRR or HDR.
                let mut latched_intents = self
                    .kms
                    .as_ref()
                    .map(|kms| kms.borrow().latched_intents())
                    .unwrap_or_default();
                self.drop_kms();
                self.release_retired_kms_devices();
                let paths = self.shared.lock_safe().device_paths.clone();
                KmsState::join_initial(
                    &new_kms,
                    &mut self.session,
                    &paths,
                    &mut scan,
                    &self.state,
                    self.event_loop.handle(),
                );
                {
                    let shared = self.shared.lock_safe();
                    latched_intents.retain(|intent| scan.same_panel(&shared.outputs, &intent.name));
                }
                new_kms
                    .borrow_mut()
                    .restore_latched_intents(&latched_intents);
                scan.reconcile(&new_kms.borrow().outputs());
                self.kms = Some(new_kms);
                // A rebuilt KmsState powers every connector: DPMS is not among
                // the latched intents it replays. Soft-disabled bookkeeping
                // that outlived it would hide a lit head from policy. Cleared
                // before the sync below, which re-sends output-management
                // heads with their enabled state.
                self.state.soft_disabled_outputs.clear();
                self.state.needs_redraw = true;
                // Publish the restored modes and positions exactly once. A
                // connector without a CRTC never reaches policy.
                let changed =
                    scan.publish(&self.shared, &self.pending_events, Some(&HashSet::new()));
                // The rebuilt KMS state owns a fresh EGL context. Never use it
                // to resize/delete raw names from the old compositor; the next
                // step replaces that compositor wholesale in the new context.
                self.sync_wayland_state_from_kms(false);
                if changed {
                    self.notify_connector_change(false);
                }

                // The rebuilt KMS state carries a fresh EGL context, so every GL
                // object the compositor created in the previous context (shaders,
                // textures, FBOs) is now dangling.
                if self.recreate_compositor_for_current_kms() {
                    self.kms_reinit_retry.reset();
                } else if let Some(delay) = self.kms_reinit_retry.on_failure() {
                    // Keep policy and reconstruction intent while the temporary
                    // renderer-less path presents the built-in lock shield.
                    self.schedule_kms_reinit_retry(delay);
                }

                // Usually free now that the old compositor is gone; a device
                // something still holds is retried on later turns.
                self.release_retired_kms_devices();
                self.request_flush();
            }
            Err(err) => match self.kms_reinit_retry.on_failure() {
                Some(delay) => {
                    log::warn!(
                        "KMS re-init failed (keeping previous state, retrying in {delay:?}): {err}"
                    );
                    self.pending_kms_inventory = Some(scan);
                    self.schedule_kms_reinit_retry(delay);
                }
                None => log::warn!(
                    "KMS re-init failed (keeping previous state; no retry until the next hotplug or session activation): {err}"
                ),
            },
        }
    }

    fn reconcile_session_active(&mut self) {
        let session_active = self.session.is_active();
        let was_active = self.shared.lock_safe().session_active;
        if session_active == was_active {
            return;
        }

        if session_active {
            self.shared.lock_safe().session_active = true;
            log::info!("[udev] session became active; refreshing outputs");
            let seat_name = self.session.seat();
            refresh_preferred_device_id(&self.shared, &seat_name);
            self.shared.lock_safe().kms_connectors_need_probe = true;
            self.request_flush();
        } else if was_active {
            // Treat libseat's polled inactive state as advisory only. LightDM can
            // leave libseat reporting inactive during session handoff even after
            // KMS has been opened successfully. Real deactivation is handled by
            // the PauseSession notifier.
            let now = Instant::now();
            if self
                .last_inactive_session_log
                .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(2))
            {
                self.last_inactive_session_log = Some(now);
                log::debug!(
                    "[udev] libseat still reports inactive; keeping current session active"
                );
            }
        }
    }

    pub fn new() -> Result<Self, BackendError> {
        Self::new_with_restart(false)
    }

    pub(crate) fn new_with_restart(restarting: bool) -> Result<Self, BackendError> {
        let child_environment = crate::child_environment::ChildEnvironment::default();
        let event_loop: EventLoop<'static, JwmWaylandState> =
            EventLoop::try_new().map_err(|e| BackendError::Other(Box::new(e)))?;
        let display: Rc<RefCell<Display<JwmWaylandState>>> = Rc::new(RefCell::new(
            Display::new().map_err(|e| BackendError::Other(Box::new(e)))?,
        ));
        let display_handle = display.borrow().handle();

        // Flush outgoing Wayland messages on demand (e.g. vblank-driven frame callbacks).
        // Coalesce requests to avoid piling up flush messages under heavy input/vblank.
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

        // Wake the event loop on Wayland client requests, and dispatch them immediately.
        // We duplicate the display poll fd so the event source doesn't need to own `Display`.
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

        // Prepare key binding suppression table (like X11 grabs) for the udev/Wayland path.
        // We match against the same (mods, keysym) pair that JWM uses for shortcuts.
        {
            let config = CONFIG.load_full();
            let key_bindings = shortcut_bindings_from_config(&config);

            let mut s = shared.lock_safe();
            s.key_bindings = key_bindings;
            s.binding_config = Some(config);
        }

        // Hot-reload of the user config: watch the parent directory (not the
        // file inode itself — editors save via tmpfile+rename, which would
        // make a file-inode watch silently die after the first save) and push
        // ConfigChanged into pending_events whenever the config filename
        // appears with a CLOSE_WRITE / MOVED_TO / CREATE event.
        {
            use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

            let pending = pending_events.clone();
            let setup = || -> Result<(), BackendError> {
                let config_path = crate::config::Config::get_default_config_path();
                let watch_dir = config_path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| config_path.clone());
                let config_file_name = config_path.file_name().map(|n| n.to_os_string());

                let inotify = Inotify::init(InitFlags::IN_NONBLOCK)
                    .map_err(|e| BackendError::Message(format!("inotify init failed: {e}")))?;
                inotify
                    .add_watch(
                        &watch_dir,
                        AddWatchFlags::IN_CLOSE_WRITE
                            | AddWatchFlags::IN_MOVED_TO
                            | AddWatchFlags::IN_CREATE,
                    )
                    .map_err(|e| {
                        BackendError::Message(format!("inotify watch {:?} failed: {e}", watch_dir))
                    })?;

                event_loop
                    .handle()
                    .insert_source(
                        calloop::generic::Generic::new(inotify, Interest::READ, Mode::Level),
                        move |_, inotify, _state| {
                            let events = inotify.read_events().unwrap_or_default();
                            let relevant =
                                events.iter().any(|ev| match (&config_file_name, &ev.name) {
                                    (Some(want), Some(got)) => got == want,
                                    _ => true,
                                });
                            if relevant {
                                pending.lock_safe().push_back(BackendEvent::ConfigChanged);
                            }
                            Ok(PostAction::Continue)
                        },
                    )
                    .map_err(|e| {
                        BackendError::Message(format!("calloop insert_source(inotify) failed: {e}"))
                    })?;
                Ok(())
            };
            if let Err(e) = setup() {
                log::warn!("[config] hot-reload disabled: {e}");
            } else {
                log::info!("[config] hot-reload enabled via inotify");
            }
        }

        let (mut session, notifier) = open_active_libseat_session().backend_context(
            "wayland-udev",
            ErrorBoundary::Device,
            "open libseat session",
        )?;
        let seat_name = session.seat();
        let session_active_at_start = true;
        shared.lock_safe().session_active = session_active_at_start;

        let (wayland_state, socket_name) = JwmWaylandState::init(
            &display_handle,
            event_loop.handle(),
            pending_events.clone(),
            flush_tx.clone(),
            flush_pending.clone(),
            seat_name.clone(),
            true,
            // The DRM/KMS frame pipeline services capture requests.
            true,
        )
        .map_err(|e| BackendError::Message(format!("wayland init failed: {e}")))?;

        // Only the actual udev input router implements this private contract.
        // Shared JwmWaylandState construction (including nested) must not expose it.
        super::viewer_handoff::init(&display_handle);
        if socket_name.is_some() {
            super::owner_location::init(&display_handle);
        }

        if let Some(name) = socket_name.as_deref() {
            // Detect nested mode: if WAYLAND_DISPLAY was already set before we
            // create our own socket, a parent compositor owns it.  In that case
            // the inherited DBUS_SESSION_BUS_ADDRESS points to the parent session's
            // bus.  Children (bar, terminals) would connect to that bus where
            // GtkApplication may find conflicting existing registrations and either
            // hang or delegate window creation back to the parent compositor.
            // Override D-Bus only for child commands so that every subsequently spawned
            // child starts without a pre-existing bus address and either skips
            // D-Bus registration or starts its own session.
            let nested = !restarting && std::env::var_os("WAYLAND_DISPLAY").is_some();
            // Publish the resolved cursor theme/size so GTK/Qt/toolkit clients
            // load the same pointer style as the compositor renders — a single,
            // session-wide cursor like macOS.
            let (cursor_theme, cursor_size) = crate::config::CONFIG.load().resolved_cursor();
            child_environment.set("WAYLAND_DISPLAY", name);
            child_environment.set("XDG_CURRENT_DESKTOP", "jwm");
            child_environment.set("XDG_SESSION_DESKTOP", "jwm");
            child_environment.set("DESKTOP_SESSION", "jwm");
            child_environment.set("XDG_SESSION_TYPE", "wayland");
            child_environment.set("XCURSOR_THEME", &cursor_theme);
            child_environment.set("XCURSOR_SIZE", cursor_size.to_string());
            if nested {
                log::info!(
                    "Nested Wayland session detected: overriding child DBUS_SESSION_BUS_ADDRESS to isolate children from parent session bus"
                );
                child_environment.set("DBUS_SESSION_BUS_ADDRESS", "");
            }
            ensure_fcitx_env_for_primary_session(nested, &child_environment);
            sync_env_import(
                &[
                    "WAYLAND_DISPLAY",
                    "XDG_CURRENT_DESKTOP",
                    "XDG_SESSION_DESKTOP",
                    "DESKTOP_SESSION",
                    "XDG_SESSION_TYPE",
                    "XCURSOR_THEME",
                    "XCURSOR_SIZE",
                    "DBUS_SESSION_BUS_ADDRESS",
                    "GTK_IM_MODULE",
                    "QT_IM_MODULE",
                    "XMODIFIERS",
                    "SDL_IM_MODULE",
                ],
                &child_environment,
            );
        }
        let mut state = Box::new(wayland_state);
        state.idle_frame_callbacks.enabled = true;

        // ---- Start XWayland ----
        // This spawns the Xwayland binary.  When it becomes ready (writes to
        // the displayfd), the calloop source fires `XWaylandEvent::Ready` and
        // we create the X11 window manager (`X11Wm`).
        {
            use std::process::Stdio;

            let (xwayland, xwayland_client) = XWayland::spawn(
                &display_handle,
                None, // auto-pick display number
                std::iter::empty::<(String, String)>(),
                std::iter::empty::<String>(), // no extra args
                true,                         // open abstract socket
                Stdio::null(),
                Stdio::null(),
                |_| {},
            )
            .map_err(|e| BackendError::Message(format!("XWayland spawn failed: {e}")))?;

            let xwayland_environment = child_environment.clone();
            xwayland_environment.remove("DISPLAY");
            let xw_client = xwayland_client.clone();
            let loop_handle = event_loop.handle();
            let xw_loop_handle = loop_handle.clone();
            let xw_signal = event_loop.get_signal();
            loop_handle
                .insert_source(xwayland, move |event, _, wl_state| {
                    match event {
                        XWaylandEvent::Ready {
                            x11_socket,
                            display_number,
                        } => {
                            log::info!("[xwayland] ready on DISPLAY=:{display_number}");
                            // `start_wm` requires `D: XwmHandler + XWaylandShellHandler + SeatHandler`.
                            // Our `JwmWaylandState` implements all three.
                            let dh = wl_state.display_handle.clone();
                            match X11Wm::start_wm(
                                xw_loop_handle.clone(),
                                &dh,
                                x11_socket,
                                xw_client.clone(),
                            ) {
                                Ok(wm) => {
                                    log::info!("[xwayland] X11Wm started");
                                    if crate::backend::x11_frame_sync::FrameSync::enabled() {
                                        wl_state.x11_feedback = XWaylandFeedback::start(
                                            &wm,
                                            display_number,
                                            xw_signal.clone(),
                                        );
                                    }
                                    wl_state.publish_xwayland(
                                        wm,
                                        &xwayland_environment,
                                        format!(":{display_number}"),
                                    );
                                    sync_env_import(&["DISPLAY"], &xwayland_environment);
                                }
                                Err(e) => {
                                    log::error!("[xwayland] X11Wm::start_wm failed: {e:?}");
                                }
                            }
                        }
                        XWaylandEvent::Error => {
                            log::error!("[xwayland] XWayland exited with error");
                        }
                    }
                })
                .map_err(|e| {
                    BackendError::Message(format!("calloop insert_source(xwayland) failed: {e}"))
                })?;
        }

        let udev_backend = SmithayUdevBackend::new(&seat_name)
            .map_err(|e| {
                BackendError::Other(Box::new(io::Error::new(
                    io::ErrorKind::Other,
                    format!("udev init failed: {e:?}"),
                )))
            })
            .backend_context(
                "wayland-udev",
                ErrorBoundary::Device,
                "enumerate udev seat devices",
            )?;

        let mut libinput_context = Libinput::new_with_udev::<
            LibinputSessionInterface<LibSeatSession>,
        >(session.clone().into());
        libinput_context
            .udev_assign_seat(&seat_name)
            .map_err(|e| {
                BackendError::Other(Box::new(io::Error::new(
                    io::ErrorKind::Other,
                    format!("libinput udev_assign_seat failed: {e:?}"),
                )))
            })
            .backend_context(
                "wayland-udev",
                ErrorBoundary::Device,
                "assign libinput seat",
            )?;
        let libinput_backend = LibinputInputBackend::new(libinput_context.clone());
        let input_devices = Rc::new(RefCell::new(super::input_config::InputDevices::new(
            session_active_at_start,
        )));
        if !session_active_at_start {
            log::debug!(
                "[udev] session inactive at startup; keeping libinput running and retrying KMS"
            );
        }

        {
            let mut shared_guard = shared.lock_safe();
            for (device_id, path) in udev_backend.device_list() {
                if !is_kms_card_path(path) {
                    continue;
                }
                shared_guard
                    .device_paths
                    .insert(device_id, path.to_path_buf());
            }
        }
        refresh_preferred_device_id(&shared, &seat_name);
        let mut pending_kms_inventory = None;
        let kms = if session_active_at_start {
            let mut scan = OutputInventory::discover(&shared, &mut session, None).backend_context(
                "wayland-udev",
                ErrorBoundary::Device,
                "scan DRM/KMS outputs",
            )?;
            if let Some((dev_id, path)) = scan.select_device(&shared) {
                match KmsState::new(
                    &mut session,
                    &path,
                    dev_id,
                    &mut scan,
                    &display_handle,
                    flush_tx.clone(),
                    flush_pending.clone(),
                    event_loop.handle(),
                ) {
                    Ok(kms) => {
                        let paths = shared.lock_safe().device_paths.clone();
                        KmsState::join_initial(
                            &kms,
                            &mut session,
                            &paths,
                            &mut scan,
                            &state,
                            event_loop.handle(),
                        );
                        scan.reconcile(&kms.borrow().outputs());
                        scan.publish(&shared, &pending_events, None);
                        sync_output_rects(&mut state, &shared);
                        Some(kms)
                    }
                    Err(err) => {
                        log::warn!("KMS init failed (running headless): {err}");
                        pending_kms_inventory = Some(scan);
                        queue_kms_reinit(&shared);
                        None
                    }
                }
            } else {
                None
            }
        } else {
            log::debug!("[udev] session inactive at startup; delaying output scan");
            None
        };

        if let Some(kms) = &kms {
            state.outputs = kms.borrow().outputs();
            state.gamma_sizes = kms.borrow_mut().gamma_sizes().into_iter().collect();
            state.output_power.sync(kms.borrow().output_power_modes());
            attach_edid_caps_to_outputs(
                &state.outputs,
                &shared.lock_safe().outputs,
                state.color_manager.as_ref(),
            );
            kms.borrow_mut().refresh_output_color_targets();

            // Keep linux-dmabuf opt-in for now. Electron/VSCode binds
            // compositor globals very early, and this path has been observed to
            // trigger a native crash before the client creates an xdg_toplevel.
            if env_flag("JWM_DMABUF") {
                let kms_ref = kms.borrow();
                let render_formats = kms_ref.dmabuf_render_formats();
                let scanout_formats = kms_ref.dmabuf_render_formats();
                let main_device = kms_ref.dev_t();
                drop(kms_ref);
                if env_flag("JWM_DMABUF_FEEDBACK") {
                    state.ensure_dmabuf_global_with_feedback(
                        &display_handle,
                        render_formats,
                        scanout_formats,
                        main_device,
                    );
                } else {
                    state.dmabuf_main_device = Some(main_device);
                    state.dmabuf_render_formats = render_formats.clone();
                    state.ensure_dmabuf_global(&display_handle, render_formats);
                    log::info!(
                        "[udev/wayland] dmabuf feedback disabled (set JWM_DMABUF_FEEDBACK=1 to enable)"
                    );
                }
            } else {
                state.dmabuf_main_device = None;
                state.dmabuf_render_formats.clear();
                log::info!("[udev/wayland] linux-dmabuf disabled (set JWM_DMABUF=1 to enable)");
            }

            // wp-linux-drm-syncobj-v1 (explicit sync).
            //
            // Keep this opt-in for now. Some clients (notably Electron/VSCode)
            // exercise this path immediately after connecting, and a failure in
            // Smithay/driver syncobj lifetime handling can take the whole WM down
            // with a native fault rather than a Rust panic.
            {
                use smithay::wayland::drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd};
                let drm_fd = kms.borrow().drm_device_fd.clone();
                let explicit_sync_enabled = env_flag("JWM_EXPLICIT_SYNC");
                if explicit_sync_enabled && supports_syncobj_eventfd(&drm_fd) {
                    state.drm_syncobj_state = Some(DrmSyncobjState::new::<
                        crate::backend::wayland::state::JwmWaylandState,
                    >(&display_handle, drm_fd));
                    log::info!("[udev/wayland] wp-linux-drm-syncobj-v1 (explicit sync) enabled");
                } else if explicit_sync_enabled {
                    log::info!(
                        "[udev/wayland] DRM syncobj eventfd not supported, explicit sync disabled"
                    );
                } else {
                    log::info!(
                        "[udev/wayland] explicit sync disabled (set JWM_EXPLICIT_SYNC=1 to enable)"
                    );
                }
            }

            // Wire screencopy pending queue to KMS state.
            if let Some(ref screencopy_queue) = state.screencopy_pending {
                kms.borrow_mut()
                    .set_screencopy_pending(screencopy_queue.clone());
            }
            if let Some(ref image_capture_queue) = state.image_capture_pending {
                kms.borrow_mut()
                    .set_image_capture_pending(image_capture_queue.clone());
            }
            kms.borrow_mut()
                .set_capture_counters(state.capture_counters.clone());
        }

        {
            let pending_events = pending_events.clone();
            let shared = shared.clone();
            let flush_tx = flush_tx.clone();
            let flush_pending = flush_pending.clone();
            // Button codes whose press landed on a toast card and was kept
            // from the clients: their release must be kept back with them, or
            // a client would hold a press that never ends.
            let mut toast_swallowed_buttons: HashSet<u32> = HashSet::new();
            let input_devices_for_events = input_devices.clone();
            let mut vt_session = session.clone();
            event_loop
                .handle()
                .insert_source(libinput_backend, move |event, _, state| {
                    // A pause can race already-readable physical events. Still
                    // retire removed devices, but never feed stale input.
                    let device_event = matches!(&event, InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. });
                    if !device_event {
                        let s = shared.lock_safe();
                        if !s.session_active || s.kms_pause_pending {
                            return;
                        }
                    }
                    crate::backend::wayland_udev::remote_keyboard::revoke(state, crate::backend::wayland_udev::remote_keyboard::LOCAL);
                    reconcile_touch_routes(state, &shared);
                    let (gesture_modal, wm_swipe_allowed, session_active) = {
                        let s = shared.lock_safe();
                        (!s.session_active || (!state.session_locked && (s.screenshot_grab_active || s.system_ui_grab_active || s.button_routes.shortcut.is_some())),
                        !state.session_locked && s.allows_wm_swipe(state.gesture_swipe_id, state.gesture_swipe.fingers),
                        s.session_active)
                    };
                    if gesture_modal && !wm_swipe_allowed { cancel_native_swipe(state); }
                    if !device_event {
                        state.idle_notifier_state.notify_activity(&state.seat);
                        state.last_input = std::time::Instant::now();
                    }
                    if matches!(&event, InputEvent::PointerMotion { .. }
                        | InputEvent::PointerMotionAbsolute { .. }
                        | InputEvent::PointerButton { .. }
                        | InputEvent::PointerAxis { .. }) {
                        state.pending_pointer_dispatch =
                            (session_active && !state.session_locked).then_some(state.last_input);
                        // Validate the old position before motion: an ordinary
                        // leave stays resumable; a scene change revokes first.
                        refresh_viewer_handoff_pointer_input(state);
                    }

                    match event {
                        InputEvent::DeviceAdded { device } => {
                            input_devices_for_events.borrow_mut().added(device, crate::config::CONFIG.load().input());
                        }
                        InputEvent::DeviceRemoved { device } => {
                            input_devices_for_events.borrow_mut().removed(&device);
                            shared.lock_safe().button_routes.remove_device(device.sysname());
                            crate::backend::wayland_scroll::remove_device(state, device.sysname());
                            if [&state.gesture_swipe_device, &state.gesture_pinch_device, &state.gesture_hold_device]
                                .into_iter().any(|owner| owner.as_deref() == Some(device.sysname())) {
                                cancel_native_swipe(state);
                                state.gesture_swipe_device = None;
                            }
                        }
                        InputEvent::PointerMotion { event, .. } => {
                            let delta = event.delta();
                            let time = event.time();
                            if let Some(event) = pointer_input::motion(
                                state, &shared, time,
                                |s| (s.pointer_x + delta.x, s.pointer_y + delta.y),
                                Some(RelativeMotionEvent {
                                    delta, delta_unaccel: event.delta_unaccel(), time,
                                }),
                            ) {
                                pending_events.lock_safe().push_back(event);
                            }
                        }
                        InputEvent::PointerMotionAbsolute { event, .. } => {
                            if let Some(event) = pointer_input::motion(
                                state, &shared, event.time(),
                                |s| {
                                    let (w, h, origin_x, origin_y) = output_bounds(s.enabled_outputs());
                                    let pos = event.position_transformed(smithay::utils::Size::from((w, h)));
                                    (origin_x as f64 + pos.x, origin_y as f64 + pos.y)
                                },
                                None,
                            ) {
                                pending_events.lock_safe().push_back(event);
                            }
                        }
                        InputEvent::PointerButton { event, .. } => {
                            if let Some(event) = pointer_input::button(
                                state, &shared, &mut toast_swallowed_buttons,
                                event.device().sysname(), event.button_code(), event.state(), event.time(),
                            ) {
                                pending_events.lock_safe().push_back(event);
                            }
                        }
                        InputEvent::Keyboard { event, .. } => {
                            let time = InputEventExt::time(&event);
                            let keycode = event.key_code();
                            let state_key = event.state();
                            if !vt::physical_transition(state_key, event.seat_key_count()) {
                                return;
                            }
                            let serial = SCOUNTER.next_serial();
                            let pressed = matches!(state_key, smithay::backend::input::KeyState::Pressed);
                            let session_locked = state.session_locked;
                            if vt::route_key(state, &shared, keycode, state_key, |number| {
                                match vt_session.change_vt(number) {
                                    Ok(()) => shared.lock_safe().vt_handoff.requested(Instant::now()),
                                    Err(error) => log::warn!("[udev] failed to switch to VT {number}: {error}"),
                                }
                            }) {
                                return;
                            }
                            if state.route_locked_keyboard_input(keycode, state_key, serial, time) {
                                let mut s = shared.lock_safe();
                                s.suppressed_keycodes.clear();
                                if let Some(keyboard) = state.seat.get_keyboard() {
                                    s.mods_state = mods_from_smithay(&keyboard.modifier_state()).bits();
                                }
                                drop(s);
                                cancel_key_repeat_timer(&state.loop_handle, &shared);
                                return;
                            }


                            let (_, stale_repeat_token) = {
                                let mut shared = shared.lock_safe();
                                refresh_shortcut_snapshot(&mut shared)
                            };
                            if let Some(token) = stale_repeat_token {
                                state.loop_handle.remove(token);
                            }

                            // Surface-bound handoff is routed before the fallback that
                            // focuses whatever is under the pointer. Otherwise an exit
                            // with held keys could replay that chord into a local window.
                            let modal = {
                                let s = shared.lock_safe();
                                s.screenshot_grab_active || s.scroll_capture_active || s.system_ui_grab_active || s.pair_divider_held
                            } || state.layer_shell_state.layer_surfaces().any(|surface| {
                                surface.with_cached_state(|data| {
                                    matches!(data.layer, WlrLayer::Top | WlrLayer::Overlay)
                                        && data.keyboard_interactivity == KeyboardInteractivity::Exclusive
                                }) && state.outputs.iter().any(|output| {
                                    layer_map_for_output(output).layers().any(|layer| layer.layer_surface() == &surface)
                                })
                            });
                            if modal {
                                super::viewer_handoff::escape(state);
                            } else {
                                // Do not keep SharedState locked while keyboard focus
                                // callbacks run; take only the balanced suppression set.
                                let mut suppressed = std::mem::take(&mut shared.lock_safe().suppressed_keycodes);
                                let routed = route_viewer_handoff_keyboard(
                                    state, keycode, state_key, serial, time,
                                    &CONFIG.load(), &mut suppressed,
                                );
                                {
                                    let mut s = shared.lock_safe();
                                    s.suppressed_keycodes = suppressed;
                                    if let Some(outcome) = &routed {
                                        s.mods_state = outcome.mods;
                                    }
                                }
                                if let Some(outcome) = routed {
                                    cancel_key_repeat_timer(&state.loop_handle, &shared);
                                    if let Some((keycode, mods)) = outcome.wm_key {
                                        pending_events.lock_safe().push_back(BackendEvent::KeyPress {
                                            keycode, state: mods, time: time.millis(), repeat: false,
                                        });
                                    }
                                    return;
                                }
                            }

                            let debug_keys = std::env::var("JWM_DEBUG_KEYS")
                                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                                .unwrap_or(false);

                            // Layer-shell surfaces can request exclusive keyboard interactivity
                            // (e.g. lock screens / OSD). If such a surface exists on Top/Overlay,
                            // route keyboard events directly to it and do not emit WM shortcuts.
                            let mut handled_by_exclusive_layer = false;
                            let mut shortcuts_inhibited = false;

                            // If nothing is focused, focus the surface under the pointer (best-effort).
                            if let Some(kbd) = state.seat.get_keyboard() {
                                if debug_keys && pressed {
                                    // Smithay exposes keycodes in the XKB/Wayland domain (evdev + 8).
                                    // Keep them as-is; adding +8 again will shift keys (e.g. Enter -> j).
                                    let xkb_keycode_u8 = u8::try_from(u32::from(keycode)).unwrap_or(0);
                                    let evdev_keycode = u32::from(keycode).saturating_sub(8);
                                    log::info!(
                                        "[udev:key] xkb_keycode={} evdev_keycode={} focus_before={} time={}",
                                        xkb_keycode_u8,
                                        evdev_keycode,
                                        kbd.current_focus().is_some(),
                                        time.millis()
                                    );
                                }

                                let modal_grab_active = {
                                    let s = shared.lock_safe();
                                    s.screenshot_grab_active || s.scroll_capture_active || s.system_ui_grab_active || s.pair_divider_held
                                };
                                if !modal_grab_active && let Some(surface) = state.exclusive_keyboard_layer() {
                                    handled_by_exclusive_layer = true;
                                    state.focus_keyboard_layer(surface, serial);
                                    state.keyboard_input_for_popup(
                                        keycode, state_key, serial, time,
                                        |_, _, _| {
                                            // Do not forward the release of an intercepted
                                            // shortcut if a layer appeared mid-chord.
                                            let code = u8::try_from(u32::from(keycode)).unwrap_or(0);
                                            if !pressed && shared.lock_safe().suppressed_keycodes.remove(&code) {
                                                FilterResult::Intercept(())
                                            } else {
                                                FilterResult::Forward
                                            }
                                        },
                                    );
                                    shared.lock_safe().mods_state = mods_from_smithay(&kbd.modifier_state()).bits();
                                }

                                if !handled_by_exclusive_layer {
                                    if session_locked || kbd.current_focus().is_none() {
                                        let location = {
                                            let s = shared.lock_safe();
                                            (s.pointer_x, s.pointer_y).into()
                                        };
                                        state.focus_pointer_target(location, serial, false);
                                    }
                                    shortcuts_inhibited = state.seat.keyboard_shortcuts_inhibited();

                                    state.keyboard_input_for_popup(
                                        keycode,
                                        state_key,
                                        serial,
                                        time,
                                        |_, modifiers, _handle| {
                                            let mods_bits = mods_from_smithay(modifiers).bits();

                                            // Smithay provides XKB/Wayland keycodes already (evdev + 8).
                                            // Use them directly for xkbcommon lookups.
                                            let xkb_keycode_u8 =
                                                u8::try_from(u32::from(keycode)).unwrap_or(0);

                                            let Some(mut s) = shared.lock().ok() else {
                                                return FilterResult::Forward;
                                            };

                                            s.mods_state = mods_bits;

                                            // Keep key press/release symmetric: if we intercepted a press,
                                            // also intercept its release so clients don't see a stray release.
                                            if !pressed {
                                                if s.suppressed_keycodes.remove(&xkb_keycode_u8) {
                                                    return FilterResult::Intercept(());
                                                }
                                                return FilterResult::Forward;
                                            }

                                            let keysym = s
                                                .keysym_table
                                                .get(xkb_keycode_u8 as usize)
                                                .copied()
                                                .unwrap_or(0);

                                            let clean_mods =
                                                crate::backend::common_define::Mods::from_bits_truncate(mods_bits)
                                                    & allowed_shortcut_mods();

                                            let is_wm_shortcut = s
                                                .key_bindings
                                                .iter()
                                                .any(|binding| {
                                                    binding.keysym == keysym
                                                        && binding.mods == clean_mods
                                                });
                                            // An interactive capture is modal:
                                            // X11 takes the keyboard with
                                            // `owner_events = false`, so this
                                            // backend has to match by keeping
                                            // *everything*. An allowlist used
                                            // to live here, and it leaked the
                                            // keys it did not name — Tab and
                                            // the g/w/m/d source pickers went
                                            // to the focused client — while
                                            // making the text tool impossible,
                                            // since typing a label means every
                                            // printable key is a screenshot
                                            // control.
                                            let is_screenshot_control = s.screenshot_grab_active || s.scroll_capture_active;
                                            let should_suppress = s.system_ui_grab_active
                                                || is_screenshot_control
                                                || (!session_locked
                                                    && !shortcuts_inhibited
                                                    && is_wm_shortcut);

                                            if should_suppress {
                                                s.suppressed_keycodes.insert(xkb_keycode_u8);
                                                FilterResult::Intercept(())
                                            } else {
                                                FilterResult::Forward
                                            }
                                        },
                                    );

                                    // Keep modifier state correct even if Smithay decides not to call
                                    // the filter closure (e.g. when no focus exists).
                                    let mods_bits = mods_from_smithay(&kbd.modifier_state()).bits();
                                    if let Some(mut s) = shared.lock().ok() {
                                        s.mods_state = mods_bits;
                                    }
                                }
                            } else if debug_keys && pressed {
                                log::warn!("[udev:key] seat.get_keyboard() returned None (no keyboard configured?)");
                            }

                            // JWM only uses press for shortcuts for now. When an active client
                            // inhibits compositor shortcuts, let that client receive the combo
                            // and keep the WM repeat state quiet.
                            let (screenshot_grab_active, system_ui_grab_active) = {
                                let s = shared.lock_safe();
                                (s.screenshot_grab_active || s.scroll_capture_active, s.system_ui_grab_active)
                            };
                            if session_locked
                                || (!(screenshot_grab_active || system_ui_grab_active)
                                    && (shortcuts_inhibited || handled_by_exclusive_layer))
                            {
                                cancel_key_repeat_timer(&state.loop_handle, &shared);
                            }
                            if matches!(state_key, smithay::backend::input::KeyState::Pressed)
                                && !session_locked
                                && (screenshot_grab_active || system_ui_grab_active
                                    || (!shortcuts_inhibited && !handled_by_exclusive_layer))
                            {
                                // Smithay provides XKB/Wayland keycodes already (evdev + 8).
                                let keycode_u32 = u32::from(keycode);
                                let keycode_u8 = u8::try_from(keycode_u32).unwrap_or(0);
                                let mods_state = shared.lock_safe().mods_state;
                                pending_events.lock_safe().push_back(BackendEvent::KeyPress {
                                    keycode: keycode_u8,
                                    state: mods_state,
                                    time: time.millis(),
                                    repeat: false,
                                });

                                // Start (or reset) key repeat for bound shortcuts.
                                // This mirrors X11 autorepeat behavior for WM shortcuts.
                                cancel_key_repeat_timer(&state.loop_handle, &shared);
                                let repeat_generation = {
                                    let mut s = shared.lock_safe();

                                    let keysym = s
                                        .keysym_table
                                        .get(keycode_u8 as usize)
                                        .copied()
                                        .unwrap_or(0);
                                    let clean_mods = Mods::from_bits_truncate(mods_state) & allowed_shortcut_mods();
                                    if s.repeatable_key(keysym, clean_mods) {
                                        s.repeat_generation = s.repeat_generation.wrapping_add(1);
                                        let generation = s.repeat_generation;
                                        s.repeat = Some(RepeatState {
                                            generation,
                                            session_lock_epoch: state.session_lock_epoch,
                                            keycode: keycode_u8,
                                            mods_raw: mods_state,
                                            required_mods: clean_mods,
                                            press_time: time.millis(),
                                            pressed_at: Instant::now(),
                                            timer_token: None,
                                        });
                                        Some(generation)
                                    } else {
                                        None
                                    }
                                };
                                if let Some(generation) = repeat_generation {
                                    match arm_key_repeat_timer(
                                        &state.loop_handle,
                                        shared.clone(),
                                        pending_events.clone(),
                                        generation,
                                    ) {
                                        Ok(token) => {
                                            let mut s = shared.lock_safe();
                                            if let Some(repeat) = s.repeat.as_mut().filter(|repeat| {
                                                repeat.generation == generation
                                            }) {
                                                repeat.timer_token = Some(token);
                                            } else {
                                                drop(s);
                                                state.loop_handle.remove(token);
                                            }
                                        }
                                        Err(error) => {
                                            log::warn!(
                                                "[udev/key-repeat] could not arm timer: {error}"
                                            );
                                            let mut s = shared.lock_safe();
                                            if s.repeat.is_some_and(|repeat| {
                                                repeat.generation == generation
                                            }) {
                                                s.repeat = None;
                                            }
                                        }
                                    }
                                }

                                if debug_keys {
                                    log::info!(
                                        "[udev:key->wm] keycode={} mods_state=0x{:x} time={}",
                                        keycode_u8,
                                        mods_state,
                                        time.millis()
                                    );
                                }
                            }

                            // Stop repeating when the held shortcut key is released, or when
                            // modifiers are no longer satisfied (e.g. Alt released).
                            if matches!(state_key, smithay::backend::input::KeyState::Released) {
                                let keycode_u8 = u8::try_from(u32::from(keycode)).unwrap_or(0);
                                let should_cancel = {
                                    let s = shared.lock_safe();
                                    if let Some(rep) = s.repeat {
                                        let current_mods =
                                            Mods::from_bits_truncate(s.mods_state)
                                                & allowed_shortcut_mods();
                                        rep.keycode == keycode_u8
                                            || current_mods != rep.required_mods
                                    } else {
                                        false
                                    }
                                };
                                if should_cancel {
                                    cancel_key_repeat_timer(&state.loop_handle, &shared);
                                }
                                // A system UI grab owns the keyboard the way an
                                // X11 keyboard grab would, and the Alt+Tab
                                // switcher commits on the modifier going up:
                                // mirror releases to the WM while the grab is
                                // active, even for a key whose press predates
                                // it — Alt itself is the common one.
                                // A move also needs Shift-up to update precision
                                // snapping while the pointer stays stationary.
                                let (moving, mods_state) = {
                                    let s = shared.lock_safe();
                                    (s.button_routes.shortcut.is_some(), s.mods_state)
                                };
                                if !session_locked && (system_ui_grab_active
                                    || (moving && !shortcuts_inhibited && !handled_by_exclusive_layer))
                                {
                                    pending_events.lock_safe().push_back(
                                        BackendEvent::KeyRelease {
                                            keycode: keycode_u8,
                                            state_after: Some(mods_state),
                                            time: time.millis(),
                                        },
                                    );
                                }
                            }
                        }
                        InputEvent::PointerAxis { event, .. } => {
                            let (mode, x, y, output, mods) = {
                                let s = shared.lock_safe();
                                let mode = scroll_mode(state, &s);
                                let (x, y) = (s.pointer_x, s.pointer_y);
                                (mode, x, y, output_at(s.enabled_outputs(), x, y), s.mods_state)
                            };
                            crate::backend::wayland_scroll::axis(
                                state, &event, mode, true,
                                HitTarget::Background { output }, mods, x, y,
                            );
                        }
                        InputEvent::TouchDown { event, .. } => {
                            let time = event.time();
                            let slot = event.slot();
                            if !shared.lock_safe().touch_routes.down(slot) { return; }
                            let (w, h, origin_x, origin_y) = {
                                let s = shared.lock_safe();
                                output_bounds(s.enabled_outputs())
                            };
                            let pos = event.position_transformed(smithay::utils::Size::from((w, h)));
                            let pos: Point<f64, Logical> =
                                (origin_x as f64 + pos.x, origin_y as f64 + pos.y).into();
                            let focus = state.contact_focus(pos);
                            if let Some(touch) = state.seat.get_touch() {
                                touch.down(
                                    state,
                                    focus,
                                    &smithay::input::touch::DownEvent {
                                        slot,
                                        location: pos,
                                        serial: SCOUNTER.next_serial(),
                                        time,
                                    },
                                );
                            }
                        }
                        InputEvent::TouchMotion { event, .. } => {
                            let time = event.time();
                            let slot = event.slot();
                            if !shared.lock_safe().touch_routes.motion(slot) { return; }
                            let (w, h, origin_x, origin_y) = {
                                let s = shared.lock_safe();
                                output_bounds(s.enabled_outputs())
                            };
                            let pos = event.position_transformed(smithay::utils::Size::from((w, h)));
                            let pos: Point<f64, Logical> =
                                (origin_x as f64 + pos.x, origin_y as f64 + pos.y).into();
                            let focus = state.contact_focus(pos);
                            if let Some(touch) = state.seat.get_touch() {
                                touch.motion(
                                    state,
                                    focus,
                                    &smithay::input::touch::MotionEvent {
                                        slot,
                                        location: pos,
                                        time,
                                    },
                                );
                            }
                        }
                        InputEvent::TouchUp { event, .. } => {
                            let time = event.time();
                            let slot = event.slot();
                            if !shared.lock_safe().touch_routes.up(slot) { return; }
                            if let Some(touch) = state.seat.get_touch() {
                                touch.up(
                                    state,
                                    &smithay::input::touch::UpEvent {
                                        slot,
                                        serial: SCOUNTER.next_serial(),
                                        time,
                                    },
                                );
                            }
                        }
                        InputEvent::TouchCancel { .. } => {
                            shared.lock_safe().touch_routes.cancel();
                            if let Some(touch) = state.seat.get_touch() {
                                touch.unset_grab(state);
                                touch.cancel(state);
                            }
                        }
                        InputEvent::TouchFrame { .. } => {
                            if shared.lock_safe().touch_routes.frame()
                                && let Some(touch) = state.seat.get_touch() {
                                touch.frame(state);
                            }
                        }
                        InputEvent::GestureSwipeBegin { event, .. } => {
                            use crate::backend::gesture_swipe::{SwipeInput, next_swipe_id};
                            let device = event.device().sysname().to_owned();
                            if native_gesture_has_other_device(state, &device) { return; }
                            cancel_native_swipe(state);
                            state.gesture_swipe_device = Some(device);
                            let fingers = event.fingers();
                            let cfg = crate::config::CONFIG.load();
                            let accepts_begin = shared.lock_safe().allows_wm_swipe(0, fingers);
                            let intercept = accepts_begin && !state.session_locked && gesture_swipe_should_intercept(
                                fingers,
                                &cfg.behavior().gesture_swipe,
                            );
                            state.gesture_swipe.begin(fingers, intercept || gesture_modal);
                            state.gesture_swipe.config_signature = cfg.gesture_swipe_signature();
                            if intercept {
                                let id = next_swipe_id();
                                state.gesture_swipe_id = id;
                                pending_events.lock_safe().push_back(BackendEvent::GestureSwipe(SwipeInput::Begin {
                                    id, fingers, config_signature: cfg.gesture_swipe_signature(),
                                }));
                            } else if !gesture_modal && let Some(pointer) = state.seat.get_pointer() {
                                pointer.gesture_swipe_begin(
                                    state,
                                    &smithay::input::pointer::GestureSwipeBeginEvent {
                                        serial: SCOUNTER.next_serial(),
                                        time: event.time(),
                                        fingers,
                                    },
                                );
                            }
                        }
                        InputEvent::GestureSwipeUpdate { event, .. } => {
                            if state.gesture_swipe_device.as_deref() != Some(event.device().sysname()) { return; }
                            if state.gesture_swipe.intercept {
                                if state.gesture_swipe_id != 0 {
                                    let d = event.delta();
                                    pending_events.lock_safe().push_back(BackendEvent::GestureSwipe(crate::backend::gesture_swipe::SwipeInput::Update {
                                        id: state.gesture_swipe_id, dx: d.x, dy: d.y, time: event.time().millis(),
                                    }));
                                }
                            } else if let Some(pointer) = state.seat.get_pointer() {
                                pointer.gesture_swipe_update(
                                    state,
                                    &smithay::input::pointer::GestureSwipeUpdateEvent {
                                        time: event.time(),
                                        delta: event.delta(),
                                    },
                                );
                            }
                        }
                        InputEvent::GestureSwipeEnd { event, .. } => {
                            if state.gesture_swipe_device.as_deref() != Some(event.device().sysname()) { return; }
                            if state.gesture_swipe.intercept {
                                if state.gesture_swipe_id != 0 {
                                    pending_events.lock_safe().push_back(BackendEvent::GestureSwipe(crate::backend::gesture_swipe::SwipeInput::End {
                                        id: state.gesture_swipe_id,
                                        cancelled: event.cancelled() || state.session_locked || (gesture_modal && !wm_swipe_allowed),
                                        time: event.time().millis(),
                                    }));
                                }
                            } else if let Some(pointer) = state.seat.get_pointer() {
                                pointer.gesture_swipe_end(
                                    state,
                                    &smithay::input::pointer::GestureSwipeEndEvent {
                                        serial: SCOUNTER.next_serial(),
                                        time: event.time(),
                                        cancelled: event.cancelled(),
                                    },
                                );
                            }
                            state.gesture_swipe_device = None;
                            state.gesture_swipe_id = 0;
                            state.gesture_swipe = Default::default();
                        }
                        InputEvent::GesturePinchBegin { event, .. } => {
                            if gesture_modal { return; }
                            let device = event.device().sysname().to_owned();
                            if native_gesture_has_other_device(state, &device) { return; }
                            cancel_native_swipe(state);
                            state.gesture_swipe_device = None;
                            state.gesture_pinch_device = Some(device);
                            state.gesture_pinch_scale = 1.0;
                            if let Some(pointer) = state.seat.get_pointer() {
                                pointer.gesture_pinch_begin(
                                    state,
                                    &smithay::input::pointer::GesturePinchBeginEvent {
                                        serial: SCOUNTER.next_serial(),
                                        time: event.time(),
                                        fingers: event.fingers(),
                                    },
                                );
                            }
                        }
                        InputEvent::GesturePinchUpdate { event, .. } => {
                            if state.gesture_pinch_device.as_deref() != Some(event.device().sysname()) { return; }
                            let scale = event.scale();
                            let prev = state.gesture_pinch_scale;
                            if scale.is_finite() && scale > 0.0 {
                                state.gesture_pinch_scale = scale;
                            }
                            if let Some(pointer) = state.seat.get_pointer() {
                                if !gesture_modal
                                    && !state.session_locked
                                    && pointer.current_focus().is_none()
                                    && scale.is_finite()
                                    && prev.is_finite()
                                    && scale > 0.0
                                    && prev > 0.0
                                {
                                    let ratio = scale / prev;
                                    let steps = (ratio.ln() * 6.0).clamp(-8.0, 8.0);
                                    if steps.abs() > 1e-4 {
                                        let loc = pointer.current_location();
                                        state.push_event(BackendEvent::CelestialPinch {
                                            root_x: loc.x,
                                            root_y: loc.y,
                                            scale_delta: steps,
                                        });
                                    }
                                } else {
                                    pointer.gesture_pinch_update(
                                        state,
                                        &smithay::input::pointer::GesturePinchUpdateEvent {
                                            time: event.time(),
                                            delta: event.delta(),
                                            scale,
                                            rotation: event.rotation(),
                                        },
                                    );
                                }
                            }
                        }
                        InputEvent::GesturePinchEnd { event, .. } => {
                            if state.gesture_pinch_device.as_deref() != Some(event.device().sysname()) { return; }
                            state.gesture_pinch_device = None;
                            state.gesture_pinch_scale = 1.0;
                            if let Some(pointer) = state.seat.get_pointer() {
                                pointer.gesture_pinch_end(
                                    state,
                                    &smithay::input::pointer::GesturePinchEndEvent {
                                        serial: SCOUNTER.next_serial(),
                                        time: event.time(),
                                        cancelled: event.cancelled(),
                                    },
                                );
                            }
                        }
                        InputEvent::GestureHoldBegin { event, .. } => {
                            if gesture_modal {
                                if state.scroll_routes.belongs_to_wm() {
                                    crate::backend::wayland_scroll::cancel_wm_device(state, event.device().sysname(), event.time().millis());
                                }
                                return;
                            }
                            let device = event.device().sysname().to_owned();
                            if native_gesture_has_other_device(state, &device) { return; }
                            cancel_native_swipe(state);
                            state.gesture_swipe_device = None;
                            state.gesture_hold_device = Some(device);
                            if let Some(pointer) = state.seat.get_pointer() {
                                pointer.gesture_hold_begin(
                                    state,
                                    &smithay::input::pointer::GestureHoldBeginEvent {
                                        serial: SCOUNTER.next_serial(),
                                        time: event.time(),
                                        fingers: event.fingers(),
                                    },
                                );
                            }
                        }
                        InputEvent::GestureHoldEnd { event, .. } => {
                            if state.gesture_hold_device.as_deref() != Some(event.device().sysname()) { return; }
                            state.gesture_hold_device = None;
                            if let Some(pointer) = state.seat.get_pointer() {
                                pointer.gesture_hold_end(
                                    state,
                                    &smithay::input::pointer::GestureHoldEndEvent {
                                        serial: SCOUNTER.next_serial(),
                                        time: event.time(),
                                        cancelled: event.cancelled(),
                                    },
                                );
                            }
                        }
                        _ => {}
                    }

                    state.discard_locked_wm_input();
                    // Input events can enqueue Wayland protocol messages; flush them promptly.
                    if !flush_pending.swap(true, Ordering::SeqCst) {
                        let _ = flush_tx.send(());
                    }
                })
                .map_err(|e| BackendError::Message(format!("calloop insert_source(libinput) failed: {e}")))?;
        }

        {
            let shared = shared.clone();
            let pending_events = pending_events.clone();
            let seat_name = seat_name.clone();
            let notifier_libinput_context = libinput_context.clone();
            let input_devices_for_session = input_devices.clone();
            event_loop
                .handle()
                .insert_source(notifier, move |event, &mut (), state| match event {
                    SessionEvent::PauseSession => {
                        // Queue-bound presentation proof cannot survive VT ABA.
                        state.invalidate_presentation_generation();
                        crate::backend::wayland_udev::image_copy_capture::set_toplevel_capture_block(state,crate::backend::wayland_udev::image_copy_capture::CAPTURE_BLOCK_INACTIVE,true);
                        input_devices_for_session.borrow_mut().set_active(false);
                        vt::pause_input(state, &shared);
                        notifier_libinput_context.suspend();
                        pending_events
                            .lock_safe()
                            .push_back(BackendEvent::ScreenLayoutChanged);
                    }
                    SessionEvent::ActivateSession => {
                        shared.lock_safe().session_active = true;
                        // Resume from the outer loop, after any pending pause
                        // has been applied even in a single calloop dispatch.
                        refresh_preferred_device_id(&shared, &seat_name);
                        pending_events
                            .lock_safe()
                            .push_back(BackendEvent::ScreenLayoutChanged);
                        shared.lock_safe().kms_connectors_need_probe = true;
                    }
                })
                .map_err(|e| {
                    BackendError::Message(format!(
                        "calloop insert_source(libseat notifier) failed: {e}"
                    ))
                })?;
        }

        {
            let shared = shared.clone();
            let seat_name = seat_name.clone();
            event_loop
                .handle()
                .insert_source(udev_backend, move |event, _, state| {
                    let lifecycle = {
                        let mut shared = shared.lock_safe();
                        // A PCI rebind can emit events for the render node
                        // as well as the KMS card. Only the latter owns heads.
                        match &event {
                            UdevEvent::Added { path, .. } if !is_kms_card_path(path) => return,
                            UdevEvent::Removed { device_id } | UdevEvent::Changed { device_id }
                                if !shared.device_paths.contains_key(device_id) =>
                            {
                                return;
                            }
                            _ => {}
                        }
                        shared.kms_connectors_need_probe = true;
                        match event {
                            UdevEvent::Added { device_id, path } => {
                                shared.device_paths.insert(device_id, path.to_path_buf());
                                true
                            }
                            UdevEvent::Changed { .. } => false,
                            UdevEvent::Removed { device_id } => {
                                shared.device_paths.remove(&device_id);
                                shared.removed_drm_devices.insert(device_id);
                                true
                            }
                        }
                    };
                    if lifecycle {
                        refresh_preferred_device_id(&shared, &seat_name);
                        // A pending flip can share this dispatch with removal.
                        state.invalidate_presentation_generation();
                    }
                })
                .map_err(|e| {
                    BackendError::Message(format!("calloop insert_source(udev) failed: {e}"))
                })?;
        }

        let output_ops: Box<dyn OutputOps> = Box::new(UdevOutputOps {
            shared: shared.clone(),
        });
        let input_ops: Box<dyn InputOps> = Box::new(UdevInputOps {
            shared: shared.clone(),
        });

        let state_ptr: *mut JwmWaylandState = &mut *state;

        // Build the base keycode->keysym translation table used both by JWM (KeyOps) and by
        // the Smithay input filter (for shortcut suppression).
        let mut key_ops_impl = UdevKeyOps::new()?;
        {
            let mut s = shared.lock_safe();
            let mut non_zero = 0usize;
            for kc in 0u16..=255u16 {
                let u8_kc = kc as u8;
                let sym = key_ops_impl.keysym_from_keycode(u8_kc)?;
                s.keysym_table[u8_kc as usize] = sym;
                if sym != 0 {
                    non_zero += 1;
                }
            }

            // If almost everything is NoSymbol, shortcuts will never match.
            if non_zero < 32 {
                log::warn!(
                    "xkb keysym table looks mostly empty (non_zero={non_zero}/256); keyboard shortcuts likely won't work"
                );
            }
        }

        let key_ops =
            crate::backend::wayland_key_ops::BindingAwareKeyOps::new(Box::new(key_ops_impl), {
                let shared = shared.clone();
                move |bindings| shared.lock_safe().replace_key_grabs(bindings)
            });

        Ok(Self {
            child_environment,
            display_handle,
            benchmark_auto_exit: false,
            event_loop: SendWrapper(event_loop),
            state,
            socket_name,
            pending_events,

            flush_tx: flush_tx.clone(),
            flush_pending: flush_pending.clone(),

            shared,
            session,
            libinput_context,
            input_resume: vt::InputResume::default(),
            input_devices,

            kms,
            pending_kms_inventory,
            window_ops: Box::new(WaylandWindowOps {
                state: SendWrapper(state_ptr),
                flush_tx: flush_tx.clone(),
                flush_pending: flush_pending.clone(),
            }),
            input_ops,
            property_ops: Box::new(WaylandPropertyOps {
                state: SendWrapper(state_ptr),
                flush_tx: flush_tx.clone(),
                flush_pending: flush_pending.clone(),
            }),
            output_ops,
            key_ops: Box::new(key_ops),
            cursor_provider: Box::new(DummyCursorProvider),

            compositor: None,
            deferred_fbo_presentation: None,
            last_fbo_presentation_window: None,
            compositor_desired: CompositorDesiredState::default(),
            cursor_motion: false,
            drag: None,
            last_inactive_session_log: None,
            output_management_tx_seq: 0,
            last_output_management_tx: None,
            kms_reinit_retry: KmsReinitRetry::default(),
            kms_reinit_retry_timer: None,
            retired_kms_devices: Vec::new(),
            scratch_tex_updates: Vec::new(),
            scratch_texture_scene: Vec::new(),
            scratch_full_scene: Vec::new(),
            offscreen_window_textures: HashMap::new(),
            minimized_capture_attempts: MinimizedCaptureAttemptGate::default(),
            minimized_capture_frame: 0,
            toast_rects_published: false,
        })
    }
}

fn output_bounds<'a>(outputs: impl IntoIterator<Item = &'a OutputInfo>) -> (i32, i32, i32, i32) {
    let mut outputs = outputs.into_iter();
    let Some(first) = outputs.next() else {
        return (1920, 1080, 0, 0);
    };
    let mut min_x = i64::from(first.x);
    let mut min_y = i64::from(first.y);
    let mut max_x = min_x + i64::from(first.width.max(1));
    let mut max_y = min_y + i64::from(first.height.max(1));
    for output in outputs {
        let x = i64::from(output.x);
        let y = i64::from(output.y);
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + i64::from(output.width.max(1)));
        max_y = max_y.max(y + i64::from(output.height.max(1)));
    }
    (
        (max_x - min_x).clamp(1, i64::from(i32::MAX)) as i32,
        (max_y - min_y).clamp(1, i64::from(i32::MAX)) as i32,
        min_x as i32,
        min_y as i32,
    )
}

/// One KMS head as it is scanned out, in the WM's global physical space.
#[derive(Clone, Debug, PartialEq)]
struct KmsOutputGeometry {
    name: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    /// Exact mode refresh in mHz.
    refresh_mhz: i32,
    scale: f64,
    /// `wl_output` transform (`0..=7`).
    transform: i32,
}

impl KmsOutputGeometry {
    fn of(output: &smithay::output::Output) -> Option<Self> {
        let mode = output.current_mode()?;
        let location = output.current_location();
        Some(Self {
            name: output.name(),
            x: location.x,
            y: location.y,
            width: mode.size.w,
            height: mode.size.h,
            refresh_mhz: mode.refresh,
            scale: output.current_scale().fractional_scale(),
            transform: smithay_output_transform_to_wl(output.current_transform()),
        })
    }
}

fn smithay_output_transform_to_wl(transform: smithay::utils::Transform) -> i32 {
    match transform {
        smithay::utils::Transform::Normal => 0,
        smithay::utils::Transform::_90 => 1,
        smithay::utils::Transform::_180 => 2,
        smithay::utils::Transform::_270 => 3,
        smithay::utils::Transform::Flipped => 4,
        smithay::utils::Transform::Flipped90 => 5,
        smithay::utils::Transform::Flipped180 => 6,
        smithay::utils::Transform::Flipped270 => 7,
    }
}

/// Rewrite `outputs` (matched by name) with the geometry KMS actually scans
/// out, and plan the events that bring policy's monitors in line with it.
///
/// wlr-output-management and a KMS rebuild's configuration replay both move,
/// re-mode and re-scale heads inside KMS only; policy reads the shared list.
/// A head leaving the enabled set is removed from policy and one rejoining it
/// is added, so its tag's clients move to a visible monitor instead of being
/// arranged on a dark one.
fn write_back_kms_output_geometry(
    outputs: &mut [OutputInfo],
    heads: &[KmsOutputGeometry],
    disabled_before: &HashSet<String>,
    disabled_after: &HashSet<String>,
) -> Vec<BackendEvent> {
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    let mut added = Vec::new();
    for info in outputs.iter_mut() {
        let before = info.clone();
        if let Some(head) = heads.iter().find(|head| head.name == info.name) {
            info.x = head.x;
            info.y = head.y;
            info.width = head.width;
            info.height = head.height;
            info.scale = head.scale as f32;
            info.transform = head.transform;
            // Use the same exact mHz as the original connector scan. Two
            // distinct modes can have identical integer vrefresh values.
            if head.refresh_mhz > 0 {
                info.refresh_rate = head.refresh_mhz as u32;
            }
        }
        let was_enabled = !disabled_before.contains(&info.name);
        let is_enabled = !disabled_after.contains(&info.name);
        match (was_enabled, is_enabled) {
            (true, true) if !output_info_equivalent(&before, info) => {
                changed.push(BackendEvent::OutputChanged(info.clone()));
            }
            (true, false) => removed.push(BackendEvent::OutputRemoved(info.id)),
            (false, true) => added.push(BackendEvent::OutputAdded(info.clone())),
            _ => {}
        }
    }
    removed.extend(changed);
    removed.extend(added);
    removed
}

fn output_management_snapshot(
    outputs: &[OutputInfo],
    soft_disabled: &std::collections::HashSet<String>,
) -> Vec<crate::backend::api::OutputManagementOutputSnapshot> {
    let mut snapshot: Vec<_> = outputs
        .iter()
        .map(
            |output| crate::backend::api::OutputManagementOutputSnapshot {
                name: output.name.clone(),
                stable_key: output.identity.stable_key.clone(),
                enabled: !soft_disabled.contains(&output.name),
                x: output.x,
                y: output.y,
                width: output.width,
                height: output.height,
                scale: output.scale,
                refresh_rate: output.refresh_rate,
            },
        )
        .collect();
    snapshot.sort_by(|a, b| a.name.cmp(&b.name));
    snapshot
}

fn output_management_failure(
    output_name: impl Into<String>,
    reason: String,
) -> crate::backend::api::OutputManagementFailure {
    let mut failure = crate::backend::api::OutputManagementFailure {
        output_name: output_name.into(),
        reason,
        field: None,
        drm_property: None,
        requested_value: None,
    };

    let lower = failure.reason.to_ascii_lowercase();
    if lower.contains("mode") || lower.contains("use_mode") {
        failure.field = Some("mode".into());
        failure.drm_property = Some("MODE_ID".into());
    } else if lower.contains("transform") {
        failure.field = Some("transform".into());
        failure.drm_property = Some("rotation/reflection".into());
    } else if lower.contains("scale") {
        failure.field = Some("scale".into());
    } else if lower.contains("kms") || lower.contains("drm") {
        failure.field = Some("backend".into());
        failure.drm_property = Some("DRM_DEVICE".into());
    }

    failure
}

/// Keep the pointer inside the union of scanned-out rectangles, rather than
/// their bounding box. Preserve valid subpixel locations and deterministically
/// choose the first output when two projections have the same distance.
fn project_pointer_to_outputs<'a>(
    outputs: impl IntoIterator<Item = &'a OutputInfo>,
    x: f64,
    y: f64,
) -> (f64, f64) {
    let mut nearest = (x, y);
    let mut distance = f64::INFINITY;
    for output in outputs {
        if output.width <= 0 || output.height <= 0 {
            continue;
        }
        let left = f64::from(output.x);
        let top = f64::from(output.y);
        let right = left + f64::from(output.width);
        let bottom = top + f64::from(output.height);
        if x >= left && x < right && y >= top && y < bottom {
            return (x, y);
        }
        // Output rectangles are half-open. next_down retains fractional
        // precision while ensuring the projected point is actually inside.
        let projected = (
            x.clamp(left, right.next_down()),
            y.clamp(top, bottom.next_down()),
        );
        let candidate_distance = (projected.0 - x).hypot(projected.1 - y);
        if candidate_distance < distance {
            nearest = projected;
            distance = candidate_distance;
        }
    }
    nearest
}

fn output_at<'a>(
    outputs: impl IntoIterator<Item = &'a OutputInfo>,
    x: f64,
    y: f64,
) -> Option<OutputId> {
    outputs
        .into_iter()
        .find(|o| {
            x >= f64::from(o.x)
                && y >= f64::from(o.y)
                && x < f64::from(o.x) + f64::from(o.width)
                && y < f64::from(o.y) + f64::from(o.height)
        })
        .map(|o| o.id)
}

impl CompositorBenchmark for UdevBackend {
    fn compositor_benchmark_start(&mut self, frames: u32, warmup: u32) -> bool {
        let started = self
            .compositor
            .as_mut()
            .is_some_and(|compositor| compositor.benchmark_start(frames, warmup));
        if started {
            self.state.pending_pointer_dispatch = None;
        }
        started
    }

    fn compositor_benchmark_stop(&mut self) -> Option<String> {
        self.compositor.as_mut()?.benchmark_stop()
    }

    fn compositor_benchmark_report(&self) -> Option<String> {
        self.compositor.as_ref()?.benchmark_report()
    }

    fn compositor_benchmark_is_complete(&self) -> bool {
        self.compositor
            .as_ref()
            .is_some_and(|compositor| compositor.benchmark_is_complete())
    }

    fn compositor_benchmark_set_auto_exit(&mut self, enabled: bool) {
        self.benchmark_auto_exit = enabled;
    }
}

impl BackendDiagnostics for UdevBackend {
    fn compositor_fps(&self) -> f32 {
        self.compositor
            .as_ref()
            .map_or(0.0, |compositor| compositor.fps())
    }

    fn compositor_get_metrics(&self) -> Option<crate::backend::api::CompositorMetrics> {
        let mut metrics = self.compositor.as_ref()?.get_metrics();
        // IPC can run during a VT change before the loop publishes the
        // latest HUD snapshot. Sample both metrics from that same KMS state.
        let kms = self.kms.as_ref().map(|kms| kms.borrow());
        metrics.vrr_active = kms
            .as_ref()
            .is_some_and(|kms| any_output_vrr_active(kms.presentation_vrr_states(&self.state)));
        let confirmed = kms
            .as_ref()
            .map(|kms| kms.confirmed_scanout())
            .unwrap_or_default();
        metrics.direct_scanout_active = confirmed.active;
        metrics.direct_scanout_count = confirmed.count;
        metrics.direct_scanout_bypass_time_ms = confirmed.bypass_ms;
        Some(metrics)
    }

    fn compositor_scene_linear_active(&self) -> bool {
        self.compositor
            .as_ref()
            .is_some_and(|compositor| compositor.scene_linear_color_path_active())
    }

    fn compositor_blur_status(&self) -> Option<crate::backend::api::BlurStatus> {
        self.compositor
            .as_ref()
            .map(|compositor| compositor.get_blur_status())
    }

    fn compositor_direct_scanout_status(&self) -> Option<crate::backend::api::DirectScanoutStatus> {
        let compositor = self.compositor.as_ref()?;
        let (outputs, confirmed) = self
            .kms
            .as_ref()
            .map(|kms| {
                let kms = kms.borrow();
                (
                    kms.direct_scanout_output_statuses(),
                    kms.confirmed_scanout(),
                )
            })
            .unwrap_or_default();
        let mut status = compositor.get_direct_scanout_status(outputs);
        status.active = confirmed.active;
        status.current_window = confirmed.window;
        status.scanout_count = confirmed.count;
        status.bypass_time_ms = confirmed.bypass_ms;
        Some(status)
    }

    fn compositor_presentation_timing_status(
        &self,
    ) -> Option<crate::backend::api::PresentationTimingStatus> {
        self.kms
            .as_ref()
            .map(|kms| kms.borrow().presentation_timing_status())
    }

    fn compositor_color_delivery_status(&self) -> Option<crate::backend::api::ColorDeliveryStatus> {
        self.kms.as_ref().map(|kms| {
            kms.borrow()
                .color_delivery_status(&self.state.soft_disabled_outputs)
        })
    }

    fn compositor_output_management_status(
        &self,
    ) -> Option<crate::backend::api::OutputManagementStatus> {
        let mut soft_disabled: Vec<String> =
            self.state.soft_disabled_outputs.iter().cloned().collect();
        soft_disabled.sort();
        Some(crate::backend::api::OutputManagementStatus {
            pending_ack_count: self.state.pending_output_acks.len(),
            soft_disabled_outputs: soft_disabled,
            last_transaction: self.last_output_management_tx.clone(),
            last_rejected: self.state.last_output_management_rejection.clone(),
        })
    }

    fn compositor_capture_status(&self) -> Option<crate::backend::api::CaptureStatus> {
        let screencopy_pending = self
            .state
            .screencopy_pending
            .as_ref()
            .map(|queue| queue.lock_safe().len())
            .unwrap_or(0);
        let (image_pending, image_output_pending, image_toplevel_pending) = self
            .state
            .image_capture_pending
            .as_ref()
            .map(|queue| {
                let queue = queue.lock_safe();
                let output_count = queue
                    .iter()
                    .filter(|pending| {
                        matches!(
                            &pending.source,
                            crate::backend::wayland_udev::image_copy_capture::CaptureSource::Output(_)
                        )
                    })
                    .count();
                let toplevel_count = queue
                    .iter()
                    .filter(|pending| {
                        matches!(
                            &pending.source,
                            crate::backend::wayland_udev::image_copy_capture::CaptureSource::Toplevel(_)
                        )
                    })
                    .count();
                (queue.len(), output_count, toplevel_count)
            })
            .unwrap_or((0, 0, 0));
        let dmabuf_format_count = self.state.dmabuf_render_formats.len();
        let counters = self.state.capture_counters.lock_safe().clone();

        Some(crate::backend::api::CaptureStatus {
            screencopy: crate::backend::api::CaptureProtocolStatus {
                enabled: self.state.screencopy_pending.is_some(),
                pending_frames: screencopy_pending,
            },
            image_copy_capture: crate::backend::api::CaptureProtocolStatus {
                enabled: self.state.image_capture_pending.is_some(),
                pending_frames: image_pending,
            },
            image_copy_output_pending_frames: image_output_pending,
            image_copy_toplevel_pending_frames: image_toplevel_pending,
            screencopy_queued_total: counters.screencopy_queued_total,
            screencopy_failed_total: counters.screencopy_failed_total,
            screencopy_fulfilled_total: counters.screencopy_fulfilled_total,
            screencopy_render_failed_total: counters.screencopy_render_failed_total,
            image_copy_sessions_total: counters.image_copy_sessions_total,
            image_copy_queued_total: counters.image_copy_queued_total,
            image_copy_failed_total: counters.image_copy_failed_total,
            image_copy_fulfilled_total: counters.image_copy_fulfilled_total,
            image_copy_render_failed_total: counters.image_copy_render_failed_total,
            image_copy_output_queued_total: counters.image_copy_output_queued_total,
            image_copy_toplevel_queued_total: counters.image_copy_toplevel_queued_total,
            last_queued_unix_ms: counters.last_queued_unix_ms,
            last_fulfilled_unix_ms: counters.last_fulfilled_unix_ms,
            last_failed_unix_ms: counters.last_failed_unix_ms,
            last_failure_reason: counters.last_failure_reason.clone(),
            dmabuf_advertised: self.state.dmabuf_main_device.is_some() && dmabuf_format_count > 0,
            dmabuf_format_count,
            cursor_capture_supported: self.state.image_capture_pending.is_some(),
            sensitive_content_masking: false,
            policy: "allow_all_visible_content".into(),
        })
    }

    fn compositor_xwayland_status(&self) -> Option<crate::backend::api::XWaylandStatus> {
        Some(self.state.xwayland_status())
    }

    fn compositor_protocol_bind_counts(&self) -> Vec<crate::backend::api::ProtocolBindStatus> {
        self.state.protocol_bind_counts_snapshot()
    }

    fn compositor_presentation_statuses(
        &self,
    ) -> Vec<crate::backend::api::PresentationOutputStatus> {
        self.kms
            .as_ref()
            .map(|kms| kms.borrow().presentation_output_statuses(&self.state))
            .unwrap_or_default()
    }

    fn compositor_hdr_enable_refusals(&self) -> Vec<(String, Option<String>)> {
        let Some(kms) = self.kms.as_ref() else {
            return Vec::new();
        };
        let (linear_tail_safe, scene_linear_active) = self.hdr_gate_frame_evidence();
        let kms = kms.borrow();
        kms.output_names()
            .into_iter()
            .enumerate()
            .map(|(index, name)| {
                let refusal = kms
                    .hdr_enable_refusal_for_output(
                        index,
                        &self.state,
                        linear_tail_safe,
                        scene_linear_active,
                    )
                    .map(|refusal| refusal.wire_name().to_string());
                (name, refusal)
            })
            .collect()
    }

    fn compositor_hdr_enable_available(&self) -> bool {
        let Some(kms) = self.kms.as_ref() else {
            return false;
        };
        let (linear_tail_safe, scene_linear_active) = self.hdr_gate_frame_evidence();
        let kms = kms.borrow();
        // The command's policy, not the frame loop's: this answers "would an
        // enable be accepted", and an enable is exactly what clears a
        // recorded driver rejection. Asking the frame-loop question here
        // would advertise the enable as unavailable on an output the very
        // next `set_hdr_metadata` would accept.
        (0..kms.output_names().len()).any(|index| {
            kms.hdr_enable_command_refusal_for_output(
                index,
                &self.state,
                linear_tail_safe,
                scene_linear_active,
            )
            .is_none_or(|refusal| !kms::hdr_enable_refusal_is_permanent(refusal))
        })
    }

    fn compositor_tearing_hint_count(&self) -> usize {
        // Surfaces asking to tear, not surfaces that have ever held a
        // control object: the map keeps an entry for every live object, and
        // a client that binds one and stays on vsync is not demand.
        self.state
            .tearing_hints
            .as_ref()
            .map(crate::backend::wayland_udev::tearing_control::async_hint_count)
            .unwrap_or(0)
    }

    fn compositor_session_lock_surface_count(&self) -> usize {
        self.state.lock_surfaces.len()
    }

    fn compositor_session_locked(&self) -> bool {
        self.state.session_locked
    }

    fn compositor_color_managed_surfaces(
        &self,
    ) -> Vec<crate::backend::api::ColorManagedSurfaceInfo> {
        let Some(color_manager) = self.state.color_manager.as_ref() else {
            return Vec::new();
        };
        color_manager
            .snapshot_surface_descriptions()
            .into_iter()
            .map(
                |(object_id, record)| crate::backend::api::ColorManagedSurfaceInfo {
                    surface_object_id: format!("{:?}", object_id),
                    identity: record.identity,
                    tf_named: record.params.tf_named,
                    tf_power: record.params.tf_power,
                    primaries_named: record.params.primaries_named,
                    primaries: record.params.primaries,
                    min_lum: record.params.min_lum,
                    max_lum: record.params.max_lum,
                    reference_lum: record.params.reference_lum,
                    mastering_primaries: record.params.mastering_primaries,
                    mastering_min_lum: record.params.mastering_min_lum,
                    mastering_max_lum: record.params.mastering_max_lum,
                    max_cll: record.params.max_cll,
                    max_fall: record.params.max_fall,
                },
            )
            .collect()
    }
}

impl CompositorControl for UdevBackend {
    crate::backend::compositor_common::celestial::delegate_celestial_controls!();
    crate::backend::compositor_common::waterlily_gl::delegate_waterlily_controls!();

    fn compositor_set_scroll_capture_active(&mut self, active: bool) {
        self.shared.lock_safe().scroll_capture_active = active;
    }

    fn compositor_refresh_wallpapers(&mut self) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.refresh_wallpaper_images();
        }
    }

    fn compositor_refresh_dynamic_wallpapers(&mut self) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.reload_wallpapers(true);
        }
    }

    fn compositor_apply_config(&mut self) {
        crate::backend::wayland_scroll::cancel(&mut self.state);
        cancel_native_swipe(&mut self.state);
        self.input_devices
            .borrow_mut()
            .apply_config(crate::config::CONFIG.load().input());
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.apply_config();
        }
        // Pick up cursor theme/size changes from the reloaded config.
        if let Some(kms) = self.kms.as_ref() {
            kms.borrow_mut().reload_cursor_config();
        }
    }

    fn compositor_set_color_temperature(&mut self, temperature: f32) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_color_temperature(temperature);
        }
    }

    fn compositor_set_saturation(&mut self, saturation: f32) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_saturation(saturation);
        }
    }

    fn compositor_set_brightness(&mut self, brightness: f32) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_brightness(brightness);
        }
    }

    fn compositor_set_contrast(&mut self, contrast: f32) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_contrast(contrast);
        }
    }

    fn compositor_set_invert_colors(&mut self, invert: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_invert_colors(invert);
        }
    }

    fn compositor_set_grayscale(&mut self, grayscale: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_grayscale(grayscale);
        }
    }

    fn compositor_set_debug_hud(&mut self, enabled: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_debug_hud(enabled);
        }
    }

    fn compositor_set_debug_hud_extended(&mut self, enabled: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_debug_hud_extended(enabled);
        }
    }

    fn compositor_set_transition_mode(&mut self, mode: &str) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_transition_mode(mode);
        }
    }
}

impl CompositorMedia for UdevBackend {
    fn take_screenshot_to_file(&mut self, path: &std::path::Path) -> Result<bool, BackendError> {
        if let Some(kms) = &self.kms {
            kms.borrow_mut()
                .request_screenshot(path.to_path_buf().into())
                .map_err(|error| BackendError::Message(error.to_string()))?;
            self.state.needs_redraw = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn take_screenshot_region_to_file(
        &mut self,
        path: &std::path::Path,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Result<bool, BackendError> {
        if let Some(kms) = &self.kms {
            kms.borrow_mut()
                .request_screenshot_region(path.to_path_buf().into(), x, y, width, height)
                .map_err(|error| BackendError::Message(error.to_string()))?;
            self.state.needs_redraw = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn take_screenshot_to_memory(
        &mut self,
        target: crate::backend::compositor_common::screenshot::ScreenshotMemorySender,
    ) -> Result<bool, BackendError> {
        if let Some(kms) = &self.kms {
            kms.borrow_mut()
                .request_screenshot(
                    crate::backend::compositor_common::screenshot::ScreenshotDestination::Memory(
                        target,
                    ),
                )
                .map_err(|error| BackendError::Message(error.to_string()))?;
            self.state.needs_redraw = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn take_screenshot_region_to_memory(
        &mut self,
        target: crate::backend::compositor_common::screenshot::ScreenshotMemorySender,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Result<bool, BackendError> {
        if let Some(kms) = &self.kms {
            kms.borrow_mut()
                .request_screenshot_region(
                    crate::backend::compositor_common::screenshot::ScreenshotDestination::Memory(
                        target,
                    ),
                    x,
                    y,
                    width,
                    height,
                )
                .map_err(|error| BackendError::Message(error.to_string()))?;
            self.state.needs_redraw = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn compositor_start_recording(&mut self, path: &str) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.start_recording(path);
        }
    }

    fn compositor_start_recording_region(&mut self, path: &str, region: (i32, i32, u32, u32)) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.start_recording_region(path, region);
        }
        self.request_render();
    }

    fn compositor_request_recording_region(
        &mut self,
        path: &str,
        region: (i32, i32, u32, u32),
    ) -> Result<(), BackendError> {
        let compositor = self.compositor.as_mut().ok_or_else(|| {
            BackendError::Message("screen recording requires an active compositor".into())
        })?;
        compositor.start_recording_region(path, region);
        self.request_render();
        Ok(())
    }

    fn compositor_request_recording_region_tracked(
        &mut self,
        path: &str,
        region: (i32, i32, u32, u32),
    ) -> Result<Option<crate::backend::recording_admission::RecordingStartReceipt>, BackendError>
    {
        let compositor = self.compositor.as_mut().ok_or_else(|| {
            BackendError::Message("screen recording requires an active compositor".into())
        })?;
        let (reporter, receipt) = crate::backend::recording_admission::recording_start_channel();
        compositor.start_recording_region_tracked(path, region, reporter);
        self.request_render();
        Ok(Some(receipt))
    }

    fn compositor_request_recording_region_with_audio_tracked(
        &mut self,
        path: &str,
        region: (i32, i32, u32, u32),
        audio: &crate::backend::recording_admission::RecordingAudioOptions,
    ) -> Result<Option<crate::backend::recording_admission::RecordingStartReceipt>, BackendError>
    {
        let compositor = self.compositor.as_mut().ok_or_else(|| {
            BackendError::Message("screen recording requires an active compositor".into())
        })?;
        let (reporter, receipt) = crate::backend::recording_admission::recording_start_channel();
        compositor.start_recording_region_with_audio_tracked(path, region, audio.clone(), reporter);
        self.request_render();
        Ok(Some(receipt))
    }

    fn compositor_set_recording_region(&mut self, region: (i32, i32, u32, u32)) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_recording_region(region);
        }
        self.request_render();
    }

    fn compositor_set_recording_region_overlay(&mut self, region: Option<(i32, i32, u32, u32)>) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_recording_region_overlay(region);
        }
        self.request_render();
    }

    fn compositor_set_recording_region_interactive(&mut self, interactive: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_recording_region_interactive(interactive);
        }
        self.request_render();
    }

    fn compositor_set_capture_selection_active(&mut self, active: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_capture_selection_active(active);
        }
        self.request_render();
    }

    fn compositor_set_capture_hint(&mut self, hint: Option<String>) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_capture_hint(hint);
        }
        self.request_render();
    }

    fn compositor_set_mic_indicator(&mut self, active: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_mic_indicator(active);
        }
        self.request_render();
    }

    fn compositor_set_audio_recording_indicator(
        &mut self,
        status: crate::backend::api::AudioRecordingIndicator,
    ) {
        if self
            .compositor
            .as_mut()
            .is_some_and(|compositor| compositor.set_audio_recording_indicator(status))
        {
            self.request_render();
        }
    }

    fn compositor_stop_recording(&mut self) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.stop_recording();
        }
        // Mirrors the start path: the stop is applied inside render_frame, so
        // the loop has to be woken for one.
        self.request_render();
    }

    fn compositor_tracks_recording_encoder_exit(&self) -> bool {
        true
    }

    fn compositor_stop_recording_tracked(
        &mut self,
    ) -> Option<crate::backend::recording_completion::RecordingStopReceipt> {
        let compositor = self.compositor.as_mut()?;
        let (reporter, receipt) = crate::backend::recording_completion::recording_stop_channel();
        compositor.stop_recording_tracked(reporter);
        self.request_render();
        Some(receipt)
    }

    fn compositor_recording_failed(&self) -> bool {
        self.compositor
            .as_ref()
            .is_some_and(|compositor| compositor.recording_failed())
    }

    fn compositor_recording_stats(&self) -> Option<crate::backend::api::RecordingStats> {
        self.compositor.as_ref()?.recording_stats()
    }

    fn compositor_notify_audio_timing(
        &mut self,
        window: WindowId,
        fps: f32,
        buffer_latency_ms: u32,
    ) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.notify_audio_timing(window.raw(), fps, buffer_latency_ms);
        }
    }

    fn compositor_capture_thumbnail(
        &self,
        window: WindowId,
        max_size: u32,
    ) -> Option<(Vec<u8>, u32, u32)> {
        let compositor = self.compositor.as_ref()?;
        let kms = self.kms.as_ref()?;
        kms.borrow_mut()
            .with_renderer(|renderer| unsafe {
                compositor.capture_thumbnail(renderer, window.raw(), max_size)
            })
            .ok()?
    }

    fn compositor_request_live_thumbnail(
        &mut self,
        window: u32,
        max_size: u32,
    ) -> Option<(Vec<u8>, u32, u32)> {
        let compositor = self.compositor.as_ref()?;
        let kms = self.kms.as_ref()?;
        kms.borrow_mut()
            .with_renderer(|renderer| unsafe {
                compositor.capture_thumbnail(renderer, u64::from(window), max_size)
            })
            .ok()?
    }
}

fn control_center_scale_for_viewport<'a>(
    outputs: impl IntoIterator<Item = &'a OutputInfo>,
    viewport: crate::backend::api::SystemUiViewport,
) -> Option<f32> {
    // Do not borrow scale from an adjacent, cloned, or rotated output.
    let mut matching = outputs.into_iter().filter(|output| {
        output.x == viewport.x
            && output.y == viewport.y
            && output.width == viewport.width
            && output.height == viewport.height
    });
    let output = matching.next()?;
    if matching.next().is_some()
        || output.transform != 0
        || !output.scale.is_finite()
        || !(1.0..=4.0).contains(&output.scale)
    {
        return None;
    }
    (output.scale > 1.0).then_some(output.scale)
}

impl CompositorWorkspaceEffects for UdevBackend {
    fn compositor_set_screenshot_freeze(&mut self, active: bool) {
        if let Some(compositor) = &mut self.compositor {
            compositor.set_screenshot_freeze(active && !self.state.session_locked);
        }
    }

    fn compositor_control_center_scale(
        &self,
        viewport: crate::backend::api::SystemUiViewport,
    ) -> Option<f32> {
        let shared = self.shared.lock_safe();
        control_center_scale_for_viewport(shared.enabled_outputs(), viewport)
    }

    fn compositor_scroll_epoch(&self) -> u64 {
        self.state.scroll_routes.epoch()
    }

    fn compositor_cancel_scroll(&mut self) {
        crate::backend::wayland_scroll::cancel(&mut self.state);
        // Common modal/capture handoffs revoke client gesture ownership too,
        // before waiting for the next physical libinput event.
        cancel_native_swipe(&mut self.state);
    }

    fn compositor_set_system_ui(&mut self, overlay: Option<SystemUiOverlay>) {
        if self.compositor_desired.set_system_ui(overlay.clone()) {
            self.state.idle_frame_callbacks.builtin_locked =
                self.compositor_desired.builtin_session_locked();
            self.state.invalidate_presentation_generation();
        }
        let locked = overlay.as_ref().is_some_and(|overlay| overlay.locked);
        crate::backend::wayland_udev::image_copy_capture::set_toplevel_capture_block(
            &mut self.state,
            crate::backend::wayland_udev::image_copy_capture::CAPTURE_BLOCK_BUILTIN_LOCK,
            locked,
        );
        if locked {
            cancel_key_repeat_timer(&self.state.loop_handle, &self.shared);
            self.pending_events
                .lock_safe()
                .retain(|event| !matches!(event, BackendEvent::KeyPress { .. }));
        }
        {
            let mut shared = self.shared.lock_safe();
            let active = overlay.is_some() || shared.pair_palette_active;
            let switcher = overlay.as_ref().is_some_and(|ui| ui.switcher.is_some());
            shared.set_system_ui_grab(active, switcher);
            shared.wm_swipe_panel = overlay
                .as_ref()
                .filter(|ui| !ui.locked)
                .and_then(|ui| ui.touchpad_swipe_id);
            let modal = shared.system_ui_grab_active
                || shared.screenshot_grab_active
                || !shared.session_active;
            shared.touch_routes.set_modal(modal);
            let button_modal = !shared.session_active || (modal && !self.state.session_locked);
            shared.button_routes.set_modal(button_modal);
        }
        reconcile_touch_routes(&mut self.state, &self.shared);
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_system_ui(overlay);
        }
        self.request_render();
    }

    fn compositor_set_monitor_shades(&mut self, shades: &[crate::backend::api::MonitorShade]) {
        // Input routing follows what is drawn: the shade swallows pointer,
        // scroll and touch input instead of letting the backend deliver it to
        // the hidden client before policy sees the press.
        self.state.set_monitor_shades(shades);
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_monitor_shades(shades);
        }
        self.request_render();
    }

    fn compositor_set_system_ui_buttons(
        &mut self,
        state: crate::backend::api::SystemUiButtonState,
    ) {
        if self
            .compositor
            .as_mut()
            .is_some_and(|compositor| compositor.set_system_ui_buttons(state))
        {
            self.request_render();
        }
    }

    fn compositor_set_system_ui_hover(&mut self, row: Option<usize>) {
        if self
            .compositor
            .as_mut()
            .is_some_and(|compositor| compositor.set_system_ui_hover(row))
        {
            self.request_render();
        }
    }

    fn compositor_system_ui_has_preview_buttons(&self) -> bool {
        self.compositor
            .as_ref()
            .is_some_and(|compositor| compositor.system_ui_has_preview_buttons())
    }

    fn compositor_system_ui_hit_test(
        &self,
        x: f64,
        y: f64,
    ) -> crate::backend::api::SystemUiHitTarget {
        self.compositor.as_ref().map_or(
            crate::backend::api::SystemUiHitTarget::Unavailable,
            |compositor| compositor.system_ui_hit_test(x, y),
        )
    }

    fn compositor_system_ui_scroll_t(&self, y: f64) -> Option<f32> {
        self.compositor
            .as_ref()
            .and_then(|compositor| compositor.system_ui_scroll_t(y))
    }

    fn compositor_system_ui_row_height(&self) -> Option<f64> {
        self.compositor
            .as_ref()
            .and_then(|compositor| compositor.system_ui_row_height())
    }

    fn compositor_push_toast(&mut self, toast: crate::backend::api::ToastNotification) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.push_toast(toast);
        }
        self.request_render();
    }
    fn compositor_supports_eva_overlay(&self) -> bool {
        if self.compositor.is_none() || self.state.session_locked {
            return false;
        }
        let shared = self.shared.lock_safe();
        if !shared.session_active || shared.enabled_outputs().next().is_none() {
            return false;
        }
        self.kms.as_ref().is_some_and(|kms| {
            kms.try_borrow()
                .ok()
                .is_some_and(|kms| !kms.eva_visible_output_rects(&self.state).is_empty())
        })
    }
    fn compositor_eva_viewport_visible(&self, viewport: [f32; 4]) -> bool {
        if !self.compositor_supports_eva_overlay() {
            return false;
        }
        self.kms.as_ref().is_some_and(|kms| {
            kms.try_borrow().ok().is_some_and(|kms| {
                kms.eva_visible_output_rects(&self.state)
                    .iter()
                    .any(|output| {
                        crate::backend::compositor_common::eva_overlay::eva_viewport_on_output(
                            viewport, *output,
                        )
                    })
            })
        })
    }

    fn compositor_set_companion_node(
        &mut self,
        node: Option<
            std::sync::Arc<crate::backend::compositor_common::companion_scene::RasterNode>,
        >,
    ) {
        if self
            .compositor
            .as_mut()
            .is_some_and(|c| c.set_companion_node(node))
        {
            self.request_render();
        }
    }
    fn compositor_set_eva_overlay(&mut self, snapshot: serde_json::Value) {
        if self
            .compositor
            .as_mut()
            .is_some_and(|c| c.set_eva_overlay(snapshot))
        {
            self.request_render();
        }
    }

    fn compositor_show_osd(&mut self, kind: crate::backend::api::OsdKind, percent: u8) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.show_osd(kind, percent);
        }
        self.request_render();
    }
    fn compositor_show_media_osd(&mut self, label: &str) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.show_media_osd(label);
        }
        self.request_render();
    }
    fn compositor_click_toast(&mut self, x: f32, y: f32) -> crate::backend::api::ToastClick {
        if let Some(compositor) = self.compositor.as_mut() {
            let result = compositor.click_toast(x, y);
            if result != crate::backend::api::ToastClick::Miss {
                self.request_render();
            }
            return result;
        }
        crate::backend::api::ToastClick::Miss
    }
    fn compositor_notify_tag_switch(
        &mut self,
        duration: Duration,
        direction: i32,
        exclude_top: u32,
        monitor_rect: (i32, i32, u32, u32),
    ) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.notify_tag_switch(duration, direction, exclude_top, monitor_rect);
        }
    }

    fn compositor_set_magnifier(&mut self, enabled: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_magnifier(enabled);
        }
    }

    fn compositor_begin_workspace_swipe(&mut self, rect: (i32, i32, u32, u32)) -> bool {
        self.compositor
            .as_mut()
            .is_some_and(|c| c.begin_workspace_swipe(rect))
    }
    fn compositor_update_workspace_swipe(&mut self, progress: f32, direction: i32) {
        if let Some(c) = self.compositor.as_mut() {
            c.update_workspace_swipe(progress, direction);
        }
        self.request_render();
    }
    fn compositor_end_workspace_swipe(&mut self, commit: bool, animate: bool) {
        if let Some(c) = self.compositor.as_mut() {
            c.end_workspace_swipe(commit, animate);
        }
        self.request_render();
    }
    fn compositor_workspace_swipe_active(&self) -> bool {
        self.compositor
            .as_ref()
            .is_some_and(|c| c.workspace_swipe_active())
    }

    fn compositor_reset_window_reflow(&mut self, window: WindowId) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.reset_window_reflow(window.raw());
        }
    }

    fn compositor_set_layout_preview(&mut self, preview: crate::backend::api::LayoutPreview) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_layout_preview(preview);
        }
    }

    fn compositor_set_pair_palette(&mut self, palette: Option<crate::backend::api::PairPalette>) {
        {
            let mut shared = self.shared.lock_safe();
            shared.pair_palette_active = palette.is_some();
            let active = shared.pair_palette_active || self.compositor_desired.system_ui.is_some();
            let switcher = shared.switcher_active;
            shared.set_system_ui_grab(active, switcher);
            shared.wm_swipe_panel = None;
            let modal = shared.system_ui_grab_active
                || shared.screenshot_grab_active
                || !shared.session_active;
            shared.touch_routes.set_modal(modal);
            let button_modal = !shared.session_active || (modal && !self.state.session_locked);
            shared.button_routes.set_modal(button_modal);
        }
        reconcile_touch_routes(&mut self.state, &self.shared);
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_pair_palette(palette);
        }
        self.request_render();
    }
    fn compositor_set_pair_divider(&mut self, state: Option<crate::backend::api::PairDivider>) {
        self.shared.lock_safe().pair_divider = state;
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_pair_divider(state);
        }
    }
    fn compositor_pair_divider(&self) -> Option<crate::backend::api::PairDivider> {
        self.compositor
            .as_ref()
            .and_then(|c| c.pair_divider_state())
    }

    fn compositor_set_snap_hint(&mut self, hint: Option<crate::backend::api::SnapHint>) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_snap_hint(hint);
        }
    }

    fn compositor_set_snap_preview(&mut self, preview: Option<(f32, f32, f32, f32)>) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_snap_preview(preview);
        }
    }

    fn compositor_clear_snap_preview_immediate(&mut self) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.clear_snap_preview_immediate();
        }
    }

    fn compositor_set_overview_mode(
        &mut self,
        active: bool,
        windows: &[(WindowId, f32, f32, f32, f32, bool, String)],
    ) {
        if let Some(compositor) = self.compositor.as_mut() {
            let entries = windows
                .iter()
                .map(|(window, x, y, width, height, selected, title)| {
                    (
                        window.raw(),
                        *x,
                        *y,
                        *width,
                        *height,
                        *selected,
                        title.clone(),
                    )
                })
                .collect::<Vec<_>>();
            compositor.set_overview_mode(active, &entries);
            self.request_render();
        }
    }

    fn compositor_set_overview_monitor(&mut self, x: i32, y: i32, width: u32, height: u32) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_overview_monitor(x, y, width, height);
            self.request_render();
        }
    }

    fn compositor_set_monitor_identities(&mut self, identities: &[u64]) {
        self.compositor_desired.monitor_identities = identities.to_vec();
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_monitor_identities(identities);
        }
    }

    fn compositor_set_monitors(&mut self, monitors: &[(u32, i32, i32, u32, u32, u32)]) {
        // Taskbars follow the same monitor and tag changes, compositor or not.
        self.state.sync_workspace_monitors(monitors);
        self.compositor_desired.monitors.clear();
        self.compositor_desired.monitors.extend_from_slice(monitors);
        let refresh_rates = self.desired_monitor_refresh_rates();
        let outputs = self.output_ops.enumerate_outputs();
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_monitors(monitors);
            compositor
                .celestial
                .set_astronomy_output_identities(&outputs);
            compositor.apply_per_monitor_refresh_rates(&refresh_rates);
        }
    }

    fn compositor_set_overview_selection(&mut self, window: WindowId) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_overview_selection(window.raw());
            self.request_render();
        }
    }

    fn compositor_set_expose_search(&mut self, search: Option<crate::backend::api::ExposeSearch>) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_expose_search(search);
            self.request_render();
        }
    }

    fn compositor_set_expose_shelf(
        &mut self,
        shelf: Option<std::sync::Arc<crate::backend::compositor_common::expose::shelf::Shelf>>,
    ) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_expose_shelf(shelf);
        }
    }

    fn compositor_set_expose_transfer(
        &mut self,
        cue: Option<crate::backend::compositor_common::expose::TransferCue>,
    ) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_expose_transfer(cue);
            self.request_render();
        }
    }

    fn compositor_set_expose_mode(
        &mut self,
        active: bool,
        windows: Vec<(WindowId, i32, i32, u32, u32, String)>,
    ) {
        self.shared.lock_safe().expose_gestures = active;
        if let Some(compositor) = self.compositor.as_mut() {
            let entries = windows
                .into_iter()
                .map(|(window, x, y, width, height, title)| {
                    (window.raw(), x, y, width, height, title)
                })
                .collect();
            compositor.set_expose_mode(active, entries);
        }
    }

    fn compositor_expose_size(&self) -> Option<(u32, u32)> {
        Some(self.compositor.as_ref()?.screen_size())
    }

    fn compositor_expose_click(&mut self, x: f32, y: f32) -> Option<WindowId> {
        self.compositor
            .as_ref()?
            .expose_click(x, y)
            .map(WindowId::from_raw)
    }

    fn compositor_expose_move(&mut self, dir: ExposeNavDirection) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.expose_move_selection(dir);
        }
    }

    fn compositor_expose_selected(&mut self) -> Option<WindowId> {
        self.compositor
            .as_ref()?
            .expose_selected()
            .map(WindowId::from_raw)
    }

    fn compositor_expose_select(&mut self, win: Option<WindowId>) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.expose_select_id(win.map(|window| window.raw()));
        }
    }
}

impl CompositorWindowEffects for UdevBackend {
    fn compositor_window_covers_point(&self, window: WindowId, x: i32, y: i32) -> bool {
        self.state.window_covers_point(window, x, y)
    }

    fn compositor_set_frame_extents(
        &mut self,
        window: WindowId,
        left: u32,
        right: u32,
        top: u32,
        bottom: u32,
    ) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_frame_extents(window.raw(), left, right, top, bottom);
        }
    }

    fn compositor_set_window_shaped(&mut self, window: WindowId, _shaped: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_bounding_shape(window.raw(), self.state.bounding_shape(window));
        }
    }

    fn compositor_set_window_urgent(&mut self, window: WindowId, urgent: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_window_urgent(window.raw(), urgent);
        }
    }

    fn compositor_set_window_pip(&mut self, window: WindowId, pip: bool) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_window_pip(window.raw(), pip);
        }
    }

    fn compositor_request_window_iconify(&mut self, win: WindowId) -> Result<(), BackendError> {
        let desired = &mut self.compositor_desired;
        if !desired.minimized_windows.contains(&win.raw())
            || desired.iconic_frames.contains_key(&win)
            || !self
                .state
                .x11_surfaces
                .get(&win)
                .is_some_and(|x11| !x11.is_override_redirect() && x11.is_hidden())
        {
            return Ok(());
        }
        desired.pending_iconify.insert(win);
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.request_iconic_snapshot(win.raw());
            self.request_render();
        }
        Ok(())
    }

    fn compositor_cancel_window_iconify(&mut self, win: WindowId) -> Result<(), BackendError> {
        let desired = &mut self.compositor_desired;
        desired.pending_iconify.remove(&win);
        let Some(generation) = desired
            .iconic_frames
            .get(&win)
            .map(MinimizedSnapshot::generation)
        else {
            return Ok(());
        };
        if let Some(surface) = self.state.x11_surfaces.get(&win)
            && !surface
                .set_frame_iconified(false)
                .map_err(|e| BackendError::Other(Box::new(e)))?
        {
            return Err(BackendError::Message(format!(
                "XWayland window {win:?} is not viewable"
            )));
        }
        desired.iconic_frames.remove(&win);
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.release_iconic_snapshot(win.raw(), generation);
            // Newly available capacity permits another capture attempt.
            for waiting in &desired.pending_iconify {
                compositor.request_iconic_snapshot(waiting.raw());
            }
        }
        Ok(())
    }

    fn compositor_set_window_minimized(&mut self, window: WindowId, minimized: bool) {
        self.minimized_capture_attempts.withdraw(window.raw());
        self.compositor_desired
            .set_minimized(window.raw(), minimized);
        if let Some(compositor) = self.compositor.as_mut() {
            if minimized {
                compositor.minimize_window(window.raw());
            } else {
                compositor.restore_window(window.raw());
            }
        }
        self.request_render();
    }

    fn compositor_forget_minimized_window_visual(&mut self, window: WindowId) {
        let window_id = window.raw();
        // Forget the durable command first, so a compositor/KMS recreation
        // cannot replay the client while live resources are being retired.
        self.compositor_desired.retire_window(window_id);
        self.minimized_capture_attempts.withdraw(window_id);
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.forget_minimized_window_visual(window_id);
        }
        // Subsurface/viewport capture has a backend-owned strong texture in
        // addition to WaylandCompositor's WindowState/retained owner.
        self.offscreen_window_textures.remove(&window_id);
        self.scratch_tex_updates
            .retain(|(candidate, ..)| *candidate != window_id);
        self.request_render();
    }

    fn compositor_ensure_minimized_window_visual(&mut self, window: WindowId) {
        self.compositor_desired.ensure_minimized(window.raw());
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.ensure_minimized_window_visual(window.raw());
        }
        self.request_render();
    }

    fn compositor_set_window_dock_geometry(
        &mut self,
        window: WindowId,
        target: Option<CompositorRect>,
    ) {
        let target = target.and_then(CompositorRect::normalized);
        let was_addressable = self
            .compositor_desired
            .dock_targets
            .contains_key(&window.raw());
        if target.is_none() || !was_addressable {
            // Withdrawal cancels a stale wait, while None -> Some is a new
            // capture lease that must be allowed to try immediately.
            self.minimized_capture_attempts.withdraw(window.raw());
        }
        self.compositor_desired
            .set_dock_target(window.raw(), target);
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_window_dock_geometry(window.raw(), target);
        }
        self.request_render();
    }

    fn compositor_set_minimized_preview_edge(&mut self, edge: xbar_core::placement::BarEdge) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_minimized_preview_edge(edge);
        }
    }

    fn compositor_set_dock_group(&mut self, group: Option<crate::backend::api::DockGroupPreview>) {
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.set_dock_group(group);
        }
        self.request_render();
    }

    fn compositor_set_minimized_window_preview(
        &mut self,
        window: Option<WindowId>,
        anchor: Option<CompositorRect>,
    ) {
        if let Some(compositor) = self.compositor.as_mut() {
            let request = window
                .zip(anchor)
                .map(|(window, anchor)| (window.raw(), anchor));
            compositor.set_minimized_window_preview(request);
            self.minimized_capture_attempts
                .windows
                .retain(|window_id, _| compositor.needs_minimized_window_texture(*window_id));
        }
        self.request_render();
    }

    fn compositor_force_full_redraw(&mut self) {
        if let Some(c) = self.compositor.as_mut() {
            c.force_full_redraw();
        }
    }
    fn compositor_set_mouse_position(&mut self, x: f32, y: f32) {
        if let Some(c) = self.compositor.as_mut() {
            c.set_mouse_position(x, y);
        }
    }
    fn compositor_deactivate_edge_glow(&mut self) {
        if let Some(c) = self.compositor.as_mut() {
            c.deactivate_edge_glow();
        }
    }
    fn compositor_unsuppress_edge_glow(&mut self) {
        if let Some(c) = self.compositor.as_mut() {
            c.unsuppress_edge_glow();
        }
    }
    fn compositor_notify_window_move_start(&mut self, window: WindowId) {
        if let Some(c) = self.compositor.as_mut() {
            c.notify_window_move_start(window.raw());
        }
    }
    fn compositor_notify_window_move_delta(&mut self, window: WindowId, dx: f32, dy: f32) {
        if let Some(c) = self.compositor.as_mut() {
            c.notify_window_move_delta(window.raw(), dx, dy);
        }
    }
    fn compositor_notify_window_move_end(&mut self, window: WindowId) {
        if let Some(c) = self.compositor.as_mut() {
            c.notify_window_move_end(window.raw());
        }
    }
    fn compositor_set_dock_position(&mut self, x: f32, y: f32) {
        if let Some(c) = self.compositor.as_mut() {
            c.set_dock_position(x, y);
        }
    }
    fn compositor_set_peek_mode(&mut self, active: bool) {
        if let Some(c) = self.compositor.as_mut() {
            c.set_peek_mode(active);
        }
    }
    fn compositor_set_window_groups(
        &mut self,
        groups: Vec<crate::backend::compositor_common::window_tabs::TabGroup>,
    ) {
        if let Some(c) = self.compositor.as_mut() {
            c.set_window_groups(groups);
        }
    }
    fn compositor_zoom_to_fit(&mut self, window: Option<WindowId>) {
        if let Some(c) = self.compositor.as_mut() {
            c.zoom_to_fit(window.map(|win| win.raw()));
        }
    }
}

impl CompositorAnnotation for UdevBackend {
    fn compositor_set_colorblind_mode(&mut self, mode: &str) {
        if let Some(c) = self.compositor.as_mut() {
            c.set_colorblind_mode(mode);
        }
    }
    fn compositor_set_annotation_mode(&mut self, active: bool) {
        if let Some(c) = self.compositor.as_mut() {
            c.set_annotation_mode(active);
        }
    }
    fn compositor_set_annotation_color(&mut self, rgba: [f32; 4]) {
        if let Some(c) = self.compositor.as_mut() {
            c.set_annotation_color(rgba[0], rgba[1], rgba[2], rgba[3]);
        }
    }
    fn compositor_set_annotation_line_width(&mut self, width: f32) {
        if let Some(c) = self.compositor.as_mut() {
            c.set_annotation_line_width(width);
        }
    }
    fn compositor_annotation_add_point(&mut self, x: f32, y: f32) {
        if let Some(c) = self.compositor.as_mut() {
            c.annotation_add_point(x, y);
        }
    }
    fn compositor_annotation_begin_stroke(&mut self) {
        if let Some(c) = self.compositor.as_mut() {
            c.annotation_new_stroke();
        }
    }
    fn compositor_annotation_add_quad(
        &mut self,
        quad: crate::backend::compositor_common::annotation_overlay::AnnotationQuad,
    ) {
        if let Some(c) = self.compositor.as_mut() {
            c.annotation_add_quad(quad);
        }
    }
    fn compositor_annotation_add_text(
        &mut self,
        label: crate::backend::compositor_common::annotation_overlay::AnnotationLabel,
    ) {
        if let Some(c) = self.compositor.as_mut() {
            c.annotation_add_text(label);
        }
    }
    fn compositor_set_screenshot_toolbar(
        &mut self,
        toolbar: Option<crate::backend::compositor_common::screenshot_toolbar::ScreenshotToolbar>,
    ) {
        // Rectangles, icons and flags only — the window manager keeps the hit
        // test, so nothing here can resolve to the wrong tool.
        if let Some(c) = self.compositor.as_mut() {
            c.set_screenshot_toolbar(toolbar);
        }
    }
}

impl DisplayControl for UdevBackend {
    fn supports_output_layout(&self) -> bool {
        self.kms.is_some() && self.compositor.is_some()
    }

    fn apply_output_layout(
        &mut self,
        layout: &[OutputPlacement],
    ) -> Result<crate::backend::api::OutputLayoutRefresh, BackendError> {
        if !self.supports_output_layout()
            || self.state.any_output_locked()
            || !self.shared.lock_safe().session_active
        {
            return Err(BackendError::Unsupported(
                "display layout requires an active unlocked KMS session",
            ));
        }
        if !self.state.pending_output_acks.is_empty() {
            return Err(BackendError::Message(
                "A display change is pending. Retry after it finishes.".into(),
            ));
        }
        let changes = position_changes(layout, &OutputPlacement::active(self.output_ops()))?;
        if !changes.is_empty() {
            self.apply_output_configuration(changes)?;
        }
        // Each OutputChanged needs the original work area for migration.
        Ok(crate::backend::api::OutputLayoutRefresh::ViaOutputEvents)
    }

    fn query_vrr_capabilities(
        &self,
        output: OutputId,
    ) -> Option<crate::backend::api::VrrCapabilities> {
        let kms = self.kms.as_ref()?;
        let index = self.kms_output_index(output)?;
        kms.borrow().query_vrr_for_output(index, &self.state)
    }
    fn query_kms_color_pipeline_caps(
        &self,
        output: OutputId,
    ) -> Option<crate::backend::api::KmsColorPipelineCaps> {
        let kms = self.kms.as_ref()?;
        let index = self.kms_output_index(output)?;
        kms.borrow_mut().query_color_pipeline_caps_for_output(index)
    }
    fn set_vrr_mode(
        &mut self,
        output: OutputId,
        mode: crate::backend::api::VrrMode,
    ) -> Result<(), BackendError> {
        if !self.kms_session_active() {
            return Err(BackendError::Unsupported("KMS session is suspended"));
        }
        let kms = self
            .kms
            .as_ref()
            .ok_or(BackendError::Unsupported("no KMS"))?;
        let index = self
            .kms_output_index(output)
            .ok_or(BackendError::NotFound("output not found"))?;
        kms.borrow_mut()
            .set_vrr_for_output(index, mode)
            .map_err(BackendError::Message)?;
        // Wake a static desktop too. A busy head will coalesce this change
        // and run its policy after the pending flip.
        self.request_render();
        Ok(())
    }
    /// Ask for (or drop) HDR signalling on one output.
    ///
    /// This latches *intent*. The actual `Colorspace`/`HDR_OUTPUT_METADATA`
    /// commit is made — and unmade — by the per-frame reconciliation in
    /// `refresh_color_pipeline_offload`, because every precondition can change
    /// without a modeset: a toast, a session lock, a gamma-control client, a
    /// route change, an unimportable cursor tree. Signalling PQ/BT.2020 over a
    /// frame the compositor encoded as sRGB is a whole-screen colorimetric
    /// error, so it is a control loop rather than a one-shot.
    ///
    /// An enable is refused up front when the refusal is one the user can do
    /// something about — an incapable panel, an off switch — so the command
    /// answers with the reason instead of silently latching an intent that
    /// will never be honored. Refusals that are merely *momentary* (a toast on
    /// screen right now) do not fail the request: the latch outlives them.
    fn set_hdr_metadata(&mut self, output: OutputId, enabled: bool) -> Result<(), BackendError> {
        let kms = self
            .kms
            .clone()
            .ok_or(BackendError::Unsupported("no KMS"))?;
        let index = self
            .kms_output_index(output)
            .ok_or(BackendError::NotFound("output not found"))?;

        if enabled {
            let (linear_tail_safe, scene_linear_active) = self.hdr_gate_frame_evidence();
            if let Some(refusal) = kms.borrow().hdr_enable_command_refusal_for_output(
                index,
                &self.state,
                linear_tail_safe,
                scene_linear_active,
            ) && kms::hdr_enable_refusal_is_permanent(refusal)
            {
                return Err(BackendError::Message(refusal.enable_command_message()));
            }
        }
        kms.borrow_mut().set_hdr_requested(index, enabled);

        if let Some(compositor) = self.compositor.as_mut() {
            compositor.force_full_redraw();
        }
        self.state.needs_redraw = true;
        kms.borrow_mut().request_render();
        self.request_flush();
        Ok(())
    }
}

impl RenderScheduler for UdevBackend {
    fn request_pointer_motion_render(&mut self) {
        if self.drag.is_some() {
            self.request_render();
        } else {
            self.cursor_motion = true;
            self.request_flush();
        }
    }

    fn request_render(&mut self) {
        self.state.needs_redraw = true;
        if let Some(kms) = &self.kms {
            kms.borrow_mut().request_render();
        }
        self.request_flush();
    }
    fn has_compositor(&self) -> bool {
        self.compositor.is_some()
    }
    fn compositor_needs_render(&self) -> bool {
        self.state.needs_redraw || self.compositor.as_ref().is_some_and(|c| c.needs_render())
    }
}

impl Backend for UdevBackend {
    fn native_wayland_owner_supported(&self) -> bool {
        self.socket_name.is_some()
    }

    fn native_wayland_owner_tick(
        &mut self,
        location: &dyn Fn(&dyn Backend, WindowId) -> Option<companion_protocol::OwnerLocation>,
    ) {
        use crate::backend::compositor_common::companion_desktop::{self, wayland_owner};
        for command in wayland_owner::commands() {
            match command {
                wayland_owner::Command::Expect(expectation) => {
                    super::owner_location::expect(&mut self.state, expectation);
                }
                wayland_owner::Command::Locate {
                    connection,
                    request_id,
                    binding_id,
                } => {
                    let result = if companion_desktop::owner_location_allowed() {
                        super::owner_location::location_window(&self.state, &binding_id)
                            .and_then(|window| location(self, window))
                    } else {
                        None
                    };
                    wayland_owner::located(connection, request_id, binding_id, result);
                }
            }
        }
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
        Some(self.state.offer_clipboard_with_receipt(offer))
    }

    fn set_clipboard_png(&mut self, png: &[u8]) -> bool {
        self.state.offer_clipboard_png(png.to_vec())
    }

    fn drain_clipboard(&mut self) -> Vec<crate::backend::clipboard_offer::CapturedClipboard> {
        self.state.drain_clipboard_captured()
    }

    fn idle_millis(&mut self) -> Option<u64> {
        // This compositor owns the input pipeline, so the clock is its own
        // rather than an extension's.
        Some(self.state.last_input.elapsed().as_millis() as u64)
    }

    fn idle_inhibited_by_client(&self) -> bool {
        self.state.idle_inhibited_by_visible_surface()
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

    fn check_existing_wm(&self) -> Result<(), BackendError> {
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    crate::backend::wayland::properties::delegate_desktop_properties!(as_mut);

    fn on_focused_client_changed(&mut self, win: Option<WindowId>) -> Result<(), BackendError> {
        match win {
            Some(w) => self.window_ops.set_input_focus(w)?,
            None => self.window_ops.set_input_focus_root()?,
        }

        self.state.set_active_toplevel(win);
        self.state.needs_redraw = true;
        self.request_flush();
        Ok(())
    }

    fn begin_move(&mut self, win: WindowId) -> Result<(), BackendError> {
        let geom = self.window_ops.get_geometry(win)?;
        let (rx, ry) = self.input_ops.get_pointer_position()?;
        let _ = self.input_ops.set_cursor(StdCursorKind::Hand);
        let _ = self.input_ops.grab_pointer(0, None)?;
        self.drag = Some(UdevDragState {
            win,
            start_geom: geom,
            start_root_x: rx,
            start_root_y: ry,
            action: UdevDragAction::Move,
        });
        self.state.needs_redraw = true;
        self.request_flush();
        Ok(())
    }

    fn begin_resize(&mut self, win: WindowId, edge: ResizeEdge) -> Result<(), BackendError> {
        let geom = self.window_ops.get_geometry(win)?;
        let (rx, ry) = self.input_ops.get_pointer_position()?;
        let cursor_kind = match edge {
            ResizeEdge::Top | ResizeEdge::Bottom => StdCursorKind::VDoubleArrow,
            ResizeEdge::Left | ResizeEdge::Right => StdCursorKind::HDoubleArrow,
            ResizeEdge::TopLeft => StdCursorKind::TopLeftCorner,
            ResizeEdge::TopRight => StdCursorKind::TopRightCorner,
            ResizeEdge::BottomLeft => StdCursorKind::BottomLeftCorner,
            ResizeEdge::BottomRight => StdCursorKind::BottomRightCorner,
        };
        let _ = self.input_ops.set_cursor(cursor_kind);
        let _ = self.input_ops.grab_pointer(0, None)?;
        self.drag = Some(UdevDragState {
            win,
            start_geom: geom,
            start_root_x: rx,
            start_root_y: ry,
            action: UdevDragAction::Resize(edge),
        });
        self.state.needs_redraw = true;
        self.request_flush();
        Ok(())
    }

    fn begin_track(
        &mut self,
        win: WindowId,
        intent: crate::backend::api::InteractionAction,
    ) -> Result<bool, BackendError> {
        let geom = self.window_ops.get_geometry(win)?;
        let (rx, ry) = self.input_ops.get_pointer_position()?;
        let cursor_kind = match intent {
            crate::backend::api::InteractionAction::Resize(edge) => match edge {
                ResizeEdge::Top | ResizeEdge::Bottom => StdCursorKind::VDoubleArrow,
                ResizeEdge::Left | ResizeEdge::Right => StdCursorKind::HDoubleArrow,
                ResizeEdge::TopLeft => StdCursorKind::TopLeftCorner,
                ResizeEdge::TopRight => StdCursorKind::TopRightCorner,
                ResizeEdge::BottomLeft => StdCursorKind::BottomLeftCorner,
                ResizeEdge::BottomRight => StdCursorKind::BottomRightCorner,
            },
            _ => StdCursorKind::Hand,
        };
        let _ = self.input_ops.set_cursor(cursor_kind);
        let _ = self.input_ops.grab_pointer(0, None)?;
        self.drag = Some(UdevDragState {
            win,
            start_geom: geom,
            start_root_x: rx,
            start_root_y: ry,
            action: UdevDragAction::Track,
        });
        self.state.needs_redraw = true;
        self.request_flush();
        Ok(true)
    }

    fn handle_motion(&mut self, x: f64, y: f64, _time: u32) -> Result<bool, BackendError> {
        let Some(state) = self.drag else {
            return Ok(false);
        };

        let dx = (x - state.start_root_x) as i32;
        let dy = (y - state.start_root_y) as i32;

        match state.action {
            UdevDragAction::Move => {
                let new_x = state.start_geom.x + dx;
                let new_y = state.start_geom.y + dy;
                self.window_ops.set_position(state.win, new_x, new_y)?;
            }
            UdevDragAction::Resize(edge) => {
                let mut new_x = state.start_geom.x;
                let mut new_y = state.start_geom.y;
                let mut new_w = state.start_geom.w as i32;
                let mut new_h = state.start_geom.h as i32;

                match edge {
                    ResizeEdge::Top => {
                        new_y = state.start_geom.y + dy;
                        new_h = state.start_geom.h as i32 - dy;
                    }
                    ResizeEdge::Bottom => {
                        new_h = state.start_geom.h as i32 + dy;
                    }
                    ResizeEdge::Left => {
                        new_x = state.start_geom.x + dx;
                        new_w = state.start_geom.w as i32 - dx;
                    }
                    ResizeEdge::Right => {
                        new_w = state.start_geom.w as i32 + dx;
                    }
                    ResizeEdge::TopLeft => {
                        new_x = state.start_geom.x + dx;
                        new_w = state.start_geom.w as i32 - dx;
                        new_y = state.start_geom.y + dy;
                        new_h = state.start_geom.h as i32 - dy;
                    }
                    ResizeEdge::TopRight => {
                        new_w = state.start_geom.w as i32 + dx;
                        new_y = state.start_geom.y + dy;
                        new_h = state.start_geom.h as i32 - dy;
                    }
                    ResizeEdge::BottomLeft => {
                        new_x = state.start_geom.x + dx;
                        new_w = state.start_geom.w as i32 - dx;
                        new_h = state.start_geom.h as i32 + dy;
                    }
                    ResizeEdge::BottomRight => {
                        new_w = state.start_geom.w as i32 + dx;
                        new_h = state.start_geom.h as i32 + dy;
                    }
                }

                // Keep the window in a valid state.
                new_w = new_w.max(1);
                new_h = new_h.max(1);

                self.window_ops.configure(
                    state.win,
                    new_x,
                    new_y,
                    new_w as u32,
                    new_h as u32,
                    state.start_geom.border,
                )?;
            }
            // 追踪模式:窗口不动,Jwm 拿根坐标决定何时升级/如何预览。
            UdevDragAction::Track => {}
        }

        Ok(true)
    }

    fn handle_button_release(&mut self, _time: u32) -> Result<bool, BackendError> {
        if self.drag.is_some() {
            self.drag = None;
            let _ = self.input_ops.ungrab_pointer();
            let _ = self.input_ops.set_cursor(StdCursorKind::LeftPtr);
            self.state.needs_redraw = true;
            self.request_flush();
            return Ok(true);
        }
        Ok(false)
    }

    fn interaction_geometry(&self) -> Option<(WindowId, i32, i32, u32, u32)> {
        let drag = self.drag?;
        if matches!(drag.action, UdevDragAction::Track) {
            return None;
        }
        let g = self.window_ops.get_geometry(drag.win).ok()?;
        (g.w > 0 && g.h > 0).then_some((drag.win, g.x, g.y, g.w, g.h))
    }

    fn interaction_action(&self) -> Option<crate::backend::api::InteractionAction> {
        self.drag.map(|s| match s.action {
            UdevDragAction::Move => crate::backend::api::InteractionAction::Move,
            UdevDragAction::Resize(edge) => crate::backend::api::InteractionAction::Resize(edge),
            UdevDragAction::Track => crate::backend::api::InteractionAction::Track,
        })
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
        &mut self.state.native_colors
    }

    fn has_partial_damage(&self) -> bool {
        self.compositor
            .as_ref()
            .map_or(false, |c| c.partial_damage_enabled())
    }

    fn set_partial_damage(&mut self, enabled: bool) -> Result<bool, BackendError> {
        match self.compositor.as_mut() {
            Some(c) => {
                c.set_partial_damage(enabled);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn set_compositor_enabled(&mut self, enabled: bool) -> Result<bool, BackendError> {
        if enabled && self.compositor.is_none() {
            let created = if let Some(kms) = &self.kms {
                let mut kms_ref = kms.borrow_mut();
                let (w, h) = kms_ref.total_screen_size();
                let hdr_10bit = kms_ref.supports_10bit();
                match kms_ref
                    .with_renderer(|gl| unsafe { WaylandCompositor::new(gl, w, h, hdr_10bit) })
                {
                    Ok(Ok(compositor)) => Some(compositor),
                    Ok(Err(e)) => {
                        log::error!("Failed to create wayland compositor: {}", e);
                        None
                    }
                    Err(e) => {
                        log::error!("Failed to access GL context: {:?}", e);
                        None
                    }
                }
            } else {
                None
            };
            if let Some(compositor) = created {
                self.install_compositor(compositor);
                Ok(true)
            } else {
                Ok(false)
            }
        } else if !enabled && self.compositor.is_none() {
            // A deliberate disable cancels a failed reconstruction, but does
            // not discard a lock snapshot or its fail-closed KMS shield.
            Ok(std::mem::take(
                &mut self.compositor_desired.restore_after_reinit,
            ))
        } else if !enabled && self.compositor.is_some() {
            // A runtime toggle leaves KMS and its EGL context alive. Acquire
            // that exact context before mutating any owner; if acquisition
            // fails, keep the compositor intact so a later retry can release
            // its raw names instead of losing the only ownership record.
            let Some(kms) = self.kms.clone() else {
                return Err(BackendError::Message(
                    "cannot disable Wayland compositor without its KMS renderer".into(),
                ));
            };
            let (output_texture, output_generation) = self
                .compositor
                .as_ref()
                .map(|compositor| {
                    (
                        compositor.output_texture_id(),
                        compositor.output_texture_generation(),
                    )
                })
                .expect("compositor presence was checked");
            let mut kms_ref = kms.borrow_mut();
            kms_ref.with_renderer(|_| ()).map_err(|error| {
                BackendError::Message(format!(
                    "failed to acquire the KMS GL context for compositor teardown preflight: {error}"
                ))
            })?;
            self.remap_iconic_frames()?;
            if let Err(error) = kms_ref.disable_color_pipeline(self.state.color_manager.as_ref()) {
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.force_full_redraw();
                }
                self.state.needs_redraw = true;
                return Err(BackendError::Message(format!(
                    "cannot disable Wayland compositor while KMS color properties remain active: {error}"
                )));
            }
            let renderer_owns_output = kms_ref
                .compositor_output_texture_is_renderer_owned(output_texture, output_generation);
            let output_ownership = if renderer_owns_output {
                CompositorOutputTextureOwnership::SmithayRenderer
            } else {
                CompositorOutputTextureOwnership::RawCompositor
            };
            let release_result = {
                let compositor = self
                    .compositor
                    .as_mut()
                    .expect("compositor presence was checked");
                kms_ref.with_renderer(|gl| unsafe {
                    compositor.release_gpu_resources(gl, output_ownership)
                })
            };
            let released = match release_result {
                Ok(released) => released,
                Err(error) => {
                    if let Some(compositor) = self.compositor.as_mut() {
                        compositor.force_full_redraw();
                    }
                    self.state.needs_redraw = true;
                    return Err(BackendError::Message(format!(
                        "failed to acquire the KMS GL context for compositor teardown: {error}"
                    )));
                }
            };
            if renderer_owns_output
                && !kms_ref.retire_compositor_output_texture(output_texture, output_generation)
            {
                // The ownership decision and retirement happen under one
                // exclusive KMS borrow; disagreement would mean the raw name
                // was neither deleted nor retained by a live Smithay owner.
                log::error!(
                    "[udev] compositor output texture ownership changed during runtime teardown"
                );
                debug_assert!(false, "renderer-owned compositor texture was not retired");
            }
            drop(kms_ref);
            debug_assert!(
                released,
                "live compositor GPU resources were already released"
            );
            self.compositor = None;
            self.compositor_desired.restore_after_reinit = false;
            self.publish_toast_hit_rects();
            self.minimized_capture_attempts.clear();
            self.scratch_tex_updates.clear();
            self.offscreen_window_textures.clear();
            // Force a KMS frame immediately so the compositor's last wallpaper
            // framebuffer is replaced by the non-composited black background.
            RenderScheduler::request_render(self);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn compositor_set_terminal_slide_clip(
        &mut self,
        clip: Option<(WindowId, crate::core::types::Rect)>,
    ) {
        if let Some(compositor) = &mut self.compositor {
            compositor.set_terminal_slide_clip(clip.map(|(window, rect)| (window.raw(), rect)));
        }
    }

    fn compositor_render_frame(
        &mut self,
        scene: &[(u64, i32, i32, u32, u32)],
        focused_window: Option<u64>,
    ) -> Result<bool, BackendError> {
        // Evict compositor state for windows whose client surface was destroyed.
        // Do this even while compositing/KMS is disabled: otherwise a dead id
        // can survive in desired state and be replayed into a later compositor.
        self.retire_queued_compositor_dead_windows();

        if self.compositor.is_none() || self.kms.is_none() {
            return Ok(false);
        }
        self.minimized_capture_frame = self.minimized_capture_frame.saturating_add(1);
        let minimized_capture_frame = self.minimized_capture_frame;
        let x11_snapshot = self
            .state
            .x11_feedback
            .as_mut()
            .and_then(XWaylandFeedback::begin_desktop);

        // Capture callbacks only from a real current import. The owned candidate
        // discards on every failed/unproven path; this function never dispatches
        // client commits between import, compositor sampling and receipt binding.
        let mut deferred = self.deferred_fbo_presentation.take();
        let deferred_commit = deferred.as_ref().map(|prepared| {
            let candidate = prepared.candidate();
            (candidate.window, candidate.token)
        });
        let mut parked = None;
        let mut fbo_candidate = self.kms.as_ref().and_then(|kms| {
            let screen_size = self.compositor.as_ref()?.screen_size();
            let mut kms = kms.borrow_mut();
            // One exact receipt per draw. Rotate among pending samples so a
            // repeatedly committing client does not always get first choice.
            // KMS may discard unselected feedback; clients can request a
            // fresh sample on a later commit.
            let start = self
                .last_fbo_presentation_window
                .and_then(|last| scene.iter().position(|placement| placement.0 == last))
                .map_or(0, |index| index + 1);
            scene[start..]
                .iter()
                .chain(&scene[..start])
                .find_map(|placement| {
                    let &(window, x, y, width, height) = placement;
                    let rect = (x, y, width, height);
                    let retrying = deferred
                        .as_ref()
                        .is_some_and(|prepared| prepared.candidate().window == window);
                    if !retrying && !fbo_presentation::has_pending_feedback(&self.state, window) {
                        return None;
                    }
                    let output = kms.fbo_presentation_output(&self.state, rect, screen_size);
                    let blocked = match output {
                        Some(route) => !kms.presentation_output_ready(route),
                        None => kms.presentation_scene_is_dark(&self.state, rect),
                    };
                    if blocked {
                        if retrying {
                            parked = deferred
                                .take()
                                .and_then(|prepared| prepared.park(&self.state, rect, output));
                        }
                        return None;
                    }
                    let placement = std::slice::from_ref(placement);
                    kms.with_gles_renderer(|renderer| {
                        let prior = if retrying { deferred.take() } else { None };
                        prior
                            .and_then(|candidate| {
                                candidate.resume(&self.state, renderer, placement)
                            })
                            .or_else(|| fbo_presentation::prepare(&self.state, renderer, placement))
                    })
                    .map(|prepared| (prepared, output))
                })
        });
        if let Some((prepared, _)) = &fbo_candidate {
            self.last_fbo_presentation_window = Some(prepared.candidate().window);
        }
        self.deferred_fbo_presentation = parked;
        if let Some(kms) = &self.kms {
            kms.borrow_mut().set_fbo_presentation(None);
        }

        // Phase 1: Import surface textures into GL cache (borrow kms only, no compositor borrow).
        // Reuse a persistent scratch buffer (taken out so we can freely borrow
        // other self fields below) instead of allocating one each frame.
        let mut tex_updates = std::mem::take(&mut self.scratch_tex_updates);
        tex_updates.clear();
        let mut texture_scene = std::mem::take(&mut self.scratch_texture_scene);
        texture_scene.clear();
        texture_scene.extend_from_slice(scene);
        // A minimized client is absent from JWM's drawable scene. After an
        // initial compositor create/recreate there is therefore no ordinary
        // path that could repopulate its retained Dock texture. Import only
        // compositor-confirmed pending ids, and keep them out of full_scene so
        // their live surfaces are never drawn at the hidden geometry.
        if let Some(compositor) = self
            .compositor
            .as_ref()
            .filter(|compositor| compositor.has_pending_minimized_window_textures())
        {
            for &window_id in &self.compositor_desired.minimized_windows {
                if !compositor.needs_minimized_window_texture(window_id)
                    || texture_scene.iter().any(|(id, ..)| *id == window_id)
                {
                    continue;
                }
                let win = WindowId::from_raw(window_id);
                if let Some(geometry) = self.state.window_geometry.get(&win).copied()
                    && geometry.w > 0
                    && geometry.h > 0
                {
                    texture_scene.push((window_id, geometry.x, geometry.y, geometry.w, geometry.h));
                }
            }
        }
        // Taken out so the per-window loop can borrow it mutably while `self.kms`
        // is also borrowed; restored at the end of Phase 1.
        let mut offscreen = std::mem::take(&mut self.offscreen_window_textures);
        let mut flush_after_resize_configure = false;
        // Rate-limit diagnostic logging: log at most once per second.
        static LAST_CRF_LOG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let crf_now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // Per-window texture diagnostics are useful when debugging a client,
        // but walking every surface and formatting its state once per second
        // is unnecessary work in normal sessions.
        let crf_log_this = log::log_enabled!(log::Level::Debug) && !scene.is_empty() && {
            let prev = LAST_CRF_LOG.load(std::sync::atomic::Ordering::Relaxed);
            if crf_now_secs > prev {
                LAST_CRF_LOG.store(crf_now_secs, std::sync::atomic::Ordering::Relaxed);
                true
            } else {
                false
            }
        };

        if let Some(kms) = &self.kms {
            let mut kms_ref = kms.borrow_mut();
            for &(win_id, _, _, w, h) in &texture_scene {
                let win = crate::backend::common_define::WindowId::from_raw(win_id);
                let hidden_minimized_capture =
                    !scene.iter().any(|(live_id, _, _, _, _)| *live_id == win_id)
                        && self.compositor_desired.minimized_windows.contains(&win_id)
                        && self.compositor.as_ref().is_some_and(|compositor| {
                            compositor.needs_minimized_window_texture(win_id)
                        });
                let surface_commit_epoch = hidden_minimized_capture
                    .then(|| self.state.surface_commit_epoch(win))
                    .flatten();
                if hidden_minimized_capture
                    && !self.minimized_capture_attempts.begin_attempt(
                        win_id,
                        surface_commit_epoch,
                        minimized_capture_frame,
                    )
                {
                    continue;
                }
                let surface_opt = self.state.surface_for_window(win);
                if crf_log_this {
                    let is_x11 = self.state.x11_surfaces.contains_key(&win);
                    let class = self
                        .state
                        .window_app_id
                        .get(&win)
                        .map(|s| s.as_str())
                        .unwrap_or("");
                    let children = surface_opt
                        .as_ref()
                        .map(|s| get_children(s).len())
                        .unwrap_or(0);
                    log::debug!(
                        "[crf] win={win_id:#x} class={class:?} x11={is_x11} surface={} subsurfaces={children} size={w}x{h}",
                        surface_opt.is_some()
                    );
                }
                if let Some(surface) = surface_opt {
                    if hidden_minimized_capture && !surface_tree_has_committed_buffer(&surface) {
                        self.minimized_capture_attempts.finish_attempt(
                            win_id,
                            minimized_capture_frame,
                            MinimizedCaptureAttemptResult::AwaitSurfaceCommit,
                        );
                        continue;
                    }
                    let has_viewport_state = with_states(&surface, |states| {
                        let mut cached = states.cached_state.get::<ViewportCachedState>();
                        let current = cached.current();
                        current.src.is_some() || current.dst.is_some()
                    });
                    // Electron/CEF clients (e.g. feishu) render their content into
                    // wl_subsurfaces while the root toplevel surface carries no
                    // buffer. Reading only the root surface therefore yields a
                    // transparent window. When subsurfaces are present, composite
                    // the whole surface tree into a single per-window offscreen
                    // texture so all existing per-window effects keep working.
                    //
                    // Clients that use wp_viewport (notably iced/wgpu) also need
                    // this path: the raw texture fast path bypasses Smithay's
                    // viewport/fractional-scale handling and can leave the
                    // visible content stale even though buffers keep committing.
                    // XWayland frame pixmaps include undefined or old pixels
                    // outside the client contour. Preserve transparent holes
                    // in the same offscreen pass used for surface trees.
                    let shape = self.state.bounding_shape(win).cloned();
                    if !get_children(&surface).is_empty() || has_viewport_state || shape.is_some() {
                        let (gx, gy, cw, ch) = with_states(&surface, |states| {
                            let mut cached = states.cached_state.get::<SurfaceCachedState>();
                            match cached.current().geometry {
                                Some(r) if r.size.w > 0 && r.size.h > 0 => {
                                    (r.loc.x, r.loc.y, r.size.w, r.size.h)
                                }
                                _ => (0, 0, w as i32, h as i32),
                            }
                        });
                        let committed_w = cw.max(1) as u32;
                        let committed_h = ch.max(1) as u32;
                        let wait_for_configured_size = has_viewport_state
                            && viewport_resize_pending(
                                (committed_w, committed_h),
                                self.state.window_geometry.get(&win),
                            );
                        if wait_for_configured_size {
                            self.state.enforce_toplevel_configure_size(win, &surface);
                            self.state.needs_redraw = true;
                            flush_after_resize_configure = true;
                            if crf_log_this {
                                log::debug!(
                                    "[crf] win={win_id:#x} viewport awaiting configured size, committed={}x{} visual={}x{}",
                                    committed_w,
                                    committed_h,
                                    w,
                                    h
                                );
                            }
                            if hidden_minimized_capture {
                                self.minimized_capture_attempts.finish_attempt(
                                    win_id,
                                    minimized_capture_frame,
                                    MinimizedCaptureAttemptResult::AwaitSurfaceCommit,
                                );
                                continue;
                            }
                            // Keep importing live committed buffers while the
                            // client catches up. The compositor fits them to
                            // the animated rectangle; freezing the old texture
                            // here stalls terminal text and subsurface clients
                            // throughout rapid focus/layout changes.
                        }
                        let (target_w, target_h) = (cw.max(1), ch.max(1));
                        let crop = Rectangle::new((gx, gy).into(), (target_w, target_h).into());
                        let composited = kms_ref.with_gles_renderer(|renderer| {
                            surface_texture::render_tree(
                                renderer,
                                &mut offscreen,
                                win_id,
                                &surface,
                                shape.as_ref(),
                                crop,
                            )
                        });
                        if let Some(texture) = composited {
                            if crf_log_this {
                                log::debug!(
                                    "[crf] win={win_id:#x} composited surface tree -> tex={} {target_w}x{target_h}",
                                    texture.tex_id()
                                );
                            }
                            let has_alpha =
                                shape.is_some() || !surface_declares_opaque_rect(&surface, crop);
                            // render_output flips Y in its projection, so the
                            // offscreen is stored top-to-bottom => y_inverted=false.
                            // Content is already cropped to geometry => full UV.
                            tex_updates.push((
                                win_id,
                                texture,
                                target_w as u32,
                                target_h as u32,
                                has_alpha,
                                false,
                                [0.0, 0.0, 1.0, 1.0],
                            ));
                            if hidden_minimized_capture {
                                self.minimized_capture_attempts.finish_attempt(
                                    win_id,
                                    minimized_capture_frame,
                                    MinimizedCaptureAttemptResult::Success,
                                );
                            }
                        } else if hidden_minimized_capture {
                            self.minimized_capture_attempts.finish_attempt(
                                win_id,
                                minimized_capture_frame,
                                MinimizedCaptureAttemptResult::TransientFailure,
                            );
                        }
                        continue;
                    }
                    let tid = kms_ref.with_gles_renderer(|renderer| {
                        let import_result = import_surface_tree(renderer, &surface);
                        let ctx_id = renderer.context_id();
                        let tex = with_states(&surface, |states| {
                            let rsd = states.data_map.get::<RendererSurfaceStateUserData>();
                            // Single lock per surface: derive both the texture
                            // info (hot path) and the rate-limited buffer-type
                            // diagnostic from the same guard so the logging gate
                            // never takes a second lock on the same surface.
                            let (tex_info, log_buf) = match rsd {
                                Some(d) => {
                                    let locked = d.lock_safe();
                                    let tex_info =
                                        locked.texture::<GlesTexture>(ctx_id).map(|t| {
                                            let has_alpha = locked
                                                .buffer()
                                                .and_then(|b| buffer_has_alpha(&**b))
                                                .unwrap_or(true);
                                            let tex_size = t.size();
                                            (
                                                t.clone(), t.is_y_inverted(), has_alpha, tex_size,
                                                locked.buffer_scale(),
                                            )
                                        });
                                    let log_buf = if crf_log_this {
                                        let buf = locked.buffer();
                                        let has_buf = buf.is_some();
                                        let type_str = buf
                                            .and_then(|b| buffer_type(&**b))
                                            .map(|t| match t {
                                                BufferType::Shm => "shm",
                                                BufferType::Dma => "dma",
                                                BufferType::Egl => "egl",
                                                BufferType::SinglePixel => "single",
                                                _ => "other",
                                            })
                                            .unwrap_or("unknown");
                                        Some((has_buf, type_str))
                                    } else {
                                        None
                                    };
                                    (tex_info, log_buf)
                                }
                                None => (None, crf_log_this.then_some((false, "no_rsd"))),
                            };
                            if crf_log_this {
                                let (has_buf, buf_type_str) = log_buf.unwrap_or((false, "no_rsd"));
                                log::debug!("[crf] win={win_id:#x} import_ok={} has_buf={has_buf} buf={buf_type_str} tex={:?} y_inv={:?} alpha={:?}",
                                    import_result.is_ok(),
                                    tex_info.as_ref().map(|(texture, ..)| texture.tex_id()),
                                    tex_info.as_ref().map(|(_, yi, ..)| *yi),
                                    tex_info.as_ref().map(|(_, _, alpha, ..)| *alpha));
                            }
                            tex_info
                        });
                        tex
                    });
                    if let Some((texture, y_inverted, has_alpha, tex_size, buffer_scale)) = tid {
                        // Compute content UV sub-rect from xdg geometry offset and texture size
                        let geo_offset = with_states(&surface, |states| {
                            let mut cached = states.cached_state.get::<SurfaceCachedState>();
                            cached
                                .current()
                                .geometry
                                .map(|r| (r.loc.x, r.loc.y))
                                .unwrap_or((0, 0))
                        });
                        let tex_w = tex_size.w as f32;
                        let tex_h = tex_size.h as f32;
                        // xdg geometry and the window quad describe surface
                        // units. Convert them to the attachment's texel units
                        // before cropping a high-DPI native buffer.
                        let buffer_scale = buffer_scale.max(1) as f32;
                        let content_uv = if tex_w > 0.0 && tex_h > 0.0 {
                            let u = geo_offset.0 as f32 * buffer_scale / tex_w;
                            let v = geo_offset.1 as f32 * buffer_scale / tex_h;
                            let uw = w as f32 * buffer_scale / tex_w;
                            let uh = h as f32 * buffer_scale / tex_h;
                            [u, v, uw.min(1.0 - u), uh.min(1.0 - v)]
                        } else {
                            [0.0, 0.0, 1.0, 1.0]
                        };
                        let opaque_target = Rectangle::<i32, Logical>::new(
                            geo_offset.into(),
                            (w.max(1) as i32, h.max(1) as i32).into(),
                        );
                        let has_alpha =
                            has_alpha && !surface_declares_opaque_rect(&surface, opaque_target);
                        if crf_log_this {
                            log::debug!(
                                "[crf] win={win_id:#x} tex_size={}x{} scene={}x{} uv={:?} effective_alpha={has_alpha}",
                                tex_size.w,
                                tex_size.h,
                                w,
                                h,
                                content_uv
                            );
                        }
                        // A restored rectangular shape (or removed viewport /
                        // subsurface) can switch back to the direct import.
                        // The compositor owns the previous texture until the
                        // new import is installed below.
                        offscreen.remove(&win_id);
                        tex_updates.push((
                            win_id,
                            texture,
                            tex_size.w.max(1) as u32,
                            tex_size.h.max(1) as u32,
                            has_alpha,
                            y_inverted,
                            content_uv,
                        ));
                        if hidden_minimized_capture {
                            self.minimized_capture_attempts.finish_attempt(
                                win_id,
                                minimized_capture_frame,
                                MinimizedCaptureAttemptResult::Success,
                            );
                        }
                    } else if hidden_minimized_capture {
                        self.minimized_capture_attempts.finish_attempt(
                            win_id,
                            minimized_capture_frame,
                            // A renderer may report either an import error or
                            // a successful no-op while the committed buffer is
                            // not usable in this context yet. Both are
                            // transient and receive the bounded backoff.
                            MinimizedCaptureAttemptResult::TransientFailure,
                        );
                    }
                } else if hidden_minimized_capture {
                    self.minimized_capture_attempts.finish_attempt(
                        win_id,
                        minimized_capture_frame,
                        MinimizedCaptureAttemptResult::AwaitSurfaceCommit,
                    );
                }
            }
        }
        if flush_after_resize_configure {
            self.request_flush();
        }
        if crf_log_this || (!texture_scene.is_empty() && tex_updates.len() != texture_scene.len()) {
            log::debug!(
                "[crf] tex_updates={} texture_scene={}",
                tex_updates.len(),
                texture_scene.len()
            );
        }

        // Phase 1b: xdg menus and input method candidates use the same
        // surface tree import and logical crop as their hit-test geometry.
        let mut full_scene = std::mem::take(&mut self.scratch_full_scene);
        full_scene.clear();
        full_scene.extend_from_slice(scene);
        if let (Some(kms), Some(compositor)) = (&self.kms, &self.compositor) {
            let mut kms_ref = kms.borrow_mut();
            let (width, height) = compositor.screen_size();
            let desktop = Rectangle::from_size((width as i32, height as i32).into());
            let mut import = |id, surface: &_, rect, origin| {
                let tree = smithay::desktop::utils::bbox_from_surface_tree(surface, origin);
                let crop = surface_texture::popup_crop(desktop, rect, tree, origin)?;
                let update = kms_ref.with_gles_renderer(|renderer| {
                    surface_texture::import_popup(renderer, &mut offscreen, id, surface, crop)
                })?;
                let pos = origin + crop.loc;
                let placement = (id, pos.x, pos.y, crop.size.w as u32, crop.size.h as u32);
                Some((update, placement))
            };
            // Insert newest first at the same parent slot. Older menus
            // then end up below their children, with the entire tree below
            // the next application, just like the non-FBO render path.
            for (owner, surface, rect) in self.state.mapped_popups().rev() {
                let Some(parent) = full_scene.iter().position(|entry| entry.0 == owner.raw())
                else {
                    continue;
                };
                let id = super::compositor::XDG_POPUP_WINDOW_ID_PREFIX
                    | super::compositor::popup_surface_id(surface);
                let origin = self.state.popup_buffer_origin(surface, rect);
                if let Some((update, placement)) = import(id, surface, rect, origin) {
                    tex_updates.push(update);
                    full_scene.insert(parent + 1, placement);
                }
            }
            let im_popups = self.state.im_popup_positions();
            for anchor in &im_popups {
                // Keep the candidate above its own text field and below
                // higher windows and menus, including on the nested hosts.
                let Some(parent) = full_scene
                    .iter()
                    .position(|entry| entry.0 == anchor.parent_window.raw())
                else {
                    continue;
                };
                let id = super::compositor::IME_POPUP_WINDOW_ID_PREFIX
                    | super::compositor::popup_surface_id(&anchor.surface);
                let rect = anchor.rect;
                if let Some((update, placement)) = import(id, &anchor.surface, rect, anchor.origin)
                {
                    if crf_log_this {
                        log::debug!(
                            "[ime] popup id={id:#x} tex={} buffer={}x{} rect={rect:?} children={}",
                            update.1.tex_id(),
                            update.2,
                            update.3,
                            get_children(&anchor.surface).len()
                        );
                    }
                    tex_updates.push(update);
                    full_scene.insert(parent + 1, placement);
                } else if crf_log_this {
                    log::debug!("[ime] popup id={id:#x} has no current texture at {rect:?}");
                }
            }
        }

        // Phase 2: Update compositor window textures then render into FBO.
        let result = 'render_result: {
            if let (Some(compositor), Some(kms)) = (&mut self.compositor, &self.kms) {
                // Synthetic popup ids are not represented in
                // `state.compositor_dead_windows`. Retire any that disappeared from
                // this frame before releasing their backend offscreen owner, so
                // close-fade rendering can keep a safe GlesTexture clone.
                compositor.retire_absent_auxiliary_windows(&full_scene);
                for (win_id, texture, w, h, has_alpha, y_inverted, content_uv) in &tex_updates {
                    compositor.update_window_texture(
                        *win_id,
                        texture.clone(),
                        *w,
                        *h,
                        *has_alpha,
                        *y_inverted,
                        *content_uv,
                    );
                }
                offscreen.retain(|window_id, _| {
                    !crate::backend::wayland_udev::compositor::is_auxiliary_window_id(*window_id)
                        || full_scene
                            .iter()
                            .any(|(live_id, _, _, _, _)| live_id == window_id)
                });
                // Sync window class/app_id for per-class rules (frosted glass strength, etc.)
                for &(win_id, _, _, _, _) in &full_scene {
                    let wid = WindowId::from_raw(win_id);
                    if let Some(app_id) = self.state.window_app_id.get(&wid) {
                        // An empty app ID also matters when a client withdraws
                        // its old identity. Remove any previous match.
                        let shell_layer = is_shell_layer(
                            self.state.window_layer_info.contains_key(&wid),
                            &[app_id],
                        );
                        compositor.set_window_class(win_id, app_id, shell_layer);
                    } else if super::compositor::is_ime_popup_window_id(win_id) {
                        compositor.set_window_class(win_id, &self.state.im_popup_class, false);
                    }
                    if self.state.x11_surfaces.contains_key(&wid) {
                        compositor.set_bounding_shape(win_id, self.state.bounding_shape(wid));
                        // The XWM caches toolkit hints before the first
                        // texture is adopted, including after a restart.
                        let [l, r, t, b] =
                            self.state.client_gtk_frame_extents(wid).unwrap_or_default();
                        compositor.set_frame_extents(win_id, l, r, t, b);
                    }
                    if let Some(&fullscreen) = self.state.window_is_fullscreen.get(&wid) {
                        compositor.set_window_fullscreen(win_id, fullscreen);
                    }
                    compositor.set_window_unmanaged(
                        win_id,
                        self.state.window_layer_info.contains_key(&wid)
                            || self
                                .state
                                .x11_surfaces
                                .get(&wid)
                                .is_some_and(|surface| surface.is_override_redirect()),
                    );
                }
                // Resolve a hot scene-linear toggle before building this frame's
                // surface plans. Requested intent alone is insufficient: FP16
                // allocation can fail, while checking the old active state would
                // otherwise make the first successful frame use output-bound
                // matrices inside the new common working target.
                if let Err(error) = kms
                    .borrow_mut()
                    .with_renderer(|gl| compositor.sync_scene_linear_target(gl))
                {
                    log::warn!(
                        "[udev/compositor] failed to synchronize scene-linear target before color planning: {error:?}"
                    );
                }
                // Decide once per frame who owns final common-linear-sRGB →
                // output delivery. Surface plans below remain source-owned and
                // geometry-independent; this decision only selects paired CRTC
                // CTM/LUT, per-output shader regions, or global-sRGB fallback.
                let compositor_tail_status = compositor.linear_tail_status();
                let compositor_tail_safe = compositor_tail_status.linear_tail_safe();
                let scene_linear_color_path = compositor.scene_linear_color_path_active();
                let mut external_element_plan = kms.borrow().external_element_color_plan(
                    &self.state,
                    self.shared.lock_safe().cursor_override(),
                );
                // Capture consumers (screenshot/screencopy/image-capture)
                // derive their pixels from the compositor's explicitly encoded
                // capture view; the physical route decision does not depend on
                // them. This bit only tells the compositor to produce the view.
                let capture_view_required = kms.borrow().capture_readback_pending();

                // P0 internalize/adapt: when the frame can take a linear
                // route and the only linear-tail blockers are migratable
                // classes, import those elements now (cursor, drag icon,
                // top/overlay layer trees) and hand them to the compositor's
                // common-linear pass. Staging runs before the route decision
                // so the verdict feeds `linear_tail_safe`; any class that
                // fails to import keeps its blocker and the untouched plan
                // fails the frame closed to exact-sRGB with the KMS assembly
                // drawing every class as before.
                let mut staged_external_draws = Vec::new();
                let mut internalized_classes = [false; 5];
                if compositor_tail_safe
                    && scene_linear_color_path
                    && external_element_plan.internalization_could_make_safe()
                {
                    let staged = kms
                        .borrow_mut()
                        .stage_external_elements_for_linear(&self.state, &external_element_plan);
                    let (committed_plan, committed) =
                        kms::commit_staged_internalization(&external_element_plan, &staged.classes);
                    external_element_plan = committed_plan;
                    if committed {
                        staged_external_draws = staged.draws;
                        internalized_classes = staged.classes;
                    }
                }

                let linear_tail_safe = compositor_tail_safe && external_element_plan.is_safe();
                let cm_render_gate = crate::config::CONFIG
                    .load()
                    .behavior()
                    .color_management_render_path;
                use crate::backend::wayland_udev::color_management::params_for_output;
                use crate::backend::wayland_udev::color_pipeline::{
                    ColorSpacePrimaries, TransferKind, rgb_to_rgb_matrix,
                };
                use smithay::utils::{Logical, Point, Rectangle};

                // Take the surface→committed-params map once per frame instead
                // of acquiring the wp-color-management mutex per lookup. It
                // feeds both the per-output source-peak aggregation below and
                // the per-window surface plans further down.
                #[allow(
                    clippy::mutable_key_type,
                    reason = "Wayland ObjectId hashes by stable protocol-object identity; the per-frame map avoids locking once per rendered surface"
                )]
                let surface_params_map = if cm_render_gate {
                    self.state
                        .color_manager
                        .as_ref()
                        .map(|cm| cm.snapshot_surface_params())
                        .unwrap_or_default()
                } else {
                    Default::default()
                };

                // Per-output geometry for this frame, shared by the source-peak
                // aggregation, the retained-plan context, and the legacy
                // surface planner below.
                let output_frames: Vec<(String, Rectangle<i32, Logical>)> = self
                    .state
                    .outputs
                    .iter()
                    .filter(|output| self.state.output_enabled(output))
                    .filter_map(|o| {
                        let mode = o.current_mode()?;
                        let scale = o.current_scale().fractional_scale();
                        let logical_size = mode.size.to_f64().to_logical(scale).to_i32_round();
                        let logical_size = o.current_transform().transform_size(logical_size);
                        let rect =
                            Rectangle::<i32, Logical>::new(o.current_location(), logical_size);
                        Some((o.name(), rect))
                    })
                    .collect();
                let visual_outputs: Vec<_> = output_frames
                    .iter()
                    .map(|(name, rect)| {
                        (
                            name.clone(),
                            [
                                rect.loc.x as f32,
                                rect.loc.y as f32,
                                rect.size.w as f32,
                                rect.size.h as f32,
                            ],
                        )
                    })
                    .collect();
                let _ = kms.borrow_mut().with_renderer(|gl| unsafe {
                    compositor.configure_desktop_visual_outputs(gl, &visual_outputs);
                });
                let output_cache: Vec<(Rectangle<i32, Logical>, ParametricParams)> = self
                    .state
                    .outputs
                    .iter()
                    .filter(|output| self.state.output_enabled(output))
                    .filter_map(|o| {
                        let mode = o.current_mode()?;
                        let scale = o.current_scale().fractional_scale();
                        let logical_size = mode.size.to_f64().to_logical(scale).to_i32_round();
                        let logical_size = o.current_transform().transform_size(logical_size);
                        let rect =
                            Rectangle::<i32, Logical>::new(o.current_location(), logical_size);
                        let params = params_for_output(o);
                        Some((rect, params))
                    })
                    .collect();

                // Aggregate the frame's source peaks per output: the delivery
                // tone-map plan for an output must cover the brightest content
                // visible on it. Only the scene-linear path consumes the
                // channel; with the gate off every surface composites as
                // legacy SDR and the empty map defaults every output to the
                // pass-through plan.
                let output_source_peaks: HashMap<String, f32> = 'peaks: {
                    if !(cm_render_gate && scene_linear_color_path) {
                        break 'peaks HashMap::new();
                    }
                    let window_peaks = full_scene.iter().map(|&(win_id, x, y, w, h)| {
                        let rect = Rectangle::<i32, Logical>::new(
                            Point::from((x, y)),
                            (w.max(1) as i32, h.max(1) as i32).into(),
                        );
                        let peak = self
                            .state
                            .surface_for_window(WindowId::from_raw(win_id))
                            .and_then(|surface| surface_params_map.get(&surface.id()).cloned())
                            .map(|params| {
                                crate::backend::wayland_udev::color_pipeline::working_space_scale(
                                    TransferKind::from_params(&params),
                                )
                            })
                            .unwrap_or(1.0);
                        (rect, peak)
                    });
                    aggregate_output_source_peaks(window_peaks, &output_frames)
                };

                let decision = kms.borrow_mut().refresh_color_pipeline_offload(
                    &self.state,
                    linear_tail_safe,
                    scene_linear_color_path,
                    &output_source_peaks,
                    match full_scene.as_slice() {
                        [(id, ..)] if cm_render_gate => Some(WindowId::from_raw(*id)),
                        _ => None,
                    },
                );
                // The blocker list and the per-class IPC diagnostics derive
                // from the same plan instance that gates the KMS assembly; the
                // compositor tail contributes its table-driven typed status.
                kms.borrow_mut().record_color_delivery_attempt(
                    &decision,
                    &external_element_plan,
                    &compositor_tail_status,
                    scene_linear_color_path,
                );
                if decision.delivery_blocked {
                    // Keep the last known-good scanout visible while KMS retries a
                    // failed LUT/CTM transition. Rendering a new software-encoded
                    // frame under unknown hardware properties would corrupt every
                    // pixel, so preserve redraw intent instead of consuming it.
                    compositor.force_full_redraw();
                    self.state.needs_redraw = true;
                    break 'render_result false;
                }

                // The retained-plan generation includes output geometry and
                // color targets even in common-linear mode. Surface transforms
                // are output-independent there, but treating an EDID/profile
                // transition as a boundary is the conservative rule for raw
                // textures which may outlive their Wayland surface.
                let retained_output_context = output_cache
                    .iter()
                    .map(|(rect, params)| {
                        let output_primaries = ColorSpacePrimaries::from_params(params);
                        crate::backend::wayland_udev::compositor::RetainedOutputColorContext {
                            rect: [rect.loc.x, rect.loc.y, rect.size.w, rect.size.h],
                            output_tf: TransferKind::from_params(params),
                            working_to_output_row_major: rgb_to_rgb_matrix(
                                &ColorSpacePrimaries::SRGB_D65,
                                &output_primaries,
                            ),
                        }
                    })
                    .collect();
                let surface_description_generation = self
                    .state
                    .color_manager
                    .as_ref()
                    .map(|manager| manager.surface_description_generation())
                    .unwrap_or(0);
                compositor.reconcile_retained_color_plan_context(
                    cm_render_gate,
                    scene_linear_color_path,
                    surface_description_generation,
                    retained_output_context,
                );
                // Color transforms describe this frame's scene. Clear the previous
                // snapshot first so windows that left the scene cannot retain a
                // stale transform (and stale direct-scanout blocker).
                compositor.clear_all_color_transforms();
                if cm_render_gate {
                    // A successfully allocated scene-linear target is always
                    // canonical linear sRGB. Hidden minimized imports are not
                    // drawable scene entries, but they must receive the same
                    // current-generation source plan before retained capture.
                    for &(win_id, x, y, w, h) in
                        full_scene
                            .iter()
                            .chain(texture_scene.iter().filter(|(candidate, ..)| {
                                !full_scene.iter().any(|(live_id, ..)| live_id == candidate)
                            }))
                    {
                        let wid = WindowId::from_raw(win_id);
                        let surface = self.state.surface_for_window(wid);
                        let surface_params = surface
                            .as_ref()
                            .and_then(|s| surface_params_map.get(&s.id()));

                        let hidden_minimized_capture =
                            !full_scene.iter().any(|(live_id, ..)| *live_id == win_id);
                        let (x, y, w, h) = if hidden_minimized_capture {
                            let Some(geometry) = compositor.minimized_color_plan_geometry(win_id)
                            else {
                                // Never let a parked hidden-client rectangle
                                // choose a legacy output-bound transform.
                                continue;
                            };
                            geometry
                        } else {
                            (x, y, w, h)
                        };
                        let win_rect = Rectangle::<i32, Logical>::new(
                            Point::from((x, y)),
                            (w.max(1) as i32, h.max(1) as i32).into(),
                        );
                        let xform = surface_params.and_then(|sp| {
                            plan_frame_surface_color_transform(
                                sp,
                                scene_linear_color_path,
                                win_rect,
                                &output_cache,
                            )
                        });
                        compositor.set_window_color_transform(win_id, xform);
                    }
                }
                // Feed vblank presentation time for frame pacing
                if let Some(presented_at) = kms.borrow_mut().take_presentation_time() {
                    compositor.on_vblank_presented(presented_at);
                }
                // Hand this frame's staged external elements over. Empty when
                // the frame could not (or did not need to) internalize, which
                // also clears a set staged by a previous frame before this
                // render pass runs. The cursor bit tells capture consumers
                // (recording) whether the frame already carries the real
                // pointer image.
                compositor.set_external_elements(
                    staged_external_draws,
                    internalized_classes[kms::ExternalElementClass::Cursor.index()],
                );
                compositor.external_session_locked = self.state.session_locked;
                if self.state.session_locked {
                    compositor.set_screenshot_freeze(false);
                }
                compositor.set_presentation_candidate(
                    fbo_candidate
                        .as_ref()
                        .and_then(|(prepared, output)| output.map(|_| prepared.candidate())),
                );
                // The input and render callbacks share the event-loop thread.
                // A skipped or failed pass leaves the event for the next one.
                compositor.pointer_latency.pending = self.state.pending_pointer_dispatch.take();
                let rendered = kms
                    .borrow_mut()
                    .with_renderer(|gl| {
                        compositor.render_frame(
                            gl,
                            &full_scene,
                            focused_window,
                            linear_tail_safe,
                            decision.hw_encode_active,
                            decision.hw_ctm_active,
                            decision.software_regions.as_deref(),
                            capture_view_required,
                        )
                    })
                    .unwrap_or(false);
                self.state.pending_pointer_dispatch = compositor.pointer_latency.pending.take();
                if crf_log_this {
                    log::debug!("[crf] render_frame returned {rendered}");
                }
                let proof = fbo_candidate.take().and_then(|(prepared, output)| {
                    if let (Some(output), Some(receipt)) =
                        (output, compositor.take_presentation_receipt())
                    {
                        prepared.finish(receipt, &self.state)?.bind_output(output)
                    } else {
                        // Wait for a changed scene when it has no route. A
                        // routed frame can retry on its own as effects settle.
                        let candidate = prepared.candidate();
                        if deferred_commit != Some((candidate.window, candidate.token)) {
                            log::debug!(target: "jwm::kms::presentation",
                                "fbo_feedback_deferred window={} commit={} source={:?} output={output:?} focused={focused_window:?}",
                                candidate.window, candidate.token, candidate.rect);
                        }
                        self.deferred_fbo_presentation =
                            prepared.defer(&self.state, output);
                        None
                    }
                });
                kms.borrow_mut().set_fbo_presentation(proof);

                if rendered {
                    // The compositor texture now carries exactly the staged
                    // classes (its draw predicate matches the staging gate:
                    // scene-linear target live and the frame linear-tail
                    // safe). Publish the verdict pinned to this texture
                    // identity; a frame that internalized nothing clears the
                    // previous verdict so the KMS assembly draws every visible
                    // class again. A frame that produced nothing keeps the old
                    // texture and therefore the old verdict.
                    let verdict = if internalized_classes
                        .iter()
                        .any(|internalized| *internalized)
                    {
                        Some(kms::InternalizedExternalFrame::new(
                            compositor.output_texture_id(),
                            compositor.output_texture_generation(),
                            internalized_classes,
                        ))
                    } else {
                        None
                    };
                    let mut kms_ref = kms.borrow_mut();
                    kms_ref.desktop_rendered();
                    kms_ref.set_internalized_external_frame(verdict);
                    kms_ref.request_render();
                }
                rendered
            } else {
                false
            }
        };

        if result {
            if let (Some(snapshot), Some(compositor)) = (x11_snapshot, self.compositor.as_ref()) {
                XWaylandFeedback::finish_desktop(
                    &mut self.state,
                    &snapshot,
                    compositor,
                    tex_updates
                        .iter()
                        .map(|(window, texture, ..)| (*window, texture.tex_id())),
                );
            }
            // Only a completed compositor pass may replace the fallback shield.
            self.compositor_desired.frame_completed();
            self.service_xwayland_iconify();
        }

        // The cards this frame drew are the ones a click must be resolved
        // against, so the dispatcher is fed from the same pass that drew them.
        self.publish_toast_hit_rects();

        // A subsurface/wp_viewport client uses a backend-created offscreen
        // texture. Once a minimized window has left the drawable scene and
        // the compositor has cloned/cached that texture, keeping this second
        // strong owner would defeat the retained-cache LRU byte budget.
        if let Some(compositor) = self.compositor.as_ref()
            && !self.compositor_desired.minimized_windows.is_empty()
        {
            offscreen.retain(|window_id, _| {
                !should_release_minimized_offscreen_owner(
                    self.compositor_desired
                        .minimized_windows
                        .contains(window_id),
                    compositor.minimized_window_texture_is_pending(*window_id),
                    scene.iter().any(|(live_id, ..)| live_id == window_id),
                )
            });
        }

        // Retain the allocation, not last frame's strong texture owners.
        // In particular, a one-shot late minimize import must not keep the
        // offscreen texture alive after the compositor cache owns it.
        tex_updates.clear();

        // Return the scratch buffers for reuse on the next frame.
        self.scratch_tex_updates = tex_updates;
        self.scratch_texture_scene = texture_scene;
        self.scratch_full_scene = full_scene;
        self.offscreen_window_textures = offscreen;
        Ok(result)
    }

    fn run(&mut self, handler: &mut dyn EventHandler) -> Result<(), BackendError> {
        // IPC requests and worker completions become readable on the
        // handler's readiness hub. Without this source nothing woke the loop
        // for them: a request waited for the next unrelated event or the
        // roughly one-second maintenance deadline, long enough for bar
        // buttons and portal queries with sub-second timeouts to give up.
        let update_readiness = Arc::new(AtomicBool::new(false));
        let loop_handle = self.event_loop.handle();
        let watch_readiness = |fd| {
            let requested = Arc::clone(&update_readiness);
            match loop_handle.insert_source(
                Generic::new(fd, Interest::READ, Mode::Level),
                move |_, _, _| {
                    requested.store(true, Ordering::Release);
                    Ok(PostAction::Continue)
                },
            ) {
                Ok(token) => Some(token),
                Err(error) => {
                    log::warn!("[run] update readiness source unavailable ({error})");
                    None
                }
            }
        };
        let readiness_source = handler
            .duplicate_update_readiness_fd()
            .and_then(&watch_readiness);
        self.state.clipboard_notifier = readiness_source
            .as_ref()
            .and_then(|_| handler.async_update_notifier());
        let mut readiness_parked = false;
        let mut inactive_ipc_source = None;
        let mut was_active = true;
        let mut animation_clock = kms::AnimationClock::default();

        // Initialize compositor from config if KMS is ready and compositor not yet created.
        if self.kms.is_some() && self.compositor.is_none() {
            let wanted = crate::config::CONFIG.load().compositor_enabled();
            if wanted {
                match self.set_compositor_enabled(true) {
                    Ok(true) => log::info!("[run] Compositor initialized from config"),
                    Ok(false) => log::warn!(
                        "[run] Compositor wanted but set_compositor_enabled returned false (KMS not ready?)"
                    ),
                    Err(e) => log::warn!("[run] Failed to initialize compositor: {e}"),
                }
            }
        }

        loop {
            // Apply revocation before draining queued output/gamma requests.
            self.suspend_pending_kms();
            let mut handled_any = false;
            loop {
                let next = { self.pending_events.lock_safe().pop_front() };
                if matches!(&next, Some(BackendEvent::KeyPress { .. })) {
                    let (changed, token) = {
                        let mut shared = self.shared.lock_safe();
                        // Recheck a queued timer event too: the recipient
                        // may have changed later in the same calloop dispatch.
                        if let Some(BackendEvent::KeyPress {
                            keycode,
                            repeat: true,
                            ..
                        }) = &next
                            && (!shared.owns_key_repeat(&self.state)
                                || shared.repeat.is_none_or(|held| held.keycode != *keycode))
                        {
                            continue;
                        }
                        refresh_shortcut_snapshot(&mut shared)
                    };
                    if let Some(token) = token {
                        self.state.loop_handle.remove(token);
                    }
                    if changed {
                        // A synthetic repeat queued before ConfigChanged must
                        // never be reinterpreted as the newly bound action.
                        continue;
                    }
                }
                match next {
                    Some(BackendEvent::OutputPowerSet {
                        ref output_name,
                        on,
                    }) => {
                        handled_any = true;
                        if let Some(request) = self.state.output_power.pending.pop_front()
                            && let Some(output) = request.output.upgrade()
                        {
                            let result = (|| {
                                if !self.kms_session_active() {
                                    return Err("KMS session is suspended".to_string());
                                }
                                let kms = self.kms.as_ref().ok_or("KMS is unavailable")?;
                                let mut kms = kms.borrow_mut();
                                let idx = kms
                                    .output_index_by_identity(&output)
                                    .ok_or("output is no longer available")?;
                                let before = kms
                                    .output_power_is_on(idx)
                                    .ok_or("output does not support DPMS")?;
                                super::output_power::apply_mode_change(
                                    before,
                                    on,
                                    self.state.soft_disabled_outputs.contains(output_name),
                                    || {
                                        kms.set_dpms_for_output(
                                            idx,
                                            on,
                                            self.state.color_manager.as_ref(),
                                        )
                                    },
                                )
                            })();
                            match result {
                                Ok(changed) => {
                                    if self.state.output_power.confirm(&output, on) {
                                        self.request_flush();
                                    }
                                    if changed {
                                        // DPMS leaves the layout intact, so no
                                        // monitor change will refresh this clock.
                                        let rates = self.desired_monitor_refresh_rates();
                                        if let Some(compositor) = self.compositor.as_mut() {
                                            compositor.apply_per_monitor_refresh_rates(&rates);
                                        }
                                        self.state.invalidate_presentation_generation();
                                        self.state.needs_redraw = true;
                                    }
                                }
                                Err(error) => {
                                    log::warn!(
                                        "[udev/wayland] DPMS request failed for {output_name}: {error}"
                                    );
                                    if self.state.output_power.fail(request) {
                                        self.request_flush();
                                    }
                                }
                            }
                        }
                    }
                    Some(BackendEvent::GammaSet {
                        ref output_name,
                        gamma_size,
                        ref ramp,
                    }) => {
                        handled_any = true;
                        let mut gamma_attempted = false;
                        if let Some(ref kms) = self.kms {
                            let mut kms = kms.borrow_mut();
                            let idx = kms.output_index_by_name(output_name);
                            if let Some(idx) = idx {
                                gamma_attempted = true;
                                if let Err(e) = kms
                                    .set_gamma_for_output(idx, gamma_size, ramp)
                                    .backend_context(
                                        "wayland-udev",
                                        ErrorBoundary::Device,
                                        "apply gamma ramp",
                                    )
                                {
                                    log::warn!("{e}");
                                }
                            }
                        }
                        if gamma_attempted {
                            // The user ramp and compositor OETF are mutually
                            // exclusive owners. Even a failed ioctl may follow
                            // a successful hardware-pipeline teardown, so
                            // force a full route re-evaluation before scanout.
                            self.state.needs_redraw = true;
                            self.request_flush();
                        }
                    }
                    Some(BackendEvent::OutputConfigure { changes }) => {
                        handled_any = true;
                        // Several Applies may be validated in one dispatch.
                        // An earlier one can change the layout and invalidate
                        // the next one's last-enabled-output check.
                        let reply = self.state.pending_output_acks.pop_front();
                        if reply
                            .as_ref()
                            .is_some_and(|ack| ack.cancel_if_outdated(&mut self.state, "apply"))
                        {
                            continue;
                        }
                        let all_ok = self.apply_output_configuration(changes).is_ok();
                        if let Some(reply) = reply {
                            reply.complete(all_ok);
                        }
                    }
                    Some(ev) => {
                        handled_any = true;
                        handler.handle_event(self, ev)?;
                    }
                    None => break,
                }
            }

            // Policy has now seen every queued set/unset_maximized; answer the
            // ones it dropped so no xdg client waits on a missing configure.
            if self.state.flush_owed_xdg_state_replies() {
                self.request_flush();
            }

            self.reconcile_session_active();
            self.resume_input_if_due();
            self.maybe_reinit_kms();

            // Last, once policy placed this turn's windows and any KMS
            // rebuild replaced the outputs: taskbar handles follow each
            // window to the outputs it ended up on.
            if self.state.sync_foreign_toplevel_outputs() {
                self.request_flush();
            }

            // Make cursor changes visible even if nothing else requests a redraw.
            let (cursor_dirty, session_active) = {
                let mut shared = self.shared.lock_safe();
                (
                    std::mem::take(&mut shared.cursor_dirty),
                    shared.session_active
                        && !self
                            .kms
                            .as_ref()
                            .is_some_and(|kms| kms.borrow().session_suspended()),
                )
            };
            if cursor_dirty {
                self.state.needs_redraw = true;
                self.request_flush();
            }

            // Lost page-flip events must be retired before `can_present` is
            // computed. Otherwise the pending flag suppresses the very render
            // method that previously contained the recovery path.
            if let Some(kms) = &self.kms {
                let mut kms = kms.borrow_mut();
                if session_active {
                    kms.retry_drm_access();
                }
                kms.resume_prime(
                    &self.state,
                    session_active,
                    self.compositor_desired
                        .needs_lock_shield(self.compositor.is_some()),
                );
                kms.recover_stale_frames(&self.state);
                // Routed screenshots must terminate even while session/DPMS/
                // frame-pending gates prevent all rendering.
                kms.poll_routed_screenshots(&self.state.soft_disabled_outputs);
                if session_active && kms.recover_presentation_outputs(&self.state) {
                    // Request a fresh draw of the same commit. The recovery
                    // commit did not render it or take its feedback.
                    self.state.needs_redraw = true;
                }
            }

            // Only run compositor + animation work when KMS can actually
            // accept a new frame. This prevents the GPU from doing expensive
            // rendering that will be discarded because the previous page-flip
            // hasn't completed yet.
            let frame_started = Instant::now();
            let pacing = self.presentation_pacing();
            let can_present = session_active && pacing.can_update;
            let resume_only = session_active && !can_present && pacing.can_resume;
            if self.cursor_motion
                && (self.state.needs_redraw
                    || self.shared.lock_safe().cursor_override().is_some()
                    || !self.kms.as_ref().zip(self.compositor.as_ref()).is_some_and(
                        |(kms, compositor)| {
                            kms.borrow()
                                .can_move_external_cursor(&self.state, compositor)
                        },
                    ))
            {
                self.state.needs_redraw = true;
                self.cursor_motion = false;
            }

            if let Some(deferred) = &self.deferred_fbo_presentation {
                let now = Instant::now();
                if self.compositor.is_none()
                    || self.kms.is_none()
                    || !deferred.may_retry(&self.state, now)
                {
                    log::debug!(target: "jwm::kms::presentation",
                        "fbo_feedback_retired window={} commit={} expired={}",
                        deferred.candidate().window, deferred.candidate().token,
                        now >= deferred.next_wakeup(false));
                    self.deferred_fbo_presentation = None;
                    self.request_flush();
                } else if can_present && deferred.next_wakeup(true) <= now {
                    self.state.needs_redraw = true;
                }
            }

            let callbacks_due = self.kms.as_ref().is_some_and(|kms| {
                kms.borrow()
                    .callback_wakeup(can_present, &self.state, frame_started)
                    == Some(Duration::ZERO)
            });

            if can_present
                && self
                    .kms
                    .as_ref()
                    .is_some_and(|kms| kms.borrow().needs_desktop_repair(callbacks_due))
            {
                self.state.needs_redraw = true;
            }
            // Only a new buffer from the previously confirmed fullscreen
            // root can advance without producing a new desktop texture.
            // Keep the dirty bit while a presenting head is unavailable.
            let primary_repaint =
                if can_present && let Some(window) = self.state.scanout_repaint.take() {
                    let update = self
                        .kms
                        .as_ref()
                        .zip(self.compositor.as_ref())
                        .filter(|_| {
                            !callbacks_due
                                && !self.cursor_motion
                                && self.deferred_fbo_presentation.is_none()
                                && self.shared.lock_safe().cursor_override().is_none()
                        })
                        .and_then(|(kms, compositor)| {
                            kms.borrow()
                                .primary_repaint(&self.state, compositor, window, pacing)
                        });
                    if update.is_none() {
                        self.state.needs_redraw = true;
                    }
                    update
                } else {
                    None
                };
            if can_present
                && self
                    .state
                    .x11_feedback
                    .as_ref()
                    .is_some_and(|feedback| feedback.needs_redraw(&self.state))
            {
                self.state.needs_redraw = true;
            }
            let needs_redraw = self.state.needs_redraw;
            if needs_redraw && can_present {
                if let Some(c) = self.compositor.as_mut() {
                    c.force_full_redraw();
                }
            }

            let handler_needs_tick = handler.needs_tick();
            let compositor_pending = self
                .compositor
                .as_ref()
                .is_some_and(|compositor| compositor.needs_render());
            let update_requested = update_readiness.swap(false, Ordering::AcqRel);
            // During a VT switch the aggregate fd must stay parked as long
            // as a worker completion is waiting. Watch just the IPC sockets
            // until the session resumes, without a polling timer or GL work.
            if was_active != session_active {
                was_active = session_active;
                if session_active {
                    if let Some(token) = inactive_ipc_source.take() {
                        loop_handle.remove(token);
                    }
                } else {
                    inactive_ipc_source = handler
                        .duplicate_ipc_readiness_fd()
                        .and_then(&watch_readiness);
                }
            }
            if !session_active && update_requested {
                handler.poll_inactive_ipc();
            }
            if should_run_handler_update(
                can_present,
                handled_any
                    || update_requested
                    || self.state.clipboard_pending.is_some()
                    || (self
                        .state
                        .clipboard_notifier
                        .as_ref()
                        .is_none_or(|n| !n.is_healthy())
                        && !self.state.clipboard_captured.lock_safe().is_empty()),
                handler_needs_tick,
                needs_redraw,
                compositor_pending,
            ) {
                handler.update(self)?;
            }
            if let Some(token) = readiness_source.as_ref() {
                match readiness_source_action(can_present, update_requested, readiness_parked) {
                    ReadinessSourceAction::Park => match self.event_loop.handle().disable(token) {
                        Ok(()) => readiness_parked = true,
                        Err(error) => log::warn!("[run] could not park readiness source: {error}"),
                    },
                    ReadinessSourceAction::Resume => match self.event_loop.handle().enable(token) {
                        Ok(()) => readiness_parked = false,
                        Err(error) => {
                            log::warn!("[run] could not resume readiness source: {error}")
                        }
                    },
                    ReadinessSourceAction::Keep => {}
                }
            }

            if let Some(kms) = &self.kms {
                // Policy may have started recording, requested a capture or
                // changed color/monitor settings while a slower head was busy.
                // Recheck the barrier before consuming the scene's dirty bit.
                let can_present = can_present
                    && (!kms.borrow().any_frame_pending() || self.presentation_pacing().can_update);
                // Handler work can retire the compositor, request a capture,
                // change focus or start recording. Never fall back to a
                // desktop texture that predates the new buffer.
                let interrupted = primary_repaint.is_some()
                    && (!can_present
                        || self.state.needs_redraw
                        || self.cursor_motion
                        || kms.borrow().needs_render
                        || kms.borrow().capture_readback_pending()
                        || self.compositor.as_ref().is_none_or(|compositor| {
                            compositor.needs_render() || compositor.recording_requires_composition()
                        }));
                if interrupted {
                    self.state.needs_redraw = true;
                } else if self.state.needs_redraw && can_present {
                    kms.borrow_mut().request_render();
                    self.state.needs_redraw = false;
                }
                if !interrupted && (can_present || (resume_only && !self.state.needs_redraw)) {
                    let callback_refresh = callbacks_due && can_present;
                    if primary_repaint.is_some()
                        && let Some(compositor) = self.compositor.as_mut()
                    {
                        compositor.invalidate_after_scanout();
                    }
                    // Input policy can change the cursor during handler.update.
                    let cursor_override = self.shared.lock_safe().cursor_override();
                    kms.borrow_mut().render_if_needed(
                        &mut self.state,
                        cursor_override,
                        std::mem::take(&mut self.cursor_motion),
                        callback_refresh,
                        primary_repaint,
                        self.compositor.as_ref(),
                        &mut self.deferred_fbo_presentation,
                        frame_started,
                        self.compositor_desired
                            .needs_lock_shield(self.compositor.is_some()),
                    );
                    // A locked frame with nothing to queue is already on
                    // screen; flipped ones are reported by the vblank.
                    let presented = kms.borrow_mut().take_presented_locked_frames();
                    for (output_name, epoch) in presented {
                        self.state.note_locked_frame_presented(&output_name, epoch);
                    }
                }
            }
            if let Some(deferred) = &mut self.deferred_fbo_presentation {
                deferred.finish_pass(Instant::now());
            }
            if self.state.session_lock_confirmation_pending() {
                // A powered-off output, or every output while another session
                // owns the display, shows nothing unlocked and will not flip
                // a locked frame to confirm with.
                let kms = self.kms.as_ref().map(|kms| kms.borrow());
                self.state.release_session_lock_outputs(|output_name| {
                    session_active
                        && kms
                            .as_ref()
                            .is_some_and(|kms| kms.output_is_lit(output_name))
                });
            }
            self.refresh_output_vrr_metric();

            if handler.should_exit() {
                break;
            }
            // `--benchmark`: print the finished report and leave through the
            // same exit path as a quit.
            if self.benchmark_auto_exit && self.compositor_benchmark_is_complete() {
                if let Some(report) = self.compositor_benchmark_report() {
                    println!("{report}");
                }
                // Once: a resumed run loop must not print it and leave again.
                self.benchmark_auto_exit = false;
                break;
            }
            if self.benchmark_auto_exit && self.compositor.is_none() {
                log::error!(
                    "benchmark: the compositor was disabled mid-run; abandoning --benchmark"
                );
                self.benchmark_auto_exit = false;
            }

            // Determine the nearest calloop wakeup:
            // - Zero-poll for queued Wayland events that need draining
            // - Remaining time in the refresh interval for unqueued work
            // - Handler deadlines for periodic work such as config polling
            // - Block otherwise (a backend event will wake us)
            // Recheck after submission. If blocked, the DRM fd or watchdog
            // will wake this loop, even if an animation is continuously dirty.
            let pacing = self.presentation_pacing();
            let can_present = session_active && pacing.can_update;
            let has_pending_events = !self.pending_events.lock_safe().is_empty();
            let needs_tick = handler.needs_tick();
            let kms_pending = self.kms.as_ref().map_or(false, |k| k.borrow().needs_render);
            let compositor_pending = self
                .compositor
                .as_ref()
                .is_some_and(|compositor| compositor.needs_render());
            let render_work_pending = render_work_is_pending(
                can_present,
                needs_tick,
                kms_pending,
                self.state.needs_redraw || self.state.scanout_repaint.is_some(),
                compositor_pending,
            );
            let poll_session_activation = !session_active && self.kms.is_none();
            // Jwm::update can apply compositor settings, so do not route its
            // deadline through the loop while presentation is unavailable.
            // Session/DRM events will wake us; the overdue deadline is then
            // consumed as soon as `can_present` becomes true.
            let handler_wakeup = handler_wakeup_timeout(can_present, handler.next_wakeup());
            // Only when the compositor is not already asking for a frame. Its
            // deadlines — a due recording capture, an expired preview lease —
            // read as `ZERO` precisely while they are pending, and this array is
            // a `min()` with no floor, so consulting them in that state would
            // turn the dispatch into a non-blocking poll for as long as
            // something downstream (a blocked KMS delivery, a vanished DRM
            // device) keeps the frame from being produced. When work is pending
            // the output cadence governs the retry; the
            // deadline is only interesting while there is nothing to do yet.
            // The X11 loops get this from testing `compositor_needs_render()`
            // before falling back to `compositor_frame_deadline()`.
            let compositor_wakeup = (can_present && !compositor_pending)
                .then(|| {
                    self.compositor
                        .as_ref()
                        .and_then(|compositor| compositor.next_wakeup())
                })
                .flatten();
            let deferred_wakeup = self.deferred_fbo_presentation.as_ref().map(|candidate| {
                candidate
                    .next_wakeup(can_present)
                    .saturating_duration_since(Instant::now())
            });
            let frame_watchdog_wakeup = self.kms.as_ref().and_then(|kms| {
                let kms = kms.borrow();
                [
                    kms.next_frame_watchdog_wakeup(),
                    kms.next_routed_screenshot_wakeup(),
                    kms.callback_wakeup(can_present, &self.state, Instant::now()),
                    deferred_wakeup,
                ]
                .into_iter()
                .flatten()
                .min()
            });
            let timeout = event_loop_timeout(
                has_pending_events,
                poll_session_activation,
                animation_clock.next_wakeup(
                    render_work_pending.then_some(pacing.retry),
                    frame_started,
                    Instant::now(),
                ),
                handler_wakeup,
                compositor_wakeup,
                frame_watchdog_wakeup,
            )
            .into_iter()
            .chain(
                self.input_resume
                    .wakeup(self.shared.lock_safe().session_active, Instant::now()),
            )
            .min();
            // Policy may have opened (and even closed) a modal while handling
            // queued input. Flush cancellation before blocking for new input.
            reconcile_touch_routes(&mut self.state, &self.shared);
            // Virtual keyboards are served during this dispatch and bypass the
            // physical key filter; give them the same modal answer.
            self.state.virtual_input_blocked = {
                let shared = self.shared.lock_safe();
                shared.system_ui_grab_active
                    || shared.screenshot_grab_active
                    || shared.scroll_capture_active
                    || shared.button_routes.shortcut.is_some()
                    || !session_active
            };
            let capture_inactive = !session_active;
            crate::backend::wayland_udev::image_copy_capture::set_toplevel_capture_block(
                &mut self.state,
                crate::backend::wayland_udev::image_copy_capture::CAPTURE_BLOCK_INACTIVE,
                capture_inactive,
            );
            self.event_loop
                .dispatch(timeout, &mut *self.state)
                .map_err(|e| BackendError::Other(Box::new(e)))?;

            // libseat can revoke DRM master as soon as change_vt returns,
            // before the pause reaches calloop. Keep serving event sources
            // during that handoff instead of starting a frame or modeset.
            loop {
                let wait = self.shared.lock_safe().vt_handoff.next_wait();
                let Some(wait) = wait else { break };
                self.event_loop
                    .dispatch(Some(wait), &mut *self.state)
                    .map_err(|e| BackendError::Other(Box::new(e)))?;
                if wait.is_zero() {
                    break;
                }
            }

            // Tag switches, minimizing and monitor locks move windows on and
            // off the outputs without touching their idle inhibitors.
            self.state.sync_idle_inhibited();

            if let Some(location) = self.state.pending_pointer_warp.take()
                && self.shared.lock_safe().session_active
            {
                let location = {
                    let shared = self.shared.lock_safe();
                    let (x, y) = project_pointer_to_outputs(
                        shared.enabled_outputs(),
                        location.x,
                        location.y,
                    );
                    Point::from((x, y))
                };
                self.state.pointer_location = location;
                let (x, y, output) = {
                    let mut shared = self.shared.lock_safe();
                    shared.pointer_x = location.x;
                    shared.pointer_y = location.y;
                    (
                        shared.pointer_x,
                        shared.pointer_y,
                        output_at(shared.enabled_outputs(), shared.pointer_x, shared.pointer_y),
                    )
                };
                let hit = self
                    .state
                    .surface_under(location)
                    .as_ref()
                    .and_then(|(win, _, _)| win.map(HitTarget::Surface));
                self.pending_events
                    .lock_safe()
                    .push_back(BackendEvent::MotionNotify {
                        target: hit.unwrap_or(HitTarget::Background { output }),
                        root_x: x,
                        root_y: y,
                        time: 0,
                    });
                self.state.needs_redraw = true;
            }
        }

        Ok(())
    }
}

fn choose_kms_device(s: &SharedState, output_device_ids: HashSet<u64>) -> Option<(u64, PathBuf)> {
    let has_outputs = |device_id: u64| output_device_ids.contains(&device_id);

    if let Some(device_id) = s.preferred_device_id {
        if let Some(path) = s.device_paths.get(&device_id) {
            if has_outputs(device_id) {
                return Some((device_id, path.clone()));
            }
        }
    }

    if let Some((device_id, path)) = s
        .device_paths
        .iter()
        .filter(|(id, _)| has_outputs(**id))
        .min_by_key(|(id, _)| *id)
    {
        return Some((*device_id, path.clone()));
    }

    if let Some(device_id) = s.preferred_device_id {
        if let Some(path) = s.device_paths.get(&device_id) {
            return Some((device_id, path.clone()));
        }
    }

    s.device_paths
        .iter()
        .min_by_key(|(id, _)| *id)
        .map(|(id, path)| (*id, path.clone()))
}

fn output_device_ids(outputs: &[OutputInfo], keys: &HashMap<u64, OutputId>) -> HashSet<u64> {
    keys.iter()
        .filter(|(_, id)| outputs.iter().any(|out| out.id == **id))
        .map(|(key, _)| *key >> 32)
        .collect()
}

fn refresh_preferred_device_id(shared: &Arc<Mutex<SharedState>>, seat_name: &str) {
    let device_paths = shared.lock_safe().device_paths.clone();
    let preferred = preferred_kms_device_id(seat_name, &device_paths);

    let mut s = shared.lock_safe();
    if s.preferred_device_id != preferred {
        match preferred {
            Some(id) => log::info!("[udev] preferred KMS device set to dev_id={id}"),
            None => log::debug!("[udev] no preferred KMS device; using stable fallback order"),
        }
    }
    s.preferred_device_id = preferred;
}

fn preferred_kms_device_id(seat_name: &str, device_paths: &HashMap<u64, PathBuf>) -> Option<u64> {
    if let Some(path) = std::env::var_os("JWM_DRM_DEVICE").map(PathBuf::from) {
        if let Some(device_id) = match_drm_node_to_device_id(&path, device_paths) {
            return Some(device_id);
        }
        log::warn!(
            "[udev] JWM_DRM_DEVICE={:?} did not match a DRM device for seat {}; falling back",
            path,
            seat_name
        );
    }

    match primary_gpu(seat_name) {
        Ok(Some(path)) => match_drm_node_to_device_id(&path, device_paths),
        Ok(None) => None,
        Err(err) => {
            log::debug!("[udev] primary_gpu({seat_name}) failed: {err:?}");
            None
        }
    }
}

fn match_drm_node_to_device_id(path: &Path, device_paths: &HashMap<u64, PathBuf>) -> Option<u64> {
    let node = DrmNode::from_path(path).ok()?;
    let mut candidates = Vec::with_capacity(2);
    if let Some(Ok(primary)) = node.node_with_type(NodeType::Primary) {
        candidates.push(primary.dev_id() as u64);
    }
    candidates.push(node.dev_id() as u64);
    candidates.dedup();

    candidates
        .into_iter()
        .find(|device_id| device_paths.contains_key(device_id))
}

fn sync_output_rects(state: &mut JwmWaylandState, shared: &Arc<Mutex<SharedState>>) {
    let projected = {
        let s = shared.lock_safe();
        state.output_rects = s
            .enabled_outputs()
            .map(|o| Rectangle::new((o.x, o.y).into(), (o.width, o.height).into()))
            .collect();
        project_pointer_to_outputs(s.enabled_outputs(), s.pointer_x, s.pointer_y)
    };
    if !state.output_rects.is_empty() && state.pointer_location != Point::from(projected) {
        // A stationary pointer can be stranded on a disabled or unplugged
        // monitor. Resolve constraints from a live location and refresh both
        // Smithay focus and the coordinates used by the very next click.
        state.pointer_location = projected.into();
        if let Some(event) = pointer_input::motion(
            state,
            shared,
            smithay::backend::input::InputTime::now(),
            |_| projected,
            None,
        ) {
            state.push_event(event);
        }
        state.needs_redraw = true;
        state.request_client_flush();
    }
}

fn queue_kms_reinit(shared: &Arc<Mutex<SharedState>>) {
    shared.lock_safe().kms_needs_reinit = true;
}

/// Bounded exponential backoff for a failed KMS rebuild. Without it one
/// failure (EBUSY during a VT handoff, a racing hotplug) dropped the request,
/// and a hot-plugged monitor stayed dark until an unrelated event queued
/// another rebuild.
#[derive(Debug, Default)]
struct KmsReinitRetry {
    failures: u32,
}

impl KmsReinitRetry {
    const MAX_RETRIES: u32 = 6;
    const FIRST_DELAY: Duration = Duration::from_millis(250);

    // A suspended master may have no other wakeup. Keep retrying slowly
    // after the normal budget, without restarting the fast retry sequence.
    fn on_probe_failure(&mut self, resuming: bool) -> Option<Duration> {
        if resuming && self.failures >= Self::MAX_RETRIES {
            return Some(Duration::from_secs(15));
        }
        self.on_failure()
    }

    /// Record a failed attempt and return the delay before the next one, or
    /// `None` once the budget is spent. The count then starts over, so the
    /// next hotplug or session activation gets a full budget again.
    fn on_failure(&mut self) -> Option<Duration> {
        self.failures += 1;
        if self.failures > Self::MAX_RETRIES {
            self.failures = 0;
            return None;
        }
        Some(Self::FIRST_DELAY * 2u32.pow(self.failures - 1))
    }

    fn reset(&mut self) {
        self.failures = 0;
    }
}

/// Hand every retired device fd that nobody else holds to `close`, with sole
/// ownership. Fds still shared stay queued for a later call. Returns how
/// many were handed over.
fn release_unshared_device_fds(
    retired: &mut Vec<smithay::utils::DeviceFd>,
    mut close: impl FnMut(std::os::fd::OwnedFd),
) -> usize {
    let mut released = 0;
    for device in std::mem::take(retired) {
        match TryInto::<std::os::fd::OwnedFd>::try_into(device) {
            Ok(fd) => {
                close(fd);
                released += 1;
            }
            Err(still_shared) => retired.push(still_shared),
        }
    }
    released
}

/// Send `stopped` to the ext-image-copy-capture sessions of every output in
/// `previous` that `current` no longer holds. Outputs compare by identity: a
/// KMS rebuild publishes new `Output`s under the old connector names, and
/// the old ones are never rendered again. Returns whether any event was
/// sent, so the caller can flush clients.
fn stop_capture_sessions_of_departed_outputs(
    previous: &[smithay::output::Output],
    current: &[smithay::output::Output],
) -> bool {
    let mut stopped = false;
    for output in previous.iter().filter(|output| !current.contains(output)) {
        stopped |=
            crate::backend::wayland_udev::image_copy_capture::stop_output_capture_sessions(output);
    }
    stopped
}

// Keep test-only helpers after production code: structural regression tests
// deliberately inspect the prefix before the first test-only item.
/// Test-only entry to the production single-surface renderer, without exposing
/// the KMS state or duplicating capture logic in the protocol fixtures.
#[cfg(test)]
pub(crate) fn fulfill_test_toplevel_capture(
    renderer: &mut smithay::backend::renderer::gles::GlesRenderer,
    cache: &mut Option<(i32, i32, smithay::backend::renderer::gles::GlesRenderbuffer)>,
    state: &JwmWaylandState,
    pending: &super::image_copy_capture::PendingImageCaptureQueue,
) {
    KmsState::fulfill_image_capture_toplevel_frames(renderer, cache, state, pending, None);
}

// For the headless GL suite, which drives the KMS staging composite under the
// lock that serializes every GL context in the test process.
#[cfg(test)]
pub(super) use self::kms::composite_scaled_buffer_for_tests;

#[cfg(test)]
mod udev_backend_selection_tests {
    #[test]
    fn viewport_resize_tracks_configured_size_independently_of_animation() {
        let configured = crate::backend::api::Geometry {
            x: 400,
            y: 200,
            w: 1200,
            h: 800,
            border: 0,
        };
        // Both an old-size commit and a commit for a superseded layout must
        // still request the latest target; a target-sized buffer is ready
        // even while its visual rectangle is only halfway there.
        assert!(super::viewport_resize_pending(
            (800, 600),
            Some(&configured)
        ));
        assert!(super::viewport_resize_pending(
            (1000, 700),
            Some(&configured)
        ));
        assert!(!super::viewport_resize_pending(
            (1200, 800),
            Some(&configured)
        ));
        assert!(!super::viewport_resize_pending(
            (1196, 804),
            Some(&configured)
        ));
        assert!(super::viewport_resize_pending(
            (1195, 800),
            Some(&configured)
        ));
        assert!(!super::viewport_resize_pending((800, 600), None));
    }

    #[cfg(test)]
    mod builtin_lock_recovery_tests {
        use super::*;

        fn locked() -> SystemUiOverlay {
            SystemUiOverlay {
                locked: true,
                title: "Lock snapshot".into(),
                ..Default::default()
            }
        }

        #[test]
        fn deferred_frames_expire_on_lock_changes_even_after_shield_completion() {
            let mut desired = CompositorDesiredState::default();
            assert!(desired.set_system_ui(Some(locked())));
            desired.frame_completed();
            assert!(!desired.needs_lock_shield(true));
            assert!(!desired.set_system_ui(Some(locked())));
            assert!(desired.set_system_ui(None));
            assert!(!desired.set_system_ui(None));
        }

        #[test]
        fn full_lock_snapshot_survives_rebuild_until_completed_frame() {
            let mut desired = CompositorDesiredState::default();
            desired.set_system_ui(Some(locked()));
            desired.frame_completed();
            assert!(desired.begin_rebuild(true));
            assert!(desired.needs_lock_shield(false));
            desired.installed();
            assert_eq!(desired.system_ui, Some(locked()));
            assert!(desired.needs_lock_shield(true));
            desired.frame_completed();
            assert!(!desired.needs_lock_shield(true));
        }

        #[test]
        fn consecutive_failed_constructions_keep_intent_and_shield() {
            let mut desired = CompositorDesiredState::default();
            desired.set_system_ui(Some(locked()));
            assert!(desired.begin_rebuild(true));
            for _ in 0..3 {
                assert!(desired.begin_rebuild(false));
                assert!(desired.needs_lock_shield(false));
                assert_eq!(desired.system_ui, Some(locked()));
            }
            desired.installed();
            assert!(!desired.restore_after_reinit);
            assert!(desired.needs_lock_shield(true));
            desired.frame_completed();
            assert!(!desired.needs_lock_shield(true));
        }

        #[test]
        fn updates_and_unlock_while_renderer_missing_replace_saved_snapshot() {
            let mut desired = CompositorDesiredState::default();
            desired.set_system_ui(Some(locked()));
            desired.begin_rebuild(true);
            let mut updated = locked();
            updated.hint = "Try again".into();
            desired.set_system_ui(Some(updated.clone()));
            desired.installed();
            assert_eq!(desired.system_ui, Some(updated));
            desired.set_system_ui(None);
            assert!(!desired.needs_lock_shield(false));
        }

        #[test]
        fn monitor_prompt_does_not_black_every_output() {
            let mut desired = CompositorDesiredState::default();
            let mut overlay = locked();
            overlay.monitor_lock = true;
            desired.set_system_ui(Some(overlay));
            desired.begin_rebuild(true);
            assert!(!desired.needs_lock_shield(false));
            desired.installed();
            assert!(!desired.needs_lock_shield(true));
        }

        #[test]
        fn deliberate_disable_cancels_rebuild_without_unlocking() {
            let mut desired = CompositorDesiredState::default();
            desired.set_system_ui(Some(locked()));
            desired.begin_rebuild(true);
            assert!(std::mem::take(&mut desired.restore_after_reinit));
            assert!(!desired.begin_rebuild(false));
            assert!(desired.needs_lock_shield(false));
        }

        #[test]
        fn retry_budget_exhaustion_preserves_lock_and_allows_later_recovery() {
            let mut desired = CompositorDesiredState::default();
            let mut retry = KmsReinitRetry::default();
            desired.set_system_ui(Some(locked()));
            desired.begin_rebuild(true);
            for _ in 0..KmsReinitRetry::MAX_RETRIES {
                assert!(retry.on_failure().is_some());
            }
            assert!(retry.on_failure().is_none());
            assert!(desired.needs_lock_shield(false));
            assert!(desired.begin_rebuild(false));
            desired.installed();
            desired.frame_completed();
            assert!(!desired.needs_lock_shield(true));
        }
    }

    use super::*;
    use crate::config::{ArgumentConfig, GestureSwipeConfig};

    #[test]
    fn shell_layer_requires_both_the_surface_role_and_namespace() {
        for name in ["jwm-shell-1-0-left-2-1", "jwm-shell-1-0-bottom-2-1-sensor"] {
            assert!(is_shell_layer(true, &[name]));
            assert!(!is_shell_layer(false, &[name]));
        }
        assert!(!is_shell_layer(true, &["relm_bar"]));
    }

    fn process_can_run(pid: u32) -> bool {
        let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some(comm_end) = stat.iter().rposition(|byte| *byte == b')') else {
            return true;
        };
        !matches!(
            stat.get(comm_end + 1..)
                .and_then(|suffix| suffix.iter().find(|byte| !byte.is_ascii_whitespace())),
            Some(b'Z' | b'X' | b'x')
        )
    }

    #[test]
    fn environment_import_runs_both_paths_in_order_after_a_failure() {
        use std::os::unix::process::ExitStatusExt as _;

        let mut calls: Vec<(String, Vec<String>)> = Vec::new();
        sync_env_import_with(&["WAYLAND_DISPLAY", "DISPLAY"], |command, args| {
            calls.push((
                command.to_string(),
                args.iter().map(|arg| (*arg).to_string()).collect(),
            ));
            if calls.len() == 1 {
                Err(io::Error::other("offline dbus failure"))
            } else {
                Ok(std::process::ExitStatus::from_raw(0))
            }
        });

        let owned = |args: &[&str]| {
            args.iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "dbus-update-activation-environment");
        assert_eq!(
            calls[0].1,
            owned(&["--systemd", "WAYLAND_DISPLAY", "DISPLAY"])
        );
        assert_eq!(calls[1].0, "systemctl");
        assert_eq!(
            calls[1].1,
            owned(&["--user", "import-environment", "WAYLAND_DISPLAY", "DISPLAY"])
        );
    }

    #[test]
    fn environment_import_command_has_a_hard_deadline() {
        let started = Instant::now();
        let error = run_env_import_command(
            "sh",
            &["-c", "exec sleep 10"],
            Duration::from_millis(25),
            &crate::child_environment::ChildEnvironment::default(),
        )
        .expect_err("stalled environment importer must time out");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn environment_import_command_reaps_its_launch_tree() {
        let marker = std::env::temp_dir().join(format!(
            "jwm-env-import-launch-tree-{}.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        let marker_arg = marker.to_string_lossy().into_owned();
        let status = run_env_import_command(
            "sh",
            &[
                "-c",
                "sleep 10 & printf '%s %s' \"$$\" \"$!\" > \"$1\"",
                "jwm-env-import-test",
                marker_arg.as_str(),
            ],
            Duration::from_secs(1),
            &crate::child_environment::ChildEnvironment::default(),
        )
        .expect("short environment importer should complete");
        assert!(status.success());

        let pids = std::fs::read_to_string(&marker).expect("launcher wrote its process ids");
        std::fs::remove_file(&marker).expect("remove process-id marker");
        let mut pids = pids.split_ascii_whitespace().map(|pid| {
            pid.parse::<u32>()
                .expect("launcher process id should be numeric")
        });
        let launcher = pids.next().expect("direct launcher pid");
        let descendant = pids.next().expect("background descendant pid");
        assert!(pids.next().is_none());

        let mut wait_status = 0;
        let wait_result =
            unsafe { libc::waitpid(launcher as libc::pid_t, &mut wait_status, libc::WNOHANG) };
        assert_eq!(wait_result, -1, "direct launcher remained waitable");
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD),
            "direct launcher was not reaped through its Child handle"
        );

        for _ in 0..50 {
            if !process_can_run(descendant) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = unsafe { libc::kill(descendant as libc::pid_t, libc::SIGKILL) };
        panic!("environment importer descendant {descendant} survived its process group");
    }

    fn color_params(primaries_named: u32, tf_named: u32) -> ParametricParams {
        ParametricParams {
            primaries_named: Some(primaries_named),
            tf_named: Some(tf_named),
            ..ParametricParams::default()
        }
    }

    fn logical_rect(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (width, height).into())
    }

    fn swipe_binding(fingers: u32, direction: &str) -> GestureSwipeConfig {
        GestureSwipeConfig {
            fingers,
            direction: direction.to_string(),
            function: "scrolling_focus_column".to_string(),
            argument: ArgumentConfig::Int(1),
        }
    }

    #[test]
    fn shortcut_passthrough_grabs_survive_config_refresh_without_repeating() {
        let mut shared = SharedState::default();
        let exit = (
            Mods::SUPER | Mods::CONTROL,
            crate::backend::common_define::keys::KEY_F12,
        );
        shared.suppressed_keycodes.insert(30);
        shared.repeat = repeat(1, Mods::ALT, 100, Instant::now());
        shared.replace_key_grabs(&[exit]);
        assert!(shared.repeat.is_none());
        assert!(shared.suppressed_keycodes.contains(&30));
        assert_eq!(shared.key_bindings.len(), 1);
        assert_eq!(
            (shared.key_bindings[0].mods, shared.key_bindings[0].keysym),
            exit
        );
        assert!(!shared.key_bindings[0].repeatable);
        // A new config allocation must not restore all WM bindings while
        // policy still owns a passthrough window.
        shared.refresh_key_bindings(Arc::new(Config::default()));
        assert_eq!(shared.key_bindings.len(), 1);
        assert_eq!(
            (shared.key_bindings[0].mods, shared.key_bindings[0].keysym),
            exit
        );
        let normal: Vec<_> = CONFIG
            .load()
            .get_keys()
            .iter()
            .map(|key| (key.mask, key.key_sym))
            .collect();
        shared.replace_key_grabs(&normal);
        assert!(shared.key_bindings.iter().any(|binding| binding.repeatable));
        shared.replace_key_grabs(&[]);
        assert!(shared.key_bindings.is_empty());
    }

    fn repeat(
        generation: u64,
        required_mods: Mods,
        press_time: u32,
        pressed_at: Instant,
    ) -> Option<RepeatState> {
        Some(RepeatState {
            generation,
            session_lock_epoch: 3,
            keycode: 42,
            mods_raw: required_mods.bits(),
            required_mods,
            press_time,
            pressed_at,
            timer_token: None,
        })
    }

    #[test]
    fn new_client_inhibitor_stops_a_held_shortcut_without_another_key_edge() {
        use crate::backend::wayland_udev::image_copy_capture::{
            authority_tests::App, wire_test_client::Server,
        };
        let mut server = Server::new();
        let mut app = App::new(&mut server);
        server.state.set_active_toplevel(Some(app.window));
        let start = Instant::now();
        let mut shared = SharedState::default();
        shared.refresh_key_bindings(CONFIG.load_full());
        shared.mods_state = Mods::ALT.bits();
        shared.repeat = repeat(12, Mods::ALT, 1_000, start);
        shared.repeat.as_mut().unwrap().session_lock_epoch = server.state.session_lock_epoch;
        let first = start + KEY_REPEAT_DELAY;
        assert!(shared.next_key_repeat(&server.state, 12, first).is_some());

        let seat = app.client.bind("wl_seat", 7);
        let manager = app
            .client
            .bind("zwp_keyboard_shortcuts_inhibit_manager_v1", 1);
        let inhibitor = app.client.new_id();
        app.client
            .request(manager, 1, &[inhibitor, app.surface, seat]);
        server.roundtrip();
        assert!(server.state.seat.keyboard_shortcuts_inhibited());
        assert!(
            shared
                .next_key_repeat(&server.state, 12, first + KEY_REPEAT_INTERVAL)
                .is_none()
        );
        assert!(shared.repeat.is_none());

        app.client.request(inhibitor, 0, &[]);
        server.roundtrip();
        assert!(!server.state.seat.keyboard_shortcuts_inhibited());
        assert!(
            shared
                .next_key_repeat(&server.state, 12, first + KEY_REPEAT_INTERVAL * 2)
                .is_none()
        );
    }

    #[test]
    fn panel_navigation_repeats_only_while_the_grab_owns_the_key() {
        use crate::backend::common_define::keys;
        let mut shared = SharedState::default();
        assert!(!shared.repeatable_key(keys::KEY_Down, Mods::NONE));
        shared.set_system_ui_grab(true, false);
        for key in [keys::KEY_Down, keys::KEY_Page_Up, keys::KEY_BackSpace] {
            assert!(shared.repeatable_key(key, Mods::NONE));
            assert!(!shared.repeatable_key(key, Mods::SUPER));
        }
        for key in [keys::KEY_Escape, keys::KEY_Return, keys::KEY_Delete] {
            assert!(!shared.repeatable_key(key, Mods::NONE));
        }
        shared.repeat = repeat(9, Mods::NONE, 2_000, Instant::now());
        shared.suppressed_keycodes.insert(42);
        shared.set_system_ui_grab(true, false);
        assert!(
            shared.repeat.is_some(),
            "repainting the same panel retains repeat"
        );
        shared.set_system_ui_grab(false, false);
        shared.set_system_ui_grab(true, true);
        assert!(shared.repeatable_key(keys::KEY_Down, Mods::ALT));
        assert!(shared.repeatable_key(keys::KEY_Tab, Mods::SUPER | Mods::SHIFT));
        assert!(!shared.repeatable_key(keys::KEY_Delete, Mods::ALT));
        assert!(
            shared.repeat.is_none(),
            "reopening cannot rearm the previous grab"
        );
        assert!(
            shared.suppressed_keycodes.contains(&42),
            "release stays suppressed"
        );
    }

    #[test]
    fn key_repeat_first_tick_uses_the_real_initial_delay() {
        let start = Instant::now();
        let mut state = repeat(7, Mods::ALT, 1_000, start);
        let event = advance_key_repeat(
            &mut state,
            7,
            Mods::ALT.bits(),
            true,
            3,
            start + KEY_REPEAT_DELAY,
        )
        .unwrap();
        assert!(matches!(
            event,
            BackendEvent::KeyPress {
                keycode: 42,
                state,
                time: 1_400,
                repeat: true,
            } if state == Mods::ALT.bits()
        ));
        assert_eq!(state.unwrap().press_time, 1_000);

        let next = advance_key_repeat(
            &mut state,
            7,
            Mods::ALT.bits(),
            true,
            3,
            start + KEY_REPEAT_DELAY + KEY_REPEAT_INTERVAL,
        )
        .unwrap();
        assert!(matches!(next, BackendEvent::KeyPress { time: 1_450, .. }));
    }

    #[test]
    fn stale_repeat_timer_never_mutates_the_new_key() {
        let start = Instant::now();
        let mut state = repeat(8, Mods::SUPER, 2_000, start);
        assert!(
            advance_key_repeat(
                &mut state,
                7,
                Mods::SUPER.bits(),
                true,
                3,
                start + KEY_REPEAT_DELAY,
            )
            .is_none()
        );
        let current = state.expect("newer repeat survives");
        assert_eq!(current.generation, 8);
        assert_eq!(current.press_time, 2_000);
    }

    #[test]
    fn releasing_a_required_modifier_cancels_repeat() {
        let start = Instant::now();
        let mut state = repeat(9, Mods::ALT | Mods::SHIFT, 3_000, start);
        assert!(
            advance_key_repeat(
                &mut state,
                9,
                Mods::ALT.bits(),
                true,
                3,
                start + KEY_REPEAT_DELAY,
            )
            .is_none()
        );
        assert!(state.is_none());

        let mut extra_modifier = repeat(9, Mods::ALT, 3_000, start);
        assert!(
            advance_key_repeat(
                &mut extra_modifier,
                9,
                (Mods::ALT | Mods::SHIFT).bits(),
                true,
                3,
                start + KEY_REPEAT_DELAY,
            )
            .is_none()
        );
        assert!(extra_modifier.is_none());
    }

    #[test]
    fn lock_epoch_and_config_change_both_cancel_repeat() {
        let start = Instant::now();
        let mut locked = repeat(10, Mods::ALT, 4_000, start);
        assert!(
            advance_key_repeat(
                &mut locked,
                10,
                Mods::ALT.bits(),
                true,
                4,
                start + KEY_REPEAT_DELAY,
            )
            .is_none()
        );
        assert!(locked.is_none());

        let mut config_changed = repeat(11, Mods::ALT, 4_000, start);
        assert!(
            advance_key_repeat(
                &mut config_changed,
                11,
                Mods::ALT.bits(),
                false,
                3,
                start + KEY_REPEAT_DELAY,
            )
            .is_none()
        );
        assert!(config_changed.is_none());
    }

    #[test]
    fn repeat_timestamp_wraps_like_wayland_input_time() {
        let start = Instant::now();
        let mut state = repeat(12, Mods::ALT, u32::MAX - 100, start);
        let event = advance_key_repeat(
            &mut state,
            12,
            Mods::ALT.bits(),
            true,
            3,
            start + KEY_REPEAT_DELAY,
        )
        .unwrap();
        assert!(matches!(event, BackendEvent::KeyPress { time: 299, .. }));
    }

    #[test]
    fn virtual_keyboards_see_the_modal_state_before_every_client_dispatch() {
        // Virtual keyboards are served inside the client dispatch and bypass
        // the physical key filter, so the run loop must hand the state the
        // same modal answer right before it, every iteration.
        let source = include_str!("backend.rs");
        let production = source.split_once("#[cfg(test)]").unwrap().0;
        let sync = production
            .find("self.state.virtual_input_blocked = {")
            .expect("the run loop mirrors the modal state");
        let dispatch = production[sync..]
            .find(".dispatch(timeout, &mut *self.state)")
            .expect("the mirror comes before the client dispatch");
        let mirrored = &production[sync..sync + dispatch];
        for flag in [
            "system_ui_grab_active",
            "screenshot_grab_active",
            "scroll_capture_active",
            "!session_active",
        ] {
            assert!(mirrored.contains(flag), "missing {flag}");
        }
    }

    #[test]
    fn key_repeat_has_no_idle_periodic_timer() {
        let source = include_str!("backend.rs");
        let production = source.split_once("#[cfg(test)]").unwrap().0;
        assert!(!production.contains("KEY_REPEAT_TICK"));
        assert!(production.contains("Timer::from_duration(KEY_REPEAT_DELAY)"));
        assert!(production.contains("TimeoutAction::ToDuration(KEY_REPEAT_INTERVAL)"));
        assert!(production.contains("TimeoutAction::Drop"));
        assert!(!production.contains("let repeat_handle = event_loop.handle()"));
        assert!(production.contains("refresh_shortcut_snapshot(&mut shared)"));
        assert!(production.contains("cancel_key_repeat_timer(&state.loop_handle"));
        assert!(production.contains("let locked = overlay.as_ref().is_some_and"));
        assert!(
            production.contains("retain(|event| !matches!(event, BackendEvent::KeyPress"),
            "built-in lock must purge queued repeat presses"
        );
        // VT queue purging is exercised against a live seat in vt::tests.

        let state_production = crate::backend::wayland::state::production_state_source();
        assert!(state_production.contains("session_lock_epoch = self.session_lock_epoch"));
        assert!(state_production.contains("BackendEvent::KeyPress { .. }"));
    }

    #[test]
    fn the_ime_popup_pass_logs_at_the_frame_rate_of_nothing() {
        // The candidate window of an input method is alive for as long as the
        // user is typing, and `compositor_render_frame` runs for every frame
        // the compositor needs — a cursor blink, a toast fading, any
        // animation. Two unthrottled `log::info!` lines per popup per frame
        // under the default `info,jwm=info` filter meant a formatted String,
        // an `ObjectId` Debug and a `write(2)` per line on the frame thread.
        // Every other diagnostic in this function is behind the once-a-second
        // `crf_log_this`; these are now too.
        let source = include_str!("backend.rs");
        let popup_pass = source
            .split_once("for anchor in &im_popups {")
            .expect("the IME popup pass exists")
            .1
            .split_once("// Phase 2: Update compositor window textures")
            .expect("Phase 2 follows the popup pass")
            .0;

        let info = format!("log::{}!(", "info");
        assert!(
            !popup_pass.contains(&info),
            "the IME popup pass must not log at info on every frame"
        );
        // `error!` stays unconditional — a failed offscreen create/bind/render
        // is a real fault, not a per-frame observation. Everything else in
        // the pass is throttled.
        let warn = format!("log::{}!(", "warn");
        let gate = format!("if {} {{", "crf_log_this");
        for (index, _) in popup_pass.match_indices(&warn) {
            let before = &popup_pass[..index];
            assert!(
                before.trim_end().ends_with(&gate),
                "an unthrottled warn! in the IME popup pass"
            );
        }
        let debug = format!("log::{}!(", "debug");
        assert!(
            popup_pass.matches(&debug).count() >= 2,
            "the two per-popup diagnostics should survive at debug"
        );
        for (index, _) in popup_pass.match_indices(&debug) {
            let before = &popup_pass[..index];
            assert!(
                before.trim_end().ends_with(&gate),
                "an unthrottled debug! in the IME popup pass"
            );
        }
    }

    #[test]
    fn gesture_swipe_intercept_requires_configured_finger_count() {
        assert!(!gesture_swipe_should_intercept(3, &[]));
        assert!(!gesture_swipe_should_intercept(
            2,
            &[swipe_binding(2, "left")]
        ));
        assert!(!gesture_swipe_should_intercept(
            4,
            &[swipe_binding(3, "left")]
        ));
        assert!(gesture_swipe_should_intercept(
            3,
            &[swipe_binding(3, "left")]
        ));
        assert!(gesture_swipe_should_intercept(
            3,
            &[swipe_binding(3, "LEFT")]
        ));
        assert!(!gesture_swipe_should_intercept(
            6,
            &[swipe_binding(6, "left")]
        ));
        assert!(!gesture_swipe_should_intercept(
            3,
            &[swipe_binding(3, "diagonal")]
        ));
    }

    #[test]
    fn output_source_peaks_aggregate_visible_windows_per_output() {
        // Two side-by-side 1000x800 outputs.
        let outputs = [
            ("HDMI-A-1".to_string(), logical_rect(0, 0, 1000, 800)),
            ("DP-1".to_string(), logical_rect(1000, 0, 1000, 800)),
        ];
        let pq_peak = 10_000.0 / 203.0;

        // Per-output max: the PQ window raises only its own output.
        let windows = [
            (logical_rect(100, 100, 200, 200), 1.0),
            (logical_rect(1200, 100, 200, 200), pq_peak),
        ];
        let peaks = aggregate_output_source_peaks(windows.into_iter(), &outputs);
        assert_eq!(peaks["HDMI-A-1"], 1.0);
        assert_eq!(peaks["DP-1"], pq_peak);

        // A window straddling the boundary raises both outputs.
        let windows = [(logical_rect(900, 100, 300, 200), pq_peak)];
        let peaks = aggregate_output_source_peaks(windows.into_iter(), &outputs);
        assert_eq!(peaks["HDMI-A-1"], pq_peak);
        assert_eq!(peaks["DP-1"], pq_peak);

        // Windows fully outside an output do not count, and an empty scene
        // floors at the SDR reference so all-SDR outputs keep pass-through.
        let windows = [(logical_rect(5000, 100, 200, 200), pq_peak)];
        let peaks = aggregate_output_source_peaks(windows.into_iter(), &outputs);
        assert_eq!(peaks["HDMI-A-1"], 1.0);
        assert_eq!(peaks["DP-1"], 1.0);
        let peaks = aggregate_output_source_peaks(std::iter::empty(), &outputs);
        assert_eq!(peaks["HDMI-A-1"], 1.0);

        // Zero-area intersections (edge-touching rectangles) are not visible.
        let windows = [(logical_rect(1000, 0, 200, 200), pq_peak)];
        let peaks = aggregate_output_source_peaks(windows.into_iter(), &outputs);
        assert_eq!(peaks["HDMI-A-1"], 1.0);
        assert_eq!(peaks["DP-1"], pq_peak);
    }

    #[test]
    fn scene_linear_surface_plan_ignores_geometry_output_order_and_overview_target() {
        // A BT.2020/PQ source makes both candidate legacy targets visibly
        // different from the canonical source→linear-sRGB plan.
        let source = color_params(6, 11);
        let left_output = color_params(1, 2);
        let right_output = color_params(6, 13);
        let left = logical_rect(0, 0, 1000, 800);
        let right = logical_rect(1000, 0, 1000, 800);
        let forward = [(left, left_output.clone()), (right, right_output.clone())];
        let reverse = [(right, right_output), (left, left_output)];
        let expected = Some(ColorTransform::build_to_linear_srgb(&source));

        // These rectangles model the window before overview on either output,
        // a cross-output placement, and a detached overview target. Overview
        // consumes the already-built WindowState plan, so none may retarget it.
        let placements = [
            logical_rect(100, 100, 600, 500),
            logical_rect(1200, 100, 600, 500),
            logical_rect(750, 100, 700, 500),
            logical_rect(2400, 100, 600, 500),
        ];
        for outputs in [&forward[..], &reverse[..], &[][..]] {
            for placement in placements {
                assert_eq!(
                    plan_frame_surface_color_transform(&source, true, placement, outputs),
                    expected
                );
            }
        }
    }

    #[test]
    fn inactive_scene_linear_target_uses_legacy_largest_overlap_plan() {
        let source = color_params(6, 11);
        let left_output = color_params(1, 2);
        // Matching source/output descriptions exercise legacy identity
        // elision: an inactive/missing FP16 target must not force an explicit
        // scene-linear decode plan.
        let right_output = source.clone();
        let left = logical_rect(0, 0, 1000, 800);
        let right = logical_rect(1000, 0, 1000, 800);
        let forward = [(left, left_output.clone()), (right, right_output.clone())];
        let reverse = [(right, right_output.clone()), (left, left_output.clone())];

        for outputs in [&forward[..], &reverse[..]] {
            assert_eq!(
                plan_frame_surface_color_transform(
                    &source,
                    false,
                    logical_rect(100, 100, 600, 500),
                    outputs,
                ),
                ColorTransform::build(&source, &left_output)
            );
            assert_eq!(
                plan_frame_surface_color_transform(
                    &source,
                    false,
                    logical_rect(1200, 100, 600, 500),
                    outputs,
                ),
                ColorTransform::build(&source, &right_output)
            );
        }

        assert_eq!(
            plan_frame_surface_color_transform(
                &source,
                false,
                logical_rect(100, 100, 600, 500),
                &[],
            ),
            None
        );
        assert_eq!(
            plan_frame_surface_color_transform(
                &source,
                false,
                logical_rect(4000, 100, 600, 500),
                &forward,
            ),
            None,
            "zero-overlap legacy geometry must not inherit an arbitrary output plan"
        );
    }

    fn toast_card(
        id: u64,
        card: [f32; 4],
        buttons: Vec<[f32; 4]>,
    ) -> crate::backend::compositor_common::toast::ToastRects {
        crate::backend::compositor_common::toast::ToastRects { id, card, buttons }
    }

    #[test]
    fn a_press_on_a_card_belongs_to_the_card_not_the_client_under_it() {
        let cards = [
            toast_card(
                1,
                [100.0, 10.0, 300.0, 90.0],
                vec![[110.0, 70.0, 60.0, 24.0]],
            ),
            toast_card(2, [100.0, 110.0, 300.0, 90.0], Vec::new()),
        ];
        // The action chip, the body around it, and the second card.
        assert!(press_hits_toast(&cards, 120.0, 80.0));
        assert!(press_hits_toast(&cards, 380.0, 20.0));
        assert!(press_hits_toast(&cards, 200.0, 150.0));
        // Just outside the stack, and with nothing on screen at all.
        assert!(!press_hits_toast(&cards, 99.0, 20.0));
        assert!(!press_hits_toast(&cards, 200.0, 205.0));
        assert!(!press_hits_toast(&[], 200.0, 20.0));
    }

    #[test]
    fn a_swallowed_press_takes_its_release_with_it_and_only_its_own() {
        let mut swallowed = HashSet::new();
        // Press on a card: swallowed, and its release with it.
        assert!(swallow_toast_button(&mut swallowed, 272, 1, true, true));
        assert!(swallow_toast_button(&mut swallowed, 272, 1, false, false));
        // The release is swallowed exactly once; a stray second one is not.
        assert!(!swallow_toast_button(&mut swallowed, 272, 1, false, false));
        assert!(swallowed.is_empty());

        // A press that missed every card is delivered, and so is its release
        // even if a card has since slid under the pointer.
        assert!(!swallow_toast_button(&mut swallowed, 272, 1, true, false));
        assert!(!swallow_toast_button(&mut swallowed, 272, 1, false, true));

        // Buttons are tracked independently.
        assert!(swallow_toast_button(&mut swallowed, 273, 3, true, true));
        assert!(!swallow_toast_button(&mut swallowed, 274, 2, false, false));
        assert!(swallow_toast_button(&mut swallowed, 273, 3, false, false));
        assert!(swallowed.is_empty());
    }

    #[test]
    fn a_press_whose_release_was_lost_does_not_eat_the_next_one() {
        let mut swallowed = HashSet::new();
        // Press on a card, then the release never arrives: `PauseSession`
        // suspends libinput on a VT switch, and an unplugged mouse takes its
        // held buttons with it. Neither synthesises a release.
        assert!(swallow_toast_button(&mut swallowed, 272, 1, true, true));

        // The next press misses every card, so it reaches the client — and
        // its release has to reach the client too. The entry the lost release
        // never consumed must not outlive the press that replaced it.
        assert!(!swallow_toast_button(&mut swallowed, 272, 1, true, false));
        assert!(!swallow_toast_button(&mut swallowed, 272, 1, false, false));
        assert!(swallowed.is_empty());

        // The other direction still latches: a stale entry is replaced, not
        // merely dropped.
        assert!(swallow_toast_button(&mut swallowed, 272, 1, true, true));
        assert!(swallow_toast_button(&mut swallowed, 272, 1, true, true));
        assert!(swallow_toast_button(&mut swallowed, 272, 1, false, false));
        assert!(swallowed.is_empty());
    }

    #[test]
    fn the_wheel_is_never_swallowed_from_the_client() {
        let mut swallowed = HashSet::new();
        // BTN_4..BTN_7 map to details 4..=7 through the `& 0xFF` fallback.
        // The WM ignores the wheel on a card, so the press must reach the
        // client instead of becoming dead input — on the card or off it.
        for (code, detail) in [(0x104u32, 4u8), (0x105, 5), (0x106, 6), (0x107, 7)] {
            assert!(!swallow_toast_button(
                &mut swallowed,
                code,
                detail,
                true,
                true
            ));
            // Its release is delivered with it, wherever the pointer is then.
            assert!(!swallow_toast_button(
                &mut swallowed,
                code,
                detail,
                false,
                true
            ));
            assert!(!swallow_toast_button(
                &mut swallowed,
                code,
                detail,
                false,
                false
            ));
        }
        assert!(swallowed.is_empty());

        // Like every press, a wheel press discards whatever a previous press
        // of the same code left behind.
        swallowed.insert(0x104);
        assert!(!swallow_toast_button(&mut swallowed, 0x104, 4, true, true));
        assert!(swallowed.is_empty());

        // The real buttons on a card still latch exactly as before.
        assert!(swallow_toast_button(&mut swallowed, 272, 1, true, true));
        assert!(swallow_toast_button(&mut swallowed, 273, 3, true, true));
        assert!(swallow_toast_button(&mut swallowed, 274, 2, true, true));
        assert!(swallow_toast_button(&mut swallowed, 272, 1, false, false));
        assert!(swallow_toast_button(&mut swallowed, 273, 3, false, false));
        assert!(swallow_toast_button(&mut swallowed, 274, 2, false, false));
        assert!(swallowed.is_empty());
    }

    #[test]
    fn a_card_over_an_open_popup_still_reaches_the_window_manager() {
        // A press inside a client's popup is that client's alone; the WM must
        // not also resolve it against the tab strip behind the menu.
        assert!(wm_button_hidden_by_popup(true, false));
        // But a toast card is drawn above every client surface, popups
        // included, and the press was already withheld from the client. If
        // the WM were skipped too, the click would reach nobody and the card
        // could never be dismissed.
        assert!(!wm_button_hidden_by_popup(true, true));
        // Nothing under the pointer changes with no popup at all.
        assert!(!wm_button_hidden_by_popup(false, false));
        assert!(!wm_button_hidden_by_popup(false, true));
    }

    #[test]
    fn the_vrr_metric_follows_the_presentation_statuses() {
        assert!(!any_output_vrr_active([]));
        assert!(!any_output_vrr_active([false, false]));
        assert!(any_output_vrr_active([false, true]));
        assert!(any_output_vrr_active([true]));
    }

    #[test]
    fn the_vrr_metric_is_read_back_from_kms_after_the_frame() {
        let source = include_str!("backend.rs");
        let start = source
            .find(&format!("fn {}(&mut self)", "refresh_output_vrr_metric"))
            .expect("the VRR metric feed is missing");
        let end = start
            + source[start..]
                .find("\n    fn ")
                .expect("metric feed body terminator missing");
        let body = &source[start..end];
        let reader = format!(
            "{}(kms.{}(&self.state))",
            "any_output_vrr_active", "presentation_vrr_states"
        );
        assert!(
            body.contains(&reader),
            "the metric must come from the KMS presentation statuses"
        );
        assert!(body.contains(&format!("compositor.{}(active)", "set_output_vrr_active")));
    }

    #[test]
    fn due_handler_deadline_is_ignored_while_presentation_is_unavailable() {
        assert_eq!(handler_wakeup_timeout(false, Some(Duration::ZERO)), None);
        assert_eq!(
            handler_wakeup_timeout(true, Some(Duration::ZERO)),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn compositor_only_animation_runs_update_when_presentation_is_available() {
        assert!(should_run_handler_update(true, false, false, false, true));
        assert!(!should_run_handler_update(false, false, false, false, true));
    }

    #[test]
    fn ipc_readiness_runs_update_and_parks_only_while_presentation_is_unavailable() {
        // A readable readiness hub alone is a reason to run the handler.
        assert!(should_run_handler_update(true, true, false, false, false));
        use ReadinessSourceAction::{Keep, Park, Resume};
        assert_eq!(readiness_source_action(true, true, false), Keep);
        assert_eq!(readiness_source_action(true, false, false), Keep);
        // Frame pending or session inactive: update cannot drain it, so a
        // level-triggered source would make every dispatch return at once.
        assert_eq!(readiness_source_action(false, true, false), Park);
        assert_eq!(readiness_source_action(false, false, false), Keep);
        assert_eq!(readiness_source_action(false, true, true), Keep);
        assert_eq!(readiness_source_action(true, false, true), Resume);
    }

    #[test]
    fn udev_run_loop_wakes_for_handler_readiness() {
        let source = include_str!("backend.rs");
        let run = source
            .split_once("fn run(&mut self, handler: &mut dyn EventHandler)")
            .expect("Backend::run")
            .1;
        let run = run.split_once("\n    fn ").map_or(run, |(body, _)| body);
        let compact = run.split_whitespace().collect::<String>();
        assert!(compact.contains("handler.duplicate_update_readiness_fd()"));
        assert!(compact.contains("handler.duplicate_ipc_readiness_fd()"));
        assert!(compact.contains("handler.poll_inactive_ipc()"));
        assert!(compact.contains("handled_any||update_requested"));
    }

    #[test]
    fn compositor_only_animation_keeps_the_frame_wakeup_armed() {
        assert!(render_work_is_pending(true, false, false, false, true));
        assert!(!render_work_is_pending(false, false, false, false, true));
    }

    #[test]
    fn lost_page_flip_keeps_the_event_loop_watchdog_armed() {
        let watchdog = Duration::from_millis(73);
        assert_eq!(
            event_loop_timeout(false, false, None, None, None, Some(watchdog)),
            Some(watchdog),
            "a pending frame needs its own wakeup even when presentation blocks all other work"
        );
        assert_eq!(
            event_loop_timeout(
                false,
                false,
                Some(Duration::from_micros(4166)),
                None,
                None,
                Some(watchdog)
            ),
            Some(Duration::from_micros(4166)),
            "normal render cadence may wake the loop sooner"
        );
    }

    #[test]
    fn animation_timer_never_postpones_input_or_a_nearer_output_deadline() {
        let mut clock = kms::AnimationClock::default();
        let start = Instant::now();
        let render = clock.next_wakeup(
            Some(Duration::from_nanos(4_166_666)),
            start,
            start + Duration::from_millis(2),
        );
        assert_eq!(render, Some(Duration::from_nanos(2_166_666)));
        let earlier = Some(Duration::from_micros(300));
        assert_eq!(
            event_loop_timeout(true, false, render, None, None, earlier),
            Some(Duration::ZERO)
        );
        assert_eq!(
            event_loop_timeout(false, false, render, None, None, earlier),
            earlier
        );
    }

    fn test_output(id: OutputId, name: &str) -> OutputInfo {
        OutputInfo {
            id,
            name: name.to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            refresh_rate: 60_000,
            transform: 0,
            hdr_capable: false,
            hdr_metadata: None,
            identity: crate::backend::api::OutputIdentity::connector_only(name),
            physical_width_mm: 0,
            physical_height_mm: 0,
            preferred_width: 0,
            preferred_height: 0,
            preferred_refresh_mhz: 0,
        }
    }

    #[test]
    fn hotplug_diff_does_not_remove_a_disabled_head_twice_or_announce_a_failed_addition() {
        let shared = two_head_shared();
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let left = test_output(OutputId(1), "DP-1");
        let right = test_output(OutputId(2), "DP-2");
        let inventory = |outputs| OutputInventory {
            outputs,
            key_to_id: HashMap::from([(1, left.id), (2, right.id)]),
            next_raw: 3,
        };
        shared
            .lock_safe()
            .disabled_outputs
            .insert(right.name.clone());
        assert!(!inventory(vec![left.clone()]).publish(&shared, &queue, Some(&HashSet::new())));
        assert!(queue.lock_safe().is_empty());
        assert!(shared.lock_safe().disabled_outputs.is_empty());
        assert!(!inventory(vec![left.clone()]).publish(&shared, &queue, Some(&HashSet::new())));
        let mut reconnected = right.clone();
        reconnected.x = left.width;
        assert!(inventory(vec![left.clone(), reconnected]).publish(
            &shared,
            &queue,
            Some(&HashSet::new())
        ));
        assert!(
            matches!(queue.lock_safe().pop_front(), Some(BackendEvent::OutputAdded(output)) if output.id == right.id && output.x == left.width)
        );
        assert!(inventory(vec![left.clone()]).publish(&shared, &queue, Some(&HashSet::new())));
        assert!(
            matches!(queue.lock_safe().pop_front(), Some(BackendEvent::OutputRemoved(id)) if id == right.id)
        );
        assert!(queue.lock_safe().is_empty());
    }

    #[test]
    fn hotplug_replacement_detects_identity_changes_but_ignores_geometry() {
        let first = test_output(OutputId(1), "DP-1");
        let old = [first.clone()];
        let mut probed = [first];
        probed[0].x = 800;
        probed[0].width = 1280;
        probed[0].refresh_rate = 74_993;
        assert!(replaced_panels(&old, &probed).is_empty());
        probed[0].identity.serial_number = Some(42);
        assert_eq!(
            replaced_panels(&old, &probed),
            HashSet::from(["DP-1".to_owned()])
        );
    }

    #[test]
    fn reprobed_hdr_metadata_changes_the_profile_without_replacing_the_panel() {
        use crate::backend::wayland_udev::color_management::{
            output_edid_hdr_capabilities, output_hdr_metadata_active,
        };
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::test_output as wl_output;

        let mut panel = test_output(OutputId(1), "DP-1");
        panel.hdr_capable = true;
        panel.hdr_metadata = Some(crate::backend::edid::EdidHdrCapabilities {
            max_luminance_nits: 1000.0,
            min_luminance_nits: 0.005,
            max_frame_average_nits: 400.0,
            supports_bt2020: true,
            supports_pq: true,
            supports_hlg: false,
        });
        let old = [panel.clone()];
        panel.hdr_metadata.as_mut().unwrap().max_frame_average_nits = 565.0;
        let mut probed = [panel];
        let enabled = HashSet::new();
        let disabled = HashSet::from(["DP-1".to_owned()]);
        assert!(replaced_panels(&old, &probed).is_empty());
        assert!(matches!(
            output_changes(&old, &enabled, &probed, &enabled).as_slice(),
            [BackendEvent::OutputChanged(_)]
        ));
        assert!(output_changes(&old, &disabled, &probed, &disabled).is_empty());

        let outputs = [wl_output("DP-1")];
        attach_edid_caps_to_outputs(&outputs, &old, None);
        attach_edid_caps_to_outputs(&outputs, &probed, None);
        assert_eq!(
            output_edid_hdr_capabilities(&outputs[0])
                .unwrap()
                .max_frame_average_nits,
            565.0
        );
        assert!(!output_hdr_metadata_active(&outputs[0]));
        probed[0].hdr_metadata = None;
        probed[0].hdr_capable = false;
        assert!(replaced_panels(&old, &probed).is_empty());
        attach_edid_caps_to_outputs(&outputs, &probed, None);
        assert!(output_edid_hdr_capabilities(&outputs[0]).is_none());
    }

    #[test]
    fn shell_hub_mixed_output_scale_requires_an_exact_unique_owner() {
        let mut left = test_output(OutputId(1), "DP-1");
        left.x = -1920;
        left.y = -100;
        left.scale = 2.0;
        let mut right = test_output(OutputId(2), "DP-2");
        right.scale = 1.25;
        let viewport = |o: &OutputInfo| crate::backend::api::SystemUiViewport {
            x: o.x,
            y: o.y,
            width: o.width,
            height: o.height,
        };
        let l = viewport(&left);
        let r = viewport(&right);
        let mut unmatched = l;
        unmatched.width -= 1;
        assert_eq!(
            control_center_scale_for_viewport([&left, &right], l),
            Some(2.0)
        );
        assert_eq!(
            control_center_scale_for_viewport([&right, &left], r),
            Some(1.25)
        );
        assert_eq!(
            control_center_scale_for_viewport([&left, &right], unmatched),
            None
        );

        let mut duplicate = left.clone();
        duplicate.id = OutputId(3);
        duplicate.scale = 1.5;
        assert_eq!(
            control_center_scale_for_viewport([&left, &duplicate], l),
            None
        );
        left.transform = 1;
        assert_eq!(control_center_scale_for_viewport([&left, &right], l), None);
        left.transform = 0;
        for scale in [1.0, 0.75, 5.0, f32::NAN] {
            left.scale = scale;
            assert_eq!(control_center_scale_for_viewport([&left, &right], l), None);
        }
    }

    #[test]
    fn pointer_projection_rejects_the_gap_below_a_shorter_head() {
        let left = test_output(OutputId(1), "DP-1");
        let mut right = test_output(OutputId(2), "DP-2");
        right.x = 1920;
        right.height = 720;
        let outputs = [left, right];
        let (x, y) = project_pointer_to_outputs(&outputs, 1950.0, 1000.0);
        assert_eq!(x, 1920.0_f64.next_down());
        assert_eq!(y, 1000.0);
        assert_eq!(output_at(&outputs, x, y), Some(OutputId(1)));
    }

    #[test]
    fn absolute_pointer_endpoint_stays_inside_half_open_output() {
        let outputs = [test_output(OutputId(1), "DP-1")];
        let (width, height, ox, oy) = output_bounds(&outputs);
        let (x, y) =
            project_pointer_to_outputs(&outputs, f64::from(ox + width), f64::from(oy + height));
        assert_eq!((x, y), (1920.0_f64.next_down(), 1080.0_f64.next_down()));
        assert_eq!(output_at(&outputs, x, y), Some(OutputId(1)));
    }

    #[test]
    fn pointer_projection_preserves_negative_origins_and_valid_subpixels() {
        let mut output = test_output(OutputId(1), "DP-1");
        output.x = -1920;
        output.y = -1080;
        let outputs = [output];
        assert_eq!(
            project_pointer_to_outputs(&outputs, -0.25, -0.75),
            (-0.25, -0.75)
        );
        let (x, y) = project_pointer_to_outputs(&outputs, 0.0, 0.0);
        assert!(x < 0.0 && y < 0.0);
        assert_eq!(output_at(&outputs, x, y), Some(OutputId(1)));
    }

    #[test]
    fn root_pointer_query_preserves_projected_negative_output_ownership() {
        let mut output = test_output(OutputId(1), "DP-negative");
        output.x = -1920;
        output.y = -1080;
        let outputs = [output];
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let input = UdevInputOps {
            shared: shared.clone(),
        };
        for (x, y) in [(-0.25, -0.75), (0.0, 0.0), (-1920.0, -1080.0)] {
            let projected = project_pointer_to_outputs(&outputs, x, y);
            {
                let mut state = shared.lock_safe();
                state.pointer_x = projected.0;
                state.pointer_y = projected.1;
            }
            let (px, py, _, _) = input.query_pointer_root().unwrap();
            assert_eq!(
                output_at(&outputs, f64::from(px), f64::from(py)),
                Some(OutputId(1)),
            );
            assert_eq!(input.get_pointer_position().unwrap(), projected);
        }
    }

    #[test]
    fn pointer_hit_testing_does_not_truncate_negative_subpixels() {
        let outputs = [test_output(OutputId(1), "DP-1")];
        assert_eq!(output_at(&outputs, -0.25, 10.0), None);
        assert_eq!(output_at(&outputs, 10.0, -0.25), None);
    }

    #[test]
    fn pointer_projection_ignores_invalid_heads_and_handles_no_outputs() {
        let outputs: [OutputInfo; 0] = [];
        assert_eq!(
            project_pointer_to_outputs(&outputs, 17.5, -4.0),
            (17.5, -4.0)
        );
        let mut invalid = test_output(OutputId(1), "DP-1");
        invalid.width = 0;
        assert_eq!(
            project_pointer_to_outputs([&invalid], 17.5, -4.0),
            (17.5, -4.0)
        );
    }

    #[test]
    fn pointer_projection_uses_only_enabled_outputs() {
        let mut shared = SharedState::default();
        let left = test_output(OutputId(1), "DP-1");
        let mut right = test_output(OutputId(2), "DP-2");
        right.x = 1920;
        shared.outputs = vec![left, right];
        shared.disabled_outputs.insert("DP-2".to_string());
        let (x, y) = project_pointer_to_outputs(shared.enabled_outputs(), 2000.0, 10.0);
        assert_eq!((x, y), (1920.0_f64.next_down(), 10.0));
    }

    #[test]
    fn overlapping_disabled_head_cannot_own_a_projected_pointer() {
        let mut shared = SharedState::default();
        shared.outputs = vec![
            test_output(OutputId(1), "DP-disabled"),
            test_output(OutputId(2), "DP-active"),
        ];
        shared.disabled_outputs.insert("DP-disabled".to_string());
        let (x, y) = project_pointer_to_outputs(shared.enabled_outputs(), 1920.0, 1080.0);
        assert_eq!(output_at(shared.enabled_outputs(), x, y), Some(OutputId(2)),);
        assert_eq!(
            output_at(shared.enabled_outputs(), 100.0, 100.0),
            Some(OutputId(2)),
        );
    }

    #[test]
    fn disabled_adjacent_head_does_not_consume_absolute_device_range() {
        let mut shared = SharedState::default();
        let active = test_output(OutputId(1), "DP-active");
        let mut disabled = test_output(OutputId(2), "DP-disabled");
        disabled.x = 1920;
        shared.outputs = vec![active, disabled];
        shared.disabled_outputs.insert("DP-disabled".to_string());
        let (width, height, x, y) = output_bounds(shared.enabled_outputs());
        assert_eq!((width, height, x, y), (1920, 1080, 0, 0));
        let (px, py) = project_pointer_to_outputs(
            shared.enabled_outputs(),
            f64::from(x) + 0.75 * f64::from(width),
            f64::from(y) + 0.5 * f64::from(height),
        );
        assert_eq!((px, py), (1440.0, 540.0));
    }

    #[test]
    fn absolute_device_bounds_preserve_enabled_negative_origins() {
        let mut left = test_output(OutputId(1), "DP-left");
        left.x = -1920;
        left.y = -720;
        let right = test_output(OutputId(2), "DP-right");
        assert_eq!(output_bounds([&left, &right]), (3840, 1800, -1920, -720));
    }

    #[test]
    fn absolute_device_bounds_clamp_extreme_extents_without_overflow() {
        let mut low = test_output(OutputId(1), "DP-low");
        low.x = i32::MIN;
        low.y = i32::MIN;
        let mut high = test_output(OutputId(2), "DP-high");
        high.x = i32::MAX;
        high.y = i32::MAX;
        assert_eq!(
            output_bounds([&low, &high]),
            (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
        );
    }

    #[test]
    fn absolute_device_bounds_keep_empty_effective_output_fallback() {
        let mut shared = SharedState::default();
        shared.outputs.push(test_output(OutputId(1), "DP-disabled"));
        shared.disabled_outputs.insert("DP-disabled".to_string());
        assert_eq!(output_bounds(shared.enabled_outputs()), (1920, 1080, 0, 0));
    }

    #[test]
    fn drag_watchdog_observes_physical_button_mask_even_after_delivery_changes() {
        use crate::backend::api::InputOps;
        let input = super::UdevInputOps {
            shared: Default::default(),
        };
        input.shared.lock().unwrap().mods_state = 4;
        let mask = || input.query_pointer_root().unwrap().2;
        assert_eq!(mask(), 4);
        {
            let mut state = input.shared.lock().unwrap();
            state.button_routes.button(272, true, true);
            state.button_routes.button(273, true, false);
            state.button_routes.button(275, true, true);
        }
        assert_eq!(mask(), 4 | 1 << 8 | 1 << 10);
        input.shared.lock().unwrap().button_routes.set_modal(true);
        assert_eq!(mask(), 4 | 1 << 8 | 1 << 10);
        input
            .shared
            .lock()
            .unwrap()
            .button_routes
            .button(272, false, true);
        assert_eq!(mask(), 4 | 1 << 10);
        input
            .shared
            .lock()
            .unwrap()
            .button_routes
            .button(273, false, true);
        assert_eq!(mask(), 4);
    }

    #[test]
    fn modal_button_transition_releases_delivered_press_and_blocks_physical_up() {
        let mut routes = ButtonRoutes::default();
        assert!(routes.button(272, true, true));
        routes.set_modal(true);
        assert_eq!(routes.take_releases(), (vec![272], false));
        routes.set_modal(false);
        assert!(!routes.button(272, false, true));
        assert_eq!(routes.take_releases(), (vec![], false));
    }

    #[test]
    fn modal_owned_button_cannot_leak_release_when_modal_closes() {
        let mut routes = ButtonRoutes::default();
        routes.set_modal(true);
        assert!(!routes.button(272, true, true));
        routes.set_modal(false);
        assert!(!routes.button(272, false, true));
        assert!(routes.button(272, true, true));
        assert!(routes.button(272, false, true));
    }

    #[test]
    fn button_routes_preserve_toast_ownership_and_independent_buttons() {
        let mut routes = ButtonRoutes::default();
        assert!(!routes.button(272, true, false));
        assert!(routes.button(273, true, true));
        assert!(!routes.button(272, false, true));
        assert!(routes.button(273, false, false));
        assert!(!routes.button(274, false, true));
    }

    #[test]
    fn lost_release_and_duplicate_press_restart_button_ownership() {
        let mut routes = ButtonRoutes::default();
        assert!(routes.button(272, true, true));
        assert!(routes.button(272, true, true));
        assert_eq!(routes.take_releases(), (vec![272], false));
        assert!(routes.button(272, false, true));
        assert!(routes.button(272, true, true));
        routes.set_modal(true); // VT pause loses the physical release.
        assert_eq!(routes.take_releases(), (vec![272], false));
        routes.set_modal(false);
        assert!(routes.button(272, true, true));
        assert!(routes.button(272, false, true));
    }

    #[test]
    fn lock_epoch_retires_old_buttons_before_new_owner_delivery() {
        let mut routes = ButtonRoutes::default();
        assert!(routes.button(272, true, true));
        routes.set_owner_epoch((true, 1));
        assert_eq!(routes.take_releases(), (vec![272], true));
        assert!(!routes.button(272, false, true));
        assert!(routes.button(273, true, true)); // Fresh locker input still works.
        routes.set_owner_epoch((false, 1));
        assert_eq!(routes.take_releases(), (vec![273], true));
        assert!(!routes.button(273, false, true));
    }

    #[test]
    fn divider_press_release_keeps_client_routes_quiet_through_cancel() {
        use crate::backend::api::{CompositorRect, PairDivider};
        let mut s = SharedState::default();
        s.pointer_x = 640.;
        s.pointer_y = 426.;
        s.pair_divider = Some(PairDivider {
            work_area: CompositorRect::new(0., 52., 1280., 748.),
            split_x: 640.,
            proposed_x: None,
            hovered: false,
            dragging: false,
        });
        assert!(divider_button_route(
            &mut s, 0x110, true, false, false, false
        ));
        assert!(!s.button_routes.button(0x110, true, false));
        s.pair_divider = None; // Escape canceled geometry, physical button remains down.
        assert!(divider_button_route(
            &mut s, 0x111, true, false, false, false
        ));
        assert!(!s.button_routes.button(0x111, true, false));
        assert!(divider_button_route(
            &mut s, 0x110, false, false, false, false
        ));
        assert!(!s.button_routes.button(0x110, false, true));
        assert!(!s.button_routes.button(0x111, false, true));
        assert!(!s.pair_divider_held);
        assert!(!divider_button_route(
            &mut s, 0x110, true, false, false, false
        ));
        assert!(s.button_routes.button(0x110, true, true));
        assert!(s.button_routes.button(0x110, false, true));
    }

    #[test]
    fn divider_admission_preserves_modals_popups_and_existing_application_drags() {
        use crate::backend::api::{CompositorRect, PairDivider};
        let mut s = SharedState::default();
        s.pointer_x = -371.;
        s.pointer_y = 351.;
        s.pair_divider = Some(PairDivider {
            work_area: CompositorRect::new(-741., 52., 741., 598.),
            split_x: -371.,
            proposed_x: None,
            hovered: true,
            dragging: false,
        });
        for (locked, busy, popup) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            assert!(!divider_button_route(
                &mut s, 0x110, true, locked, busy, popup
            ));
        }
        for mods in [Mods::CONTROL, Mods::SUPER, Mods::ALT | Mods::SHIFT] {
            s.mods_state = mods.bits();
            assert!(!divider_button_route(
                &mut s, 0x110, true, false, false, false
            ));
        }
        s.mods_state = Mods::ALT.bits();
        assert!(s.button_routes.button(0x111, true, true));
        assert!(!divider_button_route(
            &mut s, 0x110, true, false, false, false
        ));
        assert!(s.button_routes.button(0x111, false, true));
        assert!(divider_button_route(
            &mut s, 0x110, true, false, false, false
        ));
        assert!(divider_button_route(
            &mut s, 0x110, false, false, false, false
        ));
    }

    #[test]
    fn divider_context_press_keeps_the_modal_handoff_and_release_out_of_clients() {
        use crate::backend::api::{CompositorRect, PairDivider};
        let mut shared = SharedState::default();
        shared.pointer_x = 400.;
        shared.pointer_y = 350.;
        shared.pair_divider = Some(PairDivider {
            work_area: CompositorRect::new(0., 50., 800., 600.),
            split_x: 400.,
            proposed_x: None,
            hovered: true,
            dragging: false,
        });
        assert!(divider_button_route(
            &mut shared,
            0x111,
            true,
            false,
            false,
            false
        ));
        assert!(!shared.pair_divider_held);
        assert!(!shared.button_routes.button(0x111, true, false));
        shared.button_routes.set_modal(true);
        shared.button_routes.set_modal(false);
        assert!(!shared.button_routes.button(0x111, false, true));
        assert!(shared.button_routes.button(0x110, true, true));
        assert!(shared.button_routes.button(0x110, false, true));
    }

    #[test]
    fn modal_button_cancellation_releases_real_smithay_click_grab() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Arc::new(Mutex::new(SharedState::default()));
        shared.lock_safe().session_active = true;
        let pointer = server.state.seat.get_pointer().expect("test seat pointer");
        assert!(shared.lock_safe().button_routes.button(272, true, true));
        pointer.button(
            &mut server.state,
            &ButtonEvent {
                serial: SCOUNTER.next_serial(),
                time: smithay::backend::input::InputTime::from_millis(1),
                button: 272,
                state: smithay::backend::input::ButtonState::Pressed,
            },
        );
        assert!(pointer.is_grabbed(), "press starts Smithay's implicit grab");
        {
            let mut shared = shared.lock_safe();
            shared.screenshot_grab_active = true;
            shared.button_routes.set_modal(true);
        }
        reconcile_button_routes(&mut server.state, &shared);
        assert!(
            !pointer.is_grabbed(),
            "synthetic release retires the implicit grab"
        );
        shared.lock_safe().screenshot_grab_active = false;
        reconcile_button_routes(&mut server.state, &shared);
        assert!(!shared.lock_safe().button_routes.button(272, false, true));
    }

    #[test]
    fn seat_only_card_probe_returns_its_fd_even_on_ioctl_failure() {
        use smithay::reexports::rustix::fs::OFlags;
        use std::os::fd::OwnedFd;
        #[derive(Default)]
        struct ProbeSeat {
            opened: usize,
            closed: usize,
        }
        impl Session for ProbeSeat {
            type Error = ();
            fn open(&mut self, path: &Path, _: OFlags) -> Result<OwnedFd, ()> {
                assert_eq!(path, Path::new("/dev/dri/card12"));
                self.opened += 1;
                Ok(std::fs::File::open("/dev/null").unwrap().into())
            }
            fn close(&mut self, _: OwnedFd) -> Result<(), ()> {
                self.closed += 1;
                Ok(())
            }
            fn is_active(&self) -> bool {
                true
            }
            fn change_vt(&mut self, _: i32) -> Result<(), ()> {
                unreachable!()
            }
            fn seat(&self) -> String {
                "seat0".into()
            }
        }
        let mut seat = ProbeSeat::default();
        for path in [
            "renderD129",
            "controlD64",
            "card",
            "card1-Virtual-2",
            "card1x",
            "card12",
        ] {
            let denied = Err(io::ErrorKind::PermissionDenied.into());
            assert!(
                scan_drm_outputs(1, &Path::new("/dev/dri").join(path), denied, &mut seat).is_err()
            );
        }
        let missing = Err(io::ErrorKind::NotFound.into());
        assert!(scan_drm_outputs(1, Path::new("/dev/dri/card12"), missing, &mut seat).is_err());
        assert_eq!((seat.opened, seat.closed), (1, 1));
    }

    #[test]
    fn identical_connector_handles_and_names_remain_distinct_across_cards() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::test_output as wire_output;
        let primary = libc::makedev(226, 2);
        let secondary = libc::makedev(226, 1);
        let key = |card: u64| (card << 32) | 17;
        let panel = || test_output(OutputId(0), "DP-1");
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let mut scan = OutputInventory::published(&shared);
        scan.replace_probe(vec![(key(secondary), panel()), (key(primary), panel())]);
        let first_ids = scan.key_to_id.clone();
        // Both privileged probes replace only their own unprivileged data.
        scan.replace_card(primary, vec![(key(primary), panel())]);
        scan.replace_card(secondary, vec![(key(secondary), panel())]);
        scan.scope_to_cards(primary, |_| true);
        let info = scan.connector_info();
        assert_eq!(info.len(), 2);
        assert_eq!(scan.outputs[0].name, "DP-1");
        let aux = info[&key(secondary)];
        assert_eq!(aux.name, "card1-DP-1");
        assert_eq!(aux.identity.connector, aux.name);
        assert_ne!(
            aux.identity.stable_key,
            info[&key(primary)].identity.stable_key
        );
        assert_ne!(aux.id, info[&key(primary)].id);
        scan.reconcile(&[wire_output("DP-1"), wire_output("card1-DP-1")]);
        let previous = scan.outputs.clone();
        assert_eq!(previous.len(), 2);
        scan.replace_probe(vec![(key(primary), panel()), (key(secondary), panel())]);
        scan.scope_to_cards(primary, |_| true);
        assert_eq!(scan.key_to_id, first_ids);
        assert!(scan.same_panel(&previous, "card1-DP-1"));
        // An unavailable cross-device render path must not borrow the
        // working head's name or cause an OutputRemoved for that head.
        scan.reconcile(&[wire_output("DP-1")]);
        let changes = output_changes(&previous, &HashSet::new(), &scan.outputs, &HashSet::new());
        assert!(
            matches!(changes.as_slice(), [BackendEvent::OutputRemoved(id)] if *id == first_ids[&key(secondary)])
        );
    }

    #[test]
    fn hotplug_publishes_only_scanout_heads_on_the_selected_card() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::test_output as wire_output;
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let events = Arc::new(Mutex::new(VecDeque::new()));
        {
            let mut state = shared.lock_safe();
            state
                .device_paths
                .insert(1, PathBuf::from("/dev/dri/card1"));
            state
                .device_paths
                .insert(2, PathBuf::from("/dev/dri/card2"));
            state.preferred_device_id = Some(2);
        }
        let first = (1_u64 << 32) | 17;
        let second = (2_u64 << 32) | 17;
        let skipped = (2_u64 << 32) | 23;
        let panel = || test_output(OutputId(0), "DP-1");
        let mut scan = OutputInventory::published(&shared);
        scan.replace_probe(vec![
            (first, panel()),
            (second, panel()),
            (skipped, test_output(OutputId(0), "DP-2")),
        ]);
        let first_id = scan.key_to_id[&first];
        let second_id = scan.key_to_id[&second];
        assert_ne!(first_id, second_id);
        assert_eq!(scan.select_device(&shared).unwrap().0, 2);
        scan.scope_to_cards(2, |id| id == 2);
        assert!(!scan.connector_info().contains_key(&first));
        assert_eq!(scan.connector_info().len(), 2);
        assert!(shared.lock_safe().outputs.is_empty());
        assert!(events.lock_safe().is_empty(), "probe stays private");

        // DP-2 lacks a CRTC. Only card2's DP-1 actually came up.
        scan.reconcile(&[wire_output("DP-1")]);
        assert!(scan.publish(&shared, &events, None));
        assert!(
            matches!(events.lock_safe().pop_front(), Some(BackendEvent::OutputAdded(info))
            if info.id == second_id && info.width == 64 && info.height == 48)
        );
        assert!(events.lock_safe().is_empty());

        let mut scan = OutputInventory::published(&shared);
        scan.replace_probe(vec![(second, panel())]);
        assert!(scan.same_panel(&shared.lock_safe().outputs, "DP-1"));
        scan.outputs[0].identity.monitor_serial = Some("replacement".into());
        assert!(!scan.same_panel(&shared.lock_safe().outputs, "DP-1"));
        scan.replace_probe(vec![(first, panel())]);
        assert_eq!(scan.select_device(&shared).unwrap().0, 1);
        assert!(!scan.same_panel(&shared.lock_safe().outputs, "DP-1"));
        scan.reconcile(&[wire_output("DP-1")]);
        assert!(scan.publish(&shared, &events, None));
        assert!(
            matches!(events.lock_safe().pop_front(), Some(BackendEvent::OutputRemoved(id)) if id == second_id)
        );
        assert!(
            matches!(events.lock_safe().pop_front(), Some(BackendEvent::OutputAdded(info)) if info.id == first_id)
        );
        assert!(events.lock_safe().is_empty());
    }

    #[test]
    fn output_change_reports_changed_physical_dimensions_and_preferred_mode() {
        let old = test_output(OutputId(7), "DP-7");
        let mut changed = old.clone();
        changed.physical_width_mm = 440;
        assert!(!output_info_equivalent(&old, &changed));
        changed = old.clone();
        changed.preferred_refresh_mhz = 59_940;
        assert!(!output_info_equivalent(&old, &changed));
    }

    #[test]
    fn disabling_output_reprojects_stationary_pointer_and_popup_bounds() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = two_head_shared();
        {
            let mut state = shared.lock_safe();
            state.pointer_x = 14.5;
            state.pointer_y = 44.25;
            state.disabled_outputs.insert("DP-1".into());
        }
        server.state.pointer_location = (14.5, 44.25).into();
        sync_output_rects(&mut server.state, &shared);
        let location: Point<f64, Logical> = (1920.0, 44.25).into();
        assert_eq!(server.state.pointer_location, location);
        assert_eq!(
            server.state.seat.get_pointer().unwrap().current_location(),
            location
        );
        assert_eq!(shared.lock_safe().pointer_x, 1920.0);
        assert_eq!(
            server.state.output_rects,
            [Rectangle::new((1920, 0).into(), (1920, 1080).into())]
        );
        assert!(matches!(
            server.backend_events.lock_safe().pop_back(),
            Some(BackendEvent::MotionNotify {
                target: HitTarget::Background {
                    output: Some(OutputId(2))
                },
                ..
            })
        ));
        sync_output_rects(&mut server.state, &shared);
        assert!(
            server.backend_events.lock_safe().is_empty(),
            "unchanged geometry is silent"
        );
    }

    #[test]
    fn selected_kms_device_ignores_stale_output_keys() {
        let shared = Arc::new(Mutex::new(SharedState::default()));
        {
            let mut s = shared.lock_safe();
            s.device_paths.insert(1, PathBuf::from("/dev/dri/card1"));
            s.device_paths.insert(2, PathBuf::from("/dev/dri/card2"));
            s.preferred_device_id = Some(1);

            // Device 1 has only a historical output key. The current output
            // list belongs to device 2, so device 2 must win.
            s.output_key_to_id.insert(1u64 << 32, OutputId(10));
            s.output_key_to_id.insert(2u64 << 32, OutputId(20));
            s.outputs.push(test_output(OutputId(20), "HDMI-A-1"));
        }

        let selected = OutputInventory::published(&shared)
            .select_device(&shared)
            .map(|(device_id, _)| device_id);
        assert_eq!(selected, Some(2));
    }

    #[test]
    fn current_output_device_ids_only_uses_live_outputs() {
        let mut s = SharedState::default();
        s.output_key_to_id.insert(1u64 << 32, OutputId(10));
        s.output_key_to_id.insert(2u64 << 32, OutputId(20));
        s.outputs.push(test_output(OutputId(20), "HDMI-A-1"));

        let ids = output_device_ids(&s.outputs, &s.output_key_to_id);
        assert!(!ids.contains(&1));
        assert!(ids.contains(&2));
    }

    fn kms_head(name: &str, x: i32, refresh_mhz: i32, scale: f64) -> KmsOutputGeometry {
        KmsOutputGeometry {
            name: name.to_string(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz,
            scale,
            transform: 0,
        }
    }

    fn two_head_shared() -> Arc<Mutex<SharedState>> {
        let shared = Arc::new(Mutex::new(SharedState::default()));
        {
            let mut s = shared.lock_safe();
            s.outputs.push(test_output(OutputId(1), "DP-1"));
            let mut right = test_output(OutputId(2), "DP-2");
            right.x = 1920;
            s.outputs.push(right);
        }
        shared
    }

    fn write_back(
        shared: &Arc<Mutex<SharedState>>,
        heads: &[KmsOutputGeometry],
        disabled_after: &[&str],
    ) -> Vec<BackendEvent> {
        let disabled_after: HashSet<String> =
            disabled_after.iter().map(|n| n.to_string()).collect();
        let mut s = shared.lock_safe();
        let s = &mut *s;
        let events = write_back_kms_output_geometry(
            &mut s.outputs,
            heads,
            &s.disabled_outputs,
            &disabled_after,
        );
        s.disabled_outputs = disabled_after;
        events
    }

    #[test]
    fn dpms_refresh_tracks_lit_heads_even_without_a_layout_change() {
        use crate::backend::compositor_common::frame_clock::FrameClock;
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::test_output as wl_output;
        use crate::backend::wayland_udev::output_power::OutputPowerState;

        let shared = two_head_shared();
        let mut shared = shared.lock_safe();
        shared.outputs[0].refresh_rate = 239_997;
        shared.outputs[1].refresh_rate = 59_940;
        let desired = CompositorDesiredState {
            monitors: vec![(1, 0, 0, 1920, 1080, 0), (2, 1920, 0, 1920, 1080, 0)],
            ..Default::default()
        };
        let fast = wl_output("DP-1");
        let slow = wl_output("DP-2");
        let mut power = OutputPowerState::default();
        power.sync([(fast.clone(), true), (slow.clone(), true)]);
        let budget = |power: &OutputPowerState| {
            let rates = desired.monitor_refresh_rates(&shared, power);
            FrameClock::from_rates(rates.into_iter().map(|(_, hz)| hz)).hz
        };
        assert_eq!(budget(&power), 240);
        power.confirm(&fast, false);
        assert_eq!(budget(&power), 60);
        power.confirm(&slow, false);
        assert_eq!(budget(&power), 60);
        assert_eq!(
            desired.monitor_refresh_rates(&shared, &power),
            [(1, 0), (2, 0)]
        );
        power.confirm(&fast, true);
        assert_eq!(budget(&power), 240);

        // Mirrored heads share an origin. A dark fast panel cannot mask
        // the slower, still visible one. Missing DPMS support counts as lit.
        shared.outputs[1].x = 0;
        power.sync([(fast, false)]);
        assert_eq!(desired.monitor_refresh_rates(&shared, &power)[0], (1, 60));
    }

    #[test]
    fn kms_write_back_moves_policy_outputs_to_the_scanned_out_layout() {
        let shared = two_head_shared();
        shared.lock_safe().outputs[0].refresh_rate = 59_951;
        let ops = UdevOutputOps {
            shared: shared.clone(),
        };
        assert_eq!(ops.output_at(10, 10), Some(OutputId(1)));

        // An untouched layout, at the exact mHz KMS reports, changes nothing.
        let untouched = [
            kms_head("DP-1", 0, 59_951, 1.0),
            kms_head("DP-2", 1920, 60_000, 1.0),
        ];
        assert!(write_back(&shared, &untouched, &[]).is_empty());
        assert_eq!(ops.enumerate_outputs()[0].refresh_rate, 59_951);

        // `wlr-randr --output DP-1 --pos 1920,0 --output DP-2 --pos 0,0`
        // keeps the framebuffer envelope, so KMS swaps the origins.
        let swapped = [
            kms_head("DP-1", 1920, 60_000, 1.0),
            kms_head("DP-2", 0, 60_000, 1.5),
        ];
        let events = write_back(&shared, &swapped, &[]);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            BackendEvent::OutputChanged(info) if info.id == OutputId(1) && info.x == 1920
        ));
        assert!(matches!(
            &events[1],
            BackendEvent::OutputChanged(info)
                if info.id == OutputId(2) && info.x == 0 && info.scale == 1.5
        ));
        assert_eq!(ops.output_at(10, 10), Some(OutputId(2)));
        assert_eq!(ops.output_at(1930, 10), Some(OutputId(1)));
        assert_eq!(ops.enumerate_outputs().len(), 2);

        // Popup constraints and the next KMS rebuild are seeded from it too.
        let s = shared.lock_safe();
        assert_eq!(s.outputs[0].x, 1920);
        assert_eq!(s.outputs[1].x, 0);
    }

    #[test]
    fn soft_disabled_heads_leave_policy_and_rejoin_it() {
        let shared = two_head_shared();
        let ops = UdevOutputOps {
            shared: shared.clone(),
        };
        let heads = [
            kms_head("DP-1", 0, 60_000, 1.0),
            kms_head("DP-2", 1920, 60_000, 1.0),
        ];

        let events = write_back(&shared, &heads, &["DP-1"]);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            BackendEvent::OutputRemoved(OutputId(1))
        ));
        let enumerated: Vec<OutputId> = ops.enumerate_outputs().iter().map(|o| o.id).collect();
        assert_eq!(enumerated, vec![OutputId(2)]);
        assert_eq!(ops.output_at(10, 10), None);
        let screen = ops.screen_info();
        assert_eq!((screen.width, screen.height), (3840, 1080));
        // The head keeps its identity and position for the next KMS rebuild.
        assert_eq!(shared.lock_safe().outputs.len(), 2);

        // Staying disabled is not news; re-enabling brings the monitor back.
        assert!(write_back(&shared, &heads, &["DP-1"]).is_empty());
        let events = write_back(&shared, &heads, &[]);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            BackendEvent::OutputAdded(info) if info.id == OutputId(1) && info.x == 0
        ));
        assert_eq!(ops.output_at(10, 10), Some(OutputId(1)));
    }

    #[test]
    fn failed_kms_rebuild_retries_with_bounded_backoff() {
        let mut retry = KmsReinitRetry::default();
        let delays: Vec<Option<Duration>> = (0..8).map(|_| retry.on_failure()).collect();
        assert_eq!(
            delays,
            vec![
                Some(Duration::from_millis(250)),
                Some(Duration::from_millis(500)),
                Some(Duration::from_secs(1)),
                Some(Duration::from_secs(2)),
                Some(Duration::from_secs(4)),
                Some(Duration::from_secs(8)),
                None,
                // A later hotplug or activation starts a fresh budget.
                Some(Duration::from_millis(250)),
            ]
        );
        retry.reset();
        assert_eq!(retry.on_failure(), Some(Duration::from_millis(250)));
    }

    #[test]
    fn replaced_kms_device_returns_to_the_seat_once_unshared() {
        use std::os::fd::{AsRawFd, OwnedFd};
        let (reader, writer) = std::io::pipe().expect("create pipe");
        let lone = smithay::utils::DeviceFd::from(OwnedFd::from(reader));
        let shared = smithay::utils::DeviceFd::from(OwnedFd::from(writer));
        // A GBM buffer or EGL display outliving the replaced KmsState.
        let late_user = shared.clone();
        let (lone_raw, shared_raw) = (lone.as_raw_fd(), shared.as_raw_fd());

        let mut retired = vec![lone, shared];
        let mut closed = Vec::new();
        let released = release_unshared_device_fds(&mut retired, |fd| closed.push(fd.as_raw_fd()));
        assert_eq!(released, 1);
        assert_eq!(closed, vec![lone_raw]);
        assert_eq!(retired.len(), 1, "a still-shared fd waits");

        drop(late_user);
        let released = release_unshared_device_fds(&mut retired, |fd| closed.push(fd.as_raw_fd()));
        assert_eq!(released, 1);
        assert_eq!(closed, vec![lone_raw, shared_raw]);
        assert!(retired.is_empty());
    }

    #[test]
    fn kms_layout_and_rebuild_recovery_are_wired_into_the_backend() {
        let source = include_str!("backend.rs");
        let body_of = |signature: &str| {
            let rest = source
                .split_once(signature)
                .unwrap_or_else(|| panic!("{signature}"))
                .1;
            rest.split_once("\n    fn ").map_or(rest, |(body, _)| body)
        };

        let reinit = body_of("fn maybe_reinit_kms(&mut self)");
        let (success, failure) = reinit
            .split_once("Err(err) =>")
            .expect("rebuild failure arm");
        assert!(failure.contains("kms_reinit_retry.on_failure()"));
        assert!(failure.contains("schedule_kms_reinit_retry(delay)"));
        assert!(success.contains("scan.reconcile("));
        assert!(success.contains("scan.publish("));
        assert!(reinit.contains("release_retired_kms_devices()"));
        assert!(body_of("fn drop_kms(&mut self)").contains("unregister_cards("));

        let protocol = source
            .split_once("Some(BackendEvent::OutputConfigure { changes }) =>")
            .expect("OutputConfigure arm")
            .1
            .split_once("Some(ev) =>")
            .unwrap()
            .0;
        assert!(protocol.contains("self.apply_output_configuration(changes)"));
        assert!(protocol.contains("pending_output_acks.pop_front()"));
        let local = body_of("fn apply_output_layout(");
        assert!(local.contains("position_changes("));
        assert!(local.contains("self.apply_output_configuration(changes)"));
        let configure = body_of("fn apply_output_configuration(");
        assert!(!configure.contains("pending_output_acks"));
        assert!(!local.contains("pop_front()"));
        let publish_at = configure
            .find("self.publish_kms_output_layout();")
            .expect("OutputConfigure publishes the KMS layout");
        let snapshot_at = configure
            .find("let outputs_after = output_management_snapshot(")
            .expect("transaction status snapshot");
        assert!(
            publish_at < snapshot_at,
            "outputs_after reports the published layout"
        );
    }

    #[test]
    fn a_kms_sync_stops_the_capture_sessions_of_departed_outputs() {
        use crate::backend::wayland_udev::image_copy_capture::init_image_copy_capture;
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::{
            Client, Server, test_output as wire_output,
        };
        use smithay::output::Output;

        // ext_image_copy_capture_session_v1 events.
        const SESSION_DONE: u16 = 4;
        const SESSION_STOPPED: u16 = 5;

        fn session_opcodes(client: &mut Client, session: u32) -> Vec<u16> {
            client
                .events()
                .into_iter()
                .filter(|event| event.sender == session)
                .map(|event| event.opcode)
                .collect()
        }

        /// Start a capture session on `output` from a new client.
        fn output_session(server: &mut Server, output: &Output) -> (Client, u32) {
            output.create_global::<JwmWaylandState>(&server.display.handle());
            server.state.outputs.push(output.clone());
            let mut client = server.connect();
            let wl_output = client.bind("wl_output", 4);
            let sources = client.bind("ext_output_image_capture_source_manager_v1", 1);
            let capture = client.bind("ext_image_copy_capture_manager_v1", 1);
            let source = client.new_id();
            client.request(sources, 0, &[source, wl_output]);
            let session = client.new_id();
            client.request(capture, 0, &[session, source, 0]);
            server.roundtrip();
            assert_eq!(
                session_opcodes(&mut client, session).last(),
                Some(&SESSION_DONE),
                "a live output's session is ready"
            );
            (client, session)
        }

        let mut server = Server::new();
        server.state.image_capture_pending =
            Some(init_image_copy_capture(&server.display.handle()));
        let kept = wire_output("DP-1");
        let unplugged = wire_output("HDMI-A-1");
        let rebuilt = wire_output("DP-2");
        let (mut kept_client, kept_session) = output_session(&mut server, &kept);
        let (mut unplugged_client, unplugged_session) = output_session(&mut server, &unplugged);
        let (mut rebuilt_client, rebuilt_session) = output_session(&mut server, &rebuilt);

        // HDMI-A-1 was unplugged, and a KMS rebuild published a new DP-2
        // under the old connector name; only DP-1 is the same output.
        let previous = std::mem::take(&mut server.state.outputs);
        let current = vec![kept.clone(), wire_output("DP-2")];
        assert!(stop_capture_sessions_of_departed_outputs(
            &previous, &current
        ));
        assert!(
            !stop_capture_sessions_of_departed_outputs(&previous, &current),
            "a stopped session is not stopped twice"
        );
        server.roundtrip();
        assert_eq!(
            session_opcodes(&mut unplugged_client, unplugged_session),
            [SESSION_STOPPED]
        );
        assert_eq!(
            session_opcodes(&mut rebuilt_client, rebuilt_session),
            [SESSION_STOPPED]
        );
        assert!(session_opcodes(&mut kept_client, kept_session).is_empty());

        // Both ways the backend replaces its outputs stop the departed ones.
        let source = include_str!("backend.rs");
        let sync = source
            .split_once("fn sync_wayland_state_from_kms(&mut self, resize_compositor: bool)")
            .expect("the KMS sync exists")
            .1
            .split_once("\n    fn ")
            .expect("the KMS sync ends")
            .0;
        assert!(sync.starts_with(
            " {\n        let previous_outputs = std::mem::take(&mut self.state.outputs);"
        ));
        let (without_kms, with_kms) = sync
            .split_once("self.state.outputs = kms.borrow().outputs();")
            .expect("the KMS sync publishes the KMS outputs");
        let stop = "if stop_capture_sessions_of_departed_outputs(&previous_outputs, &self.state.outputs) {\n";
        assert!(without_kms.contains(stop));
        assert!(with_kms.contains(stop));

        // Both ways a re-init drops the old KMS state run that sync: the
        // rebuild publishes the new outputs, and losing the last DRM device
        // publishes none.
        let reinit = source
            .split_once("fn maybe_reinit_kms(&mut self)")
            .expect("the KMS re-init exists")
            .1
            .split_once("\n    fn ")
            .expect("the KMS re-init ends")
            .0;
        let (before, no_device) = reinit
            .split_once("let Some((dev_id, dev_path)) = selected else {")
            .expect("the re-init handles a missing DRM device");
        let (no_device, rebuild) = no_device
            .split_once("\n        };")
            .expect("the missing-device arm ends");
        assert!(!before.contains("self.drop_kms();"));
        let sync = format!("self.{}(false);", "sync_wayland_state_from_kms");
        for (arm, body) in [("no device", no_device), ("rebuild", rebuild)] {
            let drop_at = body
                .find("self.drop_kms();")
                .unwrap_or_else(|| panic!("{arm}: the old KMS state is dropped"));
            let sync_at = body
                .find(&sync)
                .unwrap_or_else(|| panic!("{arm}: the outputs are republished"));
            assert!(drop_at < sync_at, "{arm}: the sync follows the drop");
        }
    }

    #[test]
    fn kms_write_back_preserves_fractional_refresh_and_reports_only_changes() {
        let shared = two_head_shared();
        let heads = [
            kms_head("DP-1", 0, 59_940, 1.0),
            kms_head("DP-2", 1920, 60_004, 1.0),
        ];
        let events = write_back(&shared, &heads, &[]);
        assert!(matches!(
            &events[..],
            [BackendEvent::OutputChanged(left), BackendEvent::OutputChanged(right)]
                if left.refresh_rate == 59_940 && right.refresh_rate == 60_004
        ));
        assert!(write_back(&shared, &heads, &[]).is_empty());
        let mut unknown = heads;
        unknown[0].refresh_mhz = 0;
        assert!(write_back(&shared, &unknown, &[]).is_empty());
        assert_eq!(shared.lock_safe().outputs[0].refresh_rate, 59_940);
    }

    #[test]
    fn output_info_equivalent_covers_scale_and_hdr() {
        let a = test_output(OutputId(1), "HDMI-A-1");
        let mut b = a.clone();
        assert!(output_info_equivalent(&a, &b));

        b.scale = 1.25;
        assert!(!output_info_equivalent(&a, &b));

        b = a.clone();
        b.hdr_capable = true;
        assert!(!output_info_equivalent(&a, &b));

        // Every field the HDR_OUTPUT_METADATA blob is built from has to move
        // the verdict, MaxFALL included: a rescan that misses it leaves the
        // old blob programmed for the new display.
        let caps = crate::backend::edid::EdidHdrCapabilities {
            max_luminance_nits: 1000.0,
            min_luminance_nits: 0.05,
            max_frame_average_nits: 400.0,
            supports_bt2020: true,
            supports_pq: true,
            supports_hlg: false,
        };
        let mut a = test_output(OutputId(1), "HDMI-A-1");
        a.hdr_metadata = Some(caps.clone());
        let mut b = a.clone();
        assert!(output_info_equivalent(&a, &b));
        b.hdr_metadata = Some(crate::backend::edid::EdidHdrCapabilities {
            max_frame_average_nits: 565.0,
            ..caps
        });
        assert!(!output_info_equivalent(&a, &b));
        b.hdr_metadata = None;
        assert!(!output_info_equivalent(&a, &b));
    }

    #[test]
    fn output_management_failure_classifies_context_tagged_reasons() {
        // The configure-output path now feeds `[wayland-udev/device] configure
        // output: …` reasons into the classifier; the tag itself must not
        // change which field the failure is attributed to.
        let failure = output_management_failure(
            "HDMI-A-1",
            "[wayland-udev/device] configure output: DRM use_mode failed: EINVAL".to_string(),
        );
        assert_eq!(failure.field.as_deref(), Some("mode"));
        assert_eq!(failure.drm_property.as_deref(), Some("MODE_ID"));

        let failure = output_management_failure(
            "HDMI-A-1",
            "[wayland-udev/device] configure output: unsupported transform".to_string(),
        );
        assert_eq!(failure.field.as_deref(), Some("transform"));

        // A tag-only reason must not spuriously match a field keyword.
        let failure = output_management_failure(
            "*",
            "[wayland-udev/device] configure output: no KMS backend available".to_string(),
        );
        assert_eq!(failure.field.as_deref(), Some("backend"));
    }

    #[test]
    fn output_management_envelope_preflight_allows_only_same_size_layouts() {
        let current = vec![
            ("DP-1".to_string(), (0, 0), (1920, 1080)),
            ("HDMI-A-1".to_string(), (1920, 0), (2560, 1440)),
        ];
        let change =
            |name: &str, enabled: bool, position, mode| crate::backend::api::OutputConfigChange {
                name: name.to_string(),
                enabled,
                position,
                mode,
                transform: None,
                scale: None,
                adaptive_sync: None,
            };

        assert_eq!(
            proposed_output_framebuffer_size(&current, &[]).unwrap(),
            (4480, 1440)
        );
        // Swapping the outputs preserves the existing maximum right/bottom
        // edges even though both origins change.
        let rearranged = vec![
            change("DP-1", true, Some((2560, 0)), None),
            change("HDMI-A-1", true, Some((0, 0)), None),
        ];
        assert_eq!(
            proposed_output_framebuffer_size(&current, &rearranged).unwrap(),
            (4480, 1440)
        );

        let expanded = vec![change("HDMI-A-1", true, Some((2000, 0)), None)];
        assert_eq!(
            proposed_output_framebuffer_size(&current, &expanded).unwrap(),
            (4560, 1440)
        );

        // A soft-disabled DrmOutput retains its mode/origin, so even hostile
        // geometry fields on the disabled change cannot alter the projection.
        let disabled = vec![change(
            "HDMI-A-1",
            false,
            Some((9000, 0)),
            Some((8000, 4000, 60_000)),
        )];
        assert_eq!(
            proposed_output_framebuffer_size(&current, &disabled).unwrap(),
            (4480, 1440)
        );
    }

    #[test]
    fn compositor_desired_state_retains_precreation_snapshot() {
        let mut desired = CompositorDesiredState::default();
        desired.monitors.push((7, -1920, 0, 1920, 1080, 3));
        let target = CompositorRect::new(-64.0, 1032.0, 48.0, 48.0);
        desired.set_dock_target(42, Some(target));
        desired.ensure_minimized(42);

        assert_eq!(desired.monitors, vec![(7, -1920, 0, 1920, 1080, 3)]);
        assert_eq!(desired.dock_targets.get(&42), Some(&target));
        assert!(desired.minimized_windows.contains(&42));
    }

    #[test]
    fn runtime_disable_releases_full_gpu_inventory_before_drop_and_is_fail_safe() {
        let source = include_str!("backend.rs");
        let start = source
            .find("fn set_compositor_enabled(&mut self, enabled: bool)")
            .expect("runtime compositor toggle missing");
        let end = start
            + source[start..]
                .find("fn compositor_render_frame(")
                .expect("toggle body terminator missing");
        let body = &source[start..end];

        let release = body
            .find("compositor.release_gpu_resources(gl, output_ownership)")
            .expect("runtime disable must release the complete GPU inventory");
        let drop_owner = body
            .find("self.compositor = None")
            .expect("runtime disable must eventually drop compositor state");
        assert!(release < drop_owner);
        assert!(body.contains("kms_ref.with_renderer(|gl| unsafe"));
        assert!(body.contains("failed to acquire the KMS GL context for compositor teardown"));
        assert!(body.contains("return Err(BackendError::Message"));
        assert!(!body.contains("release_minimized_thumbnail_gpu_resources"));
    }

    #[test]
    fn restore_and_visual_forget_remove_replayable_window_state_idempotently() {
        let mut desired = CompositorDesiredState::default();
        let target = CompositorRect::new(100.0, 900.0, 48.0, 48.0);

        desired.set_dock_target(1, Some(target));
        desired.set_minimized(1, true);
        desired.set_minimized(1, false);
        assert!(!desired.minimized_windows.contains(&1));
        assert!(!desired.dock_targets.contains_key(&1));

        desired.set_dock_target(2, Some(target));
        desired.set_minimized(2, true);
        desired.retire_window(2);
        desired.retire_window(2);
        assert!(!desired.minimized_windows.contains(&2));
        assert!(!desired.dock_targets.contains_key(&2));

        desired.set_dock_target(3, Some(CompositorRect::new(0.0, 0.0, 0.0, 1.0)));
        assert!(!desired.dock_targets.contains_key(&3));
    }

    #[test]
    fn minimized_offscreen_owner_drops_only_after_retained_capture() {
        assert!(should_release_minimized_offscreen_owner(true, false, false));
        assert!(!should_release_minimized_offscreen_owner(true, true, false));
        assert!(!should_release_minimized_offscreen_owner(true, false, true));
        assert!(!should_release_minimized_offscreen_owner(
            false, false, false
        ));
    }

    #[test]
    fn hidden_capture_without_buffer_attempts_once_per_known_commit_epoch() {
        let mut gate = MinimizedCaptureAttemptGate::default();
        let window_id = 41;

        assert!(gate.begin_attempt(window_id, Some(7), 0));
        gate.finish_attempt(
            window_id,
            0,
            MinimizedCaptureAttemptResult::AwaitSurfaceCommit,
        );
        for frame in 1..=100 {
            assert!(!gate.begin_attempt(window_id, Some(7), frame));
        }

        // A client commit bypasses the old epoch's wait immediately; the 100
        // unrelated compositor frames above do not affect it.
        assert!(gate.begin_attempt(window_id, Some(8), 101));
        gate.finish_attempt(
            window_id,
            101,
            MinimizedCaptureAttemptResult::AwaitSurfaceCommit,
        );
        assert!(!gate.begin_attempt(window_id, Some(8), 102));
    }

    #[test]
    fn hidden_capture_transient_failures_use_bounded_exponential_backoff() {
        let mut gate = MinimizedCaptureAttemptGate::default();
        let mut attempts = Vec::new();
        for frame in 0..100 {
            if gate.begin_attempt(9, Some(3), frame) {
                attempts.push(frame);
                gate.finish_attempt(9, frame, MinimizedCaptureAttemptResult::TransientFailure);
            }
        }
        assert_eq!(attempts, vec![0, 2, 6, 14, 30, 62]);

        // The exponent is capped: a long-lived transient renderer failure is
        // retried occasionally rather than being abandoned forever.
        assert!(gate.begin_attempt(9, Some(3), 126));
        gate.finish_attempt(9, 126, MinimizedCaptureAttemptResult::TransientFailure);
        assert!(!gate.begin_attempt(9, Some(3), 189));
        assert!(gate.begin_attempt(9, Some(3), 190));
    }

    #[test]
    fn hidden_capture_without_known_epoch_falls_back_to_bounded_polling() {
        let mut gate = MinimizedCaptureAttemptGate::default();
        let mut attempts = Vec::new();
        for frame in 0..15 {
            if gate.begin_attempt(12, None, frame) {
                attempts.push(frame);
                gate.finish_attempt(12, frame, MinimizedCaptureAttemptResult::AwaitSurfaceCommit);
            }
        }
        assert_eq!(attempts, vec![0, 2, 6, 14]);
    }

    #[test]
    fn hidden_capture_success_withdraw_and_recreate_clear_retry_state() {
        let mut gate = MinimizedCaptureAttemptGate::default();

        assert!(gate.begin_attempt(1, Some(1), 0));
        gate.finish_attempt(1, 0, MinimizedCaptureAttemptResult::Success);
        assert!(gate.begin_attempt(1, Some(1), 1));

        gate.finish_attempt(1, 1, MinimizedCaptureAttemptResult::AwaitSurfaceCommit);
        gate.withdraw(1);
        assert!(gate.begin_attempt(1, Some(1), 2));

        assert!(gate.begin_attempt(2, None, 2));
        gate.clear();
        assert!(gate.windows.is_empty());
        assert!(gate.begin_attempt(1, Some(1), 3));
        assert!(gate.begin_attempt(2, None, 3));
    }
    #[cfg(test)]
    mod modal_touch_route_tests {
        use super::*;
        fn slot(n: u32) -> smithay::backend::input::TouchSlot {
            Some(n).into()
        }

        #[test]
        fn modal_blocks_down_motion_up_and_empty_frame() {
            let mut routes = TouchRoutes::default();
            routes.set_modal(true);
            assert!(!routes.down(slot(0)));
            assert!(!routes.motion(slot(0)));
            assert!(!routes.up(slot(0)));
            assert!(!routes.frame());
        }
        #[test]
        fn modal_entered_after_down_frame_cancels_and_does_not_resume() {
            let mut routes = TouchRoutes::default();
            assert!(routes.down(slot(0)));
            assert!(routes.frame());
            routes.set_modal(true);
            assert!(std::mem::take(&mut routes.cancel_pending));
            routes.set_modal(false);
            assert!(!routes.motion(slot(0)));
            assert!(!routes.up(slot(0)));
            assert!(!routes.frame());
            assert!(routes.down(slot(0)));
        }
        #[test]
        fn up_pending_frame_is_included_in_cancellation() {
            let mut routes = TouchRoutes::default();
            assert!(routes.down(slot(0)));
            assert!(routes.up(slot(0)));
            routes.set_modal(true);
            assert!(routes.cancel_pending);
            assert!(!routes.frame());
            assert!(routes.slots.is_empty());
        }
        #[test]
        fn device_cancel_releases_suppressed_physical_slots() {
            let mut routes = TouchRoutes::default();
            routes.set_modal(true);
            assert!(!routes.down(slot(4)));
            routes.cancel();
            routes.set_modal(false);
            assert!(routes.down(slot(4)));
            assert!(routes.up(slot(4)));
            assert!(routes.frame());
            assert!(routes.slots.is_empty());
        }
        #[test]
        fn brief_modal_between_event_batches_still_cancels() {
            let mut routes = TouchRoutes::default();
            assert!(routes.down(slot(0)));
            routes.set_modal(true);
            routes.set_modal(false);
            assert!(routes.cancel_pending);
            assert!(!routes.motion(slot(0)));
            assert!(routes.down(slot(1)));
        }
        #[test]
        fn native_lock_and_unlock_change_contact_ownership() {
            let mut routes = TouchRoutes::default();
            assert!(routes.down(slot(0)));
            routes.set_owner_epoch((true, 1));
            assert!(routes.cancel_pending);
            assert!(!routes.up(slot(0)));
            assert!(routes.down(slot(1)));
            routes.set_owner_epoch((false, 1));
            assert!(!routes.motion(slot(1)));
        }
    }
}

fn scoped_connector_name(device: u64, secondary: bool, name: &str) -> String {
    if secondary {
        format!("card{}-{name}", libc::minor(device))
    } else {
        name.to_owned()
    }
}

/// Keep discovery separate from publication. Policy should only learn about
/// the modes and heads that survived reconciliation with the live manager.
struct OutputInventory {
    outputs: Vec<OutputInfo>,
    key_to_id: HashMap<u64, OutputId>,
    next_raw: u64,
}

impl OutputInventory {
    fn published(shared: &Arc<Mutex<SharedState>>) -> Self {
        let shared = shared.lock_safe();
        Self {
            outputs: shared.outputs.clone(),
            key_to_id: shared.output_key_to_id.clone(),
            next_raw: shared.next_output_raw,
        }
    }

    /// Select the render GPU without discarding potential scanout devices.
    fn select_device(&self, shared: &Arc<Mutex<SharedState>>) -> Option<(u64, PathBuf)> {
        choose_kms_device(
            &shared.lock_safe(),
            output_device_ids(&self.outputs, &self.key_to_id),
        )
    }

    /// Qualify raw connector names only after the render device is known.
    /// Leave its existing names untouched for output configuration clients.
    fn scope_to_cards(&mut self, primary: u64, admitted: impl Fn(u64) -> bool) {
        let device_of = |id| {
            self.key_to_id
                .iter()
                .find_map(|(key, value)| (*value == id).then_some(*key >> 32))
        };
        self.outputs.retain_mut(|info| {
            let Some(id) = device_of(info.id).filter(|&id| admitted(id)) else {
                return false;
            };
            if id != primary {
                info.name = scoped_connector_name(id, true, &info.name);
                info.identity.connector.clone_from(&info.name);
                info.identity.stable_key =
                    scoped_connector_name(id, true, &info.identity.stable_key);
            }
            true
        });
        self.outputs.sort_by_key(|info| {
            let id = device_of(info.id).unwrap();
            (id != primary, id)
        });
    }

    fn connector_info(&self) -> HashMap<u64, &OutputInfo> {
        self.key_to_id
            .iter()
            .filter_map(|(key, id)| {
                self.outputs
                    .iter()
                    .find(|output| output.id == *id)
                    .map(|info| (*key, info))
            })
            .collect()
    }

    fn same_panel(&self, previous: &[OutputInfo], name: &str) -> bool {
        self.outputs.iter().any(|new| {
            new.name == name
                && previous.iter().any(|old| {
                    old.id == new.id && output_identity_equivalent(&old.identity, &new.identity)
                })
        })
    }

    /// Use only modes the active card actually drives, including the mode
    /// retained across hotplug or restored after a full rebuild.
    fn reconcile(&mut self, current: &[smithay::output::Output]) {
        let heads: Vec<_> = current.iter().filter_map(KmsOutputGeometry::of).collect();
        self.outputs
            .retain(|info| heads.iter().any(|head| head.name == info.name));
        let disabled = HashSet::new();
        write_back_kms_output_geometry(&mut self.outputs, &heads, &disabled, &disabled);
    }

    fn discover(
        shared: &Arc<Mutex<SharedState>>,
        session: &mut LibSeatSession,
        live: Option<&KmsState>,
    ) -> Result<Self, BackendError> {
        let (device_paths, key_to_id, next_raw) = {
            let s = shared.lock_safe();
            (
                s.device_paths.clone(),
                s.output_key_to_id.clone(),
                s.next_output_raw,
            )
        };

        let mut new_outputs: Vec<(u64, OutputInfo)> = Vec::new();
        let mut device_paths: Vec<(u64, PathBuf)> = device_paths.into_iter().collect();
        device_paths.sort_by_key(|(id, _)| *id);
        for (dev_id, path) in device_paths {
            let scanned = if let Some(card) = live.and_then(|kms| kms.active_card(dev_id, &path)) {
                // Only the master can force a reprobe. A failed master scan
                // must never be treated as a successful unplug of every head.
                scan_card_outputs(dev_id, card)?
            } else {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path);
                match scan_drm_outputs(dev_id, &path, file, session) {
                    Ok(scanned) => scanned,
                    Err(err) => {
                        log::warn!("[udev] failed to scan DRM outputs for {:?}: {err:?}", path);
                        continue;
                    }
                }
            };
            new_outputs.extend(scanned);
        }

        let mut scan = Self {
            outputs: Vec::new(),
            key_to_id,
            next_raw,
        };
        scan.replace_probe(new_outputs);
        Ok(scan)
    }

    fn replace_probe(&mut self, scanned: Vec<(u64, OutputInfo)>) {
        self.outputs.clear();
        self.append_probe(scanned);
    }

    fn replace_card(&mut self, device: u64, scanned: Vec<(u64, OutputInfo)>) {
        self.outputs.retain(|info| {
            !self
                .key_to_id
                .iter()
                .any(|(key, id)| *key >> 32 == device && *id == info.id)
        });
        self.append_probe(scanned);
    }

    fn append_probe(&mut self, scanned: Vec<(u64, OutputInfo)>) {
        for (key, mut info) in scanned {
            info.id = *self.key_to_id.entry(key).or_insert_with(|| {
                let raw = self.next_raw;
                self.next_raw = self.next_raw.wrapping_add(1);
                OutputId(raw)
            });
            self.outputs.push(info);
        }
    }

    fn publish(
        self,
        shared: &Arc<Mutex<SharedState>>,
        pending_events: &Arc<Mutex<VecDeque<BackendEvent>>>,
        disabled: Option<&HashSet<String>>,
    ) -> bool {
        let changes = {
            let mut s = shared.lock_safe();
            let disabled_after = disabled.unwrap_or(&s.disabled_outputs);
            let changes = output_changes(
                &s.outputs,
                &s.disabled_outputs,
                &self.outputs,
                disabled_after,
            );
            s.outputs = self.outputs;
            s.output_key_to_id = self.key_to_id;
            s.next_output_raw = self.next_raw;
            if let Some(disabled) = disabled {
                s.disabled_outputs.clone_from(disabled);
            }
            changes
        };
        let changed = !changes.is_empty();
        pending_events.lock_safe().extend(changes);
        changed
    }
}

fn output_changes(
    previous: &[OutputInfo],
    previously_disabled: &HashSet<String>,
    current: &[OutputInfo],
    disabled: &HashSet<String>,
) -> Vec<BackendEvent> {
    let before = |id| {
        previous
            .iter()
            .find(|out| out.id == id && !previously_disabled.contains(&out.name))
    };
    let after = |id| {
        current
            .iter()
            .find(|out| out.id == id && !disabled.contains(&out.name))
    };
    let mut events = Vec::new();
    for old in previous
        .iter()
        .filter(|out| !previously_disabled.contains(&out.name))
    {
        if after(old.id).is_none() {
            events.push(BackendEvent::OutputRemoved(old.id));
        }
    }
    for new in current.iter().filter(|out| !disabled.contains(&out.name)) {
        match before(new.id) {
            None => events.push(BackendEvent::OutputAdded(new.clone())),
            Some(old) if !output_info_equivalent(old, new) => {
                events.push(BackendEvent::OutputChanged(new.clone()));
            }
            Some(_) => (),
        }
    }
    events
}

fn replaced_panels(previous: &[OutputInfo], current: &[OutputInfo]) -> HashSet<String> {
    current
        .iter()
        .filter(|new| {
            previous.iter().any(|old| {
                // A change to HDR metadata alone is an OutputChanged event.
                // Keep its CRTC and queued frame so the next eligible frame
                // can reassert or withdraw the existing HDR request in place.
                old.id == new.id && !output_identity_equivalent(&old.identity, &new.identity)
            })
        })
        .map(|new| new.name.clone())
        .collect()
}

fn output_info_equivalent(a: &OutputInfo, b: &OutputInfo) -> bool {
    a.name == b.name
        && a.x == b.x
        && a.y == b.y
        && a.width == b.width
        && a.height == b.height
        && a.scale.to_bits() == b.scale.to_bits()
        && a.refresh_rate == b.refresh_rate
        && a.transform == b.transform
        && a.physical_width_mm == b.physical_width_mm
        && a.physical_height_mm == b.physical_height_mm
        && a.preferred_width == b.preferred_width
        && a.preferred_height == b.preferred_height
        && a.preferred_refresh_mhz == b.preferred_refresh_mhz
        && a.hdr_capable == b.hdr_capable
        && output_identity_equivalent(&a.identity, &b.identity)
        && hdr_metadata_equivalent(a.hdr_metadata.as_ref(), b.hdr_metadata.as_ref())
}

fn output_identity_equivalent(
    a: &crate::backend::api::OutputIdentity,
    b: &crate::backend::api::OutputIdentity,
) -> bool {
    a.connector == b.connector
        && a.vendor == b.vendor
        && a.product_code == b.product_code
        && a.serial_number == b.serial_number
        && a.monitor_name == b.monitor_name
        && a.monitor_serial == b.monitor_serial
        && a.stable_key == b.stable_key
}

fn hdr_metadata_equivalent(
    a: Option<&crate::backend::edid::EdidHdrCapabilities>,
    b: Option<&crate::backend::edid::EdidHdrCapabilities>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.max_luminance_nits.to_bits() == b.max_luminance_nits.to_bits()
                && a.min_luminance_nits.to_bits() == b.min_luminance_nits.to_bits()
                // MaxFALL is load-bearing: `hdr_metadata::build_from_edid`
                // puts it into the HDR_OUTPUT_METADATA blob KMS programs, so
                // two EDIDs that differ only here describe two different
                // blobs and the rescan must report the change.
                && a.max_frame_average_nits.to_bits() == b.max_frame_average_nits.to_bits()
                && a.supports_bt2020 == b.supports_bt2020
                && a.supports_pq == b.supports_pq
                && a.supports_hlg == b.supports_hlg
        }
        _ => false,
    }
}

/// Use Smithay's pixel-clock calculation so discovery, wl_output, the KMS
/// scheduler and mode changes agree. Some virtual/legacy modes lack totals.
fn drm_refresh_millihz(mode: &drm::control::Mode) -> u32 {
    if mode.clock() != 0 && mode.hsync().2 != 0 && mode.vsync().2 != 0 {
        let refresh = smithay::output::Mode::from(*mode).refresh;
        if refresh > 0 {
            return refresh as u32;
        }
    }
    mode.vrefresh().saturating_mul(1000)
}

fn is_kms_card_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("card"))
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// Ordinary open can fail even for the active user of a seatd session.
/// Only use a temporary seat fd for an inaccessible, unowned KMS card.
/// Discovery must return it even if GETRESOURCES or the connector scan fails.
fn scan_drm_outputs<S: Session>(
    dev_id: u64,
    path: &Path,
    direct: io::Result<std::fs::File>,
    session: &mut S,
) -> Result<Vec<(u64, OutputInfo)>, BackendError>
where
    S::Error: std::fmt::Debug,
{
    use smithay::reexports::rustix::fs::OFlags;

    #[derive(Debug)]
    struct DrmCard(std::fs::File);
    impl std::os::unix::io::AsFd for DrmCard {
        fn as_fd(&self) -> std::os::unix::io::BorrowedFd<'_> {
            self.0.as_fd()
        }
    }
    impl drm::Device for DrmCard {}
    impl drm::control::Device for DrmCard {}

    match direct {
        Ok(file) => scan_card_outputs(dev_id, &DrmCard(file)),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && is_kms_card_path(path) => {
            let fd = session
                .open(
                    path,
                    OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
                )
                .map_err(|e| {
                    BackendError::Message(format!("seat open {}: {e:?}", path.display()))
                })?;
            let card = DrmCard(fd.into());
            let result = scan_card_outputs(dev_id, &card);
            session.close(card.0.into()).map_err(|e| {
                BackendError::Message(format!("seat close {}: {e:?}", path.display()))
            })?;
            result
        }
        Err(error) => Err(BackendError::Other(Box::new(error))),
    }
}

fn scan_card_outputs<D: drm::control::Device>(
    dev_id: u64,
    card: &D,
) -> Result<Vec<(u64, OutputInfo)>, BackendError> {
    let res = card.resource_handles().map_err(|e| {
        BackendError::Other(Box::new(io::Error::new(
            io::ErrorKind::Other,
            format!("drm resources failed: {e:?}"),
        )))
    })?;

    let mut outputs = Vec::new();
    for conn_handle in res.connectors() {
        let conn = card.get_connector(*conn_handle, true).map_err(|e| {
            BackendError::Other(Box::new(io::Error::new(
                io::ErrorKind::Other,
                format!("drm get_connector failed: {e:?}"),
            )))
        })?;

        if conn.state() != connector::State::Connected {
            continue;
        }
        if conn.modes().is_empty() {
            continue;
        }

        let mode = conn
            .modes()
            .iter()
            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or_else(|| conn.modes().first())
            .unwrap();

        let width = mode.size().0 as i32;
        let height = mode.size().1 as i32;
        let refresh_rate = drm_refresh_millihz(mode);
        let preferred = conn
            .modes()
            .iter()
            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            .map(|m| (m.size().0 as i32, m.size().1 as i32, drm_refresh_millihz(m)))
            .unwrap_or((width, height, refresh_rate));
        let (physical_width_mm, physical_height_mm) = {
            let size = conn.size();
            (
                size.map(|(w, _)| w as i32).unwrap_or(0),
                size.map(|(_, h)| h as i32).unwrap_or(0),
            )
        };

        let name = format!("{:?}-{}", conn.interface(), conn.interface_id());
        let key = ((dev_id as u64) << 32) | (u32::from(*conn_handle) as u64);
        let (edid_identity, hdr_metadata) = query_connector_edid_metadata(card, *conn_handle);
        let stable_key = match &edid_identity {
            Some(identity) => format!(
                "{}:{}:{:04x}:{:08x}",
                name, identity.vendor, identity.product_code, identity.serial_number
            ),
            None => name.clone(),
        };
        let identity = crate::backend::api::OutputIdentity {
            connector: name.clone(),
            vendor: edid_identity.as_ref().map(|i| i.vendor.clone()),
            product_code: edid_identity.as_ref().map(|i| i.product_code),
            serial_number: edid_identity.as_ref().map(|i| i.serial_number),
            monitor_name: edid_identity.as_ref().and_then(|i| i.monitor_name.clone()),
            monitor_serial: edid_identity
                .as_ref()
                .and_then(|i| i.monitor_serial.clone()),
            stable_key,
        };

        outputs.push((
            key,
            OutputInfo {
                id: OutputId(0),
                name,
                x: 0,
                y: 0,
                width,
                height,
                scale: 1.0,
                refresh_rate,
                transform: 0,
                hdr_capable: hdr_metadata.is_some(),
                hdr_metadata,
                identity,
                physical_width_mm,
                physical_height_mm,
                preferred_width: preferred.0,
                preferred_height: preferred.1,
                preferred_refresh_mhz: preferred.2,
            },
        ));
    }

    Ok(outputs)
}

/// Attach each output's parsed EDID HDR static-metadata block (CTA-861) onto
/// the matching `smithay::output::Output` user_data. The wp-color-management
/// Dispatch reads it back via `Output::from_resource(&wl_output)`. Lookup is by
/// output name, which both the KMS and the shared OutputInfo path build via
/// `format!("{:?}-{}", interface, interface_id)`.
///
/// The caps are *replaced*, not inserted-if-missing: see
/// [`store_edid_hdr_capabilities`] for why a write-once slot is wrong here.
///
/// [`store_edid_hdr_capabilities`]:
///     crate::backend::wayland_udev::color_management::store_edid_hdr_capabilities
fn attach_edid_caps_to_outputs(
    smithay_outputs: &[smithay::output::Output],
    shared_outputs: &[OutputInfo],
    color_manager: Option<&crate::backend::wayland_udev::color_management::ColorManagerState>,
) {
    for info in shared_outputs {
        let Some(out) = smithay_outputs.iter().find(|o| o.name() == info.name) else {
            continue;
        };
        crate::backend::wayland_udev::color_management::store_edid_hdr_capabilities(
            out,
            info.hdr_metadata.clone(),
        );
        // Seed the description of a new output. A surviving output keeps
        // advertising the profile of its last confirmed framebuffer until
        // the new signal actually presents.
        if let Some(color_manager) = color_manager {
            color_manager.on_output_description_changed(out);
        }
    }
}

fn query_connector_edid_metadata<D: drm::control::Device>(
    dev: &D,
    conn_handle: connector::Handle,
) -> (
    Option<crate::backend::edid::EdidIdentity>,
    Option<crate::backend::edid::EdidHdrCapabilities>,
) {
    use crate::backend::edid::{parse_edid_hdr_from_bytes, parse_edid_identity_from_bytes};

    let Some(props) = dev.get_properties(conn_handle).ok() else {
        return (None, None);
    };
    let (handles, values) = props.as_props_and_values();
    for (prop_handle, value) in handles.iter().zip(values.iter()) {
        let Ok(info) = dev.get_property(*prop_handle) else {
            continue;
        };
        if info.name().to_str() != Ok("EDID") {
            continue;
        }
        if *value == 0 {
            return (None, None);
        }
        let Some(blob) = dev.get_property_blob(*value).ok() else {
            return (None, None);
        };
        return (
            parse_edid_identity_from_bytes(&blob),
            parse_edid_hdr_from_bytes(&blob),
        );
    }
    (None, None)
}

#[cfg(test)]
mod touchpad_swipe_owner_tests {
    use super::SharedState;

    #[test]
    fn native_touchpad_panel_retains_only_its_sequence_and_capture_still_revokes_it() {
        let mut shared = SharedState::default();
        assert!(shared.allows_wm_swipe(0, 3));
        shared.system_ui_grab_active = true;
        shared.wm_swipe_panel = Some(42);
        assert!(shared.allows_wm_swipe(42, 4));
        assert!(!shared.allows_wm_swipe(43, 4));
        assert!(
            !shared.allows_wm_swipe(0, 4),
            "a fresh Begin cannot inherit the panel"
        );
        shared.screenshot_grab_active = true;
        assert!(!shared.allows_wm_swipe(42, 4));
        shared.screenshot_grab_active = false;
        shared.scroll_capture_active = true;
        assert!(!shared.allows_wm_swipe(42, 4));
        shared.scroll_capture_active = false;
        shared.session_active = false;
        assert!(!shared.allows_wm_swipe(42, 4));
    }

    #[test]
    fn native_expose_allows_four_finger_navigation_and_other_panels_keep_it_blocked() {
        let mut shared = SharedState {
            screenshot_grab_active: true,
            expose_gestures: true,
            ..Default::default()
        };
        assert!(shared.allows_wm_swipe(0, 4));
        assert!(shared.allows_wm_swipe(42, 4));
        assert!(!shared.allows_wm_swipe(0, 3));
        assert!(!shared.allows_wm_swipe(0, 5));
        shared.system_ui_grab_active = true;
        assert!(!shared.allows_wm_swipe(42, 4));
        shared.system_ui_grab_active = false;
        shared.expose_gestures = false;
        assert!(!shared.allows_wm_swipe(42, 4));
    }
}

#[cfg(test)]
pub(crate) use self::kms::{
    KmsRenderElement, composite_fbo_elements_for_test, compositor_frame_element_for_test,
    fbo_cursor_composition_for_test, physical_cursor_element_for_test,
};

#[cfg(test)]
mod viewer_handoff_key_route_tests {
    use super::*;
    use crate::backend::wayland_udev::{
        image_copy_capture::{authority_tests::App, wire_test_client::Server},
        viewer_handoff,
    };
    use smithay::backend::input::{InputTime, KeyState};
    use smithay::input::pointer::MotionEvent;

    struct Fixture {
        server: Server,
        viewer: App,
        local: App,
        keyboard: u32,
        local_keyboard: u32,
        session: u32,
        suppressed: HashSet<u8>,
    }
    fn sync(server: &mut Server) {
        server.roundtrip();
        server.roundtrip();
    }
    impl Fixture {
        fn new() -> Self {
            let mut server = Server::new();
            viewer_handoff::init(&server.display.handle());
            let mut local = App::new(&mut server);
            let local_seat = local.client.bind("wl_seat", 7);
            let local_keyboard = local.client.new_id();
            local.client.request(local_seat, 1, &[local_keyboard]);
            let mut viewer = App::new(&mut server);
            let seat = viewer.client.bind("wl_seat", 7);
            let pointer_id = viewer.client.new_id();
            viewer.client.request(seat, 0, &[pointer_id]);
            let keyboard = viewer.client.new_id();
            viewer.client.request(seat, 1, &[keyboard]);
            sync(&mut server);
            let local_surface = server.state.surface_for_window(local.window).unwrap();
            server
                .state
                .set_keyboard_focus(Some(local_surface), SCOUNTER.next_serial());
            let manager = viewer
                .client
                .bind("jwm_remote_viewer_handoff_manager_v1", 2);
            let session = viewer.client.new_id();
            viewer
                .client
                .request(manager, 1, &[session, viewer.surface, seat, 30_000]);
            sync(&mut server);
            assert!(
                viewer
                    .client
                    .events()
                    .iter()
                    .any(|e| e.sender == session && e.opcode == 0)
            );
            let geometry = server.state.window_geometry[&viewer.window];
            let location = (f64::from(geometry.x) + 4.0, f64::from(geometry.y) + 4.0).into();
            server.state.pointer_location = location;
            let focus = server
                .state
                .surface_under(location)
                .map(|(_, surface, origin)| (surface, origin));
            assert_eq!(
                focus.as_ref().map(|(surface, _)| surface),
                server.state.surface_for_window(viewer.window).as_ref()
            );
            let pointer = server.state.seat.get_pointer().unwrap();
            let serial = SCOUNTER.next_serial();
            pointer.motion(
                &mut server.state,
                focus,
                &MotionEvent {
                    location,
                    serial,
                    time: InputTime::now(),
                },
            );
            pointer.frame(&mut server.state);
            sync(&mut server);
            viewer.client.request(session, 1, &[1, serial.into()]);
            sync(&mut server);
            assert!(
                viewer
                    .client
                    .events()
                    .iter()
                    .any(|e| e.sender == session && e.opcode == 2)
            );
            assert!(viewer_handoff::inhibits(&server.state));
            local.client.events();
            Self {
                server,
                viewer,
                local,
                keyboard,
                local_keyboard,
                session,
                suppressed: HashSet::new(),
            }
        }
        fn key(&mut self, evdev: u32, pressed: bool) -> HandoffKeyOutcome {
            let result = route_viewer_handoff_keyboard(
                &mut self.server.state,
                (evdev + 8).into(),
                if pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
                SCOUNTER.next_serial(),
                InputTime::now(),
                &Config::default(),
                &mut self.suppressed,
            )
            .expect("handoff owns routing");
            sync(&mut self.server);
            result
        }
        fn viewer_keys(&mut self) -> Vec<(u32, u32)> {
            self.viewer
                .client
                .events()
                .into_iter()
                .filter(|e| e.sender == self.keyboard && e.opcode == 3)
                .map(|e| (e.args[2], e.args[3]))
                .collect()
        }
        fn exit(&mut self) {
            self.viewer.client.request(self.session, 2, &[2]);
            sync(&mut self.server);
            assert!(!viewer_handoff::inhibits(&self.server.state));
        }
    }
    #[test]
    fn actual_handoff_key_route_forwards_typing_then_quarantines_held_exit_without_replay() {
        let mut f = Fixture::new();
        assert!(f.key(30, true).wm_key.is_none());
        assert_eq!(f.viewer_keys(), vec![(30, 1)]);
        f.exit();
        assert!(viewer_handoff::quarantined(&f.server.state));
        assert!(
            f.server
                .state
                .seat
                .get_keyboard()
                .unwrap()
                .current_focus()
                .is_none()
        );
        assert!(f.key(48, true).wm_key.is_none());
        assert!(f.key(30, false).wm_key.is_none());
        assert!(f.key(48, false).wm_key.is_none());
        assert!(!viewer_handoff::quarantined(&f.server.state));
        assert!(
            f.viewer_keys().is_empty(),
            "old recipient never gets delayed edges"
        );
        let events = f.local.client.events();
        assert!(
            !events
                .iter()
                .any(|e| e.sender == f.local_keyboard && e.opcode == 3)
        );
        for enter in events
            .iter()
            .filter(|e| e.sender == f.local_keyboard && e.opcode == 1)
        {
            assert_eq!(
                enter.args[2], 0,
                "restored enter must carry an empty held-key array"
            );
        }
        assert!(
            f.server
                .state
                .seat
                .get_keyboard()
                .unwrap()
                .pressed_keys()
                .is_empty()
        );
    }
    #[test]
    fn actual_handoff_key_route_emergency_is_local_and_releases_symmetrically() {
        let mut f = Fixture::new();
        f.key(29, true);
        f.key(125, true);
        f.viewer_keys();
        assert!(f.key(88, true).wm_key.is_none());
        assert!(!viewer_handoff::inhibits(&f.server.state));
        assert!(f.viewer_keys().is_empty(), "F12 never reaches viewer");
        f.key(88, false);
        f.key(125, false);
        f.key(29, false);
        assert!(f.suppressed.is_empty());
        assert!(!viewer_handoff::quarantined(&f.server.state));
        assert!(f.viewer_keys().is_empty(), "escape release cannot leak");
    }
    #[test]
    fn actual_handoff_key_route_preserves_both_lock_actions_even_with_standard_inhibitor() {
        for monitor in [false, true] {
            let mut f = Fixture::new();
            let seat = f.viewer.client.bind("wl_seat", 7);
            let manager = f
                .viewer
                .client
                .bind("zwp_keyboard_shortcuts_inhibit_manager_v1", 1);
            let inhibitor = f.viewer.client.new_id();
            f.viewer
                .client
                .request(manager, 1, &[inhibitor, f.viewer.surface, seat]);
            sync(&mut f.server);
            assert!(f.server.state.seat.keyboard_shortcuts_inhibited());
            f.key(29, true);
            f.key(56, true);
            if monitor {
                f.key(42, true);
            }
            f.viewer_keys();
            let lock = f
                .key(1, true)
                .wm_key
                .expect("configured lock must reach WM");
            assert_eq!(lock.0, 9);
            assert_eq!(
                Mods::from_bits_truncate(lock.1) & allowed_shortcut_mods(),
                Mods::CONTROL | Mods::ALT | if monitor { Mods::SHIFT } else { Mods::empty() }
            );
            assert!(!viewer_handoff::inhibits(&f.server.state));
            assert!(
                f.viewer_keys().is_empty(),
                "lock Escape never reaches viewer"
            );
            f.key(1, false);
            if monitor {
                f.key(42, false);
            }
            f.key(56, false);
            f.key(29, false);
            assert!(f.suppressed.is_empty());
        }
    }
    // Model a popup/XWayland grab that refuses to relinquish focus. Cleanup must
    // not mistake a requested None focus for an actual recipient-free keyboard.
    struct RefuseUnfocusGrab {
        start: smithay::input::keyboard::GrabStartData<JwmWaylandState>,
    }
    impl smithay::input::keyboard::KeyboardGrab<JwmWaylandState> for RefuseUnfocusGrab {
        fn input(
            &mut self,
            state: &mut JwmWaylandState,
            handle: &mut smithay::input::keyboard::KeyboardInnerHandle<'_, JwmWaylandState>,
            key: smithay::input::keyboard::Keycode,
            pressed: KeyState,
            mods: Option<smithay::input::keyboard::ModifiersState>,
            serial: smithay::utils::Serial,
            time: InputTime,
        ) {
            handle.input(state, key, pressed, mods, serial, time);
        }
        fn set_focus(
            &mut self,
            state: &mut JwmWaylandState,
            handle: &mut smithay::input::keyboard::KeyboardInnerHandle<'_, JwmWaylandState>,
            focus: Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
            serial: smithay::utils::Serial,
        ) {
            if focus.is_some() {
                handle.set_focus(state, focus, serial);
            }
        }
        fn start_data(&self) -> &smithay::input::keyboard::GrabStartData<JwmWaylandState> {
            &self.start
        }
        fn unset(&mut self, _state: &mut JwmWaylandState) {}
    }

    #[test]
    fn vt_pause_ends_repeat_even_when_a_grab_refuses_unfocus() {
        let mut f = Fixture::new();
        f.key(30, true);
        assert_eq!(f.viewer_keys(), vec![(30, 1)]);
        let keyboard = f.server.state.seat.get_keyboard().unwrap();
        let viewer = f.server.state.surface_for_window(f.viewer.window).unwrap();
        let local = f.server.state.surface_for_window(f.local.window).unwrap();
        keyboard.set_grab(
            &mut f.server.state,
            RefuseUnfocusGrab {
                start: smithay::input::keyboard::GrabStartData {
                    focus: Some(viewer),
                },
            },
            SCOUNTER.next_serial(),
        );
        vt::pause_input(
            &mut f.server.state,
            &Arc::new(Mutex::new(SharedState::default())),
        );
        sync(&mut f.server);
        assert!(!keyboard.is_grabbed());
        assert!(keyboard.current_focus().is_none());
        assert!(!viewer_handoff::quarantined(&f.server.state));
        f.server
            .state
            .set_keyboard_focus(Some(local), SCOUNTER.next_serial());
        sync(&mut f.server);
        let viewer_events = f.viewer.client.events();
        assert!(
            viewer_events
                .iter()
                .any(|e| e.sender == f.keyboard && e.opcode == 2)
        );
        assert!(
            !viewer_events
                .iter()
                .any(|e| e.sender == f.keyboard && e.opcode == 3)
        );
        let local_events = f.local.client.events();
        assert!(
            local_events
                .iter()
                .any(|e| e.sender == f.local_keyboard && e.opcode == 1 && e.args[2] == 0)
        );
        assert!(
            !local_events
                .iter()
                .any(|e| e.sender == f.local_keyboard && e.opcode == 3)
        );
    }

    #[test]
    fn actual_handoff_key_route_new_grab_revokes_before_input_without_timer() {
        let mut f = Fixture::new();
        f.key(30, true);
        assert_eq!(f.viewer_keys(), vec![(30, 1)]);
        let keyboard = f.server.state.seat.get_keyboard().unwrap();
        let viewer_surface = f.server.state.surface_for_window(f.viewer.window).unwrap();
        keyboard.set_grab(
            &mut f.server.state,
            RefuseUnfocusGrab {
                start: smithay::input::keyboard::GrabStartData {
                    focus: Some(viewer_surface),
                },
            },
            SCOUNTER.next_serial(),
        );
        // No timer dispatch or explicit exit: the next physical input must
        // retire the handoff before it can be delivered through the new grab.
        f.key(31, true);
        assert!(!viewer_handoff::registered_for_test(&f.server.state));
        assert!(viewer_handoff::quarantined(&f.server.state));
        assert!(f.viewer_keys().is_empty());
        assert!(
            f.local
                .client
                .events()
                .iter()
                .all(|e| e.sender != f.local_keyboard || e.opcode != 3)
        );
        f.key(31, false);
        f.key(30, false);
        assert!(keyboard.pressed_keys().is_empty());
        assert!(f.viewer_keys().is_empty());
    }

    #[test]
    fn actual_handoff_key_route_grab_refuses_unfocus_without_cleanup_delivery_or_replay() {
        let mut f = Fixture::new();
        f.key(30, true);
        assert_eq!(f.viewer_keys(), vec![(30, 1)]);
        let keyboard = f.server.state.seat.get_keyboard().unwrap();
        let viewer_surface = f.server.state.surface_for_window(f.viewer.window).unwrap();
        keyboard.set_grab(
            &mut f.server.state,
            RefuseUnfocusGrab {
                start: smithay::input::keyboard::GrabStartData {
                    focus: Some(viewer_surface.clone()),
                },
            },
            SCOUNTER.next_serial(),
        );
        f.exit();
        assert_eq!(keyboard.current_focus(), Some(viewer_surface));
        assert_eq!(
            f.server.state.active_toplevel,
            Some(f.viewer.window),
            "activation projection must follow actual focus when grab refuses None"
        );
        assert!(viewer_handoff::quarantined(&f.server.state));
        assert_eq!(keyboard.pressed_keys(), HashSet::from([38_u32.into()]));
        assert!(
            f.viewer_keys().is_empty(),
            "cleanup cannot deliver synthetic releases through retained focus"
        );

        keyboard.unset_grab(&mut f.server.state);
        let local_surface = f.server.state.surface_for_window(f.local.window).unwrap();
        f.server
            .state
            .set_keyboard_focus(Some(local_surface), SCOUNTER.next_serial());
        sync(&mut f.server);
        let events = f.local.client.events();
        let enters: Vec<_> = events
            .iter()
            .filter(|e| e.sender == f.local_keyboard && e.opcode == 1)
            .collect();
        assert!(
            !enters.is_empty(),
            "real local recipient must receive enter"
        );
        assert!(
            enters.iter().all(|e| e.args[2] == 0),
            "physical held key must not replay into local enter"
        );
        assert!(
            !events
                .iter()
                .any(|e| e.sender == f.local_keyboard && e.opcode == 3)
        );
        assert_eq!(keyboard.pressed_keys(), HashSet::from([38_u32.into()]));

        f.key(30, false);
        assert!(keyboard.pressed_keys().is_empty());
        assert!(!viewer_handoff::quarantined(&f.server.state));
        assert!(f.viewer_keys().is_empty());
        assert!(
            !f.local
                .client
                .events()
                .iter()
                .any(|e| e.sender == f.local_keyboard && e.opcode == 3),
            "physical release must not reach a recipient that never received the press"
        );
    }
}
