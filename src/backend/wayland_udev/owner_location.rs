//! Exact, display-only association of an Eva owner with one native toplevel.
use crate::backend::common_define::WindowId;
use crate::backend::compositor_common::companion_desktop::{
    self, wayland_owner::Expectation as WaylandExpectation,
};
use crate::backend::wayland::state::{JwmWaylandState, client_is_sandboxed};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
    backend::{ClientId, ObjectId},
    protocol::wl_surface::WlSurface,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
};

#[allow(unreachable_pub)]
mod protocol {
    use smithay::reexports::wayland_server;
    use smithay::reexports::wayland_server::protocol::*;
    pub mod __interfaces {
        use smithay::reexports::wayland_server::backend as wayland_backend;
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!(
            "vendor/companion-protocol/src/wayland/jterm-eva-owner-v1.xml"
        );
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!(
        "vendor/companion-protocol/src/wayland/jterm-eva-owner-v1.xml"
    );
}
use protocol::jterm_eva_owner_v1::{self, JtermEvaOwnerV1};

const MAX_TRACKED: usize = 8;
const MAX_WAIT_NS: u64 = 2_000_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Owner {
    uid: u32,
    pid: u32,
    start_ticks: u64,
}

struct NativeSurface {
    client: ClientId,
    object: ObjectId,
    window: WindowId,
    surface: Weak<WlSurface>,
    owner: Owner,
}

impl NativeSurface {
    fn same_lifetime(&self, other: &Self) -> bool {
        self.client == other.client
            && self.object == other.object
            && self.window == other.window
            && self.owner == other.owner
    }

    fn is_mapped(&self, state: &JwmWaylandState) -> bool {
        let Ok(surface) = self.surface.upgrade() else {
            return false;
        };
        surface.id() == self.object
            && surface
                .client()
                .is_some_and(|client| client.id() == self.client)
            && mapped_toplevel(state, &surface) == Some(self.window)
            && process_start_ticks(self.owner.pid) == Some(self.owner.start_ticks)
    }
}

fn mapped_toplevel(state: &JwmWaylandState, surface: &WlSurface) -> Option<WindowId> {
    let window = *state.surface_to_window.get(&surface.id())?;
    (surface.is_alive()
        && state.mapped_windows.contains(&window)
        && state
            .toplevels
            .get(&window)
            .is_some_and(|toplevel| toplevel.wl_surface() == surface))
    .then_some(window)
}

fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks: u64 = stat
        .rsplit_once(") ")?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    (ticks != 0).then_some(ticks)
}

fn valid_challenge(challenge: &str) -> bool {
    challenge.len() == 32
        && challenge
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

struct Observation {
    surface: NativeSurface,
    deadline: u64,
    conflicted: bool,
}

/// Guesses before authentication are bounded separately from the one expected
/// registration, so they cannot make a valid auth-first submission wait.
#[derive(Default)]
pub(crate) struct OwnerLocationState {
    expected: Option<WaylandExpectation>,
    observed: BTreeMap<String, Observation>,
    spent: BTreeMap<String, u64>,
    bound: VecDeque<(String, NativeSurface)>,
}

impl OwnerLocationState {
    fn expire(&mut self, now: u64) {
        self.expected.take_if(|entry| entry.expires_at_ns <= now);
        self.observed.retain(|_, entry| entry.deadline > now);
        self.spent.retain(|_, deadline| *deadline > now);
    }

    pub(crate) fn forget_window(&mut self, window: WindowId) {
        self.bound.retain(|(_, surface)| surface.window != window);
        for entry in self
            .observed
            .values_mut()
            .filter(|entry| entry.surface.window == window)
        {
            entry.conflicted = true;
        }
    }

    fn expect(
        &mut self,
        expected: WaylandExpectation,
        now: u64,
    ) -> Option<(WaylandExpectation, Observation)> {
        self.expire(now);
        if !valid_challenge(&expected.challenge)
            || expected.pid == 0
            || expected.start_ticks == 0
            || expected.expires_at_ns <= now
            || expected.expires_at_ns > now.saturating_add(MAX_WAIT_NS)
            || self.spent.contains_key(&expected.challenge)
            || self.bound.iter().any(|(id, _)| id == &expected.challenge)
        {
            return None;
        }
        if let Some(current) = self
            .expected
            .as_ref()
            .filter(|entry| entry.challenge == expected.challenge)
            && current != &expected
        {
            return None;
        }
        let observed = self.observed.remove(&expected.challenge);
        self.expected = Some(expected);
        self.match_observation(observed?)
    }

    fn observe(
        &mut self,
        challenge: String,
        surface: NativeSurface,
        now: u64,
    ) -> Option<(WaylandExpectation, Observation)> {
        self.expire(now);
        if self.spent.contains_key(&challenge) || self.bound.iter().any(|(id, _)| id == &challenge)
        {
            return None;
        }
        let observed = Observation {
            surface,
            deadline: now.saturating_add(MAX_WAIT_NS),
            conflicted: false,
        };
        if self
            .expected
            .as_ref()
            .is_some_and(|entry| entry.challenge == challenge)
        {
            return self.match_observation(observed);
        }
        if let Some(existing) = self.observed.get_mut(&challenge) {
            existing.conflicted |= !existing.surface.same_lifetime(&observed.surface);
        } else if self.observed.len() < MAX_TRACKED
            && self
                .observed
                .values()
                .all(|entry| entry.surface.client != observed.surface.client)
        {
            self.observed.insert(challenge, observed);
        }
        None
    }

    fn match_observation(
        &mut self,
        observed: Observation,
    ) -> Option<(WaylandExpectation, Observation)> {
        let expected = self.expected.as_ref()?;
        let owner = observed.surface.owner;
        if self.spent.len() >= MAX_TRACKED
            || owner.uid != expected.uid
            || owner.pid != expected.pid
            || owner.start_ticks != expected.start_ticks
        {
            return None;
        }
        let expected = self.expected.take()?;
        self.spent
            .insert(expected.challenge.clone(), expected.expires_at_ns);
        Some((expected, observed))
    }
}

pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<JwmWaylandState, JtermEvaOwnerV1, ()>(1, ());
}

fn bind_pair(state: &mut JwmWaylandState, pair: Option<(WaylandExpectation, Observation)>) {
    let Some((expected, observed)) = pair else {
        return;
    };
    if state.session_locked
        || observed.conflicted
        || !observed.surface.is_mapped(state)
        || companion_desktop::boottime_ns().is_none_or(|now| now >= expected.expires_at_ns)
    {
        return;
    }
    if companion_desktop::wayland_owner::bound(expected.connection, expected.challenge.clone()) {
        if state.owner_location.bound.len() >= MAX_TRACKED {
            state.owner_location.bound.pop_front();
        }
        state
            .owner_location
            .bound
            .push_back((expected.challenge, observed.surface));
    }
}

pub(crate) fn expect(state: &mut JwmWaylandState, expectation: WaylandExpectation) {
    if let Some(now) = companion_desktop::boottime_ns() {
        let pair = state.owner_location.expect(expectation, now);
        bind_pair(state, pair);
    }
}

pub(crate) fn location_window(state: &JwmWaylandState, binding_id: &str) -> Option<WindowId> {
    let (_, surface) = state
        .owner_location
        .bound
        .iter()
        .find(|(id, _)| id == binding_id)?;
    (!state.session_locked && surface.is_mapped(state)).then_some(surface.window)
}

impl GlobalDispatch<JtermEvaOwnerV1, ()> for JwmWaylandState {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<JtermEvaOwnerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        !client_is_sandboxed(&client)
    }
}

impl Dispatch<JtermEvaOwnerV1, ()> for JwmWaylandState {
    fn request(
        state: &mut Self,
        client: &Client,
        _: &JtermEvaOwnerV1,
        request: jterm_eva_owner_v1::Request,
        _: &(),
        display: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let jterm_eva_owner_v1::Request::RegisterSurface { surface, challenge } = request else {
            return;
        };
        if !valid_challenge(&challenge)
            || state.session_locked
            || surface.client().as_ref().map(Client::id) != Some(client.id())
        {
            return;
        }
        let Some(window) = mapped_toplevel(state, &surface) else {
            return;
        };
        let Ok(credentials) = client.get_credentials(display) else {
            return;
        };
        let Ok(pid) = u32::try_from(credentials.pid) else {
            return;
        };
        let Some(start_ticks) = process_start_ticks(pid) else {
            return;
        };
        let Some(now) = companion_desktop::boottime_ns() else {
            return;
        };
        let native = NativeSurface {
            client: client.id(),
            object: surface.id(),
            window,
            surface: surface.downgrade(),
            owner: Owner {
                uid: credentials.uid,
                pid,
                start_ticks,
            },
        };
        let pair = state.owner_location.observe(challenge, native, now);
        bind_pair(state, pair);
    }
}
