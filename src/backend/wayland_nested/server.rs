//! Create the private Wayland display, client queue and calloop sources.
//! Each host stores the returned display *after* its EGL renderer so it
//! stays alive through renderer teardown.

use super::{Host, NestedState};
use crate::backend::error::BackendError;
use crate::backend::wayland::state::JwmWaylandState;
use crate::child_environment::ChildEnvironment;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, Mode, PostAction, channel};
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) struct Server {
    pub(crate) child_environment: ChildEnvironment,
    pub(crate) event_loop: EventLoop<'static, JwmWaylandState>,
    pub(crate) state: Box<NestedState>,
    pub(crate) flush_pending: Arc<AtomicBool>,
    pub(crate) display: Rc<RefCell<Display<JwmWaylandState>>>,
    pub(crate) display_handle: DisplayHandle,
}

impl Server {
    pub(crate) fn new(host: Host) -> Result<Self, BackendError> {
        let child_environment = ChildEnvironment::for_nested_host();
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
            event_loop
                .handle()
                .insert_source(
                    Generic::new(wayland_poll_fd, Interest::READ, Mode::Level),
                    move |_, _, state| {
                        if let Err(err) = display.borrow_mut().dispatch_clients(state) {
                            log::warn!("wayland dispatch_clients failed: {err:?}");
                        }
                        state.finish_ime_key_releases();
                        state.request_client_flush();
                        Ok(PostAction::Continue)
                    },
                )
                .map_err(|e| {
                    BackendError::Message(format!(
                        "calloop insert_source(wayland display) failed: {e}"
                    ))
                })?;
        }

        let (wayland_state, socket_name) = JwmWaylandState::init(
            &display_handle,
            event_loop.handle(),
            Arc::new(Mutex::new(VecDeque::new())),
            flush_tx,
            flush_pending.clone(),
            host.name().to_owned(),
            true,
            // Neither nested frame loop drains the capture queues;
            // do not advertise capture globals clients could never complete.
            false,
        )
        .map_err(|e| BackendError::Message(format!("wayland init failed: {e}")))?;

        // A nested host must keep its own WAYLAND_DISPLAY while opening
        // its window. Only child processes connect to the private socket.
        if let Some(name) = socket_name {
            child_environment.set("WAYLAND_DISPLAY", name);
        }
        Ok(Self {
            child_environment,
            event_loop,
            state: Box::new(NestedState::new(wayland_state)),
            flush_pending,
            display,
            display_handle,
        })
    }

    pub(crate) fn start_xwayland(&self, enabled: bool) -> Result<(), BackendError> {
        crate::backend::wayland::xwayland::start_nested(
            &self.display_handle,
            self.event_loop.handle(),
            self.child_environment.clone(),
            enabled,
        )
    }
}

/// Retire client buffers while the renderer is still bound. In particular,
/// Mesa's wl_drm buffer destructors need their EGL state even after the event
/// loop stops. The wl_display itself must survive the later EGL unbind.
pub(crate) fn disconnect_clients(display: &DisplayHandle) {
    use smithay::reexports::wayland_server::backend::DisconnectReason;

    let backend = display.backend_handle();
    // with_all_clients holds the backend lock. Disconnect outside the visit.
    let mut clients = Vec::new();
    backend.with_all_clients(|id| clients.push(id));
    for id in clients {
        backend.kill_client(id, DisconnectReason::ConnectionClosed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn nested_shutdown_retires_only_its_clients_while_the_display_is_live() {
        let display = Display::<()>::new().unwrap();
        let other = Display::<()>::new().unwrap();
        let handle = display.handle();
        let mut backend = handle.backend_handle();
        let mut host = other.handle().backend_handle();
        let (peer, _outer) = UnixStream::pair().unwrap();
        let outer = host.insert_client(peer, Arc::new(())).unwrap();
        for count in [0, 1, 4] {
            let mut connections = Vec::new();
            for _ in 0..count {
                let (peer, stream) = UnixStream::pair().unwrap();
                connections.push((backend.insert_client(peer, Arc::new(())).unwrap(), stream));
            }
            let mut visited = Vec::new();
            backend.with_all_clients(|id| visited.push(id));
            assert_eq!(visited.len(), count);
            assert!(connections.iter().all(|(id, _)| visited.contains(id)));
            disconnect_clients(&handle);
            for (id, _) in connections {
                assert!(backend.get_client_data(id).is_err());
            }
            backend.with_all_clients(|_| panic!("client left on nested display"));
            assert!(host.get_client_data(outer.clone()).is_ok());
        }
    }
}
