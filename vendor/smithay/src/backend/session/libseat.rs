//!
//! Implementation of the [`Session`] trait through the libseat.
//!
//! This requires libseat to be available on the system.

use libseat::{Seat, SeatEvent};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    os::unix::io::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rustix::{fs::OFlags, io::Errno};

use calloop::{
    EventSource, Poll, PostAction, Readiness, Token, TokenFactory,
    channel::{self, Channel},
};

use crate::backend::session::{AsErrno, Event as SessionEvent, Session};

use tracing::{debug, info_span, instrument};

#[derive(Debug)]
struct LibSeatSessionImpl {
    seat: RefCell<Seat>,
    active: Arc<AtomicBool>,
    pauses: Rc<PendingPauses>,
    devices: RefCell<HashMap<RawFd, libseat::Device>>,
}

// Count undelivered Disable events, not changes to the last active bit.
// Even Disable + Enable in one dispatch invalidates a prepared frame.
#[derive(Debug, Default)]
struct PendingPauses(Cell<usize>);

impl PendingPauses {
    fn enqueue(&self, tx: &channel::Sender<SeatEvent>, event: SeatEvent) {
        if let SeatEvent::Disable = event {
            self.0.set(self.0.get() + 1);
        }
        tx.send(event).unwrap();
    }

    fn delivered(&self) {
        self.0.set(self.0.get() - 1);
    }

    fn initially_active(&self, rx: &Channel<SeatEvent>) -> bool {
        // Never consume a Disable here: the notifier must acknowledge it.
        self.0.get() == 0 && matches!(rx.try_recv(), Ok(SeatEvent::Enable))
    }

    fn check(&self, dispatch: impl FnOnce()) -> bool {
        if self.0.get() == 0 {
            dispatch();
        }
        self.0.get() != 0
    }
}

impl Drop for LibSeatSessionImpl {
    fn drop(&mut self) {
        debug!("Closing seat")
    }
}

/// [`Session`] via the libseat
#[derive(Debug, Clone)]
pub struct LibSeatSession {
    internal: Weak<LibSeatSessionImpl>,
    seat_name: String,
    span: tracing::Span,
}

/// `SessionNotifier` via the libseat
#[derive(Debug)]
pub struct LibSeatSessionNotifier {
    internal: Rc<LibSeatSessionImpl>,
    rx: Channel<SeatEvent>,
    token: Option<Token>,
    span: tracing::Span,
}

impl LibSeatSession {
    /// Tries to create a new session via libseat.
    pub fn new() -> Result<(LibSeatSession, LibSeatSessionNotifier), Error> {
        let span = info_span!("backend_session", "type" = "libseat");
        let _guard = span.enter();
        let (tx, rx) = calloop::channel::channel();
        let pauses = Rc::new(PendingPauses::default());

        let seat = {
            let pauses = pauses.clone();
            Seat::open(move |_seat, event| {
                debug!(?event, "Seat callback called");
                pauses.enqueue(&tx, event);
            })
        };

        drop(_guard);
        seat.map(|mut seat| {
            let seat_name = seat.name().to_owned();

            // In some cases enable_seat event is available right after startup
            // so, we can dispatch it
            seat.dispatch(0).unwrap();
            let active = pauses.initially_active(&rx);

            let internal = Rc::new(LibSeatSessionImpl {
                seat: RefCell::new(seat),
                active: Arc::new(AtomicBool::new(active)),
                pauses,
                devices: RefCell::new(HashMap::new()),
            });

            let session = LibSeatSession {
                internal: Rc::downgrade(&internal),
                seat_name,
                span: span.clone(),
            };

            let notifier = LibSeatSessionNotifier {
                internal,
                rx,
                token: None,
                span,
            };

            (session, notifier)
        })
        .map_err(|err| Error::FailedToOpenSession(Errno::from_raw_os_error(err.into())))
    }

    /// Check for a seat revocation that arrived during rendering. Dispatch
    /// without blocking, leaving acknowledgements and ordered session changes
    /// to the notifier. Its channel wakes calloop even if the fd is now empty.
    /// Only an actual Disable vetoes a submission. A seat error by itself
    /// must not conceal a DRM error or permanently stop presentation.
    pub fn poll_pause_pending(&self) -> bool {
        let Some(internal) = self.internal.upgrade() else {
            return false;
        };
        internal.pauses.check(|| {
            if let Err(err) = internal.seat.borrow_mut().dispatch(0) {
                tracing::warn!(?err, "failed to check for a pending seat revocation");
            }
        })
    }
}

impl Session for LibSeatSession {
    type Error = Error;

    #[instrument(parent = &self.span, skip(self))]
    fn open(&mut self, path: &Path, _flags: OFlags) -> Result<OwnedFd, Self::Error> {
        if let Some(session) = self.internal.upgrade() {
            debug!("Opening device: {:?}", path);

            session
                .seat
                .borrow_mut()
                .open_device(&path)
                .map(|device| {
                    let raw_fd = device.as_fd().as_raw_fd();

                    session.devices.borrow_mut().insert(raw_fd, device);

                    // SAFETY: `libseat::Device` does not close fd on drop
                    unsafe { OwnedFd::from_raw_fd(raw_fd) }
                })
                .map_err(|err| Error::FailedToOpenDevice(Errno::from_raw_os_error(err.into())))
        } else {
            Err(Error::SessionLost)
        }
    }

    #[instrument(parent = &self.span, skip(self))]
    fn close(&mut self, fd: OwnedFd) -> Result<(), Self::Error> {
        if let Some(session) = self.internal.upgrade() {
            debug!("Closing device: {:?}", fd);

            if let Some(dev) = session.devices.borrow_mut().remove(&fd.as_fd().as_raw_fd()) {
                session
                    .seat
                    .borrow_mut()
                    .close_device(dev)
                    .map_err(|err| Error::FailedToCloseDevice(Errno::from_raw_os_error(err.into())))
            } else {
                Ok(())
            }
            // `fd` is closed on drop
        } else {
            Err(Error::SessionLost)
        }
    }

    #[instrument(parent = &self.span, skip(self))]
    fn change_vt(&mut self, vt: i32) -> Result<(), Self::Error> {
        if let Some(session) = self.internal.upgrade() {
            debug!("Session switch: {:?}", vt);
            session
                .seat
                .borrow_mut()
                .switch_session(vt)
                .map_err(|err| Error::FailedToChangeVt(Errno::from_raw_os_error(err.into())))
        } else {
            Err(Error::SessionLost)
        }
    }

    fn is_active(&self) -> bool {
        if let Some(internal) = self.internal.upgrade() {
            internal.active.load(Ordering::SeqCst)
        } else {
            false
        }
    }

    fn seat(&self) -> String {
        self.seat_name.clone()
    }
}

impl LibSeatSessionNotifier {
    /// Creates a new session object belonging to this notifier.
    pub fn session(&self) -> LibSeatSession {
        LibSeatSession {
            internal: Rc::downgrade(&self.internal),
            seat_name: self.internal.seat.borrow_mut().name().to_owned(),
            span: self.span.clone(),
        }
    }
}

impl EventSource for LibSeatSessionNotifier {
    type Event = SessionEvent;
    type Metadata = ();
    type Ret = ();
    type Error = Error;

    #[profiling::function]
    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        mut callback: F,
    ) -> Result<PostAction, Error>
    where
        F: FnMut(SessionEvent, &mut ()),
    {
        let internal = &self.internal;
        let mut deliver = |event| match event {
            SeatEvent::Enable => {
                internal.active.store(true, Ordering::SeqCst);
                callback(SessionEvent::ActivateSession, &mut ());
            }
            SeatEvent::Disable => {
                internal.pauses.delivered();
                internal.active.store(false, Ordering::SeqCst);
                // Pause even when acknowledging the handoff fails. The
                // device can already have been revoked by the seat manager.
                if let Err(err) = internal.seat.borrow_mut().disable() {
                    tracing::error!(?err, "failed to acknowledge seat disable");
                }
                callback(SessionEvent::PauseSession, &mut ());
            }
        };
        if Some(token) == self.token {
            internal
                .seat
                .borrow_mut()
                .dispatch(0)
                .map_err(|_| Error::SessionLost)?;
            // The channel's ping has a different calloop token. Waiting for
            // that token leaves a whole dispatch turn in which the seat may
            // have revoked DRM master but the compositor still sees it active.
            // Deliver after releasing the seat borrow so callbacks can close
            // or reopen devices. A later ping finds these events consumed.
            while let Ok(event) = self.rx.try_recv() {
                deliver(event);
            }
            return Ok(PostAction::Continue);
        }

        self.rx
            .process_events(readiness, token, |event, _| match event {
                channel::Event::Msg(event) => deliver(event),
                channel::Event::Closed => {
                    // Tx is stored inside of Seat, and Rc<Seat> is stored in LibSeatSessionNotifier so this is unreachable
                }
            })
            .map_err(|_| Error::SessionLost)
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.rx.register(poll, factory)?;

        self.token = Some(factory.token());
        let mut seat = self.internal.seat.borrow_mut();
        // Safety: the seat fd cannot be close without removing the LibSeatSessionNotifier from the event loop
        unsafe {
            poll.register(
                seat.get_fd().unwrap(),
                calloop::Interest::READ,
                calloop::Mode::Level,
                self.token.unwrap(),
            )
        }
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.rx.reregister(poll, factory)?;

        self.token = Some(factory.token());
        let mut seat = self.internal.seat.borrow_mut();
        poll.reregister(
            seat.get_fd().unwrap(),
            calloop::Interest::READ,
            calloop::Mode::Level,
            self.token.unwrap(),
        )
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.rx.unregister(poll)?;

        self.token = None;
        let mut seat = self.internal.seat.borrow_mut();
        poll.unregister(seat.get_fd().unwrap())
    }
}

/// Errors related to direct/tty sessions
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Failed to open session
    #[error("Failed to open session: {0}")]
    FailedToOpenSession(Errno),

    /// Failed to open device
    #[error("Failed to open device: {0}")]
    FailedToOpenDevice(Errno),

    /// Failed to close device
    #[error("Failed to close device: {0}")]
    FailedToCloseDevice(Errno),

    /// Failed to close device
    #[error("Failed to change vt: {0}")]
    FailedToChangeVt(Errno),

    /// Session is already closed,
    #[error("Session is already closed")]
    SessionLost,
}

impl AsErrno for Error {
    fn as_errno(&self) -> Option<i32> {
        match self {
            &Self::FailedToOpenSession(errno)
            | &Self::FailedToOpenDevice(errno)
            | &Self::FailedToCloseDevice(errno)
            | &Self::FailedToChangeVt(errno) => Some(errno.raw_os_error()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_queued_disable_blocks_submission() {
        let pauses = PendingPauses::default();
        let (tx, rx) = channel::channel();
        // Same VT, a failed request or an unrelated wakeup is no veto.
        assert!(!pauses.check(|| {}));
        assert!(!pauses.check(|| pauses.enqueue(&tx, SeatEvent::Enable)));
        assert!(pauses.initially_active(&rx));
        pauses.enqueue(&tx, SeatEvent::Disable);
        assert!(!pauses.initially_active(&rx));
        assert!(pauses.check(|| panic!("a known pause needs no more dispatch")));
        assert!(matches!(rx.try_recv(), Ok(SeatEvent::Disable)));
        pauses.delivered();
        assert!(!pauses.check(|| {}));
    }

    #[test]
    fn polling_during_render_preserves_order_and_wakes_the_notifier() {
        use std::time::Duration;

        let (tx, rx) = channel::channel();
        let pauses = PendingPauses::default();
        let mut event_loop = calloop::EventLoop::<Vec<SeatEvent>>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(rx, |event, _, seen| {
                if let channel::Event::Msg(event) = event {
                    seen.push(event);
                }
            })
            .unwrap();
        // An external VT switch and return during one render still veto
        // that frame. The seat fd itself need not become readable again.
        assert!(pauses.check(|| {
            pauses.enqueue(&tx, SeatEvent::Disable);
            pauses.enqueue(&tx, SeatEvent::Enable);
            pauses.enqueue(&tx, SeatEvent::Disable);
        }));
        let mut seen = Vec::new();
        event_loop.dispatch(Duration::ZERO, &mut seen).unwrap();
        assert!(matches!(
            seen.as_slice(),
            [SeatEvent::Disable, SeatEvent::Enable, SeatEvent::Disable]
        ));
        pauses.delivered();
        assert!(pauses.check(|| {}));
        pauses.delivered();
        assert!(!pauses.check(|| {}));
    }
}
