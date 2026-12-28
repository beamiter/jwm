//! Local authorization for a foreground desktop share. A selected window
//! cannot be promoted to this scope. Only physical input can approve a share.
#[path = "remote_desktop_cursor.rs"]
pub(crate) mod cursor;
#[path = "remote_desktop_drop.rs"]
pub(super) mod file_drop;
pub(crate) use file_drop::drag;

use super::{
    image_copy_capture::{CaptureSource, ImageCaptureSourceData},
    state::{JwmWaylandState, client_is_sandboxed, output_logical_size},
};
use crate::{
    backend::api::ToastNotification,
    remote_desktop_protocol::{
        AUDIO, CLIPBOARD, CONFIRM_KEY, CONFIRM_SECONDS, CONFIRM_VIEW, DESKTOP_VERSION, FILE_DROP,
        FILE_SEND, INPUT, MAX_OUTPUTS, PIXEL_LAYOUT_VERSION, SELECTED_PIXELS_VERSION,
        server::jwm_remote_desktop_v1::{JwmRemoteDesktopV1, Request},
    },
    sync_ext::MutexExt,
};
use smithay::{
    input::keyboard::KeymapFileId,
    output::{Mode, Output},
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, backend::ClientId,
    },
    utils::{Logical, Physical, Rectangle, Size, Transform},
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const DENIED: u32 = 1;
const REVOKED: u32 = 2;
const LAYOUT_CHANGED: u32 = 3;
const INVALID: u32 = 4;
const MAX_PENDING: usize = 512;

#[derive(Clone, PartialEq)]
struct Screen {
    output: Output,
    mode: Mode,
    transform: Transform,
    scale: f64,
    /// Protocol coordinates. A pixel share uses one unit per seat pixel.
    rect: Rectangle<i32, Logical>,
}

impl Screen {
    fn snapshot(output: &Output) -> Option<Self> {
        let mode = output.current_mode()?;
        let transform = output.current_transform();
        let scale = output.current_scale().fractional_scale();
        let size = output_logical_size(mode.size, scale, transform);
        (size.w > 0 && size.h > 0).then(|| Self {
            output: output.clone(),
            mode,
            transform,
            scale,
            rect: Rectangle::new(output.current_location(), size),
        })
    }

    fn current(&self, state: &JwmWaylandState) -> bool {
        state.outputs.contains(&self.output)
            && !state.soft_disabled_outputs.contains(&self.output.name())
            && self.output.current_mode() == Some(self.mode)
            && self.output.current_transform() == self.transform
            && self.output.current_scale().fractional_scale() == self.scale
            && self.output.current_location() == self.rect.loc
    }

    fn seat_size(&self) -> Size<i32, Physical> {
        self.transform.transform_size(self.mode.size)
    }

    /// A logical share needs projection onto the physical OutputInfo
    /// layout. A whole-desktop pixel share uses the identity mapping.
    /// Preserve the output's signed origin and invert the cursor's floor
    /// mapping within it. A pixel on another screen is never a substitute.
    fn seat_point(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        let project = |coordinate: i32, origin: i32, logical: i32, pixels: i32| {
            let local = coordinate.checked_sub(origin)?;
            if !(0..logical).contains(&local) || pixels <= 0 {
                return None;
            }
            let offset = (local as u64 * pixels as u64).div_ceil(logical as u64);
            origin.checked_add((offset as i32).min(pixels - 1))
        };
        let r = self.rect;
        let size = self.seat_size();
        Some((
            project(x, r.loc.x, r.size.w, size.w)?,
            project(y, r.loc.y, r.size.h, size.h)?,
        ))
    }

    fn contains_seat(&self, x: i32, y: i32) -> bool {
        let size = self.seat_size();
        x.checked_sub(self.rect.loc.x)
            .is_some_and(|v| (0..size.w).contains(&v))
            && y.checked_sub(self.rect.loc.y)
                .is_some_and(|v| (0..size.h).contains(&v))
    }
}

struct Catalog {
    screens: Vec<Screen>,
    selected: Mutex<Option<Vec<Screen>>>,
}

struct Share {
    owner: JwmRemoteDesktopV1,
    screens: Vec<Screen>,
    flags: u32,
    deadline: Option<Instant>,
    keymap: Option<KeymapFileId>,
    /// Strong ownership never leaves the grant, including during readback.
    frame_ready: Arc<AtomicBool>,
    cursor: Option<Box<cursor::Channel>>,
    /// A delivered scene arms just one change notification per selected
    /// output. Uncaptured and already dirty outputs carry no content key.
    observed: Option<Vec<Option<u64>>>,
}

impl Share {
    fn live(&self, state: &JwmWaylandState) -> bool {
        self.owner.is_alive()
            && !blocked(state)
            && self.screens.iter().all(|screen| screen.current(state))
            && self.keymap.is_none_or(|id| {
                state
                    .seat
                    .get_keyboard()
                    .and_then(|seat| seat.with_current_keymap(|_, current| current))
                    == Some(id)
            })
    }

    fn summary(&self) -> String {
        permission_summary(self.flags)
    }
}

// One line for the session, one for the direction of file drags and
// one reserved for the physical approval / stop keys. Toasts don't wrap.
fn permission_summary(flags: u32) -> String {
    let mut parts = vec![if flags & INPUT != 0 {
        "Keys + mouse"
    } else {
        "View only"
    }];
    if flags & CLIPBOARD != 0 {
        parts.push("Clipboard");
    }
    if flags & AUDIO != 0 {
        parts.push("Audio");
    }
    let mut summary = parts.join(" / ");
    summary.push_str(match (flags & FILE_DROP != 0, flags & FILE_SEND != 0) {
        (true, true) => "\nSend and receive files by drag",
        (true, false) => "\nReceive files by drag",
        (false, true) => "\nSend files by drag",
        (false, false) => "",
    });
    summary
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SeatEvent {
    Motion(i32, i32),
    Button(u8, bool),
    DragRelease(drag::Object),
    Key(u8, bool),
    KeyboardState,
    CommitText(String),
    ReleaseAll,
}

#[derive(Default)]
pub(crate) struct Desktop {
    share: Option<Share>,
    cursor_available: bool,
    file_drop: Option<Box<file_drop::Pending>>,
    viewer_press: Option<file_drop::ViewerPress>,
    pub(super) outgoing: drag::Outgoing,
    queue: VecDeque<SeatEvent>,
    pub(super) notice: Option<ToastNotification>,
    pub(super) notice_slot: Option<u64>,
    /// Pin the consent and status cards before a viewer can move the seat.
    notice_output: Option<String>,
}

impl Desktop {
    pub(crate) fn watching_multiple_outputs(&self) -> bool {
        self.share
            .as_ref()
            .is_some_and(|share| share.observed.is_some() && share.screens.len() > 1)
    }

    pub(crate) fn observe_output(
        &mut self,
        output: &Output,
        captured: bool,
        content: impl FnOnce() -> u64,
    ) {
        let Some(share) = &mut self.share else {
            return;
        };
        let Some(keys) = &mut share.observed else {
            return;
        };
        let Some(i) = share.screens.iter().position(|s| &s.output == output) else {
            return;
        };
        if captured {
            keys[i] = Some(content());
        } else if keys[i].is_some_and(|old| old != content()) {
            keys[i] = None;
            share.owner.output_changed(output.name());
        }
    }

    pub(crate) fn controls_seat(&self) -> bool {
        self.share.as_ref().is_some_and(|s| s.flags & INPUT != 0)
    }

    pub(super) fn pending(&self) -> bool {
        self.share.as_ref().is_some_and(|s| s.deadline.is_some())
    }

    pub(super) fn engaged(&self) -> bool {
        self.share.is_some()
    }

    fn seat_point(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        self.share
            .as_ref()?
            .screens
            .iter()
            .find_map(|s| s.seat_point(x, y))
    }

    pub(super) fn includes_seat(&self, x: i32, y: i32) -> bool {
        self.share
            .as_ref()
            .is_some_and(|s| s.screens.iter().any(|o| o.contains_seat(x, y)))
    }

    pub(super) fn take_event(&mut self) -> Option<SeatEvent> {
        self.queue.pop_front()
    }

    pub(super) fn interrupt(&mut self) {
        self.outgoing.cancel();
        if let Some(drop) = &self.file_drop {
            drop.cancel();
        }
        if let Some(share) = &self.share {
            for event in &self.queue {
                match event {
                    SeatEvent::KeyboardState | SeatEvent::CommitText(_) => {
                        share.owner.input_result(0)
                    }
                    SeatEvent::DragRelease(object) if object.is_alive() => object.stopped(),
                    _ => {}
                }
            }
        }
        self.queue.clear();
    }

    pub(super) fn input_result(&self, status: u32) {
        if let Some(share) = &self.share {
            share.owner.input_result(status);
        }
    }

    fn owned_by(&self, owner: &JwmRemoteDesktopV1) -> bool {
        self.share.as_ref().is_some_and(|s| &s.owner == owner)
    }
}

fn blocked(state: &JwmWaylandState) -> bool {
    state.any_output_locked() || state.toplevel_capture_authorities.blocked != 0
}

fn stop(state: &mut JwmWaylandState, reason: u32) {
    let Some(share) = state.remote_desktop.share.take() else {
        return;
    };
    state.remote_desktop.interrupt();
    file_drop::check(state);
    if share.flags & INPUT != 0 {
        state.remote_desktop.queue.push_back(SeatEvent::ReleaseAll);
    }
    if share.owner.is_alive() {
        share.owner.stopped(reason);
        state.request_client_flush();
    }
    state.remote_desktop.notice = Some(ToastNotification {
        app: "Remote Control".into(),
        title: if share.deadline.is_some() {
            "Desktop sharing declined"
        } else {
            "Desktop sharing stopped"
        }
        .into(),
        ..Default::default()
    });
}

pub(crate) fn revoke(state: &mut JwmWaylandState) {
    file_drop::revoke_viewer(state);
    stop(state, REVOKED);
}

pub(super) fn check(state: &mut JwmWaylandState) {
    if let Some(share) = &state.remote_desktop.share {
        if share
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            stop(state, DENIED);
        } else if !share.live(state) {
            stop(state, LAYOUT_CHANGED);
        }
    }
    file_drop::check(state);
    drag::check(state);
}

pub(super) fn confirm(state: &mut JwmWaylandState) {
    check(state);
    if state.remote_desktop.notice.is_some()
        && state
            .remote_desktop
            .share
            .as_ref()
            .is_some_and(|s| s.flags != 0 && s.deadline.is_some())
    {
        // A physical chord arriving in the dispatch that created the
        // request cannot approve a prompt the compositor has not yet seen.
        return;
    }
    let Some(share) = state.remote_desktop.share.as_mut() else {
        return;
    };
    if share.deadline.take().is_none() {
        revoke(state);
        return;
    }
    if share.flags & INPUT != 0 {
        share.keymap = state.seat.get_keyboard().and_then(|keyboard| {
            keyboard
                .with_current_keymap(|file, id| {
                    file.with_fd(true, |fd, size| share.owner.keymap(fd, size as u32))
                        .ok()
                        .map(|_| id)
                })
                .flatten()
        });
        if share.keymap.is_none() {
            stop(state, DENIED);
            return;
        }
    }
    share.owner.ready();
    state.remote_desktop.notice = Some(ToastNotification {
        app: "Remote Control".into(),
        title: "Desktop sharing active".into(),
        body: format!("{}\n{CONFIRM_KEY} to stop", share.summary()),
        urgency: 2,
        timeout_ms: 5500,
        ..Default::default()
    });
    state.request_client_flush();
}

#[derive(Clone, Copy, PartialEq)]
enum Coordinates {
    Logical,
    DesktopPixels,
    SelectedPixels,
}

fn local_output(state: &JwmWaylandState) -> Option<&Output> {
    state.outputs.iter().find(|output| {
        state.output_enabled(output)
            && crate::backend::wayland::layer::seat_bounds(output)
                .is_some_and(|bounds| bounds.to_f64().contains(state.pointer_location))
    })
}

/// Resolve the original head again for each status update. The stop
/// notice must still reach the local user after a disconnect or hotplug.
pub(super) fn notice_viewport(state: &JwmWaylandState) -> Option<([f32; 4], f32)> {
    let outputs = state.workspace_outputs();
    let name = state.remote_desktop.notice_output.as_deref();
    let preferred = outputs.iter().find(|out| name == Some(out.name().as_str()));
    preferred
        .into_iter()
        .chain(outputs.iter())
        .find_map(|output| {
            let r = crate::backend::wayland::layer::seat_bounds(output)?;
            (r.size.w > 0 && r.size.h > 0).then(|| {
                (
                    [
                        r.loc.x as f32,
                        r.loc.y as f32,
                        r.size.w as f32,
                        r.size.h as f32,
                    ],
                    output.current_scale().fractional_scale() as f32,
                )
            })
        })
}

fn start(
    state: &mut JwmWaylandState,
    owner: &JwmRemoteDesktopV1,
    mut screens: Vec<Screen>,
    flags: u32,
    coordinates: Coordinates,
) {
    if flags & !(INPUT | CLIPBOARD | AUDIO | FILE_DROP | FILE_SEND | CONFIRM_VIEW) != 0
        || (coordinates == Coordinates::DesktopPixels
            && (owner.version() < PIXEL_LAYOUT_VERSION
                || screens.len() < 2
                || !file_drop::whole_desktop(state, &screens)))
        || (coordinates == Coordinates::SelectedPixels && owner.version() < SELECTED_PIXELS_VERSION)
        || (flags & CONFIRM_VIEW != 0 && owner.version() < 5)
        || (flags & (FILE_DROP | FILE_SEND) != 0
            && (owner.version() < 2
                || (flags & FILE_SEND != 0 && owner.version() < 4)
                || flags & (INPUT | CLIPBOARD) != INPUT | CLIPBOARD
                || !file_drop::whole_desktop(state, &screens)))
        || screens.is_empty()
        || state.remote_desktop.engaged()
        || blocked(state)
        || !screens.iter().all(|s| s.current(state))
        || (flags & INPUT != 0
            && (!state.remote_keyboard_seat_eligible()
                || super::remote_control::active(state)
                || super::remote_pointer::active(state)
                || super::remote_keyboard::active(state)
                || super::remote_text::active(state)
                || super::remote_popup::active(state)))
    {
        owner.stopped(DENIED);
        return;
    }
    if coordinates != Coordinates::Logical {
        for screen in &mut screens {
            screen.rect.size = screen.seat_size().to_logical(1);
        }
    }
    state.remote_desktop.notice_output =
        Some(local_output(state).unwrap_or(&screens[0].output).name());
    let share = Share {
        owner: owner.clone(),
        screens,
        flags,
        deadline: Some(Instant::now() + Duration::from_secs(CONFIRM_SECONDS)),
        keymap: None,
        frame_ready: Arc::default(),
        cursor: None,
        observed: None,
    };
    let displays = if share.screens.len() == 1 {
        share.screens[0].output.name()
    } else {
        format!("{} displays", share.screens.len())
    };
    state.remote_desktop.notice = Some(ToastNotification {
        app: "Remote Control".into(),
        title: format!("Share {displays}?"),
        body: format!("{}\n{CONFIRM_KEY} allow / Esc deny", share.summary()),
        urgency: 2,
        timeout_ms: (CONFIRM_SECONDS * 1000) as u32,
        ..Default::default()
    });
    state.remote_desktop.share = Some(share);
    // A foreground, display-only launch already has explicit local consent.
    if flags == 0 {
        confirm(state);
    }
}

pub(crate) fn init(dh: &DisplayHandle) {
    dh.create_global::<JwmWaylandState, JwmRemoteDesktopV1, _>(DESKTOP_VERSION, ());
}

impl GlobalDispatch<JwmRemoteDesktopV1, ()> for JwmWaylandState {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<JwmRemoteDesktopV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let screens: Vec<_> = state
            .outputs
            .iter()
            .filter(|o| !state.soft_disabled_outputs.contains(&o.name()))
            .filter_map(Screen::snapshot)
            .take(MAX_OUTPUTS + 1)
            .collect();
        let owner = init.init(
            resource,
            Catalog {
                screens: screens.clone(),
                selected: Mutex::new(Some(Vec::new())),
            },
        );
        for screen in screens {
            let r = screen.rect;
            owner.output(screen.output.name(), r.loc.x, r.loc.y, r.size.w, r.size.h);
            if owner.version() >= PIXEL_LAYOUT_VERSION {
                let size = screen.seat_size();
                owner.output_pixels(size.w, size.h);
            }
        }
        owner.done();
    }

    fn can_view(client: Client, _: &()) -> bool {
        !client_is_sandboxed(&client)
    }
}

impl Dispatch<JwmRemoteDesktopV1, Catalog> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _: &Client,
        owner: &JwmRemoteDesktopV1,
        request: Request,
        data: &Catalog,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let owns = state.remote_desktop.owned_by(owner);
        let event = match request {
            Request::WatchChanges => {
                check(state);
                if owns
                    && let Some(share) = state.remote_desktop.share.as_mut()
                    && share.deadline.is_none()
                    && share.observed.is_none()
                {
                    share.observed = Some(vec![None; share.screens.len()]);
                }
                return;
            }
            Request::SeparateCursor => {
                check(state);
                cursor::negotiate(state, owner);
                return;
            }
            Request::NextCursor => {
                check(state);
                cursor::request(state, owner);
                return;
            }
            Request::ReleaseFileDrag { id } => {
                let object = init.init(id, ());
                if !owns
                    || !state
                        .remote_desktop
                        .share
                        .as_ref()
                        .is_some_and(|s| s.flags & FILE_SEND != 0)
                {
                    object.stopped();
                    return;
                }
                SeatEvent::DragRelease(object)
            }
            Request::WatchViewerDrop { id, serial } => {
                let object = init.init(id, ());
                file_drop::watch(state, owner, object, serial.into());
                return;
            }
            Request::PrepareFileDrop { id, x, y } => {
                let object = init.init(id, ());
                file_drop::prepare(state, owner, object, x, y);
                return;
            }
            Request::Destroy => {
                if owns {
                    revoke(state);
                }
                return;
            }
            Request::CreateSource { source, name } => {
                let source_data = state
                    .remote_desktop
                    .share
                    .as_ref()
                    .filter(|s| owns && s.deadline.is_none() && s.live(state))
                    .and_then(|s| {
                        let screen = s.screens.iter().find(|o| o.output.name() == name)?;
                        Some(CaptureSource::Output(
                            screen.output.clone(),
                            Some(Arc::downgrade(&s.frame_ready)),
                        ))
                    });
                // Initialize even an invalid new_id. An inert source sends stopped.
                init.init(
                    source,
                    ImageCaptureSourceData {
                        source: source_data,
                    },
                );
                return;
            }
            Request::IncludeOutput { name } if !owns => {
                let mut selected = data.selected.lock_safe();
                if let Some(items) = selected.as_mut()
                    && items.len() < MAX_OUTPUTS
                    && data.screens.len() <= MAX_OUTPUTS
                    && let Some(screen) = data.screens.iter().find(|s| s.output.name() == name)
                    && !items.contains(screen)
                {
                    items.push(screen.clone());
                } else {
                    *selected = None;
                    owner.stopped(INVALID);
                }
                return;
            }
            Request::Share { flags }
            | Request::SharePixels { flags }
            | Request::ShareSelectedPixels { flags }
                if !owns =>
            {
                if let Some(screens) = data.selected.lock_safe().take() {
                    let coordinates = match request {
                        Request::SharePixels { .. } => Coordinates::DesktopPixels,
                        Request::ShareSelectedPixels { .. } => Coordinates::SelectedPixels,
                        _ => Coordinates::Logical,
                    };
                    start(state, owner, screens, flags, coordinates);
                } else {
                    owner.stopped(INVALID);
                }
                return;
            }
            Request::Motion { x, y } if owns => {
                let Some((x, y)) = state.remote_desktop.seat_point(x, y) else {
                    stop(state, INVALID);
                    return;
                };
                SeatEvent::Motion(x, y)
            }
            Request::Button { button, pressed } if (1..=9).contains(&button) && pressed <= 1 => {
                SeatEvent::Button(button as u8, pressed == 1)
            }
            Request::Key { keycode, pressed } if (9..=255).contains(&keycode) && pressed <= 1 => {
                SeatEvent::Key(keycode as u8, pressed == 1)
            }
            Request::ReleaseAll => SeatEvent::ReleaseAll,
            Request::KeyboardState => SeatEvent::KeyboardState,
            Request::CommitText { text } => {
                let Some(text) = String::from_utf8(text)
                    .ok()
                    .filter(|s| crate::remote_desktop_protocol::valid_text(s))
                else {
                    if owns {
                        owner.input_result(0);
                    }
                    return;
                };
                SeatEvent::CommitText(text)
            }
            _ => {
                if owns {
                    stop(state, INVALID);
                }
                return;
            }
        };
        if !owns {
            return;
        }
        let desktop = &mut state.remote_desktop;
        if desktop.queue.len() >= MAX_PENDING
            || !desktop.controls_seat()
            || !desktop.share.as_ref().is_some_and(|s| {
                s.frame_ready.load(Ordering::Acquire)
                    || event == SeatEvent::ReleaseAll && s.deadline.is_none()
            })
        {
            stop(state, INVALID);
            return;
        }
        // Never compress across an edge or a scroll packet.
        if matches!(event, SeatEvent::Motion(..))
            && matches!(desktop.queue.back(), Some(SeatEvent::Motion(..)))
        {
            desktop.queue.pop_back();
        }
        desktop.queue.push_back(event);
    }

    fn destroyed(state: &mut Self, _: ClientId, owner: &JwmRemoteDesktopV1, _: &Catalog) {
        if state.remote_desktop.owned_by(owner) {
            revoke(state);
        }
    }
}

#[cfg(test)]
mod change_tests {
    use super::super::image_copy_capture::wire_test_client::{Client, Server, test_output};
    use super::*;
    use crate::remote_desktop_protocol::WATCH_VERSION;

    #[test]
    fn approval_keeps_each_drag_direction_and_space_for_the_shortcut() {
        assert_eq!(permission_summary(0), "View only");
        for (flags, direction) in [
            (FILE_DROP, "Receive files by drag"),
            (FILE_SEND, "Send files by drag"),
            (FILE_DROP | FILE_SEND, "Send and receive files by drag"),
        ] {
            let summary = permission_summary(INPUT | CLIPBOARD | AUDIO | flags);
            assert_eq!(
                summary,
                format!("Keys + mouse / Clipboard / Audio\n{direction}")
            );
        }
    }

    fn events(server: &mut Server, client: &mut Client, id: u32) -> Vec<(u16, Vec<u32>)> {
        server.roundtrip();
        client
            .events()
            .into_iter()
            .filter(|e| e.sender == id)
            .map(|e| (e.opcode, e.args))
            .collect()
    }

    #[test]
    fn notices_stay_on_the_local_head_and_fall_back_after_unplug() {
        let mut server = Server::new();
        init(&server.display.handle());
        let first = test_output("A");
        first.change_current_state(
            None,
            Some(Transform::_90),
            Some(smithay::output::Scale::Fractional(1.25)),
            Some((-48, 0).into()),
        );
        let second = test_output("B");
        server.state.outputs.extend([first.clone(), second.clone()]);
        // Beyond the logical extent on a rotated and scaled head.
        server.state.pointer_location = (-0.25, 61.5).into();
        assert_eq!(local_output(&server.state), Some(&first));
        let mut c = server.connect();
        let owner = c.bind("jwm_remote_desktop_v1", SELECTED_PIXELS_VERSION);
        events(&mut server, &mut c, owner);
        c.request(owner, 1, &[2, u32::from_ne_bytes([b'B', 0, 0, 0])]);
        c.request(owner, 17, &[CONFIRM_VIEW]);
        assert!(events(&mut server, &mut c, owner).is_empty());
        assert!(server.state.remote_desktop.pending());
        let local = Some(([-48.0, 0.0, 48.0, 64.0], 1.25));
        assert_eq!(notice_viewport(&server.state), local);
        assert!(server.state.remote_desktop.notice.take().is_some());
        confirm(&mut server.state);
        assert_eq!(events(&mut server, &mut c, owner), vec![(3, vec![])]);
        server.state.pointer_location = (0.0, 35.0).into();
        assert_eq!(local_output(&server.state), Some(&second));
        assert_eq!(notice_viewport(&server.state), local);
        server.state.soft_disabled_outputs.insert(first.name());
        revoke(&mut server.state);
        let fallback = Some(([0.0, 0.0, 64.0, 48.0], 1.0));
        assert_eq!(notice_viewport(&server.state), fallback);
        server.state.outputs.clear();
        assert_eq!(notice_viewport(&server.state), None);
    }

    #[test]
    fn pixel_share_uses_every_output_and_preserves_consent_and_revocation() {
        let mut server = Server::new();
        init(&server.display.handle());
        let first = test_output("A");
        first.change_current_state(
            None,
            Some(Transform::_90),
            Some(smithay::output::Scale::Fractional(1.25)),
            None,
        );
        let second = test_output("B");
        second.change_current_state(None, None, None, Some((48, 0).into()));
        server.state.outputs.extend([first.clone(), second]);
        let name = |ch| [2, u32::from_ne_bytes([ch, 0, 0, 0])];
        let mut c = server.connect();
        let old = c.bind("jwm_remote_desktop_v1", WATCH_VERSION);
        let catalog = events(&mut server, &mut c, old);
        assert_eq!(catalog.iter().map(|e| e.0).collect::<Vec<_>>(), [0, 0, 1]);
        assert_eq!(&catalog[0].1[4..], &[38, 51]);
        let part = c.bind("jwm_remote_desktop_v1", PIXEL_LAYOUT_VERSION);
        let catalog = events(&mut server, &mut c, part);
        assert_eq!(
            catalog.iter().map(|e| e.0).collect::<Vec<_>>(),
            [0, 10, 0, 10, 1]
        );
        assert_eq!(catalog[1].1, [48, 64]);
        assert_eq!(catalog[3].1, [64, 48]);
        c.request(part, 1, &name(b'A'));
        c.request(part, 16, &[0]);
        assert_eq!(events(&mut server, &mut c, part), vec![(5, vec![DENIED])]);
        assert!(!server.state.remote_desktop.engaged());

        // Native pixels do not extend a one-monitor grant to its neighbor
        // or make the selection eligible for a full-desktop file drag.
        let drag = c.bind("jwm_remote_desktop_v1", SELECTED_PIXELS_VERSION);
        events(&mut server, &mut c, drag);
        c.request(drag, 1, &name(b'A'));
        c.request(drag, 17, &[INPUT | CLIPBOARD | FILE_DROP]);
        assert_eq!(events(&mut server, &mut c, drag), vec![(5, vec![DENIED])]);
        let one = c.bind("jwm_remote_desktop_v1", SELECTED_PIXELS_VERSION);
        events(&mut server, &mut c, one);
        c.request(one, 1, &name(b'A'));
        c.request(one, 17, &[CONFIRM_VIEW]);
        assert!(events(&mut server, &mut c, one).is_empty());
        assert!(server.state.remote_desktop.pending());
        assert!(server.state.remote_desktop.notice.take().is_some());
        confirm(&mut server.state);
        assert_eq!(events(&mut server, &mut c, one), vec![(3, vec![])]);
        assert_eq!(
            server.state.remote_desktop.seat_point(47, 63),
            Some((47, 63))
        );
        assert_eq!(server.state.remote_desktop.seat_point(48, 0), None);
        assert!(!server.state.remote_desktop.controls_seat());
        revoke(&mut server.state);
        assert_eq!(events(&mut server, &mut c, one), vec![(5, vec![REVOKED])]);
        let all = c.bind("jwm_remote_desktop_v1", PIXEL_LAYOUT_VERSION);
        events(&mut server, &mut c, all);
        for ch in b"AB" {
            c.request(all, 1, &name(*ch));
        }
        c.request(all, 16, &[CONFIRM_VIEW]);
        assert!(events(&mut server, &mut c, all).is_empty());
        assert!(server.state.remote_desktop.pending());
        assert!(server.state.remote_desktop.notice.take().is_some());
        confirm(&mut server.state);
        assert_eq!(events(&mut server, &mut c, all), vec![(3, vec![])]);
        let desktop = &server.state.remote_desktop;
        assert_eq!(desktop.seat_point(47, 63), Some((47, 63)));
        assert_eq!(desktop.seat_point(48, 47), Some((48, 47)));
        assert_eq!(desktop.seat_point(48, 48), None);
        assert!(!desktop.controls_seat());
        first.change_current_state(
            None,
            None,
            Some(smithay::output::Scale::Fractional(1.5)),
            None,
        );
        check(&mut server.state);
        assert_eq!(
            events(&mut server, &mut c, all),
            vec![(5, vec![LAYOUT_CHANGED])]
        );
        assert!(!server.state.remote_desktop.engaged());
    }

    #[test]
    fn watch_requires_consent_and_coalesces_only_successfully_captured_outputs() {
        let mut server = Server::new();
        init(&server.display.handle());
        let first = test_output("A");
        let second = test_output("B");
        let unselected = test_output("C");
        server
            .state
            .outputs
            .extend([first.clone(), second.clone(), unselected.clone()]);
        let name = |ch| [2, u32::from_ne_bytes([ch, 0, 0, 0])];
        let mut c = server.connect();
        let id = c.bind("jwm_remote_desktop_v1", WATCH_VERSION);
        for ch in b"AB" {
            c.request(id, 1, &name(*ch));
        }
        c.request(id, 2, &[CONFIRM_VIEW]);
        c.request(id, 15, &[]);
        events(&mut server, &mut c, id);
        server.state.remote_desktop.notice.take();
        confirm(&mut server.state);
        assert_eq!(events(&mut server, &mut c, id), vec![(3, vec![])]);
        let mut other = server.connect();
        let stranger = other.bind("jwm_remote_desktop_v1", WATCH_VERSION);
        other.request(stranger, 15, &[]);
        events(&mut server, &mut other, stranger);
        server
            .state
            .remote_desktop
            .observe_output(&first, true, || panic!("unapproved subscription"));
        c.request(id, 15, &[]);
        assert!(events(&mut server, &mut c, id).is_empty());
        let d = &mut server.state.remote_desktop;
        d.observe_output(&unselected, true, || panic!("unselected output"));
        d.observe_output(&second, false, || panic!("uncaptured output"));
        d.observe_output(&first, true, || 10);
        d.observe_output(&first, false, || 10);
        d.observe_output(&second, true, || 20);
        assert!(events(&mut server, &mut c, id).is_empty());
        let d = &mut server.state.remote_desktop;
        d.observe_output(&first, false, || 11);
        d.observe_output(&first, false, || panic!("coalesced work"));
        d.observe_output(&second, false, || 20);
        assert_eq!(
            events(&mut server, &mut c, id),
            vec![(9, name(b'A').to_vec())]
        );
        assert!(events(&mut server, &mut other, stranger).is_empty());
        let d = &mut server.state.remote_desktop;
        d.observe_output(&first, true, || 12);
        d.observe_output(&second, false, || 21);
        d.observe_output(&first, false, || 13);
        assert_eq!(
            events(&mut server, &mut c, id),
            vec![(9, name(b'B').to_vec()), (9, name(b'A').to_vec())]
        );
        server
            .state
            .remote_desktop
            .observe_output(&first, true, || 14);
        revoke(&mut server.state);
        server
            .state
            .remote_desktop
            .observe_output(&first, false, || panic!("revoked grant"));
        assert_eq!(events(&mut server, &mut c, id), vec![(5, vec![REVOKED])]);
    }
}
