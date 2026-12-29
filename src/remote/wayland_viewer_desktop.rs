//! Native presentation of a desktop connection. Keep window leases on their
//! original input objects: desktop events use the negotiated desktop record
//! and are accepted only against the image actually on screen.
use super::{
    RemoteResult, State, ViewerEvent, WaylandViewer,
    pointer::{Mapping, map_point},
};
use crate::remote::{
    client::ClientOptions,
    display_menu::{Action as MenuAction, DisplayMenu, HeldArrow, Input as MenuInput},
    source_session::SourceId,
    viewer_backend::{
        CLICK_EDGE_MARGIN, SeamlessInput, local_retry_intent_allows, retain_click_at_edge,
    },
    wayland_io::{clipboard_target, read_keymap},
    wayland_scroll::Scroll,
    x11_keymap::{KeymapTable, NativeKeymap},
    x11_viewer::escape_keysym_from_name,
};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum,
    protocol::{wl_callback, wl_keyboard as kb, wl_pointer as ptr, wl_seat, wl_surface::WlSurface},
};
use wayland_protocols::wp::{
    cursor_shape::v1::client::{
        wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1 as Cursor},
        wp_cursor_shape_manager_v1::WpCursorShapeManagerV1 as Cursors,
    },
    keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as InhibitManager,
        zwp_keyboard_shortcuts_inhibitor_v1::{
            self as inhibitor, ZwpKeyboardShortcutsInhibitorV1 as Inhibitor,
        },
    },
    pointer_constraints::zv1::client::{
        zwp_confined_pointer_v1::{self as confinement, ZwpConfinedPointerV1 as Confined},
        zwp_pointer_constraints_v1::{self as constraints, ZwpPointerConstraintsV1 as Constraints},
    },
};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self as activation_token, XdgActivationTokenV1 as ActivationToken},
    xdg_activation_v1::XdgActivationV1 as Activation,
};

const MAX_EVENTS: usize = 512;

#[path = "wayland_viewer_file_drop.rs"]
mod file_drop;

#[derive(Default)]
pub(super) struct Globals {
    pub(super) viewporter: Option<u32>,
    pub(super) fractional_scale: Option<u32>,
    pub(super) activation: Option<u32>,
    pub(super) inhibit: Option<u32>,
    pub(super) constraints: Option<u32>,
    pub(super) cursors: Option<u32>,
    pub(super) data_device: Option<u32>,
    pub(super) jwm_desktop: Option<u32>,
}

pub(super) struct Device;
#[derive(Default)]
struct Grab {
    requested: bool,
    seamless: Option<SeamlessInput>,
    inhibit: Option<InhibitManager>,
    constraints: Option<Constraints>,
    inhibitor: Option<Inhibitor>,
    confinement: Option<Confined>,
    active: bool,
    sync_hover: bool,
    confined: bool,
    paused: bool,
    edge_deadline: Option<Instant>,
    user_released: bool,
}

impl Grab {
    fn release(&mut self) {
        if let Some(object) = self.inhibitor.take() {
            object.destroy();
        }
        if let Some(object) = self.confinement.take() {
            object.destroy();
        }
        self.active = false;
        self.sync_hover = false;
        self.confined = false;
        self.edge_deadline = None;
    }

    fn ready(&self) -> bool {
        !self.requested || (self.active && (self.confinement.is_none() || self.confined))
    }
}

fn has_local_release(map: &NativeKeymap, escape: u32) -> bool {
    let width = map.modifiers.len() / 8;
    let physical_modifier = |row: usize| {
        map.modifiers[row * width..(row + 1) * width]
            .iter()
            .any(|&key| key >= 9 && map.symbols[usize::from(key - 8) * 4] != 0)
    };
    physical_modifier(2)
        && physical_modifier(6)
        && escape != 0
        && map
            .symbols
            .chunks_exact(4)
            .skip(1)
            .any(|row| row[0] == escape)
}

// This interval belongs to a continuous absence of presentation, not to
// a single commit. Some compositors periodically discard occluded frames.
struct BackgroundWait {
    since: Instant,
    checked: Instant,
    retry_after: Option<Instant>,
    probe: Option<(wl_callback::WlCallback, Instant)>,
}

impl BackgroundWait {
    fn new(since: Instant) -> Self {
        Self {
            since,
            checked: since,
            retry_after: None,
            probe: None,
        }
    }
}

struct BackgroundSync;

impl Dispatch<wl_callback::WlCallback, BackgroundSync> for State {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &BackgroundSync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.confirm_background_sync(callback, Instant::now());
        }
    }
}

impl State {
    fn input_waiting_after_ack(&self, acknowledged: bool) -> bool {
        acknowledged && self.desktop.as_deref().is_some_and(Desktop::pending)
    }

    fn waiting_in_background(&self) -> bool {
        !self.closed
            && self.source_change.is_none()
            && self.desktop.as_deref().is_some_and(Desktop::inactive)
            && (self.pending.as_ref().is_some_and(|p| !p.presented)
                || self.viewport_redraw.is_some())
    }

    fn poll_background_wait(
        &mut self,
        now: Instant,
        sync: impl FnOnce() -> wl_callback::WlCallback,
    ) -> RemoteResult<bool> {
        if !self.waiting_in_background() {
            return Ok(false);
        }
        let feedback = self.feedback_deadline();
        let since = self.pending.as_ref().map_or(now, |p| p.started);
        let desktop = self.desktop.as_mut().unwrap();
        let wait = desktop
            .background
            .get_or_insert_with(|| BackgroundWait::new(since));
        // A stream of discarded redraws must not buy an unresponsive
        // compositor a fresh deadline. Keep one outstanding round trip.
        let limit = wait.checked + super::TIMEOUT;
        let (deadline, reason) = feedback
            .filter(|(at, _)| *at <= limit)
            .unwrap_or((limit, super::PresentationTimeout::Current));
        if now >= deadline {
            return Err(reason.into());
        }
        if wait.probe.is_some() {
            return Ok(false);
        }
        if deadline - now <= Duration::from_secs(1) {
            wait.probe = Some((sync(), deadline));
            return Ok(false);
        }
        // Legacy peers see ordinary heartbeats until the original foreground
        // deadline. A local sync is never a presentation or a wire ACK.
        Ok(wait.checked > wait.since && now.duration_since(wait.since) >= super::TIMEOUT)
    }

    fn confirm_background_sync(&mut self, callback: &wl_callback::WlCallback, now: Instant) {
        if !self.waiting_in_background() {
            return;
        }
        let desktop = self.desktop.as_mut().unwrap();
        let Some(wait) = &mut desktop.background else {
            return;
        };
        // Focus, presentation or a new source can end the interval before
        // this callback runs. A late reply must never revive expired feedback.
        if let Some((object, deadline)) = &wait.probe
            && object == callback
            && now < *deadline
        {
            wait.probe = None;
            wait.checked = now;
            if let Some(pending) = &mut self.pending {
                pending.started = now;
            }
            for old in &mut self.obsolete_feedback {
                old.started = now;
            }
            desktop.invalidate();
        }
    }
}

#[derive(Default)]
pub(super) struct Desktop {
    pub(super) viewporter:
        Option<wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter>,
    pub(super) menu: Option<DisplayMenu>,
    pub(super) menu_scale: Option<super::display_menu::MenuScale>,
    // Newer xdg_popup roles must be destroyed first, including on Drop.
    // The cursor always sits above the local chooser.
    pub(super) remote_cursor: Option<super::cursor::Plane>,
    pub(super) overlay: Option<super::display_menu::Overlay>,
    pub(super) choice: Option<SourceId>,
    device: Option<wl_seat::WlSeat>,
    keyboard: Option<kb::WlKeyboard>,
    pointer: Option<ptr::WlPointer>,
    pub(super) surface: Option<WlSurface>,
    activation: Option<Activation>,
    pending_activation: Option<ActivationToken>,
    local_map: Option<NativeKeymap>,
    repeat_timing: Option<(Duration, Duration)>,
    negotiated: Option<KeymapTable>,
    // Activation is driven by focus on our own surface. Entry never
    // replays any keys the user already held over another application.
    focused: bool,
    keys_on_enter: HashSet<u8>,
    local_keys: HashSet<u8>,
    drop_chord_held: bool,
    local_buttons: HashSet<u8>,
    keys: HashSet<u8>,
    buttons: HashSet<u8>,
    position: Option<(f64, f64)>,
    cursor: Option<Cursor>,
    pointer_serial: Option<u32>,
    cursor_hidden: bool,
    axes: Scroll,
    pub(super) presented: Option<Mapping>,
    discarded: u8,
    shown: bool,
    resizes_source: bool,
    background: Option<BackgroundWait>,
    file_drop: Option<Box<file_drop::Target>>,
    reverse_drop: Option<Box<file_drop::Reverse>>,
    events: Vec<ViewerEvent>,
    failure: Option<&'static str>,
    admitted: bool,
    passive: bool,
    reopen_after_loss: bool,
    user_restricted_clipboard: bool,
    reconnecting: bool,
    pointer_enabled: bool,
    cycle: bool,
    clipboard: bool,
    escape: u32,
    escape_name: String,
    toggle: bool,
    closing: bool,
    grab: Grab,
    identity: String,
    title: Option<String>,
    clipboard_status: String,
    clipboard_activity: Option<String>,
    pub(super) clipboard_title_dirty: bool,
}

impl Desktop {
    fn set_clipboard_scope(
        &mut self,
        enabled: bool,
        mut policy: String,
        notice: Option<&'static str>,
    ) {
        // A notice can explain just one of several restrictions. Preserve
        // the actual content AND direction, including a denied request.
        if let Some(notice) = notice {
            policy.push_str(" · ");
            policy.push_str(notice);
        }
        self.clipboard = enabled;
        self.clipboard_status = policy;
        if !enabled {
            self.clipboard_activity = None;
        }
    }

    pub(super) fn check(&self) -> RemoteResult<()> {
        if let Some(reason) = self.failure {
            return Err(reason.into());
        }
        Ok(())
    }

    pub(super) fn background_deadline(&self) -> Option<Instant> {
        self.background.as_ref()?.probe.as_ref().map(|(_, at)| *at)
    }

    fn push(&mut self, event: ViewerEvent) {
        // Real input supersedes a pending hover position. A button or scroll
        // already carries its own position, and keys must keep their order.
        self.grab.sync_hover = false;
        if matches!(event, ViewerEvent::Pointer { .. })
            && matches!(self.events.last(), Some(ViewerEvent::Pointer { .. }))
        {
            self.events.pop();
        }
        if self.events.len() >= MAX_EVENTS {
            self.failure = Some("Wayland desktop viewer input backlog exceeded");
            return;
        }
        self.events.push(event);
    }

    fn queue_release_all(&mut self) {
        if !matches!(self.events.last(), Some(ViewerEvent::ReleaseAll)) {
            self.push(ViewerEvent::ReleaseAll);
        }
    }

    fn release(&mut self) {
        self.cancel_viewer_press();
        if !self.keys.is_empty() || !self.buttons.is_empty() {
            self.queue_release_all();
        }
        self.keys.clear();
        self.buttons.clear();
        self.axes = Scroll::default();
    }

    fn ungrab(&mut self, user: bool) {
        self.release();
        self.grab.release();
        if user {
            self.grab.user_released = true;
            self.grab.paused = true;
        }
    }

    pub(super) fn manager_removed(&mut self, shortcuts: bool) {
        if (shortcuts && self.grab.inhibit.is_some())
            || (!shortcuts && self.grab.constraints.is_some())
        {
            self.disconnected();
        }
    }

    fn invalidate_events(&mut self) {
        // Keep local intent, but never replay input from the previous
        // viewport or keyboard focus.
        let before = self.events.len();
        self.events.retain(|event| {
            matches!(
                event,
                ViewerEvent::Close
                    | ViewerEvent::CycleSource
                    | ViewerEvent::NarrowClipboard
                    | ViewerEvent::ReleaseAll
            )
        });
        // Removing an unsent up can leave a previously sent down held.
        if self.events.len() != before {
            self.queue_release_all();
        }
    }

    fn release_control(&mut self, user: bool) {
        // Discard the local backlog and fence the sender even if a poll
        // already took the last up. Managed release discards that poll.
        if self.pointer_enabled || self.negotiated.is_some() {
            self.invalidate_events();
            self.queue_release_all();
        }
        self.ungrab(user);
    }

    fn pointer_leave(&mut self) {
        // In focus mode, moving the pointer alone must not turn Ctrl+C
        // into a bare C. An implicit drag can report a release outside the
        // window before this leave, even when the drop was cancelled.
        let keep_keys = self.focused
            && self.admitted
            && self.negotiated.is_some()
            && !self.grab.requested
            && !self.drop_chord_held
            && self.local_buttons.is_empty()
            && self.buttons.is_empty()
            && !self.menu_pointer()
            && self
                .presented
                .zip(self.position)
                .is_some_and(|(map, pos)| !file_drop::outside_window(map, pos));
        self.menu_input(MenuInput::Leave);
        self.position = None;
        self.pointer_serial = None;
        self.cursor_hidden = false;
        self.local_buttons.clear();
        if self.grab.seamless.is_some() {
            self.ungrab(false);
        } else if keep_keys {
            self.cancel_viewer_press();
            self.axes = Scroll::default();
        } else {
            if self.leaving_after_drop() {
                self.release_drop_keys();
            }
            self.release();
        }
    }

    fn keyboard_leave(&mut self) {
        self.focused = false;
        self.hide_menu();
        self.release_control(false);
        self.grab.paused = true;
        self.local_keys.clear();
        self.drop_chord_held = false;
        self.keys_on_enter.clear();
    }

    pub(super) fn invalidate(&mut self) {
        if let Some(target) = &mut self.file_drop {
            target.cancel();
        }
        self.clear_picture();
    }

    pub(super) fn discard_picture(&mut self) {
        if let Some(target) = &mut self.file_drop {
            target.pause(self.presented, Instant::now());
        }
        self.clear_picture();
    }

    fn clear_picture(&mut self) {
        // Make room for the release before dropping held keys or buttons.
        // Even a full queue is valid until a new input edge arrives.
        self.invalidate_events();
        if self.shown && self.grab.seamless.is_some() {
            self.ungrab(false);
            self.grab.paused = true;
        } else {
            self.release();
        }
        self.hide_menu();
        self.presented = None;
        if let Some(plane) = &mut self.remote_cursor {
            plane.hide();
        }
    }

    // Only a passive viewer can keep a role, image or presentation state.
    fn may_retain(&self) -> bool {
        self.passive
            && !self.admitted
            && !self.closing
            && !self.pointer_enabled
            && self.negotiated.is_none()
            && !self.grab.requested
            && !self.clipboard
            && self.failure.is_none()
    }

    fn begin_cleanup(&mut self) {
        // Remember both active and in-flight grabs before releasing the
        // inhibitor. Later local release chords may go to another app.
        self.reopen_after_loss = self.admitted
            && !self.resizes_source
            && !self.grab.active
            && !self.grab.confined
            && self.grab.inhibitor.is_none()
            && self.grab.confinement.is_none()
            && self.keys.is_empty()
            && self.buttons.is_empty();
        self.admitted = false;
        self.disable_file_drop();
        self.background = None;
        self.pointer_enabled = false;
        self.update_cursor();
        self.negotiated = None;
        self.invalidate();
        self.grab.release();
    }

    fn retry_allowed(&self, transport_lost: bool, backlog: bool) -> bool {
        // An interactive retry always opens a new connection and window.
        // It must never authorize a decoder fallback or renew a resize.
        (self.may_retain() || (transport_lost && self.reopen_after_loss))
            && !self.admitted
            && self.failure.is_none()
            && local_retry_intent_allows(
                &self.events,
                self.closing,
                self.grab.user_released,
                self.user_restricted_clipboard,
                backlog,
            )
    }

    fn inactive(&self) -> bool {
        self.admitted
            && self.shown
            && !self.resizes_source
            && !self.focused
            && !self.closing
            && !self.reconnecting
            && !self.grab.active
            && !self.grab.confined
            && self.keys.is_empty()
            && self.buttons.is_empty()
            && self.failure.is_none()
    }

    /// Unmap in reverse creation order. Keep the cursor sample so it can
    /// reappear without waiting for another host motion or video frame.
    pub(super) fn clear_overlays(&mut self) {
        if let Some(plane) = &mut self.remote_cursor {
            plane.hide();
        }
        self.overlay = None;
    }

    fn freeze(&mut self) {
        self.clear_overlays();
        self.remote_cursor = None;
        self.shown = false;
        self.background = None;
        self.reconnecting = true;
        self.cycle = false;
        self.menu = None;
        self.choice = None;
        self.events.clear();
        self.clipboard_activity = None;
        self.discarded = 0;
    }

    pub(super) fn detach_surface(&mut self) {
        if let Some(plane) = &mut self.remote_cursor {
            plane.clear_source();
        }
        self.shown = false;
        self.background = None;
        self.discarded = 0;
        self.invalidate();
        if let Some(token) = self.pending_activation.take() {
            token.destroy();
        }
        self.ungrab(false);
        self.focused = false;
        self.local_keys.clear();
        self.drop_chord_held = false;
        self.local_buttons.clear();
        self.keys_on_enter.clear();
        self.position = None;
        self.pointer_serial = None;
        self.cursor_hidden = false;
        self.menu = None;
        self.clear_overlays();
        self.choice = None;
        self.menu_scale = None;
        self.surface = None;
        self.title = None;
    }

    pub(super) fn remove_activation(&mut self) {
        if let Some(token) = self.pending_activation.take() {
            token.destroy();
        }
        if let Some(manager) = self.activation.take() {
            manager.destroy();
        }
    }

    pub(super) fn retry_pending(&self, now: Instant) -> bool {
        self.inactive()
            && self
                .background
                .as_ref()
                .and_then(|b| b.retry_after)
                .is_some_and(|t| now < t)
    }

    pub(super) fn retry_discarded(
        &mut self,
        started: Instant,
        now: Instant,
        upscaled: bool,
    ) -> bool {
        if self.inactive() {
            // Limit replay even if the compositor immediately discards every
            // commit. Focus and a successful presentation cancel the delay.
            let wait = self
                .background
                .get_or_insert_with(|| BackgroundWait::new(started));
            wait.retry_after = Some(now + Duration::from_millis(500));
            return true;
        }
        // First frames and active windows retain their bounded retry count.
        self.discarded = self.discarded.saturating_add(1);
        // Older compositors advertise wp_viewporter but cannot certify a
        // scaled desktop frame. Give the remaining retries to a fresh full
        // upload. Only its own presented event can satisfy the pending ACK.
        if upscaled
            && self.discarded >= 2
            && let Some(manager) = self.viewporter.take()
        {
            manager.destroy();
            eprintln!("jwm-remote: scaled Wayland frames discarded, using CPU scaling");
        }
        self.discarded <= 3
    }

    pub(super) fn presented(&mut self, mapping: Mapping) {
        self.shown = true;
        self.background = None;
        self.discarded = 0;
        if self.presented.is_some_and(|old| {
            (
                old.source_epoch,
                old.geometry_epoch,
                old.generation,
                old.viewport,
                old.source,
            ) != (
                mapping.source_epoch,
                mapping.geometry_epoch,
                mapping.generation,
                mapping.viewport,
                mapping.source,
            )
        }) {
            self.invalidate();
        }
        self.presented = Some(mapping);
    }

    fn point(&self) -> Option<(u16, u16)> {
        let (x, y) = self.position?;
        let (x, y, _, _) = map_point(self.presented?, x, y)?;
        Some((x, y))
    }

    pub(super) fn event_deadline(&self) -> Option<Instant> {
        self.menu
            .as_ref()
            .and_then(|menu| {
                menu.hide_at
                    .or_else(|| menu.held_arrow.as_ref().map(|key| key.next))
            })
            .into_iter()
            .chain(self.grab.edge_deadline)
            .chain(self.background.as_ref().and_then(|wait| wait.retry_after))
            .chain(self.file_drop.as_ref().and_then(|target| target.deadline()))
            .min()
    }

    pub(super) fn expire_delays(&mut self, now: Instant) {
        // A discarded desktop frame can retry before the next heartbeat.
        // Consume the wake even when both buffers are still busy.
        if let Some(wait) = &mut self.background {
            wait.retry_after.take_if(|at| *at <= now);
        }
        if self.grab.edge_deadline.is_some_and(|t| now >= t) {
            self.grab.edge_deadline = None;
            if self.point().is_none() && self.buttons.is_empty() {
                self.ungrab(false);
            }
        }
    }

    fn outside_image(&mut self, now: Instant) {
        match self.grab.seamless {
            Some(SeamlessInput::Click) if self.grab.inhibitor.is_some() || self.grab.active => {
                let near = self
                    .position
                    .zip(self.presented)
                    .is_some_and(|((x, y), map)| map.within_margin(x, y, CLICK_EDGE_MARGIN));
                if !retain_click_at_edge(
                    &mut self.grab.edge_deadline,
                    !self.buttons.is_empty(),
                    near,
                    now,
                ) {
                    self.ungrab(false);
                }
            }
            // The implicit grab keeps reporting the release over the local
            // target. Preserve the remote button until that edge arrives.
            Some(SeamlessInput::Hover) if self.dragging_out() => {}
            Some(SeamlessInput::Hover) => {
                self.ungrab(false);
                // Crossing a black bar counts as leaving the image. A
                // missing presentation, by itself, is never a crossing.
                if self.presented.is_some() {
                    self.grab.paused = false;
                }
            }
            _ => {}
        }
    }

    fn clean_hover_entry(&self) -> bool {
        self.focused
            && !self.grab.paused
            && self.local_keys.is_empty()
            && self.keys_on_enter.is_empty()
            && self.local_buttons.is_empty()
    }

    fn shortcuts_active(&mut self) {
        if !self.grab.active {
            self.grab.active = true;
            // The entry motion requested inhibition before the grab was
            // ready. A stationary pointer won't produce another motion.
            self.grab.sync_hover = self.grab.seamless == Some(SeamlessInput::Hover)
                && self.admitted
                && self.pointer_enabled
                && self.clean_hover_entry();
        }
    }

    // A relayout or popup dismissal can return the pointer to the remote
    // image without an input edge. Keep partial steps with their owner.
    pub(super) fn with_menu<T>(&mut self, change: impl FnOnce(&mut DisplayMenu) -> T) -> Option<T> {
        let menu = self.menu.as_mut()?;
        let owned = menu.owns_pointer();
        let result = change(menu);
        if owned != menu.owns_pointer() {
            self.axes = Scroll::default();
        }
        Some(result)
    }

    pub(super) fn hide_menu(&mut self) {
        self.with_menu(DisplayMenu::hide);
    }

    fn menu_pointer(&self) -> bool {
        self.menu.as_ref().is_some_and(|menu| {
            menu.owns_pointer()
                || (self.buttons.is_empty()
                    && self
                        .position
                        .is_some_and(|(x, y)| menu.covers(x.floor() as i16, y.floor() as i16)))
        })
    }

    fn cycle_source(&mut self) {
        self.invalidate();
        self.grab.release();
        self.push(ViewerEvent::CycleSource);
    }

    // Keep UI presses on this side of the connection. A display choice
    // enters the existing selection path only after releasing held input.
    fn menu_input(&mut self, input: MenuInput) -> bool {
        if self.presented.is_none() {
            return false;
        }
        let dragging = !self.buttons.is_empty();
        let Some(action) = self.with_menu(|menu| menu.event(input, dragging)) else {
            return false;
        };
        match action {
            MenuAction::Pass => return false,
            MenuAction::Consume => {}
            MenuAction::Release => {
                self.release_control(false);
                // Dismissing the chooser is not a new hover entry. Otherwise
                // the next title update can immediately reacquire the grab.
                self.grab.paused = true;
            }
            MenuAction::Cycle | MenuAction::Select(_) if self.cycle => {
                if let MenuAction::Select(id) = action {
                    self.choice = Some(id);
                }
                self.cycle_source();
            }
            _ => {}
        }
        true
    }

    fn update_cursor(&mut self) {
        let (Some(cursor), Some(pointer), Some(serial)) =
            (&self.cursor, &self.pointer, self.pointer_serial)
        else {
            return;
        };
        // Keep the local pointer over bars and menus, or while waiting for
        // the first independent cursor. Composited video includes its own.
        let hide = self.pointer_enabled
            && self
                .remote_cursor
                .as_ref()
                .is_none_or(|plane| plane.ready())
            && self.grab.ready()
            && self.point().is_some()
            && !self.menu_pointer();
        if hide != self.cursor_hidden {
            if hide {
                pointer.set_cursor(serial, None, 0, 0);
            } else {
                cursor.set_shape(serial, Shape::Default);
            }
            self.cursor_hidden = hide;
        }
    }

    fn grab(&mut self, qh: &QueueHandle<State>, clicked: bool) {
        if !self.grab.requested
            || self.menu_pointer()
            || self.grab.inhibitor.is_some()
            || !self.admitted
            || self.presented.is_none()
            || (self.grab.seamless == Some(SeamlessInput::Hover) && !self.clean_hover_entry())
            || (self.grab.seamless != Some(SeamlessInput::Hover) && !clicked)
            || (self.grab.seamless.is_some() && self.point().is_none())
            || (!self.focused && !clicked)
        {
            return;
        }
        let (Some(manager), Some(seat), Some(surface)) =
            (&self.grab.inhibit, &self.device, &self.surface)
        else {
            return;
        };
        self.grab.inhibitor = Some(manager.inhibit_shortcuts(surface, seat, qh, Device));
        self.grab.paused = false;
        if self.pointer_enabled
            && self.grab.seamless.is_none()
            && let (Some(constraints), Some(pointer)) = (&self.grab.constraints, &self.pointer)
        {
            self.grab.confinement = Some(constraints.confine_pointer(
                surface,
                pointer,
                None,
                constraints::Lifetime::Persistent,
                qh,
                Device,
            ));
        }
    }

    // Only a drag already held by the remote desktop can reach an image
    // edge through a black bar. Keep clicks, scrolls and drop targets strict.
    fn drag_edge_point(&self) -> Option<(u16, u16)> {
        if self.buttons.is_empty()
            || !self.admitted
            || !self.focused
            || !self.pointer_enabled
            || !self.grab.ready()
        {
            return None;
        }
        let (x, y) = self.position?;
        let map = self.presented?;
        let layout = map.layout()?;
        let scale = f64::from(map.buffer_scale);
        let clip = |p: f64, viewport: u16, offset: u16, size: u16| {
            if !(0.0..f64::from(viewport)).contains(&p) {
                return None;
            }
            let pixel = (p * scale).floor();
            let last = f64::from(offset + size - 1);
            let at = pixel.clamp(f64::from(offset), last);
            Some(((at + 0.5) / scale, pixel > last))
        };
        let (cx, right) = clip(x, map.viewport.0, layout.offset.0, layout.content.0)?;
        let (cy, bottom) = clip(y, map.viewport.1, layout.offset.1, layout.content.1)?;
        // A downscaled last pixel need not cover the final source pixel.
        let (sx, sy, _, _) = map_point(map, cx, cy)?;
        Some((
            if right { map.source.0 - 1 } else { sx },
            if bottom { map.source.1 - 1 } else { sy },
        ))
    }

    fn motion(&mut self, x: f64, y: f64, qh: &QueueHandle<State>) {
        self.position = Some((x, y));
        if self.menu_input(MenuInput::Motion(x.floor() as i16, y.floor() as i16)) {
            return;
        }
        let Some((x, y)) = self.point() else {
            self.outside_image(Instant::now());
            if let Some((x, y)) = self.drag_edge_point() {
                self.push(ViewerEvent::Pointer { x, y });
            }
            return;
        };
        self.grab.edge_deadline = None;
        self.grab(qh, false);
        if self.pointer_enabled && self.grab.ready() {
            self.push(ViewerEvent::Pointer { x, y });
        }
    }

    fn button(
        &mut self,
        button: u8,
        pressed: bool,
        qh: &QueueHandle<State>,
        conn: &Connection,
        serial: u32,
    ) {
        if pressed {
            self.local_buttons.insert(button);
        } else {
            self.local_buttons.remove(&button);
        }
        if let Some((x, y)) = self.position {
            let (x, y) = (x.floor() as i16, y.floor() as i16);
            let input = if pressed {
                MenuInput::Press(button, x, y)
            } else {
                MenuInput::Release(button, x, y)
            };
            if self.menu_input(input) {
                return;
            }
        }
        if !self.pointer_enabled {
            if pressed && self.negotiated.is_some() && self.point().is_some() {
                self.grab(qh, true);
            }
            return;
        }
        if pressed {
            // A local click during a suspended hover is not an entry.
            if self.grab.seamless == Some(SeamlessInput::Hover) && !self.grab.ready() {
                return;
            }
            let Some((x, y)) = self.point() else {
                return;
            };
            self.grab.edge_deadline = None;
            self.grab(qh, true);
            // The initiating click is already delivered on our surface.
            // Only forward keyboard shortcuts after inhibitor activation.
            if self.grab.requested && self.grab.inhibitor.is_none() {
                return;
            }
            if !self.buttons.insert(button) {
                return;
            }
            self.push(ViewerEvent::Pointer { x, y });
            if button == 1 {
                self.watch_viewer_press(conn, qh, serial);
            } else {
                self.cancel_viewer_press();
            }
        } else if !self.buttons.remove(&button) {
            return;
        } else if let Some((x, y)) = self.point() {
            self.push(ViewerEvent::Pointer { x, y });
        }
        if !pressed
            && button == 1
            && let Some(token) = self.take_outside_release()
        {
            self.finish_outside_drop(token);
            return;
        }
        self.push(ViewerEvent::Button { button, pressed });
        if !pressed && self.point().is_none() {
            self.outside_image(Instant::now());
        }
    }

    fn finish_outside_drop(&mut self, token: u32) {
        self.drop_chord_held |= !self.keys.is_empty();
        self.push(ViewerEvent::DropOutside { token });
        if self.grab.seamless.is_some() {
            self.grab.release();
            self.release_drop_keys();
        }
    }

    fn release_drop_keys(&mut self) {
        // ReleaseAll would also discard the drop from the outgoing batch.
        for keycode in std::mem::take(&mut self.keys) {
            self.push(ViewerEvent::Key {
                keycode,
                pressed: false,
            });
        }
        self.axes = Scroll::default();
    }

    fn scroll(&mut self) {
        let (mut detents, _) = self.axes.finish();
        // X11 dismisses the single-source notice on the first wheel press.
        // A Wayland frame can batch more steps after that press.
        if self.presented.is_some()
            && self.position.is_some()
            && let Some(first) = detents.iter_mut().find(|count| **count != 0)
            && self.menu.as_mut().is_some_and(DisplayMenu::dismiss_notice)
        {
            *first -= first.signum();
            self.axes = Scroll::default();
        }
        let steps = [4, 6]
            .into_iter()
            .zip(detents)
            .filter(|&(_, count)| count != 0)
            .map(|(base, count)| (base + u8::from(count > 0), count.abs()));
        if self.menu.as_ref().is_some_and(DisplayMenu::owns_pointer) {
            // Either axis can dismiss the chooser outside its panel. Keep
            // the entire frame local even if the first step closes it.
            if let Some((x, y)) = self.position {
                let (x, y) = (x.floor() as i16, y.floor() as i16);
                for (button, count) in steps {
                    for _ in 0..count {
                        self.menu_input(MenuInput::Press(button, x, y));
                    }
                }
            }
            return;
        }
        let Some((x, y)) = self
            .point()
            .filter(|_| self.pointer_enabled && self.grab.ready() && !self.menu_pointer())
        else {
            self.axes = Scroll::default();
            return;
        };
        for (button, count) in steps {
            self.push(ViewerEvent::Pointer { x, y });
            for _ in 0..count {
                self.push(ViewerEvent::Button {
                    button,
                    pressed: true,
                });
                self.push(ViewerEvent::Button {
                    button,
                    pressed: false,
                });
            }
        }
    }

    // XKB can bind Mod5/Mod3 to a virtual key even though the
    // physical AltGr or Level5 key changes the active level.
    fn level_shift(map: &NativeKeymap, code: u8) -> bool {
        use xkbcommon::xkb::keysyms::{KEY_ISO_Level3_Shift, KEY_ISO_Level5_Shift};
        map.symbols
            .get(usize::from(code - 8) * 4)
            .is_some_and(|s| [KEY_ISO_Level3_Shift, KEY_ISO_Level5_Shift].contains(s))
    }

    fn local_shortcut(&mut self, code: u8) -> bool {
        let Some(map) = &self.local_map else {
            return false;
        };
        let symbol = map.symbols.get(usize::from(code - 8) * 4);
        let is_r = symbol == Some(&xkbcommon::xkb::keysyms::KEY_r);
        if !is_r && symbol != Some(&self.escape) {
            return false;
        }
        let stride = map.modifiers.len() / 8;
        let held = |row: usize| {
            map.modifiers[row * stride..(row + 1) * stride]
                .iter()
                .any(|k| self.local_keys.contains(k))
        };
        if !held(6) {
            return false;
        }
        // As on X11, Mod3 and AltGr (Mod5) disqualify the Super+R
        // shortcuts but do not block the configured escape chords.
        if is_r && !held(2) && !held(3) && !held(5) && !held(7) {
            if self
                .local_keys
                .iter()
                .any(|&key| Self::level_shift(map, key))
            {
                return false;
            }
            if held(0) {
                if self.menu.is_some() {
                    return self.menu_input(MenuInput::Next);
                }
                if !self.toggle {
                    return false;
                }
                if self.cycle {
                    self.cycle_source();
                }
            } else if self.toggle {
                self.closing = true;
            } else {
                return false;
            }
            return true;
        }
        if !held(2) || symbol != Some(&self.escape) {
            return false;
        }
        match (held(0), held(3)) {
            (true, false) if self.cycle => self.cycle_source(),
            (false, true) if self.clipboard => {
                self.user_restricted_clipboard = true;
                // The first restriction removes files in both directions.
                // Stop local reads before the client takes this batch.
                self.disable_forward_drop();
                self.hide_menu();
                self.invalidate_events();
                self.release();
                self.push(ViewerEvent::NarrowClipboard);
            }
            (false, false) if self.grab.requested => {
                self.hide_menu();
                self.release_control(true);
            }
            _ => return false,
        }
        true
    }

    fn cancel_menu_repeat(&mut self) {
        if let Some(menu) = &mut self.menu {
            menu.cancel_repeat();
        }
    }

    fn repeat_info(&mut self, rate: i32, delay: i32) {
        self.cancel_menu_repeat();
        self.repeat_timing = crate::remote::wayland_canvas::repeat_timing(rate, delay);
    }

    /// Poll real key and focus edges first. Even after a delayed redraw,
    /// advance at most one local row and never synthesize a remote key.
    pub(super) fn repeat_menu_arrow(&mut self, now: Instant, closed: bool) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        let Some(key) = menu.held_arrow.as_mut() else {
            return;
        };
        if closed || self.closing || !self.focused || !self.admitted || self.presented.is_none() {
            menu.cancel_repeat();
        } else if now >= key.next {
            key.next = now + key.interval;
            let symbol = key.symbol;
            self.menu_input(MenuInput::Key(symbol, true));
        }
    }

    fn key(&mut self, code: u8, pressed: bool) {
        if let Some(menu) = &mut self.menu
            && (pressed || menu.held_arrow.as_ref().is_some_and(|key| key.code == code))
        {
            menu.cancel_repeat();
        }
        if !self.focused || code < 9 {
            return;
        }
        if !pressed {
            self.keys_on_enter.remove(&code);
            self.local_keys.remove(&code);
            self.drop_chord_held &= !self.local_keys.is_empty();
            if self.keys.remove(&code) {
                self.push(ViewerEvent::Key {
                    keycode: code,
                    pressed: false,
                });
            }
            return;
        }
        if !self.local_keys.insert(code)
            || !self.keys_on_enter.is_empty()
            || self.local_shortcut(code)
        {
            return;
        }
        if let Some(menu) = self.menu.as_mut().filter(|m| m.is_open()) {
            use xkbcommon::xkb::keysyms::{KEY_Down, KEY_Up};
            let symbol = self
                .local_map
                .as_ref()
                .and_then(|map| map.symbols.get(usize::from(code - 8) * 4))
                .copied()
                .unwrap_or_default();
            if [KEY_Up, KEY_Down].contains(&symbol)
                && let Some((delay, interval)) = self.repeat_timing
                && self
                    .local_map
                    .as_ref()
                    .is_some_and(|m| m.repeatable[usize::from(code)])
            {
                menu.held_arrow = Some(HeldArrow {
                    code,
                    symbol,
                    next: Instant::now() + delay,
                    interval,
                });
            }
            self.menu_input(MenuInput::Key(symbol, true));
            return;
        }
        if !self.admitted
            || self.presented.is_none()
            || !self.grab.ready()
            || !self
                .negotiated
                .as_ref()
                .is_some_and(|map| map.forwards_key(code))
        {
            return;
        }
        // local_keys already includes this press. A modifier withheld on
        // focus entry, frame loss, drop or by the negotiated keymap must
        // not turn Ctrl+C into a bare C. Ordinary keys can overlap safely.
        if self.local_keys.len() > self.keys.len() + 1 {
            let Some(map) = &self.local_map else {
                return;
            };
            if self.local_keys.difference(&self.keys).any(|&key| {
                key != code && (map.modifiers.contains(&key) || Self::level_shift(map, key))
            }) {
                return;
            }
        }
        if self.keys.is_empty() {
            self.drop_chord_held = false;
        }
        if self.buttons.is_empty() {
            // A fresh chord cannot inherit a previous outside release.
            self.cancel_viewer_press();
        }
        self.keys.insert(code);
        self.push(ViewerEvent::Key {
            keycode: code,
            pressed: true,
        });
    }

    pub(super) fn pending(&self) -> bool {
        // The menu's own deadline wakes us if it covers a stationary pointer.
        !self.events.is_empty() || (self.grab.sync_hover && !self.menu_pointer())
    }

    pub(super) fn events(&mut self, closed: bool) -> Vec<ViewerEvent> {
        if closed {
            self.events.clear();
            self.release_control(false);
            self.push(ViewerEvent::Close);
        } else if !self.menu_pointer()
            && std::mem::take(&mut self.grab.sync_hover)
            && self.admitted
            && self.pointer_enabled
            && self.grab.ready()
            && self.clean_hover_entry()
            && let Some((x, y)) = self.point()
        {
            // Map the current position only after dispatching any leave,
            // focus change or presentation invalidation in the same batch.
            self.push(ViewerEvent::Pointer { x, y });
        }
        self.poll_reverse_drop(closed);
        std::mem::take(&mut self.events)
    }

    pub(super) fn disconnected(&mut self) {
        self.cancel_menu_repeat();
        self.ungrab(false);
        self.failure = Some("Wayland desktop seat changed. Reconnect to use the current seat.");
    }
}

impl Dispatch<wl_seat::WlSeat, Device> for State {
    fn event(
        s: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &Device,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(d) = &mut s.desktop else {
            return;
        };
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let WEnum::Value(caps) = capabilities else {
                d.disconnected();
                return;
            };
            let keyboard = caps.contains(wl_seat::Capability::Keyboard);
            let pointer = caps.contains(wl_seat::Capability::Pointer);
            if d.device.is_some()
                && (keyboard != d.keyboard.is_some() || pointer != d.pointer.is_some())
            {
                d.disconnected();
                return;
            }
            if d.device.is_none() {
                d.device = Some(seat.clone());
                if keyboard {
                    d.keyboard = Some(seat.get_keyboard(qh, Device));
                }
                if pointer {
                    d.pointer = Some(seat.get_pointer(qh, Device));
                }
            }
        }
    }
}

impl Dispatch<kb::WlKeyboard, Device> for State {
    fn event(
        s: &mut Self,
        _: &kb::WlKeyboard,
        event: kb::Event,
        _: &Device,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(d) = &mut s.desktop else {
            return;
        };
        match event {
            kb::Event::Keymap {
                format: WEnum::Value(kb::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                d.cancel_menu_repeat();
                let Ok(map) = read_keymap(fd, size).and_then(|b| KeymapTable::native(&b)) else {
                    d.disconnected();
                    return;
                };
                if (d.grab.requested && !has_local_release(&map, d.escape))
                    || d.negotiated
                        .as_ref()
                        .is_some_and(|old| !map.table.still_covers(old))
                {
                    d.ungrab(false);
                    d.failure = Some(
                        "Wayland viewer keymap changed. Reconnect to renegotiate keyboard control.",
                    );
                    return;
                }
                d.local_map = Some(map);
            }
            kb::Event::Keymap { .. } => d.disconnected(),
            kb::Event::RepeatInfo { rate, delay } => d.repeat_info(rate, delay),
            kb::Event::Enter { surface, keys, .. } if d.surface.as_ref() == Some(&surface) => {
                d.cancel_menu_repeat();
                d.focused = true;
                d.background = None;
                d.keys_on_enter = keys
                    .chunks_exact(4)
                    .filter_map(|bytes| {
                        u32::from_ne_bytes(bytes.try_into().ok()?)
                            .checked_add(8)?
                            .try_into()
                            .ok()
                    })
                    .collect();
                d.grab(qh, false);
            }
            kb::Event::Leave { surface, .. } if d.surface.as_ref() == Some(&surface) => {
                d.keyboard_leave();
            }
            kb::Event::Key {
                key,
                state: WEnum::Value(edge),
                ..
            } => {
                if let Some(code) = key
                    .checked_add(8)
                    .and_then(|value| u8::try_from(value).ok())
                {
                    d.key(code, edge == kb::KeyState::Pressed);
                    s.closed |= d.closing;
                } else if edge == kb::KeyState::Pressed {
                    d.cancel_menu_repeat();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ptr::WlPointer, Device> for State {
    fn event(
        s: &mut Self,
        _: &ptr::WlPointer,
        event: ptr::Event,
        _: &Device,
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(d) = &mut s.desktop else {
            return;
        };
        match event {
            ptr::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
                ..
            } if d.surface.as_ref() == Some(&surface) => {
                d.pointer_serial = Some(serial);
                d.cursor_hidden = false;
                if d.grab.seamless.is_some() {
                    d.grab.paused = false;
                }
                d.motion(surface_x, surface_y, qh);
            }
            ptr::Event::Leave { surface, .. } if d.surface.as_ref() == Some(&surface) => {
                d.pointer_leave();
            }
            ptr::Event::Motion {
                surface_x,
                surface_y,
                ..
            } if d.position.is_some() => d.motion(surface_x, surface_y, qh),
            ptr::Event::Button {
                serial,
                button,
                state: WEnum::Value(edge),
                ..
            } => {
                let button = match button {
                    272 => 1,
                    273 => 3,
                    274 => 2,
                    275 => 8,
                    276 => 9,
                    _ => return,
                };
                d.button(button, edge == ptr::ButtonState::Pressed, qh, conn, serial);
            }
            ptr::Event::Frame => d.scroll(),
            event => d.axes.observe(event),
        }
    }
}

wayland_client::delegate_noop!(State: ignore Cursor);
wayland_client::delegate_noop!(State: ignore Activation);

impl Dispatch<ActivationToken, Device> for State {
    fn event(
        state: &mut Self,
        proxy: &ActivationToken,
        event: activation_token::Event,
        _: &Device,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let activation_token::Event::Done { token } = event
            && let Some(d) = state.desktop.as_mut()
            && d.pending_activation.as_ref() == Some(proxy)
        {
            d.pending_activation = None;
            proxy.destroy();
            if !d.focused
                && !d.closing
                && let (Some(manager), Some(surface)) = (&d.activation, &d.surface)
            {
                manager.activate(token, surface);
            }
        }
    }
}
wayland_client::delegate_noop!(State: ignore Cursors);
wayland_client::delegate_noop!(State: ignore InhibitManager);
wayland_client::delegate_noop!(State: ignore Constraints);

impl Dispatch<Inhibitor, Device> for State {
    fn event(
        s: &mut Self,
        proxy: &Inhibitor,
        event: inhibitor::Event,
        _: &Device,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(d) = s
            .desktop
            .as_mut()
            .filter(|d| d.grab.inhibitor.as_ref() == Some(proxy))
        else {
            return;
        };
        match event {
            inhibitor::Event::Active => d.shortcuts_active(),
            inhibitor::Event::Inactive => d.ungrab(false),
            _ => {}
        }
    }
}

impl Dispatch<Confined, Device> for State {
    fn event(
        s: &mut Self,
        proxy: &Confined,
        event: confinement::Event,
        _: &Device,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(d) = s
            .desktop
            .as_mut()
            .filter(|d| d.grab.confinement.as_ref() == Some(proxy))
        else {
            return;
        };
        match event {
            confinement::Event::Confined => d.grab.confined = true,
            confinement::Event::Unconfined => d.ungrab(false),
            _ => {}
        }
    }
}

impl WaylandViewer {
    pub(in crate::remote) fn input_waiting_after_ack(&self, acknowledged: bool) -> bool {
        self.state.input_waiting_after_ack(acknowledged)
    }

    pub(in crate::remote) fn observe_follow_redraw(
        &self,
        follow: &mut crate::remote::follow_source_size::FollowSourceSize,
        last: crate::remote::wayland_keyboard_wire::DrawnScope,
    ) {
        let Some(mapping) = self.state.desktop.as_ref().and_then(|d| d.presented) else {
            return;
        };
        let scope = (mapping.source_epoch, mapping.geometry_epoch);
        if scope == (last.source_epoch, last.geometry_epoch)
            && mapping.sequence == last.frame_sequence
            && mapping.generation == self.state.generation
            && mapping.viewport == self.viewport()
        {
            follow.redrawn(mapping.viewport, scope, mapping.source);
        }
    }

    /// A separate local invocation has no input serial. Ask the compositor
    /// for attention and let its normal focus policy decide what to do.
    pub(in crate::remote) fn request_activation(&mut self) {
        let Some(d) = self.state.desktop.as_mut() else {
            return;
        };
        if !d.focused
            && !d.closing
            && d.pending_activation.is_none()
            && let (Some(manager), Some(surface)) = (&d.activation, &d.surface)
        {
            let token = manager.get_activation_token(&self.queue.handle(), Device);
            token.set_surface(surface);
            token.set_app_id("jwm-remote-desktop".into());
            token.commit();
            d.pending_activation = Some(token);
        }
    }

    pub(in crate::remote) fn prepare_desktop(
        &mut self,
        options: &ClientOptions,
    ) -> RemoteResult<()> {
        let deadline = Instant::now() + super::TIMEOUT;
        self.keyboard_fence(deadline)?;
        let keyboard = &self.state.keyboard;
        let [(name, version)] = keyboard.seats[..] else {
            return Err("Wayland desktop viewer requires one local seat".into());
        };
        if keyboard.ambiguous || version < 5 {
            return Err("Wayland desktop viewer requires an unambiguous wl_seat v5+".into());
        }
        let qh = self.queue.handle();
        let viewporter = self
            .state
            .desktop_globals
            .viewporter
            .filter(|_| options.scaling != crate::remote::ScalingPolicy::Cpu)
            .map(|name| self.registry.bind(name, 1, &qh, ()));
        let mut d = Desktop {
            viewporter,
            menu_scale: self.watch_menu_scale(),
            identity: self.base_title.clone(),
            passive: options.can_keep_window(),
            resizes_source: options.resize_source.is_some() || options.follow_source_size,
            surface: Some(self.role.surface.clone()),
            activation: self
                .state
                .desktop_globals
                .activation
                .map(|id| self.registry.bind(id, 1, &qh, ())),
            escape: escape_keysym_from_name(&options.escape_key)?,
            escape_name: options.escape_key.clone(),
            ..Default::default()
        };
        if options.grab_input {
            let inhibit = self
                .state
                .desktop_globals
                .inhibit
                .ok_or("Wayland input grab requires keyboard shortcut inhibition")?;
            d.grab.inhibit = Some(self.registry.bind(inhibit, 1, &qh, ()));
            if options.seamless_input.is_none() {
                let constraints = self
                    .state
                    .desktop_globals
                    .constraints
                    .ok_or("Wayland input grab requires pointer confinement")?;
                d.grab.constraints = Some(self.registry.bind(constraints, 1, &qh, ()));
            }
        }
        self.role.toplevel.set_app_id("jwm-remote-desktop".into());
        self.state.desktop = Some(Box::new(d));
        let _seat: wl_seat::WlSeat = self.registry.bind(name, version.min(8), &qh, Device);
        // The capabilities callback creates devices. Fence their initial
        // events separately so the offer describes the actual viewer seat.
        self.keyboard_fence(deadline)?;
        self.keyboard_fence(deadline)?;
        let d = self.desktop()?;
        if d.device.is_none() || (d.keyboard.is_some() && d.local_map.is_none()) {
            return Err("missing Wayland desktop seat or keymap".into());
        }
        if options.grab_input
            && !d
                .local_map
                .as_ref()
                .is_some_and(|map| has_local_release(map, d.escape))
        {
            return Err(format!(
                "--grab-input requires local Ctrl and Super modifiers and an unmodified {} key. Select another with --escape-key",
                options.escape_key
            ).into());
        }
        if !options.view_only
            && let (Some(name), Some(pointer)) = (self.state.desktop_globals.cursors, &d.pointer)
        {
            let manager: Cursors = self.registry.bind(name, 1, &qh, ());
            let cursor = manager.get_pointer(pointer, &qh, ());
            manager.destroy();
            self.state.desktop.as_mut().unwrap().cursor = Some(cursor);
        }
        Ok(())
    }

    fn desktop(&self) -> RemoteResult<&Desktop> {
        self.state
            .desktop
            .as_deref()
            .ok_or_else(|| "Wayland desktop is unavailable".into())
    }

    pub(in crate::remote) fn desktop_keymap(&self) -> RemoteResult<KeymapTable> {
        Ok(self
            .desktop()?
            .local_map
            .as_ref()
            .map_or_else(KeymapTable::empty, |map| map.table.clone()))
    }

    pub(in crate::remote) fn desktop_clipboard(
        &self,
        display: Option<&str>,
    ) -> RemoteResult<crate::backend::clipboard_x11::ClipboardTarget> {
        self.desktop()?;
        clipboard_target(display, &self.conn)
    }

    pub(in crate::remote) fn admit_desktop(
        &mut self,
        pointer: bool,
        keyboard: bool,
        keymap: &KeymapTable,
        grab: bool,
        seamless: Option<SeamlessInput>,
    ) -> RemoteResult<()> {
        self.keyboard_fence(Instant::now() + super::TIMEOUT)?;
        let d = self
            .state
            .desktop
            .as_mut()
            .ok_or("Wayland desktop is unavailable")?;
        if d.admitted
            || (d.passive && (keyboard || pointer || grab || seamless.is_some()))
            || (pointer && d.pointer.is_none())
            || (grab
                && !d
                    .local_map
                    .as_ref()
                    .is_some_and(|map| has_local_release(map, d.escape)))
            || (keyboard
                && !d
                    .local_map
                    .as_ref()
                    .is_some_and(|map| map.table.still_covers(keymap)))
        {
            return Err("Wayland seat cannot provide the negotiated control".into());
        }
        d.admitted = true;
        d.reconnecting = false;
        d.negotiated = keyboard.then(|| keymap.clone());
        d.pointer_enabled = pointer;
        d.grab.requested = grab && (pointer || keyboard);
        d.grab.seamless = seamless;
        d.grab(&self.queue.handle(), false);
        self.desktop_title();
        Ok(())
    }

    pub(in crate::remote) fn desktop_grab(&self) -> Option<bool> {
        let d = self.state.desktop.as_ref()?;
        d.grab.requested.then(|| d.grab.ready())
    }

    pub(in crate::remote) fn desktop_release(
        &mut self,
        events: &mut Vec<ViewerEvent>,
    ) -> RemoteResult<()> {
        let d = self
            .state
            .desktop
            .as_mut()
            .filter(|d| d.grab.requested)
            .ok_or("managed release requires an active desktop grab")?;
        d.release_control(true);
        events.extend(d.events(false));
        self.desktop_title();
        self.prepare_wait()
    }

    pub(in crate::remote) fn desktop_user_released(&self) -> bool {
        self.state
            .desktop
            .as_ref()
            .is_some_and(|d| d.grab.user_released)
    }

    pub(in crate::remote) fn desktop_cycle(&mut self, enabled: bool) {
        if let Some(d) = &mut self.state.desktop {
            d.cycle = enabled;
        }
    }

    pub(in crate::remote) fn desktop_toggle_shortcut(&mut self) -> RemoteResult<()> {
        let d = self
            .state
            .desktop
            .as_mut()
            .ok_or("--toggle requires a desktop viewer")?;
        d.toggle = true;
        Ok(())
    }

    pub(in crate::remote) fn desktop_clipboard_scope(
        &mut self,
        enabled: bool,
        policy: String,
        notice: Option<&'static str>,
    ) {
        if let Some(d) = &mut self.state.desktop {
            d.set_clipboard_scope(enabled, policy, notice);
            d.clipboard_title_dirty = true;
        }
    }

    pub(in crate::remote) fn desktop_clipboard_policy(&mut self, policy: String) {
        if let Some(d) = &mut self.state.desktop {
            d.clipboard_status = policy;
            d.clipboard_title_dirty = true;
        }
    }

    pub(in crate::remote) fn desktop_clipboard_activity(&mut self, activity: Option<String>) {
        if let Some(d) = &mut self.state.desktop {
            d.clipboard_activity = activity.filter(|_| d.clipboard);
            d.clipboard_title_dirty = true;
        }
    }

    pub(super) fn desktop_title(&mut self) {
        let Some(d) = &mut self.state.desktop else {
            return;
        };
        d.grab(&self.queue.handle(), false);
        d.update_cursor();
        self.publish_desktop_title();
    }

    pub(super) fn publish_desktop_title(&mut self) {
        if let Some(title) = self.state.changed_desktop_title(&self.base_title) {
            self.role.toplevel.set_title(title);
        }
    }
}

impl State {
    pub(super) fn changed_desktop_title(&mut self, label: &str) -> Option<String> {
        let d = self.desktop.as_mut()?;
        d.clipboard_title_dirty = false;
        let switching = self.source_change.is_some();
        let control = match (d.pointer_enabled, d.negotiated.is_some()) {
            (true, true) => "Control",
            (true, false) => "Pointer only · Keyboard disabled",
            (false, true) => "Keyboard only",
            (false, false) => "View only",
        };
        let mut title = d.identity.clone();
        if switching {
            if label.trim().is_empty() {
                title.push_str(" · Switching source");
            } else {
                title.push_str(" · Switching to ");
                title.push_str(label);
            }
        } else if !label.is_empty() && label != d.identity {
            title.push_str(" · ");
            title.push_str(label);
        }
        title.push_str(" — ");
        title.push_str(control);
        if d.reconnecting {
            title.push_str(" · Disconnected · Reconnecting");
        } else if switching || d.presented.is_none() {
            title.push_str(" · Waiting for frame");
        } else if d.grab.requested {
            if d.grab.ready() {
                title.push_str(" · Grabbed · Release with Ctrl+Super+");
                title.push_str(&d.escape_name);
                if d.grab.seamless.is_some() {
                    title.push_str(" or leave the image");
                }
            } else if d.grab.seamless == Some(SeamlessInput::Hover) {
                title.push_str(if d.grab.paused {
                    " · Leave and re-enter to control"
                } else {
                    " · Enter image to control"
                });
            } else {
                title.push_str(" · Click to control");
            }
        } else if d.pointer_enabled || d.negotiated.is_some() {
            title.push_str(" · Input while focused");
        }
        if !d.clipboard_status.is_empty() {
            title.push_str(" · Clipboard ");
            title.push_str(&d.clipboard_status);
        }
        if d.file_drop.is_some() {
            title.push_str(" · Drag files to host");
        }
        if d.reverse_drop.is_some() {
            title.push_str(" · Drag files out");
        }
        if let Some(activity) = &d.clipboard_activity {
            title.push_str(" · ");
            title.push_str(activity);
        }
        if d.title.as_ref() == Some(&title) {
            return None;
        }
        d.title = Some(title.clone());
        Some(title)
    }
}

impl WaylandViewer {
    pub(super) fn cleanup_desktop(&mut self) -> bool {
        if let Some(d) = &mut self.state.desktop {
            d.begin_cleanup();
            return true;
        }
        false
    }

    pub(in crate::remote) fn reconnect_allowed_after_cleanup(
        &mut self,
        transport_lost: bool,
    ) -> RemoteResult<bool> {
        if !self
            .state
            .desktop
            .as_deref()
            .is_some_and(|d| d.retry_allowed(transport_lost, false))
        {
            return Ok(false);
        }
        // Drain bounded, nonblocking batches of local intent after the
        // workers stop. No keyboard, pointer or drag can be readmitted.
        let mut backlog = true;
        for _ in 0..8 {
            backlog = self.pump()?;
            if self.state.closed || self.state.source_change.is_some() {
                return Ok(false);
            }
            if !backlog {
                break;
            }
        }
        Ok(self.desktop()?.retry_allowed(transport_lost, backlog))
    }

    /// An unfocused surface may receive no presentation feedback until it
    /// becomes visible again. Require a responsive compositor on this very
    /// connection before extending any local deadline. We retain at most the
    /// same two feedback objects and never change the SHM release rules.
    pub(in crate::remote) fn background_wait(&mut self) -> RemoteResult<bool> {
        // The normal event loop flushes the sync request and dispatches
        // its reply. Keep sending heartbeats and processing host revocation
        // while the compositor is busy.
        self.state.poll_background_wait(Instant::now(), || {
            self.conn
                .display()
                .sync(&self.queue.handle(), BackgroundSync)
        })
    }

    pub(in crate::remote) fn freeze_disconnected_window(&mut self) -> RemoteResult<()> {
        if !self.desktop()?.may_retain() {
            return Err("only a passive desktop window can be retained".into());
        }
        // Keep the compositor's last committed picture on the same role.
        // No decoded frame, menu action or ACK crosses the stream boundary.
        self.state.invalidate_viewport();
        self.retire_stream()?;
        self.state.desktop.as_mut().unwrap().freeze();
        self.desktop_title();
        self.prepare_wait()
    }

    pub(in crate::remote) fn poll_disconnected_window(&mut self) -> RemoteResult<bool> {
        self.pump()?;
        self.prepare_wait()?;
        let d = self.desktop()?;
        Ok(!self.state.closed && d.reconnecting && d.may_retain())
    }

    pub(in crate::remote) fn resume_disconnected_window(
        &mut self,
        source: String,
    ) -> RemoteResult<bool> {
        if !self.poll_disconnected_window()? {
            return Ok(false);
        }
        // A local configure during backoff changed the logical viewport.
        // It must never cause an upload of the previous stream's last frame.
        self.state.viewport_redraw = None;
        self.set_source_label(source);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_desktop_title_keeps_the_target_pending_until_presentation() {
        let mut s = State::new(640, 360);
        let label = WaylandViewer::clean_source_label("DP-2\n\0");
        assert_eq!(label, "DP-2");
        assert_eq!(
            WaylandViewer::clean_source_label(&"x".repeat(300)).len(),
            256
        );
        s.source_change = Some(super::super::SourceChange {
            started: Instant::now(),
            accepted: false,
        });
        assert!(s.changed_desktop_title(&label).is_none());
        s.desktop = Some(Box::new(Desktop {
            identity: "Office".into(),
            pointer_enabled: true,
            clipboard_status: "off".into(),
            ..Default::default()
        }));
        let switching = s.changed_desktop_title(&label).unwrap();
        assert!(switching.starts_with("Office · Switching to DP-2"));
        assert!(
            switching
                .ends_with("Pointer only · Keyboard disabled · Waiting for frame · Clipboard off")
        );
        s.source_change.as_mut().unwrap().accepted = true;
        assert!(s.changed_desktop_title(&label).is_none());
        s.desktop.as_mut().unwrap().presented(presented());
        assert!(s.changed_desktop_title(&label).is_none());
        s.source_change = None;
        let shown = s.changed_desktop_title(&label).unwrap();
        assert!(shown.starts_with("Office · DP-2 — Pointer only · Keyboard disabled"));
        assert!(!shown.contains("Switching") && !shown.contains("Waiting for frame"));
        assert!(s.changed_desktop_title(&label).is_none());
    }

    #[test]
    fn native_desktop_titles_keep_clipboard_scope_alongside_host_restrictions() {
        use crate::remote::clipboard_policy::{label, viewer_notice};
        let mut desktop = Desktop::default();
        let request = (7, 3);
        let grant = (1, 2);
        desktop.set_clipboard_scope(true, label(grant.0, grant.1), viewer_notice(request, grant));
        assert_eq!(
            desktop.clipboard_status,
            "text, from host · host allows desktop to viewer only"
        );
        desktop.clipboard_activity = Some("receiving text".into());
        desktop.set_clipboard_scope(false, label(0, 0), viewer_notice(request, (0, 0)));
        assert_eq!(
            desktop.clipboard_status,
            "off · check desktop clipboard permissions"
        );
        assert!(!desktop.clipboard && desktop.clipboard_activity.is_none());
        desktop.set_clipboard_scope(false, label(0, 0), None);
        assert_eq!(desktop.clipboard_status, "off");
    }

    fn presented() -> Mapping {
        Mapping {
            sequence: 1,
            source_epoch: 1,
            geometry_epoch: 1,
            generation: 1,
            viewport: (160, 120),
            buffer_scale: 2,
            encoded: (160, 90),
            source: (640, 360),
        }
    }

    fn pending(token: u64, generation: u64) -> super::super::Pending {
        super::super::Pending {
            upscaled: false,
            token,
            sequence: 1,
            source_epoch: 1,
            geometry_epoch: 1,
            generation,
            mapping: Mapping {
                generation,
                ..presented()
            },
            acknowledge: true,
            presented: false,
            started: Instant::now(),
        }
    }

    #[test]
    fn native_desktop_yields_one_frame_only_for_input_waiting_after_ack() {
        let mut state = State::new(160, 120);
        assert!(!state.input_waiting_after_ack(true));
        state.desktop = Some(Box::new(entering_hover()));
        assert!(!state.input_waiting_after_ack(true));
        let key = ViewerEvent::Key {
            keycode: 38,
            pressed: true,
        };
        let d = state.desktop.as_mut().unwrap();
        d.shortcuts_active();
        d.push(key);
        state.scope = Some((1, 1));
        state.pending = Some(pending(7, state.generation));
        assert!(state.finish_feedback(7, true).is_ok());
        assert_eq!(std::mem::take(&mut state.completed), [1]);
        assert!(state.input_waiting_after_ack(true));
        let d = state.desktop.as_mut().unwrap();
        assert_eq!(d.events(false), [key]);
        // Continuous motion on the next pass must not starve the frame.
        d.push(ViewerEvent::Pointer { x: 80, y: 60 });
        assert!(!state.input_waiting_after_ack(false));
    }

    #[test]
    fn native_desktop_recovery_ignores_old_feedback_even_with_reused_frame_ids() {
        for was_visible in [true, false] {
            let mut state = State::new(160, 120);
            state.desktop = Some(Box::new(Desktop {
                passive: true,
                ..Default::default()
            }));
            state.scope = Some((1, 1));
            state.pending = Some(pending(7, state.generation));
            state.resize_viewport();
            state.retire_presentation().unwrap();
            assert!(state.viewport_redraw.is_none() && state.scope.is_none());
            assert_eq!(state.obsolete_feedback.len(), 1);
            state.scope = Some((1, 1));
            state.pending = Some(pending(8, state.generation));
            assert!(state.finish_feedback(7, was_visible).is_ok());
            assert!(state.completed.is_empty());
            assert!(state.desktop.as_ref().unwrap().presented.is_none());
            assert!(!state.pending.as_ref().unwrap().presented);
            assert!(state.finish_feedback(8, true).is_ok());
            assert_eq!(state.completed, [1]);
            state.retire_presentation().unwrap();
            assert!(state.completed.is_empty() && state.obsolete_feedback.is_empty());
        }
    }

    #[test]
    fn native_desktop_recovery_never_replays_a_selection_or_reopens_a_closed_window() {
        let mut d = Desktop {
            passive: true,
            cycle: true,
            choice: Some(SourceId(2)),
            events: vec![ViewerEvent::CycleSource],
            ..Default::default()
        };
        assert!(d.may_retain());
        d.freeze();
        assert!(d.reconnecting && d.may_retain());
        assert!(!d.pending() && !d.cycle && d.choice.is_none());
        d.admitted = true;
        assert!(!d.may_retain());
        d.admitted = false;
        d.clipboard = true;
        assert!(!d.may_retain());
        d.clipboard = false;
        d.closing = true;
        assert!(!d.may_retain());
        assert!(!Desktop::default().may_retain());
    }

    #[test]
    fn desktop_transport_retry_never_retains_control_or_replays_local_input() {
        let interactive = || Desktop {
            admitted: true,
            pointer_enabled: true,
            negotiated: Some(KeymapTable::empty()),
            clipboard: true,
            presented: Some(presented()),
            grab: Grab {
                requested: true,
                seamless: Some(SeamlessInput::Click),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut d = interactive();
        assert!(!d.retry_allowed(true, false));
        d.begin_cleanup();
        assert!(d.retry_allowed(true, false));
        assert!(!d.may_retain());
        assert!(!d.pointer_enabled && d.negotiated.is_none() && d.presented.is_none());
        assert!(!d.retry_allowed(false, false), "decoder fallback");
        assert!(!d.retry_allowed(true, true), "unread local intent");
        for event in [ViewerEvent::Close, ViewerEvent::NarrowClipboard] {
            d.events = vec![event];
            assert!(!d.retry_allowed(true, false));
        }
        for block in 0..8 {
            let mut d = interactive();
            match block {
                0 => d.grab.active = true,
                1 => d.grab.confined = true,
                2 => d.resizes_source = true,
                3 => d.keys.extend([38]),
                4 => d.buttons.extend([1]),
                5 => d.closing = true,
                6 => d.grab.user_released = true,
                _ => d.disconnected(),
            }
            d.begin_cleanup();
            assert!(!d.retry_allowed(true, false), "case {block}");
            assert!(!d.grab.active && !d.grab.confined);
        }
    }

    #[test]
    fn native_desktop_uses_the_presented_content_and_releases_on_resize() {
        let mut d = Desktop {
            position: Some((80., 60.)),
            pointer_enabled: true,
            ..Default::default()
        };
        assert_eq!(d.point(), None);
        d.presented(presented());
        assert_eq!(d.point(), Some((320, 180)));
        for y in [0., 14.9, 105., f64::NAN] {
            d.position = Some((32., y));
            assert_eq!(d.point(), None);
        }
        d.buttons.insert(1);
        d.presented(Mapping {
            sequence: 2,
            ..presented()
        });
        assert!(!d.pending());
        d.presented(Mapping {
            generation: 2,
            ..presented()
        });
        assert!(matches!(
            d.events(false).as_slice(),
            [ViewerEvent::ReleaseAll]
        ));
        assert!(d.buttons.is_empty());
        // The down already crossed the wire and the up is still queued.
        d.push(ViewerEvent::Key {
            keycode: 38,
            pressed: false,
        });
        d.invalidate();
        assert!(matches!(
            d.events(false).as_slice(),
            [ViewerEvent::ReleaseAll]
        ));
    }

    fn hidden(start: Instant) -> State {
        let mut state = State::new(160, 120);
        state.desktop = Some(Box::new(Desktop {
            admitted: true,
            shown: true,
            ..Default::default()
        }));
        state.pending = Some(super::super::Pending {
            started: start,
            ..pending(7, state.generation)
        });
        state
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn background_sync_dispatch_ignores_a_reply_from_the_previous_window() {
        use crate::backend::wayland::state::JwmClientState;
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        use std::{os::unix::net::UnixStream, sync::Arc};

        let mut server = Server::new();
        let (stream, peer) = UnixStream::pair().unwrap();
        server
            .display
            .handle()
            .insert_client(peer, Arc::new(JwmClientState::default()))
            .unwrap();
        let conn = Connection::from_socket(stream).unwrap();
        let mut queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let sync = || conn.display().sync(&qh, BackgroundSync);
        let start = Instant::now() - Duration::from_millis(100);
        let due = start + super::super::TIMEOUT - Duration::from_secs(1);
        let mut state = hidden(start);
        assert!(!state.poll_background_wait(due, sync).unwrap());
        conn.flush().unwrap();
        server.roundtrip();
        // Replace the window while the old reply is queued on the same
        // connection. Only the new callback may refresh this interval.
        state.desktop.as_mut().unwrap().detach_surface();
        state = hidden(start);
        assert!(!state.poll_background_wait(due, sync).unwrap());
        state.pump(&conn, &mut queue).unwrap();
        assert_eq!(state.pending.as_ref().unwrap().started, start);
        assert!(
            state
                .desktop
                .as_ref()
                .unwrap()
                .background_deadline()
                .is_some()
        );
        server.roundtrip();
        state.pump(&conn, &mut queue).unwrap();
        assert!(state.pending.as_ref().unwrap().started > start);
        assert!(
            state
                .desktop
                .as_ref()
                .unwrap()
                .background_deadline()
                .is_none()
        );
        assert!(state.completed.is_empty());
    }

    #[test]
    fn background_sync_keeps_polling_during_a_slow_reply_without_acknowledging() {
        let (stream, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(stream).unwrap();
        let queue = conn.new_event_queue::<State>();
        let sync = || conn.display().sync(&queue.handle(), BackgroundSync);
        let start = Instant::now();
        let mut state = hidden(start);
        let deadline = start + super::super::TIMEOUT;
        let due = deadline - Duration::from_secs(1);
        let probe = sync();
        assert!(!state.poll_background_wait(due, || probe.clone()).unwrap());
        // A slow dispatch must leave the event loop free for heartbeats,
        // focus changes, revocation and close. Never queue a second sync.
        let reply = due + Duration::from_millis(850);
        assert!(
            !state
                .poll_background_wait(reply, || panic!("duplicate probe"))
                .unwrap()
        );
        assert_eq!(state.feedback_deadline().map(|(at, _)| at), Some(deadline));
        state.confirm_background_sync(&sync(), reply);
        assert_eq!(state.pending.as_ref().unwrap().started, start);
        state.confirm_background_sync(&probe, reply);
        assert_eq!(state.pending.as_ref().unwrap().started, reply);
        assert!(
            state
                .desktop
                .as_ref()
                .unwrap()
                .background_deadline()
                .is_none()
        );
        assert!(state.poll_background_wait(deadline, || panic!()).unwrap());
        assert!(state.completed.is_empty() && !state.pending.as_ref().unwrap().presented);
        assert!(state.desktop.as_ref().unwrap().presented.is_none());
        state.confirm_background_sync(&probe, deadline);
        assert_eq!(state.pending.as_ref().unwrap().started, reply);
    }

    #[test]
    fn background_sync_cannot_rescue_late_feedback_or_cross_a_focus_change() {
        let (stream, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(stream).unwrap();
        let queue = conn.new_event_queue::<State>();
        let probe = conn.display().sync(&queue.handle(), BackgroundSync);
        let start = Instant::now();
        let deadline = start + super::super::TIMEOUT;
        let mut state = hidden(start + Duration::from_secs(2));
        state
            .obsolete_feedback
            .push(super::super::ObsoleteFeedback {
                token: 6,
                started: start,
            });
        let due = deadline - Duration::from_secs(1);
        assert!(!state.poll_background_wait(due, || probe.clone()).unwrap());
        state.confirm_background_sync(&probe, deadline);
        assert_eq!(state.obsolete_feedback[0].started, start);
        let error = state
            .poll_background_wait(deadline, || panic!())
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<super::super::PresentationTimeout>(),
            Some(super::super::PresentationTimeout::Obsolete)
        ));
        // A redraw or a discarded obsolete commit must not move the
        // deadline of an outstanding sync that depended on it.
        state.obsolete_feedback.clear();
        state.pending = None;
        state.viewport_redraw = Some(super::super::ViewportRedraw::AlreadyAcked);
        assert_eq!(state.feedback_deadline().unwrap().0, deadline);
        assert!(state.poll_background_wait(deadline, || panic!()).is_err());
        let mut state = hidden(start);
        assert!(!state.poll_background_wait(due, || probe.clone()).unwrap());
        state.desktop.as_mut().unwrap().focused = true;
        state.confirm_background_sync(&probe, due);
        assert_eq!(state.pending.as_ref().unwrap().started, start);
        assert!(!state.poll_background_wait(deadline, || panic!()).unwrap());
        state.desktop.as_mut().unwrap().detach_surface();
        assert!(
            state
                .desktop
                .as_ref()
                .unwrap()
                .background_deadline()
                .is_none()
        );
    }

    #[test]
    fn presentation_wait_spans_inactive_discards_and_stops_on_presentation_or_source_change() {
        let start = Instant::now();
        let mut d = Desktop {
            admitted: true,
            ..Default::default()
        };
        assert!(!d.inactive(), "the first frame cannot wait");
        d.presented(presented());
        assert!(d.inactive());
        for i in 0..8 {
            let commit = start + Duration::from_secs(i);
            let discarded = commit + Duration::from_millis(100);
            assert!(d.retry_discarded(commit, discarded, false));
            d.invalidate();
            assert!(d.retry_pending(discarded));
            let retry = discarded + Duration::from_millis(500);
            d.expire_delays(retry - Duration::from_millis(1));
            assert_eq!(d.event_deadline(), Some(retry));
            assert!(d.background_deadline().is_none());
            d.expire_delays(retry);
            assert!(!d.retry_pending(retry));
            assert!(d.event_deadline().is_none());
            assert_eq!(d.background.as_ref().unwrap().since, start);
            assert!(d.presented.is_none());
        }
        d.presented(presented());
        assert!(d.background.is_none());
        assert!(d.retry_discarded(start, start, false));
        d.detach_surface();
        assert!(d.background.is_none() && !d.inactive());
        d.presented(presented());
        assert!(d.retry_discarded(start, start, false));
        d.freeze();
        assert!(d.background.is_none() && !d.inactive());
    }

    #[test]
    fn presentation_wait_excludes_active_input_and_resize_requests() {
        let mut d = Desktop {
            admitted: true,
            ..Default::default()
        };
        d.presented(presented());
        d.focused = true;
        assert!(!d.inactive());
        d.focused = false;
        d.buttons.insert(1);
        assert!(!d.inactive());
        d.buttons.clear();
        d.keys.insert(38);
        assert!(!d.inactive());
        d.keys.clear();
        d.grab.active = true;
        assert!(!d.inactive());
        d.grab.active = false;
        d.grab.confined = true;
        assert!(!d.inactive());
        d.grab.confined = false;
        assert!(d.inactive());
        d.resizes_source = true;
        assert!(!d.inactive());
    }

    #[test]
    fn native_desktop_close_always_releases_control_and_discards_queued_input() {
        let mut d = Desktop {
            pointer_enabled: true,
            ..Default::default()
        };
        d.push(ViewerEvent::Pointer { x: 30, y: 40 });
        assert_eq!(
            d.events(true),
            [ViewerEvent::ReleaseAll, ViewerEvent::Close]
        );
        assert_eq!(Desktop::default().events(true), [ViewerEvent::Close]);
        for _ in 0..3 {
            assert!(d.retry_discarded(Instant::now(), Instant::now(), false));
        }
        assert!(!d.retry_discarded(Instant::now(), Instant::now(), false));
        d.presented(presented());
        assert!(d.retry_discarded(Instant::now(), Instant::now(), false));
    }

    #[test]
    fn native_desktop_full_queue_releases_before_local_control() {
        let full = || {
            let mut d = entering_hover();
            d.buttons.insert(1);
            for index in 0..MAX_EVENTS {
                d.push(ViewerEvent::Button {
                    button: 5,
                    pressed: index % 2 == 0,
                });
            }
            assert!(d.check().is_ok());
            d
        };
        for action in [
            Desktop::keyboard_leave,
            Desktop::invalidate,
            Desktop::discard_picture,
        ] {
            let mut d = full();
            action(&mut d);
            assert!(d.check().is_ok());
            assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        }
        let mut d = full();
        d.cycle_source();
        assert!(d.check().is_ok());
        assert_eq!(
            d.events(false),
            [ViewerEvent::ReleaseAll, ViewerEvent::CycleSource]
        );
        let mut d = full();
        assert_eq!(
            d.events(true),
            [ViewerEvent::ReleaseAll, ViewerEvent::Close]
        );
        assert!(d.check().is_ok());

        // Exceeding the limit remains terminal even if a local action follows.
        let mut d = full();
        d.push(ViewerEvent::Pointer { x: 1, y: 2 });
        d.cycle_source();
        assert!(d.check().is_err());
    }

    #[test]
    fn native_desktop_focus_loss_fences_balanced_input_before_and_after_poll() {
        for polled in [false, true] {
            let mut d = entering_hover();
            d.shortcuts_active();
            d.axes.observe(ptr::Event::AxisValue120 {
                axis: WEnum::Value(ptr::Axis::VerticalScroll),
                value120: 120,
            });
            d.scroll();
            if polled {
                assert_eq!(d.events(false).len(), 3);
            }
            d.keyboard_leave();
            assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
            assert!(!d.focused && !d.grab.ready() && d.grab.paused);
        }

        // The down reached the peer and its up is still local.
        let mut d = Desktop {
            admitted: true,
            focused: true,
            negotiated: Some(KeymapTable::empty()),
            keys: HashSet::from([38]),
            ..Default::default()
        };
        d.key(38, false);
        d.keyboard_leave();
        assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        let mut passive = Desktop::default();
        passive.keyboard_leave();
        assert!(!passive.pending());
    }

    #[test]
    fn native_desktop_managed_release_fences_an_up_taken_by_poll() {
        let mut d = entering_hover();
        d.shortcuts_active();
        d.negotiated = Some(KeymapTable::empty());
        d.keys.insert(38);
        d.key(38, false);
        assert_eq!(
            d.events(false),
            [ViewerEvent::Key {
                keycode: 38,
                pressed: false
            }]
        );
        // The client discards the polled events on a managed release.
        d.release_control(true);
        assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        assert!(d.grab.user_released && d.grab.paused);
    }

    #[test]
    fn native_desktop_scroll_does_not_carry_from_the_margin_or_an_unready_grab() {
        let mut d = Desktop {
            pointer_enabled: true,
            position: Some((-1., 60.)),
            presented: Some(presented()),
            ..Default::default()
        };
        let half = |d: &mut Desktop| {
            d.axes.observe(ptr::Event::AxisValue120 {
                axis: WEnum::Value(ptr::Axis::VerticalScroll),
                value120: 60,
            });
            d.scroll();
        };
        half(&mut d);
        d.position = Some((80., 60.));
        half(&mut d);
        assert!(!d.pending());
        d.release();
        d.grab.requested = true;
        half(&mut d);
        d.grab.active = true;
        half(&mut d);
        assert!(!d.pending());
        half(&mut d);
        assert!(d.pending());
    }

    #[test]
    fn native_desktop_single_source_notice_consumes_one_wheel_step() {
        let mut catalog = crate::remote::display_menu::tests::catalog();
        catalog.entries.truncate(1);
        let size = (640, 360);
        let mut d = Desktop {
            pointer_enabled: true,
            position: Some((320., 12.)),
            presented: Some(Mapping {
                viewport: size,
                ..presented()
            }),
            menu: Some(DisplayMenu::new(&catalog, size)),
            ..Default::default()
        };
        let wheel = |d: &mut Desktop, axis, value120| {
            d.axes.observe(ptr::Event::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            });
            d.scroll();
        };
        assert!(d.menu_input(MenuInput::Next));
        assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        wheel(&mut d, ptr::Axis::VerticalScroll, 60);
        assert!(d.menu.as_ref().unwrap().hide_at.is_some());
        wheel(&mut d, ptr::Axis::VerticalScroll, 60);
        assert!(!d.pending());
        assert!(d.menu.as_ref().unwrap().hide_at.is_none());

        assert!(d.menu_input(MenuInput::Next));
        assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        wheel(&mut d, ptr::Axis::HorizontalScroll, -240);
        assert!(d.menu.as_ref().unwrap().hide_at.is_none());
        // The second notch still sends a motion and a press/release pair.
        assert_eq!(d.events(false).len(), 3);
    }

    #[test]
    fn native_desktop_display_menu_fences_old_scroll_and_consumes_horizontal_exit() {
        let size = (640, 360);
        let catalog = crate::remote::display_menu::tests::catalog();
        let wheel = |d: &mut Desktop, value120| {
            d.axes.observe(ptr::Event::AxisValue120 {
                axis: WEnum::Value(ptr::Axis::HorizontalScroll),
                value120,
            });
            d.scroll();
        };
        for polled in [false, true] {
            let mut d = Desktop {
                admitted: true,
                pointer_enabled: true,
                position: Some((580., 180.)),
                presented: Some(Mapping {
                    viewport: size,
                    ..presented()
                }),
                menu: Some(DisplayMenu::new(&catalog, size)),
                ..Default::default()
            };
            wheel(&mut d, 120);
            if polled {
                assert_eq!(d.events(false).len(), 3);
            }
            d.position = Some((320., 2.));
            assert!(d.menu_input(MenuInput::Motion(320, 2)));
            assert!(d.menu_input(MenuInput::Press(1, 320, 2)));
            assert!(d.menu_input(MenuInput::Release(1, 320, 2)));
            assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);

            d.position = Some((580., 180.));
            assert!(d.menu_input(MenuInput::Motion(580, 180)));
            wheel(&mut d, 60);
            assert!(d.menu.as_ref().unwrap().is_open());
            wheel(&mut d, 180);
            assert!(!d.menu.as_ref().unwrap().is_open());
            assert!(d.events(false).is_empty());
        }
    }

    #[test]
    fn native_desktop_menu_relayout_keeps_fractional_scroll_with_its_owner() {
        use crate::remote::canvas::PaintScale;

        let half = |d: &mut Desktop, time| {
            d.axes.observe(ptr::Event::Axis {
                axis: WEnum::Value(ptr::Axis::VerticalScroll),
                value: 7.5,
                time,
            });
            d.scroll();
        };
        for local in [false, true] {
            for change in 0..4 {
                let mut d = open_arrow_menu();
                d.pointer_enabled = true;
                d.position = Some((320., 120.));
                if !local {
                    d.hide_menu();
                }
                half(&mut d, 10);
                assert!(d.events(false).is_empty());
                match change {
                    0 => {
                        d.with_menu(|m| m.set_scale((640, 360), PaintScale::from_120ths(150)));
                    }
                    1 => {
                        d.with_menu(|m| m.resize((480, 320)));
                    }
                    2 => {
                        let mut catalog = crate::remote::display_menu::tests::catalog();
                        catalog.entries.reverse();
                        d.with_menu(|m| m.update(&catalog, (640, 360)));
                    }
                    _ => d.hide_menu(),
                }
                assert!(!d.menu_pointer());
                half(&mut d, 30);
                if local {
                    assert!(d.events(false).is_empty());
                    half(&mut d, 50);
                }
                assert_eq!(
                    d.events(false),
                    [
                        ViewerEvent::Pointer { x: 320, y: 120 },
                        ViewerEvent::Button {
                            button: 5,
                            pressed: true
                        },
                        ViewerEvent::Button {
                            button: 5,
                            pressed: false
                        },
                    ]
                );
            }
        }
    }

    #[test]
    fn native_desktop_scroll_reversal_delivers_the_first_opposite_notch() {
        let mut d = Desktop {
            pointer_enabled: true,
            position: Some((80., 60.)),
            presented: Some(presented()),
            ..Default::default()
        };
        for (axis, fragments, button) in [
            (ptr::Axis::VerticalScroll, [90, -60, -60], 4),
            (ptr::Axis::HorizontalScroll, [-90, 60, 60], 7),
        ] {
            for value120 in fragments {
                d.axes.observe(ptr::Event::AxisValue120 {
                    axis: WEnum::Value(axis),
                    value120,
                });
                d.scroll();
            }
            assert_eq!(
                d.events(false).as_slice(),
                [
                    ViewerEvent::Pointer { x: 320, y: 180 },
                    ViewerEvent::Button {
                        button,
                        pressed: true
                    },
                    ViewerEvent::Button {
                        button,
                        pressed: false
                    },
                ],
            );
        }
    }

    #[test]
    fn native_desktop_high_resolution_scroll_uses_one_axis_representation() {
        let mut d = Desktop {
            pointer_enabled: true,
            position: Some((80., 60.)),
            presented: Some(presented()),
            ..Default::default()
        };
        let v = WEnum::Value(ptr::Axis::VerticalScroll);
        let h = WEnum::Value(ptr::Axis::HorizontalScroll);
        for (axis, value120, discrete) in [(v, 40, 1), (h, -30, -1)] {
            d.axes.observe(ptr::Event::AxisValue120 { axis, value120 });
            d.axes.observe(ptr::Event::AxisDiscrete { axis, discrete });
            d.axes.observe(ptr::Event::Axis {
                time: 1,
                axis,
                value: 15. * f64::from(discrete),
            });
        }
        d.scroll();
        assert!(!d.pending());
        d.axes.observe(ptr::Event::AxisValue120 {
            axis: v,
            value120: 80,
        });
        d.axes.observe(ptr::Event::AxisValue120 {
            axis: h,
            value120: -90,
        });
        d.scroll();
        assert!(matches!(
            d.events(false).as_slice(),
            [
                ViewerEvent::Pointer { x: 320, y: 180 },
                ViewerEvent::Button {
                    button: 5,
                    pressed: true
                },
                ViewerEvent::Button {
                    button: 5,
                    pressed: false
                },
                ViewerEvent::Pointer { x: 320, y: 180 },
                ViewerEvent::Button {
                    button: 6,
                    pressed: true
                },
                ViewerEvent::Button {
                    button: 6,
                    pressed: false
                },
            ]
        ));
        let partial = || ptr::Event::Axis {
            time: 2,
            axis: v,
            value: 7.5,
        };
        d.axes.observe(partial());
        d.scroll();
        d.release();
        d.axes.observe(partial());
        d.scroll();
        assert!(!d.pending());
    }

    #[test]
    fn native_desktop_held_drag_tracks_the_edge_without_mapping_black_bar_clicks() {
        for scale in [1, 2, 3] {
            let mut d = entering_hover();
            d.grab.seamless = Some(SeamlessInput::Click);
            d.grab.active = true;
            d.presented(Mapping {
                buffer_scale: scale,
                ..presented()
            });
            d.position = Some((96., 8.));
            assert_eq!(d.drag_edge_point(), None);
            d.buttons.insert(1);
            for (y, edge) in [(8., 0), (119., 359)] {
                d.position = Some((96., y));
                d.outside_image(Instant::now());
                assert_eq!(d.point(), None);
                assert_eq!(d.drag_edge_point(), Some((384, edge)));
            }
            d.position = Some((96., 120.));
            assert_eq!(d.drag_edge_point(), None);
            d.position = Some((96., 8.));
            d.ungrab(true);
            assert_eq!(d.drag_edge_point(), None);
        }
    }

    #[test]
    fn native_desktop_click_edge_respects_scale_and_never_maps_black_bars() {
        let start = Instant::now();
        for scale in [1, 2, 3] {
            let mut d = Desktop {
                grab: Grab {
                    requested: true,
                    active: true,
                    seamless: Some(SeamlessInput::Click),
                    ..Default::default()
                },
                ..Default::default()
            };
            // The 160x90 picture starts at y=35 in a 160x160 surface.
            d.presented(Mapping {
                buffer_scale: scale,
                viewport: (160, 160),
                ..presented()
            });
            d.position = Some((50., 12.));
            assert!(d.point().is_none());
            d.outside_image(start);
            let due = start + Duration::from_millis(500);
            assert_eq!(d.event_deadline(), Some(due));
            d.expire_delays(due - Duration::from_millis(1));
            assert!(d.grab.ready());
            d.expire_delays(due);
            assert!(!d.grab.ready());
            assert!(d.event_deadline().is_none());
            d.grab.active = true;
            d.position = Some((50., 11.));
            d.buttons.insert(1);
            d.outside_image(due);
            assert!(d.grab.ready());
            assert!(d.buttons.contains(&1));
            assert!(d.event_deadline().is_none());
            d.buttons.clear();
            d.outside_image(due);
            assert!(!d.grab.ready());
            assert!(d.events.is_empty());
        }
    }

    fn entering_hover() -> Desktop {
        let mut d = Desktop {
            admitted: true,
            focused: true,
            pointer_enabled: true,
            position: Some((80., 60.)),
            grab: Grab {
                requested: true,
                seamless: Some(SeamlessInput::Hover),
                ..Default::default()
            },
            ..Default::default()
        };
        d.presented(presented());
        d
    }

    #[test]
    fn native_desktop_hover_syncs_a_stationary_pointer_on_activation_once() {
        let mut d = entering_hover();
        assert!(!d.grab.ready() && !d.pending());
        d.shortcuts_active();
        assert!(d.pending());
        assert_eq!(d.events(false), [ViewerEvent::Pointer { x: 320, y: 180 }]);
        d.shortcuts_active();
        assert!(!d.pending());

        for event in [
            ViewerEvent::Pointer { x: 120, y: 40 },
            ViewerEvent::Key {
                keycode: 38,
                pressed: true,
            },
        ] {
            let mut d = entering_hover();
            d.shortcuts_active();
            d.push(event);
            assert_eq!(d.events(false), [event]);
            assert!(!d.pending());
        }

        for mode in [None, Some(SeamlessInput::Click)] {
            let mut d = entering_hover();
            d.grab.seamless = mode;
            d.shortcuts_active();
            assert!(!d.pending());
        }
    }

    fn open_arrow_menu() -> Desktop {
        use xkbcommon::xkb::keysyms::{
            KEY_Alt_L, KEY_Down, KEY_End, KEY_Escape, KEY_Return, KEY_Shift_L, KEY_Up,
        };
        let size = (640, 360);
        let catalog = crate::remote::display_menu::tests::catalog();
        let mut menu = DisplayMenu::new(&catalog, size);
        menu.update(&catalog, size);
        let mut symbols = vec![0; 248 * 4];
        for (code, key) in [
            (9, KEY_Escape),
            (36, KEY_Return),
            (50, KEY_Shift_L),
            (64, KEY_Alt_L),
            (88, KEY_Down),
            (111, KEY_Up),
            (115, KEY_End),
            (116, KEY_Down),
        ] {
            symbols[(code - 8) * 4] = key;
        }
        let mut d = Desktop {
            focused: true,
            admitted: true,
            cycle: true,
            presented: Some(Mapping {
                viewport: size,
                ..presented()
            }),
            local_map: Some(NativeKeymap {
                table: KeymapTable::empty(),
                symbols,
                modifiers: vec![50, 0, 0, 64, 0, 0, 0, 0],
                repeatable: [true; 256],
            }),
            menu: Some(menu),
            ..Default::default()
        };
        d.repeat_info(25, 200);
        assert!(d.menu_input(MenuInput::Press(1, 320, 12)));
        assert!(d.menu_input(MenuInput::Release(1, 320, 12)));
        d
    }

    #[test]
    fn native_desktop_menu_arrows_repeat_locally_without_catching_up() {
        for (code, expected) in [(116, SourceId(57)), (111, SourceId(29))] {
            let mut d = open_arrow_menu();
            d.key(code, true);
            let due = d.event_deadline().unwrap();
            d.repeat_menu_arrow(due - Duration::from_millis(1), false);
            assert_eq!(d.event_deadline(), Some(due));
            let late = due + Duration::from_secs(3);
            d.repeat_menu_arrow(late, false);
            d.repeat_menu_arrow(late, false);
            assert_eq!(d.event_deadline(), Some(late + Duration::from_millis(40)));
            d.key(code, false);
            assert!(d.event_deadline().is_none());
            assert!(d.events(false).is_empty());
            d.key(36, true);
            assert_eq!(d.choice, Some(expected));
            assert_eq!(d.events(false), [ViewerEvent::CycleSource]);
        }
    }

    #[test]
    fn native_desktop_menu_repeat_follows_the_latest_arrow() {
        // Up, Shift, Alt or another physical key mapped to Down.
        for (old, choice) in [
            (111, Some(SourceId(29))),
            (50, Some(SourceId(57))),
            (64, Some(SourceId(57))),
            (88, None),
        ] {
            let mut d = open_arrow_menu();
            d.key(old, true);
            d.key(116, true);
            let due = d.event_deadline().unwrap();
            d.key(old, false);
            assert_eq!(d.event_deadline(), Some(due));
            d.repeat_menu_arrow(due, false);
            d.key(116, false);
            assert!(d.event_deadline().is_none());
            assert!(d.events(false).is_empty());
            d.key(36, true);
            assert_eq!(d.choice, choice);
        }
    }

    #[test]
    fn native_desktop_menu_repeat_stops_at_local_boundaries() {
        for (rate, delay) in [(0, 200), (-1, 200), (25, -1)] {
            let mut d = open_arrow_menu();
            d.repeat_info(rate, delay);
            d.key(116, true);
            assert!(d.event_deadline().is_none());
        }
        let mut d = open_arrow_menu();
        d.local_map.as_mut().unwrap().repeatable[116] = false;
        d.key(116, true);
        assert!(d.event_deadline().is_none());
        for edge in 0..10 {
            let mut d = open_arrow_menu();
            d.key(116, true);
            let due = d.event_deadline().unwrap();
            match edge {
                0 => d.key(116, false),
                1 => d.key(115, true),
                2 => d.key(9, true),
                3 => d.keyboard_leave(),
                4 => d.invalidate(),
                5 => d.repeat_info(15, 400),
                6 => d.freeze(),
                7 => d.menu.as_mut().unwrap().resize((320, 120)),
                8 => d.disconnected(),
                _ => d.repeat_menu_arrow(due, true),
            }
            assert!(d.event_deadline().is_none(), "case {edge}");
            d.repeat_menu_arrow(due, false);
            assert!(d.events(false).is_empty());
            assert!(d.choice.is_none());
        }
    }

    #[test]
    fn native_desktop_dismissing_display_menu_requires_a_new_hover_entry() {
        use xkbcommon::xkb::keysyms::{KEY_Escape, KEY_Return};

        for key in [Some(KEY_Escape), Some(KEY_Return), None] {
            let mut d = entering_hover();
            let size = (680, 360);
            d.presented = Some(Mapping {
                viewport: size,
                ..presented()
            });
            d.position = Some((320., 12.));
            d.shortcuts_active();
            d.keys.insert(38);
            let mut catalog = crate::remote::display_menu::tests::catalog();
            if key.is_none() {
                catalog.entries.truncate(1);
            }
            let mut menu = DisplayMenu::new(&catalog, size);
            menu.update(&catalog, size);
            d.menu = Some(menu);
            if let Some(key) = key {
                assert!(d.menu_input(MenuInput::Press(1, 320, 12)));
                assert!(d.menu_input(MenuInput::Release(1, 320, 12)));
                assert!(d.menu_input(MenuInput::Key(key, true)));
            } else {
                // Super+Shift+R shows a notice for a single shared display.
                assert!(d.menu_input(MenuInput::Next));
            }
            assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
            assert!(!d.menu_pointer() && d.point().is_some());
            assert!(!d.clean_hover_entry() && !d.grab.user_released);
            d.position = Some((1., 12.)); // Left letterbox bar
            assert!(d.point().is_none());
            d.outside_image(Instant::now());
            assert!(d.clean_hover_entry());
        }
    }

    #[test]
    fn native_desktop_hover_waits_for_a_stationary_display_header_to_hide() {
        let mut d = entering_hover();
        let size = (1280, 720);
        d.presented = None;
        d.position = Some((640., 8.));
        d.presented(Mapping {
            viewport: size,
            encoded: size,
            source: size,
            ..presented()
        });
        let catalog = crate::remote::display_menu::tests::catalog();
        let mut menu = DisplayMenu::new(&catalog, size);
        menu.update(&catalog, size);
        let deadline = menu.hide_at.unwrap();
        assert!(!menu.owns_pointer());
        d.menu = Some(menu);
        d.shortcuts_active();
        assert!(d.menu_pointer());
        assert!(!d.pending() && d.events(false).is_empty());

        let wheel = |d: &mut Desktop, value120| {
            d.axes.observe(ptr::Event::AxisValue120 {
                axis: WEnum::Value(ptr::Axis::VerticalScroll),
                value120,
            });
            d.scroll();
        };
        wheel(&mut d, 180);
        assert!(d.events(false).is_empty());
        assert_eq!(d.event_deadline(), Some(deadline));
        d.hide_menu();
        assert!(d.pending());
        assert_eq!(d.events(false), [ViewerEvent::Pointer { x: 640, y: 8 }]);
        wheel(&mut d, 60);
        assert!(!d.pending(), "a partial notch must stay with the menu");
    }

    #[test]
    fn native_desktop_hover_does_not_send_a_stale_entry() {
        let mut d = entering_hover();
        d.shortcuts_active();
        d.ungrab(true);
        assert!(!d.pending() && !d.clean_hover_entry());

        let mut d = entering_hover();
        d.shortcuts_active();
        d.presented(Mapping {
            source_epoch: 2,
            ..presented()
        });
        assert!(!d.pending());

        let mut d = entering_hover();
        d.shortcuts_active();
        d.position = Some((80., 4.));
        d.outside_image(Instant::now());
        assert!(!d.pending());

        let mut d = entering_hover();
        d.shortcuts_active();
        d.focused = false;
        assert!(d.events(false).is_empty());
        assert!(!d.pending());

        let mut d = entering_hover();
        d.local_buttons.insert(1);
        d.shortcuts_active();
        d.local_buttons.clear();
        assert!(!d.pending());
    }

    #[test]
    fn native_desktop_hover_requires_a_clean_reentry_after_escape_or_layout_change() {
        let mut d = Desktop {
            focused: true,
            grab: Grab {
                requested: true,
                seamless: Some(SeamlessInput::Hover),
                ..Default::default()
            },
            ..Default::default()
        };
        d.presented(presented());
        assert!(d.clean_hover_entry());
        d.ungrab(true);
        assert!(!d.clean_hover_entry());
        d.position = Some((52., 4.));
        d.outside_image(Instant::now());
        assert!(d.clean_hover_entry());
        d.keys_on_enter.insert(37);
        d.key(38, true);
        d.key(37, false);
        assert!(!d.clean_hover_entry());
        d.key(38, false);
        assert!(d.clean_hover_entry());
        d.local_buttons.insert(1);
        assert!(!d.clean_hover_entry());
        d.local_buttons.clear();
        d.invalidate();
        d.outside_image(Instant::now());
        d.presented(presented());
        assert!(!d.clean_hover_entry());
        d.outside_image(Instant::now());
        assert!(d.clean_hover_entry());
        d.focused = false;
        assert!(!d.clean_hover_entry());
    }

    #[test]
    fn native_desktop_escape_chords_ignore_mod3_and_altgr_but_toggles_do_not() {
        use xkbcommon::xkb::keysyms::{KEY_F12, KEY_ISO_Level3_Shift, KEY_ISO_Level5_Shift, KEY_r};
        for (row, binding, symbol) in [
            (5, 108, 0),
            (7, 108, 0),
            (5, 203, KEY_ISO_Level5_Shift),
            (7, 92, KEY_ISO_Level3_Shift),
        ] {
            let run = |keys: &[u8]| {
                let mut d = entering_hover();
                d.escape = KEY_F12;
                d.cycle = true;
                d.clipboard = true;
                d.toggle = true;
                let mut symbols = vec![0; 248 * 4];
                symbols[(96 - 8) * 4] = KEY_F12;
                symbols[(27 - 8) * 4] = KEY_r;
                let mut modifiers = vec![50, 0, 37, 64, 0, 0, 133, 0];
                modifiers[row] = binding;
                symbols[(108 - 8) * 4] = symbol;
                d.local_map = Some(NativeKeymap {
                    table: KeymapTable::empty(),
                    repeatable: [false; 256],
                    symbols,
                    modifiers,
                });
                d.shortcuts_active();
                d.buttons.insert(1);
                d.key(108, true);
                d.key(133, true);
                for &code in keys {
                    d.key(code, true);
                }
                d
            };
            let mut release = run(&[37, 96]);
            assert!(release.grab.user_released && release.grab.paused);
            assert_eq!(release.events(false), [ViewerEvent::ReleaseAll]);

            // Local escape also works in pointer-only sessions. There may
            // be no held modifier in the remote keyboard state.
            let mut pointer = entering_hover();
            pointer.escape = KEY_F12;
            pointer.local_map = release.local_map.take();
            pointer.shortcuts_active();
            pointer.push(ViewerEvent::Pointer { x: 30, y: 40 });
            for code in [37, 133, 96] {
                pointer.key(code, true);
            }
            assert_eq!(pointer.events(false), [ViewerEvent::ReleaseAll]);

            // A full wheel backlog in a pointer-only session must not
            // postpone a local restriction or release the active grab.
            let mut narrow = entering_hover();
            narrow.escape = KEY_F12;
            narrow.clipboard = true;
            narrow.local_map = pointer.local_map.take();
            narrow.shortcuts_active();
            for index in 0..MAX_EVENTS {
                narrow.push(ViewerEvent::Button {
                    button: 5,
                    pressed: index % 2 == 0,
                });
            }
            for code in [37, 133, 64, 96] {
                narrow.key(code, true);
            }
            assert!(narrow.check().is_ok() && narrow.user_restricted_clipboard);
            assert!(narrow.grab.ready() && narrow.presented.is_some());
            assert_eq!(
                narrow.events(false),
                [ViewerEvent::ReleaseAll, ViewerEvent::NarrowClipboard]
            );
            assert_eq!(
                run(&[37, 50, 96]).events(false),
                [ViewerEvent::ReleaseAll, ViewerEvent::CycleSource]
            );
            assert_eq!(
                run(&[37, 64, 96]).events(false),
                [ViewerEvent::ReleaseAll, ViewerEvent::NarrowClipboard]
            );
            assert!(!run(&[27]).closing);
            assert!(run(&[50, 27]).events(false).is_empty());
        }
    }

    #[test]
    fn native_desktop_focus_and_local_shortcuts_cannot_replay_held_keys() {
        use xkbcommon::xkb;
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_names(
            &ctx,
            "evdev",
            "pc105",
            "us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let mut map =
            KeymapTable::native(map.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1).as_bytes()).unwrap();
        assert!(has_local_release(&map, xkb::keysyms::KEY_F12));
        assert!(!has_local_release(&map, xkb::keysyms::KEY_F35));
        let modifiers = map.modifiers.clone();
        let width = modifiers.len() / 8;
        map.modifiers[6 * width..7 * width].fill(0);
        assert!(!has_local_release(&map, xkb::keysyms::KEY_F12));
        map.modifiers = modifiers;
        let mut d = Desktop {
            negotiated: Some(map.table.clone()),
            local_map: Some(map),
            admitted: true,
            focused: true,
            presented: Some(presented()),
            keys_on_enter: HashSet::from([37]),
            escape: xkb::keysyms::KEY_F12,
            grab: Grab {
                requested: true,
                active: true,
                ..Default::default()
            },
            ..Default::default()
        };
        d.key(38, true);
        d.key(37, false);
        d.key(38, false);
        assert!(!d.pending());

        // Shift was down on entry. Ctrl arrived before Shift came up.
        d.keys_on_enter.insert(50);
        d.key(37, true);
        d.key(50, false);
        d.key(54, true);
        d.key(54, false);
        assert!(!d.pending());
        d.key(37, false);

        // The keypad Enter key can be a physical level chooser with no
        // direct modifier binding. Its usual Enter must remain usable.
        let slot = (104 - 8) * 4;
        let enter = d.local_map.as_ref().unwrap().symbols[slot];
        for shift in [
            xkb::keysyms::KEY_ISO_Level3_Shift,
            xkb::keysyms::KEY_ISO_Level5_Shift,
        ] {
            d.local_map.as_mut().unwrap().symbols[slot] = shift;
            d.keys_on_enter.insert(50);
            d.key(104, true);
            d.key(50, false);
            d.key(24, true);
            d.key(24, false);
            d.key(104, false);
            assert!(!d.pending());
        }
        d.local_map.as_mut().unwrap().symbols[slot] = enter;

        // A new picture cannot restore a previously released Ctrl.
        d.key(37, true);
        d.events(false);
        d.invalidate();
        assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        d.presented(presented());
        d.key(54, true);
        d.key(37, false);
        d.key(54, false);
        assert!(!d.pending());

        // A key excluded by the negotiated map can stay local while
        // another key is forwarded. Preserve the latter's release.
        d.key(38, true);
        d.local_keys.insert(37);
        d.key(54, true);
        d.key(54, false);
        d.key(37, false);
        d.key(38, false);
        assert_eq!(
            d.events(false),
            [true, false].map(|pressed| ViewerEvent::Key {
                keycode: 38,
                pressed
            })
        );

        for code in [38, 38, 37, 133] {
            d.key(code, true);
        }
        assert!(matches!(
            d.events(false).as_slice(),
            [
                ViewerEvent::Key {
                    keycode: 38,
                    pressed: true
                },
                ViewerEvent::Key {
                    keycode: 37,
                    pressed: true
                },
                ViewerEvent::Key {
                    keycode: 133,
                    pressed: true
                },
            ]
        ));
        d.key(96, true);
        assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        assert!(d.grab.user_released);
        for code in [96, 133, 37, 38] {
            d.key(code, false);
        }
        d.key(54, true);
        assert!(!d.pending());
        d.key(54, false);

        // A pending outside release lost its watch before the next poll.
        // The physical Ctrl still selects local actions until it comes up.
        d.grab = Grab::default();
        d.pointer_enabled = true;
        d.clipboard = true;
        d.key(37, true);
        d.events(false);
        d.finish_outside_drop(1);
        d.disable_reverse_drop();
        assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        d.key(54, true);
        d.key(54, false);
        assert!(!d.pending());
        for code in [133, 64, 96] {
            d.key(code, true);
        }
        assert_eq!(d.events(false), [ViewerEvent::NarrowClipboard]);
        for code in [96, 64, 133] {
            d.key(code, false);
        }
        // Shift and C went down while the physical Ctrl was still held.
        // Suppress bare A until Shift is up, then allow S across C and A.
        d.key(50, true);
        d.key(54, true);
        d.key(37, false);
        d.key(38, true);
        assert!(!d.pending());
        d.key(50, false);
        d.key(39, true);
        for code in [54, 38, 39] {
            d.key(code, false);
        }
        assert_eq!(
            d.events(false),
            [true, false].map(|pressed| ViewerEvent::Key {
                keycode: 39,
                pressed,
            })
        );

        // An ordinary key held across a drop cannot change the next press.
        d.key(25, true);
        d.finish_outside_drop(2);
        d.release_drop_keys();
        d.events(false);
        d.key(54, true);
        assert!(d.keys.contains(&54));
        d.key(25, false);
        d.key(54, false);
        d.events(false);

        // A mouse crossing does not move keyboard focus in ordinary mode.
        d.position = Some((80., 60.));
        d.key(37, true);
        d.events(false);
        d.pointer_leave();
        d.key(54, true);
        d.key(54, false);
        d.key(37, false);
        assert_eq!(
            d.events(false),
            [(54, true), (54, false), (37, false)]
                .map(|(keycode, pressed)| ViewerEvent::Key { keycode, pressed })
        );
        // Keyboard-only focus also survives a leave across the black bar.
        d.pointer_enabled = false;
        d.position = Some((80., 8.));
        d.key(37, true);
        d.events(false);
        d.pointer_leave();
        assert!(!d.pending());
        d.keyboard_leave();
        assert_eq!(d.events(false), [ViewerEvent::ReleaseAll]);
        d.begin_cleanup();
        assert!(!d.retry_allowed(true, false));

        // A shortcut received during worker teardown remains terminal
        // even after its event was consumed and no confirmation arrived.
        let mut late = Desktop {
            local_map: d.local_map.take(),
            admitted: true,
            focused: true,
            escape: d.escape,
            clipboard: true,
            ..Default::default()
        };
        late.begin_cleanup();
        assert!(late.retry_allowed(true, false));
        for code in [37, 133, 64, 96] {
            late.key(code, true);
        }
        assert_eq!(late.events(false), [ViewerEvent::NarrowClipboard]);
        assert!(!late.retry_allowed(true, false));
    }
}
