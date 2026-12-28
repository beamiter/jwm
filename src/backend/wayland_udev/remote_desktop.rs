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
        FILE_SEND, INPUT, MAX_OUTPUTS,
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
    utils::{Logical, Rectangle, Transform},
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
            rect: Rectangle::new(output.current_location(), size),
        })
    }

    fn current(&self, state: &JwmWaylandState) -> bool {
        state.outputs.contains(&self.output)
            && !state.soft_disabled_outputs.contains(&self.output.name())
            && Self::snapshot(&self.output).as_ref() == Some(self)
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
        let mut parts = vec![if self.flags & INPUT != 0 {
            "Keys + mouse"
        } else {
            "View only"
        }];
        if self.flags & CLIPBOARD != 0 {
            parts.push("Clipboard");
        }
        match (self.flags & FILE_DROP != 0, self.flags & FILE_SEND != 0) {
            (true, true) => parts.push("Send and receive files by drag"),
            (true, false) => parts.push("Receive files by drag"),
            (false, true) => parts.push("Send files by drag"),
            (false, false) => {}
        }
        if self.flags & AUDIO != 0 {
            parts.push("Audio");
        }
        parts.join(" / ")
    }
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
}

impl Desktop {
    pub(crate) fn controls_seat(&self) -> bool {
        self.share.as_ref().is_some_and(|s| s.flags & INPUT != 0)
    }

    pub(super) fn pending(&self) -> bool {
        self.share.as_ref().is_some_and(|s| s.deadline.is_some())
    }

    pub(super) fn engaged(&self) -> bool {
        self.share.is_some()
    }

    pub(super) fn includes(&self, x: i32, y: i32) -> bool {
        self.share
            .as_ref()
            .is_some_and(|s| s.screens.iter().any(|o| o.rect.contains((x, y))))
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

fn start(
    state: &mut JwmWaylandState,
    owner: &JwmRemoteDesktopV1,
    screens: Vec<Screen>,
    flags: u32,
) {
    if flags & !(INPUT | CLIPBOARD | AUDIO | FILE_DROP | FILE_SEND | CONFIRM_VIEW) != 0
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
    let share = Share {
        owner: owner.clone(),
        screens,
        flags,
        deadline: Some(Instant::now() + Duration::from_secs(CONFIRM_SECONDS)),
        keymap: None,
        frame_ready: Arc::default(),
        cursor: None,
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
            Request::Share { flags } if !owns => {
                if let Some(screens) = data.selected.lock_safe().take() {
                    start(state, owner, screens, flags);
                } else {
                    owner.stopped(INVALID);
                }
                return;
            }
            Request::Motion { x, y } if state.remote_desktop.includes(x, y) => {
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
