//! Nested hosts already dispatch on the output clock. Sample the handler's
//! level-triggered fd on each quiet dispatch without consuming it or adding
//! another event source. The handler drains the queues in its usual order.
use super::Scene;
use crate::backend::api::{Backend, EventHandler};
use crate::backend::error::BackendError;
use crate::backend::update_notifier::AsyncUpdateNotifier;
use crate::backend::wayland::state::JwmWaylandState;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

/// Finish every dispatch, including one that skips WM maintenance. Return
/// whether a surface or overlay needs per-frame updates.
pub(crate) fn finish_dispatch(state: &mut JwmWaylandState, scene: &Scene) -> bool {
    // Policy has seen every set/unset_maximized. Reply to any it dropped
    // so no xdg client waits on a missing configure.
    if state.flush_owed_xdg_state_replies() {
        state.request_client_flush();
    }
    // Taskbar handles follow each window to its output.
    if state.sync_foreign_toplevel_outputs() {
        state.request_client_flush();
    }
    state.needs_redraw || state.session_locked || scene.needs_policy_updates()
}

pub(crate) struct PolicyUpdates {
    readiness: Option<OwnedFd>,
    deadline: Option<Instant>,
}

impl PolicyUpdates {
    pub(crate) fn new(
        handler: &dyn EventHandler,
        clipboard: &mut Option<AsyncUpdateNotifier>,
    ) -> Self {
        let readiness = handler.duplicate_update_readiness_fd();
        *clipboard = readiness
            .as_ref()
            .and_then(|_| handler.async_update_notifier());
        Self {
            readiness: readiness.filter(|_| clipboard.is_some()),
            deadline: None,
        }
    }

    pub(crate) fn run_if_due(
        &mut self,
        handler: &mut dyn EventHandler,
        backend: &mut dyn Backend,
        active: bool,
        start: Instant,
    ) -> Result<(), BackendError> {
        if self.due(handler, active, start) {
            handler.update(backend)?;
            self.updated(handler, active, start);
        }
        Ok(())
    }

    fn due(&self, handler: &dyn EventHandler, active: bool, now: Instant) -> bool {
        let (Some(fd), Some(deadline)) = (&self.readiness, self.deadline) else {
            return true;
        };
        if active
            || now >= deadline
            || !handler.async_update_readiness_healthy()
            || handler.needs_tick()
        {
            return true;
        }

        // The handler drains the aggregate after its individual queues.
        // On EINTR, hangup or any error keep the original per-frame update.
        let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        !matches!(poll(&mut fds, PollTimeout::ZERO), Ok(0))
    }

    fn updated(&mut self, handler: &dyn EventHandler, active: bool, start: Instant) {
        // Keep one normal update after the last active frame. Even a fully
        // signalled quiet session checks again on the first dispatch at
        // or after 100 ms, or earlier if the handler has a closer deadline.
        self.deadline = if active || self.readiness.is_none() {
            None
        } else {
            handler
                .next_wakeup()
                .map(|wait| start + wait.min(Duration::from_millis(100)))
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::BackendEvent;

    struct Handler {
        notify: AsyncUpdateNotifier,
        watch: bool,
        publish: bool,
        tick: bool,
        wait: Option<Duration>,
    }
    impl EventHandler for Handler {
        fn handle_event(
            &mut self,
            _: &mut dyn Backend,
            _: BackendEvent,
        ) -> Result<(), BackendError> {
            unreachable!()
        }
        fn update(&mut self, _: &mut dyn Backend) -> Result<(), BackendError> {
            unreachable!()
        }
        fn should_exit(&self) -> bool {
            false
        }
        fn needs_tick(&self) -> bool {
            self.tick
        }
        fn next_wakeup(&self) -> Option<Duration> {
            self.wait
        }
        fn duplicate_update_readiness_fd(&self) -> Option<OwnedFd> {
            if !self.watch {
                return None;
            }
            self.notify.as_fd().try_clone_to_owned().ok()
        }
        fn async_update_notifier(&self) -> Option<AsyncUpdateNotifier> {
            self.publish.then(|| self.notify.clone())
        }
        fn async_update_readiness_healthy(&self) -> bool {
            self.notify.is_healthy()
        }
    }

    #[test]
    fn quiet_host_observes_worker_and_clipboard_wakes_until_the_handler_drains_them() {
        let notify = AsyncUpdateNotifier::new().unwrap();
        let mut h = Handler {
            notify: notify.clone(),
            watch: true,
            publish: true,
            tick: false,
            wait: Some(Duration::from_secs(3)),
        };
        let mut clipboard = None;
        let mut updates = PolicyUpdates::new(&h, &mut clipboard);
        let now = Instant::now();
        assert!(updates.due(&h, false, now));
        updates.updated(&h, false, now);
        assert!(!updates.due(&h, false, now + Duration::from_millis(99)));
        assert!(updates.due(&h, false, now + Duration::from_millis(100)));
        for _ in 0..32 {
            assert!(clipboard.as_ref().unwrap().notify());
            assert!(notify.notify());
            assert!(updates.due(&h, false, now));
            assert!(updates.due(&h, false, now));
            assert_eq!(notify.drain().unwrap(), 2);
            updates.updated(&h, false, now);
            assert!(!updates.due(&h, false, now));
        }
        h.wait = Some(Duration::from_millis(7));
        updates.updated(&h, false, now);
        assert!(updates.due(&h, false, now + Duration::from_millis(7)));
        assert!(updates.due(&h, true, now));
        updates.updated(&h, true, now);
        assert!(updates.due(&h, false, now));
        updates.updated(&h, false, now);
        assert!(!updates.due(&h, false, now));
        h.tick = true;
        assert!(updates.due(&h, false, now));
        h.tick = false;
        notify.mark_unhealthy();
        assert!(updates.due(&h, false, now));
    }

    #[test]
    fn unavailable_readiness_or_deadline_preserves_frame_updates() {
        let now = Instant::now();
        let mut clipboard = None;
        for (watch, publish, wait) in [
            (true, true, None),
            (true, true, Some(Duration::ZERO)),
            (true, false, Some(Duration::from_secs(1))),
            (false, true, Some(Duration::from_secs(1))),
        ] {
            let h = Handler {
                notify: AsyncUpdateNotifier::new().unwrap(),
                watch,
                publish,
                tick: false,
                wait,
            };
            let mut updates = PolicyUpdates::new(&h, &mut clipboard);
            assert_eq!(clipboard.is_some(), watch && publish);
            updates.updated(&h, false, now);
            assert!(updates.due(&h, false, now));
        }
    }

    #[test]
    fn closed_readiness_source_never_suppresses_maintenance() {
        let now = Instant::now();
        let h = Handler {
            notify: AsyncUpdateNotifier::new().unwrap(),
            watch: true,
            publish: true,
            tick: false,
            wait: Some(Duration::from_secs(1)),
        };
        let (read, write) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut updates = PolicyUpdates {
            readiness: Some(read.into()),
            deadline: None,
        };
        updates.updated(&h, false, now);
        assert!(!updates.due(&h, false, now));
        drop(write);
        assert!(updates.due(&h, false, now));
    }
}
