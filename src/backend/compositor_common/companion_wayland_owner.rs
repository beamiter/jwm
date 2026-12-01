//! Native Wayland locator messaging, independent of X11 retirement traffic.
use crate::backend::update_notifier::AsyncUpdateNotifier;
use companion_protocol::{OwnerLocation, Request};
use std::{
    collections::VecDeque,
    sync::{Mutex, OnceLock},
};

const LIMIT: usize = 8;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Expectation {
    pub connection: u64,
    pub challenge: String,
    pub uid: u32,
    pub pid: u32,
    pub start_ticks: u64,
    pub expires_at_ns: u64,
}

pub(crate) enum Command {
    Expect(Expectation),
    Locate {
        connection: u64,
        request_id: String,
        binding_id: String,
    },
}

#[derive(Default)]
struct Queues {
    commands: VecDeque<Command>,
    replies: VecDeque<Request>,
    connection: u64,
}

impl Queues {
    fn reply(&mut self, connection: u64, request: Request) -> bool {
        if self.connection != connection || self.replies.len() >= LIMIT {
            return false;
        }
        self.replies.push_back(request);
        true
    }

    fn disconnected(&mut self) {
        self.connection = self.connection.saturating_add(1);
        self.commands.clear();
        self.replies.clear();
    }
}

struct Worker {
    queues: Mutex<Queues>,
    notify: AsyncUpdateNotifier,
}

static WORKER: OnceLock<Worker> = OnceLock::new();

pub(crate) fn start(notify: AsyncUpdateNotifier) {
    let _ = WORKER.set(Worker {
        queues: Mutex::default(),
        notify,
    });
}

pub(crate) fn enabled() -> bool {
    WORKER.get().is_some()
}

pub(crate) fn expect(challenge: String, uid: u32, pid: u32, start_ticks: u64, expires_at_ns: u64) {
    enqueue(|connection| {
        Command::Expect(Expectation {
            connection,
            challenge,
            uid,
            pid,
            start_ticks,
            expires_at_ns,
        })
    });
}

pub(crate) fn locate(request_id: String, binding_id: String) {
    if companion_protocol::identifier(&request_id) && companion_protocol::identifier(&binding_id) {
        enqueue(|connection| Command::Locate {
            connection,
            request_id,
            binding_id,
        });
    }
}

fn enqueue(make: impl FnOnce(u64) -> Command) {
    if let Some(worker) = WORKER.get() {
        let mut queues = worker.queues.lock().unwrap();
        if queues.commands.len() < LIMIT {
            let connection = queues.connection;
            queues.commands.push_back(make(connection));
            worker.notify.notify();
        }
    }
}

pub(crate) fn has_commands() -> bool {
    WORKER
        .get()
        .is_some_and(|worker| !worker.queues.lock().unwrap().commands.is_empty())
}

pub(crate) fn commands() -> Vec<Command> {
    WORKER
        .get()
        .map(|worker| worker.queues.lock().unwrap().commands.drain(..).collect())
        .unwrap_or_default()
}

fn reply(connection: u64, request: Request) -> bool {
    WORKER
        .get()
        .is_some_and(|worker| worker.queues.lock().unwrap().reply(connection, request))
}

pub(crate) fn bound(connection: u64, challenge: String) -> bool {
    reply(connection, Request::WaylandOwnerBound { challenge })
}

pub(crate) fn located(
    connection: u64,
    request_id: String,
    binding_id: String,
    location: Option<OwnerLocation>,
) {
    reply(
        connection,
        Request::WaylandPreviousOwnerLocated {
            request_id,
            binding_id,
            location: location.filter(OwnerLocation::valid),
        },
    );
}

pub(crate) fn replies() -> Vec<Request> {
    WORKER
        .get()
        .map(|worker| worker.queues.lock().unwrap().replies.drain(..).collect())
        .unwrap_or_default()
}

pub(crate) fn disconnected() {
    if let Some(worker) = WORKER.get() {
        worker.queues.lock().unwrap().disconnected();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_desktop_connection_cannot_send_a_previous_connection_reply() {
        let mut queues = Queues::default();
        let receipt = || Request::WaylandOwnerBound {
            challenge: "old-challenge".into(),
        };
        let connection = queues.connection;
        assert!(queues.reply(connection, receipt()));
        queues.disconnected();
        assert!(queues.replies.is_empty());
        assert!(!queues.reply(connection, receipt()));
        assert!(queues.reply(queues.connection, receipt()));
    }
}
