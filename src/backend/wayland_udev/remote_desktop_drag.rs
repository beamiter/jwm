//! A COPY from a native application selected by the consented remote seat.
//! Track only an implicit grab created here. A physical or touch drag, an
//! unrelated selection and a new grab with the same focus are ineligible.
use super::{CLIPBOARD, INPUT, JwmWaylandState, MAX_AGE, Site, URI_LIST_MIME, whole_desktop};
pub(crate) use crate::remote_desktop_protocol::server::jwm_remote_file_drag_v1::JwmRemoteFileDragV1 as Object;
use crate::{
    backend::clipboard_offer::is_secret,
    remote_desktop_protocol::{FILE_SEND, server::jwm_remote_file_drag_v1::Request},
};
use smithay::{
    backend::input::InputTime,
    input::{
        dnd::{DnDGrab, DndAction, Source, SourceMetadata},
        pointer::{ClickGrab, GrabStartData},
    },
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, Resource,
        backend::ClientId,
        protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial},
};
use std::{
    any::Any,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const PRIMARY: u32 = 272;
const REQUIRED: u32 = INPUT | CLIPBOARD | FILE_SEND;
const READ_LIMIT: Duration = Duration::from_secs(5);
type RemoteGrab = DnDGrab<JwmWaylandState, Tracked, WlSurface>;

fn allowed(state: &JwmWaylandState) -> bool {
    state.popup_grab_toplevel.is_none()
        && state.remote_desktop.share.as_ref().is_some_and(|share| {
            share.flags & REQUIRED == REQUIRED
                && share.deadline.is_none()
                && share.frame_ready.load(Ordering::Acquire)
                && share.live(state)
                && whole_desktop(state, &share.screens)
        })
}

fn eligible(metadata: &SourceMetadata) -> bool {
    metadata.dnd_actions.contains(&DndAction::Copy)
        && metadata.mime_types.iter().any(|t| t == URI_LIST_MIME)
        && !is_secret(&metadata.mime_types)
}

// Keep Smithay in charge of every ordinary drag. Only a verified outside
// release replaces the in-desktop destination. In that case unset_grab
// must withdraw the local offer without cancelling the original source.
#[derive(Clone)]
pub(crate) struct Tracked {
    source: WlDataSource,
    redirected: Arc<AtomicBool>,
}

impl IsAlive for Tracked {
    fn alive(&self) -> bool {
        self.source.is_alive()
    }
}

impl Source for Tracked {
    fn metadata(&self) -> Option<SourceMetadata> {
        self.source.metadata()
    }

    fn accepted(&self, mime: Option<String>) {
        self.source.accepted(mime);
    }

    fn choose_action(&self, action: DndAction) {
        self.source.choose_action(action);
    }

    fn send(&self, mime: &str, fd: OwnedFd) {
        Source::send(&self.source, mime, fd);
    }

    fn drop_performed(&self) {
        self.source.drop_performed();
    }

    fn cancel(&self) {
        if !self.redirected.load(Ordering::Acquire) {
            self.source.cancel();
        }
    }

    fn finished(&self) {
        self.source.finished();
    }
}

struct Press {
    serial: Serial,
    at: Point<i32, Logical>,
    site: Site,
    until: Instant,
    drag: Option<Tracked>,
}

impl Press {
    fn new(state: &JwmWaylandState) -> Option<Self> {
        if !allowed(state) {
            return None;
        }
        let pointer = state.seat.get_pointer()?;
        let (serial, start) = pointer.with_grab(|serial, grab| {
            grab.is::<ClickGrab<JwmWaylandState>>()
                .then(|| (serial, grab.start_data().clone()))
        })??;
        let at = start.location.to_i32_floor();
        let site = Site::application(state, at)?;
        if start.button != PRIMARY || start.focus?.0 != site.surface {
            return None;
        }
        Some(Self {
            serial,
            at,
            site,
            until: Instant::now() + MAX_AGE,
            drag: None,
        })
    }

    fn current(&self, state: &JwmWaylandState) -> bool {
        Instant::now() < self.until
            && allowed(state)
            && Site::application(state, self.at).as_ref() == Some(&self.site)
    }
}

#[derive(Default)]
pub(in crate::backend::wayland_udev) struct Outgoing {
    press: Option<Box<Press>>,
    reading: Option<Reading>,
}

struct Reading {
    object: Object,
    source: WlDataSource,
    until: Instant,
}

impl Reading {
    fn current(&self, state: &JwmWaylandState) -> bool {
        self.object.is_alive()
            && self.source.is_alive()
            && Instant::now() < self.until
            && allowed(state)
            && self.source.metadata().is_some_and(|m| eligible(&m))
    }

    fn cancel(self) {
        if self.source.is_alive() {
            self.source.cancel();
        }
        if self.object.is_alive() {
            self.object.stopped();
        }
    }
}

impl Outgoing {
    pub(in crate::backend::wayland_udev) fn cancel(&mut self) {
        self.press = None;
        if let Some(read) = self.reading.take() {
            read.cancel();
        }
    }
}

pub(in crate::backend::wayland_udev) fn button(state: &mut JwmWaylandState, primary_alone: bool) {
    state.remote_desktop.outgoing.press = if primary_alone {
        Press::new(state).map(Box::new)
    } else {
        None
    };
}

pub(crate) fn offered<S: Source>(
    state: &mut JwmWaylandState,
    source: &S,
    start: &GrabStartData<JwmWaylandState>,
    serial: Serial,
) -> Option<Tracked> {
    let press = state.remote_desktop.outgoing.press.as_ref()?;
    let source = (source as &dyn Any).downcast_ref::<WlDataSource>()?;
    if press.serial != serial
        || !press.current(state)
        || press.drag.is_some()
        || start.button != PRIMARY
        || start.focus.as_ref()?.0 != press.site.surface
        || !source.id().same_client_as(&press.site.surface.id())
        || source.version() < 3
        || !source.is_alive()
    {
        return None;
    }
    let tracked = Tracked {
        source: source.clone(),
        redirected: Arc::default(),
    };
    state.remote_desktop.outgoing.press.as_mut()?.drag = Some(tracked.clone());
    Some(tracked)
}

pub(in crate::backend::wayland_udev) fn cancel_grab(state: &mut JwmWaylandState) {
    state.remote_desktop.outgoing.press = None;
    if let Some(pointer) = state.seat.get_pointer()
        && pointer.with_grab(|_, grab| grab.is::<RemoteGrab>()) == Some(true)
    {
        pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), InputTime::now());
    }
}

pub(in crate::backend::wayland_udev) fn check(state: &mut JwmWaylandState) {
    if state
        .remote_desktop
        .outgoing
        .reading
        .as_ref()
        .is_some_and(|r| !r.current(state))
        && let Some(read) = state.remote_desktop.outgoing.reading.take()
    {
        read.cancel();
    }
}

fn redirect(state: &mut JwmWaylandState, object: &Object) -> Option<Reading> {
    let press = state.remote_desktop.outgoing.press.take()?;
    let source = press.drag.as_ref()?;
    let pointer = state.seat.get_pointer()?;
    if !object.is_alive()
        || !press.current(state)
        || state.remote_desktop.outgoing.reading.is_some()
        || pointer.with_grab(|serial, grab| serial == press.serial && grab.is::<RemoteGrab>())
            != Some(true)
        || !source.alive()
        || !eligible(&source.metadata()?)
    {
        return None;
    }
    // Both ends originate here. Neither peer can choose the descriptor
    // handed to a file manager. The compositor never waits on a pipe.
    let (reader, writer) = UnixStream::pair().ok()?;
    source.redirected.store(true, Ordering::Release);
    pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), InputTime::now());
    let source = source.source.clone();
    source.accepted(Some(URI_LIST_MIME.into()));
    source.choose_action(DndAction::Copy);
    source.drop_performed();
    Source::send(&source, URI_LIST_MIME, writer.into());
    object.receive(reader.as_fd());
    Some(Reading {
        object: object.clone(),
        source,
        until: Instant::now() + READ_LIMIT,
    })
}

pub(in crate::backend::wayland_udev) fn release(
    state: &mut JwmWaylandState,
    object: Object,
    held: bool,
) {
    if held && let Some(read) = redirect(state, &object) {
        state.remote_desktop.outgoing.reading = Some(read);
    } else {
        if held {
            cancel_grab(state);
        }
        if object.is_alive() {
            object.stopped();
        }
    }
}

impl Dispatch<Object, ()> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _: &Client,
        object: &Object,
        request: Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let Some(read) = state
            .remote_desktop
            .outgoing
            .reading
            .take_if(|r| r.object == *object)
        else {
            return;
        };
        if matches!(request, Request::Finish) && read.current(state) {
            read.source.finished();
            object.done();
        } else {
            read.cancel();
        }
        state.request_client_flush();
    }

    fn destroyed(state: &mut Self, _: ClientId, object: &Object, _: &()) {
        if let Some(read) = state
            .remote_desktop
            .outgoing
            .reading
            .take_if(|r| r.object == *object)
        {
            read.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_non_private_uri_list_with_an_explicit_copy_action_can_leave() {
        let mut m = SourceMetadata::default();
        m.mime_types.push(URI_LIST_MIME.into());
        assert!(!eligible(&m));
        m.dnd_actions.push(DndAction::Move);
        assert!(!eligible(&m));
        m.dnd_actions.push(DndAction::Copy);
        assert!(eligible(&m));
        m.mime_types.push("application/x-secret".into());
        assert!(!eligible(&m));
        m.mime_types = vec!["text/plain".into()];
        assert!(!eligible(&m));
    }
}
