//! Private Linux runtime sockets. Only applications explicitly selected by the
//! local user get a listener. Native windows and tabs require a separate
//! local grant. There is no fallback to desktop input or shell keystrokes.
//! Registrations disappear on disconnect, including crashes.
use super::wire::{self, App, OpenTarget, Pane, Reply, Request};
use jwm::remote::RemoteResult;
use jwm::remote::relay::terminal::Route;
use jwm::remote::relay_setup::ensure_private_dir;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_secs(2);
const LOCAL_TIMEOUT: Duration = Duration::from_millis(1500);
const PEER_TIMEOUT: Duration = Duration::from_millis(4500);
const MAX_PROCESSES: usize = 32;

struct Call {
    // Shared inputs are conditional even if another publisher (for example
    // a paired phone) has a write already queued on this owner.
    turn: Option<(Arc<AtomicU64>, u64)>,
    command: Request,
    expires: Instant,
    reply: mpsc::SyncSender<Reply>,
}

#[derive(Default, Eq, PartialEq)]
pub(super) struct Workspace {
    pub panes: Vec<Pane>,
    pub windows: BTreeSet<App>,
    pub tabs: BTreeSet<String>,
    pub chords: BTreeSet<String>,
}

impl From<Vec<Pane>> for Workspace {
    fn from(panes: Vec<Pane>) -> Self {
        Self {
            panes,
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct State {
    owners: BTreeMap<u64, Owner>,
    allow_open: bool,
    login_service: bool,
    windows: BTreeSet<App>,
    last_open: Option<Instant>,
    // Changed on registration, retirement or any published pane difference.
    // A heartbeat with an identical catalog must not wake the phone UI.
    revision: u64,
}

struct Owner {
    turns: BTreeMap<String, Weak<AtomicU64>>,
    workspace: Workspace,
    channel: mpsc::SyncSender<Call>,
}

impl State {
    fn lookup(&self, id: &str) -> Option<(u64, &Owner, &Pane)> {
        let mut matches = self.owners.iter().filter_map(|(lease, owner)| {
            let pane = owner.workspace.panes.iter().find(|pane| pane.id == id)?;
            Some((*lease, owner, pane))
        });
        let found = matches.next()?;
        matches.next().is_none().then_some(found)
    }

    fn panes(&self) -> Vec<Pane> {
        if self.owners.len() == 1 {
            // Each individual catalog already passed the size and ID checks.
            return self.owners.values().next().unwrap().workspace.panes.clone();
        }
        // Filter conflicts before capping the list. Even a duplicate beyond
        // the cap would prevent dispatch, and forwarding both IDs would make
        // a remote gateway reject the entire machine's catalog.
        let mut seen = BTreeSet::new();
        let mut conflicts = BTreeSet::new();
        for pane in self
            .owners
            .values()
            .flat_map(|owner| &owner.workspace.panes)
        {
            if !seen.insert(&pane.id) {
                conflicts.insert(&pane.id);
            }
        }
        let mut panes: Vec<_> = self
            .owners
            .values()
            .flat_map(|owner| {
                owner
                    .workspace
                    .panes
                    .iter()
                    .filter(|pane| !conflicts.contains(&pane.id))
                    .enumerate()
            })
            .collect();
        if panes.len() > wire::MAX_PANES {
            // Give every process its first pane before taking seconds.
            panes.sort_by_key(|(index, _)| *index);
            panes.truncate(wire::MAX_PANES);
        }
        panes.into_iter().map(|(_, pane)| pane.clone()).collect()
    }
}

struct Lease<'a> {
    id: u64,
    directory: &'a Directory,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut state = self.directory.state.lock().unwrap();
        state.owners.remove(&self.id);
        state.revision += 1;
    }
}

impl Lease<'_> {
    fn publish(&self, entries: impl Into<Workspace>) {
        let entries = entries.into();
        let mut state = self.directory.state.lock().unwrap();
        let owner = state.owners.get_mut(&self.id).unwrap();
        if owner.workspace != entries {
            owner.workspace = entries;
            state.revision += 1;
        }
    }

    fn dispatch(
        &self,
        call: Call,
        stop: &AtomicBool,
        exchange: impl FnOnce(&Request, Instant) -> RemoteResult<Reply>,
    ) -> RemoteResult<()> {
        // The worker can be waiting for a catalog when a call is queued.
        // Check the refreshed identity and permission just before sending.
        let reply = if stop.load(Ordering::Acquire) {
            Reply::Gone
        } else if let Err(reason) = self.directory.route(&call.command, Some(self.id)) {
            reason
        } else if Instant::now() >= call.expires {
            Reply::Busy
        } else if let Request::Write { pane, .. } = &call.command {
            let tracked = self.directory.state.lock().unwrap().owners[&self.id]
                .turns
                .get(pane)
                .and_then(Weak::upgrade);
            if call.turn.as_ref().is_some_and(|(room, expected)| {
                tracked.as_ref().is_none_or(|current| {
                    !Arc::ptr_eq(current, room) || current.load(Ordering::Acquire) != *expected
                })
            }) {
                Reply::Gone
            } else {
                // This worker is the single point at which writes from
                // the phone and all shared-session clients are ordered.
                let reply = exchange(&call.command, call.expires)?;
                if let Some(turn) = tracked
                    && !matches!(
                        reply,
                        Reply::Gone | Reply::Busy | Reply::ReadOnly | Reply::Invalid
                    )
                {
                    turn.fetch_add(1, Ordering::Release);
                }
                reply
            }
        } else {
            exchange(&call.command, call.expires)?
        };
        let _ = call.reply.send(reply);
        Ok(())
    }
}

pub(super) struct Directory {
    state: Mutex<State>,
    control: bool,
    remote: bool,
}

impl Directory {
    pub fn new(control: bool, remote: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            control,
            remote,
        })
    }

    pub fn catalog(&self) -> (bool, Vec<Pane>) {
        let (_, online, panes) = self.snapshot();
        (online, panes)
    }

    pub fn revision(&self) -> u64 {
        self.state.lock().unwrap().revision
    }

    pub fn snapshot(&self) -> (u64, bool, Vec<Pane>) {
        let (revision, online, workspace) = self.workspace();
        (revision, online, workspace.panes)
    }

    pub fn workspace(&self) -> (u64, bool, Workspace) {
        let state = self.state.lock().unwrap();
        let revision = state.revision;
        let online = !self.remote || !state.owners.is_empty();
        let mut workspace = Workspace::from(state.panes());
        if self.control && online {
            for pane in &workspace.panes {
                if pane.writable
                    && let Some((_, owner, _)) = state.lookup(&pane.id)
                {
                    if owner.workspace.chords.contains(&pane.id) {
                        workspace.chords.insert(pane.id.clone());
                    }
                    if state.allow_open && owner.workspace.tabs.contains(&pane.id) {
                        workspace.tabs.insert(pane.id.clone());
                    }
                }
            }
        }
        if self.control && state.allow_open && online {
            if self.remote {
                for owner in state.owners.values() {
                    workspace.windows.extend(&owner.workspace.windows);
                }
            } else if state.owners.len() < MAX_PROCESSES {
                workspace.windows.clone_from(&state.windows);
            }
            if workspace.panes.len() == wire::MAX_PANES {
                workspace.tabs.clear();
                workspace.windows.clear();
            }
        }
        drop(state);
        workspace
            .panes
            .sort_by_key(|pane| (pane.app, pane.pid, pane.number));
        (revision, online, workspace)
    }

    /// The browser cannot enable this switch. The local app list and login
    /// service state are set only by the owner at this hop.
    pub fn allow_open(&self, enabled: bool, apps: &BTreeSet<App>, login_service: bool) {
        let enabled = self.control && enabled;
        {
            let state = self.state.lock().unwrap();
            if state.allow_open == enabled && state.login_service == login_service {
                return;
            }
        }
        let windows = if enabled && !self.remote {
            super::opening::available(apps)
        } else {
            BTreeSet::new()
        };
        let mut state = self.state.lock().unwrap();
        if (state.allow_open, state.login_service) != (enabled, login_service)
            || state.windows != windows
        {
            state.allow_open = enabled;
            state.windows = windows;
            state.login_service = login_service;
            state.revision += 1;
        }
    }

    fn destination<'a>(state: &'a State, target: &OpenTarget) -> Result<(u64, &'a Owner), Reply> {
        if !state.allow_open {
            return Err(Reply::ReadOnly);
        }
        match target {
            OpenTarget::Window { app } => {
                let mut candidates = state
                    .owners
                    .iter()
                    .filter(|(_, o)| o.workspace.windows.contains(app));
                let (&lease, owner) = candidates.next().ok_or(Reply::Unavailable)?;
                if candidates.next().is_some() {
                    return Err(Reply::Gone);
                }
                Ok((lease, owner))
            }
            OpenTarget::Tab { pane } => {
                let (lease, owner, source) = state.lookup(pane).ok_or(Reply::Gone)?;
                if !source.writable {
                    return Err(Reply::ReadOnly);
                }
                if !owner.workspace.tabs.contains(pane) {
                    return Err(Reply::Unavailable);
                }
                Ok((lease, owner))
            }
        }
    }

    /// Check the exact catalog the phone saw, consume a single admission and
    /// bind the handoff to the current process. No retries on a lost receipt.
    pub fn open(&self, target: OpenTarget, start: wire::Start, revision: Option<u64>) -> Reply {
        if !self.control {
            return Reply::ReadOnly;
        }
        let mut state = self.state.lock().unwrap();
        if !state.allow_open {
            return Reply::ReadOnly;
        }
        if revision.is_some_and(|stamp| stamp != state.revision) {
            return Reply::Gone;
        }
        let existing = state.panes();
        if state
            .last_open
            .is_some_and(|when| when.elapsed() < Duration::from_millis(650))
            || existing.len() >= wire::MAX_PANES
        {
            return Reply::Busy;
        }
        if let OpenTarget::Window { app } = target
            && !self.remote
        {
            if !state.windows.contains(&app) {
                return Reply::Unavailable;
            }
            if state.owners.len() >= MAX_PROCESSES {
                return Reply::Busy;
            }
            state.last_open = Some(Instant::now());
            let login = state.login_service;
            drop(state);
            return super::opening::launch(app, start, login);
        }
        let lease = match Self::destination(&state, &target) {
            Ok((lease, _)) => lease,
            Err(error) => return error,
        };
        state.last_open = Some(Instant::now());
        drop(state);
        // The catalog can be refreshed immediately after the receipt.
        // Compare with the pre-dispatch snapshot, not with that later list.
        match self.bound(Request::Open { target, start }, Some(lease)) {
            Reply::Opened { pane } if existing.iter().any(|p| p.id == pane) => Reply::Unconfirmed,
            Reply::Started { pid, .. } if existing.iter().any(|p| p.pid == pid) => {
                Reply::Unconfirmed
            }
            result => result,
        }
    }

    pub fn owner(&self, pane: &str) -> Option<u64> {
        self.state.lock().unwrap().lookup(pane).map(|(id, ..)| id)
    }

    fn timeout(&self) -> Duration {
        if self.remote {
            PEER_TIMEOUT
        } else {
            LOCAL_TIMEOUT
        }
    }

    fn route(
        &self,
        command: &Request,
        expected: Option<u64>,
    ) -> Result<(mpsc::SyncSender<Call>, bool), Reply> {
        let id = match command {
            Request::Open { target, .. } => {
                if !self.control {
                    return Err(Reply::ReadOnly);
                }
                let state = self.state.lock().unwrap();
                let (lease, owner) = Self::destination(&state, target)?;
                if expected != Some(lease) {
                    return Err(Reply::Gone);
                }
                return Ok((owner.channel.clone(), true));
            }
            Request::Read { pane, .. }
            | Request::History { pane, .. }
            | Request::Write { pane, .. } => pane,
            Request::List => return Err(Reply::Invalid),
        };
        let state = self.state.lock().unwrap();
        let (lease, owner, pane) = state.lookup(id).ok_or(Reply::Gone)?;
        if expected.is_some_and(|id| id != lease) {
            return Err(Reply::Gone);
        }
        let writable = self.control && pane.writable;
        if matches!(command, Request::Write { .. }) && !writable {
            return Err(Reply::ReadOnly);
        }
        if matches!(
            command,
            Request::Write {
                input: wire::Input::Chord { .. },
                ..
            }
        ) && !owner.workspace.chords.contains(id)
        {
            return Err(Reply::Invalid);
        }
        Ok((owner.channel.clone(), writable))
    }

    pub fn handle(&self, command: Request) -> Reply {
        match command {
            Request::Open { target, start } => self.open(target, start, None),
            _ => self.bound(command, None),
        }
    }

    pub(super) fn track_input(&self, pane: &str, owner: u64) -> Option<Arc<AtomicU64>> {
        let mut state = self.state.lock().unwrap();
        if state.lookup(pane)?.0 != owner {
            return None;
        }
        let turns = &mut state.owners.get_mut(&owner)?.turns;
        turns.retain(|_, counter| counter.strong_count() > 0);
        let turn = Arc::new(AtomicU64::new(0));
        turns.insert(pane.to_owned(), Arc::downgrade(&turn));
        Some(turn)
    }

    pub fn bound(&self, command: Request, expected: Option<u64>) -> Reply {
        self.bound_in_turn(command, expected, None)
    }

    pub(super) fn bound_in_turn(
        &self,
        command: Request,
        expected: Option<u64>,
        turn: Option<(Arc<AtomicU64>, u64)>,
    ) -> Reply {
        if !command.valid() {
            return Reply::Invalid;
        }
        let write = matches!(command, Request::Write { .. });
        let opening = match &command {
            Request::Open { target, .. } => Some(target.clone()),
            _ => None,
        };
        if command.wants_workspace() {
            let (_, _, catalog) = self.workspace();
            return Reply::Workspace {
                panes: catalog.panes,
                windows: catalog.windows.into_iter().collect(),
                tabs: catalog.tabs.into_iter().collect(),
                chords: if command.wants_chords() {
                    catalog.chords.into_iter().collect()
                } else {
                    vec![]
                },
            };
        }
        if command.is_catalog() {
            return Reply::Catalog {
                panes: self.catalog().1,
            };
        }
        let history = matches!(command, Request::History { .. });
        let pages = matches!(command, Request::Read { pages: true, .. });
        let codex = matches!(command, Request::Read { codex: true, .. });
        let (channel, writable) = match self.route(&command, expected) {
            Ok(route) => route,
            Err(reply) => return reply,
        };
        let timeout = self.timeout();
        let (reply, result) = mpsc::sync_channel(1);
        let call = Call {
            turn,
            command,
            expires: Instant::now() + timeout,
            reply,
        };
        if channel.try_send(call).is_err() {
            return Reply::Busy;
        }
        // Never replay a write whose receipt was lost.
        let response = result.recv_timeout(timeout);
        if let Some(target) = opening {
            return match response {
                Ok(Reply::Opened { pane })
                    if matches!(&target, OpenTarget::Tab { pane: source } if *source != pane)
                        && wire::valid_pane(&pane) =>
                {
                    Reply::Opened { pane }
                }
                Ok(Reply::Started { app, pid })
                    if pid > 1 && target == (OpenTarget::Window { app }) =>
                {
                    Reply::Started { app, pid }
                }
                Ok(
                    r @ (Reply::Unavailable
                    | Reply::Busy
                    | Reply::Gone
                    | Reply::Invalid
                    | Reply::ReadOnly),
                ) => r,
                _ => Reply::Unconfirmed,
            };
        }
        match response {
            Ok(Reply::Frame { mut frame })
                if !write
                    && !history
                    && (pages || frame.history_cursor.is_empty())
                    && (codex || frame.codex.is_none())
                    && frame.valid() =>
            {
                frame.writable &= writable;
                Reply::Frame { frame }
            }
            Ok(Reply::History(page)) if history && page.valid() => Reply::History(page),
            Ok(Reply::Expired) if history => Reply::Expired,
            Ok(Reply::Accepted) if write => Reply::Accepted,
            Ok(Reply::Unchanged) if !write && !history => Reply::Unchanged,
            Ok(r @ (Reply::Busy | Reply::Gone | Reply::Invalid | Reply::ReadOnly)) => r,
            _ if write => Reply::Unconfirmed,
            _ => Reply::Gone,
        }
    }

    fn register(
        &self,
        channel: mpsc::SyncSender<Call>,
        entries: impl Into<Workspace>,
    ) -> Lease<'_> {
        let mut state = self.state.lock().unwrap();
        state.revision += 1;
        let id = state.revision;
        state.owners.insert(
            id,
            Owner {
                turns: BTreeMap::new(),
                workspace: entries.into(),
                channel,
            },
        );
        Lease {
            id,
            directory: self,
        }
    }

    // One serial worker owns each stream. Catalog updates cannot hold a lock
    // over GUI, relay or socket I/O, nor starve a phone awaiting a key receipt.
    fn run(
        &self,
        source: Option<(App, u32)>,
        stop: &AtomicBool,
        mut exchange: impl FnMut(&Request, Instant) -> RemoteResult<Reply>,
    ) -> RemoteResult<()> {
        let check = |reply, request: &Request| -> RemoteResult<Workspace> {
            let (mut panes, windows, tabs, chords) = match reply {
                Reply::Workspace {
                    panes,
                    windows,
                    tabs,
                    chords,
                } if request.wants_workspace() => (panes, windows, tabs, chords),
                Reply::Catalog { panes } if !request.wants_workspace() => {
                    (panes, vec![], vec![], vec![])
                }
                _ => return Err("invalid terminal catalog".into()),
            };
            if (source.is_some() && !windows.is_empty())
                || windows.len() > super::APPS.len()
                || tabs.len() > panes.len()
                || chords.len() > panes.len()
                || (!request.wants_chords() && !chords.is_empty())
            {
                return Err("invalid terminal capabilities".into());
            }
            let mut ids = BTreeSet::new();
            if panes.len() > wire::MAX_PANES {
                return Err("terminal catalog too large".into());
            }
            for pane in &mut panes {
                if source.is_some_and(|origin| origin != (pane.app, pane.pid))
                    || pane.id.len() != 32
                    || !pane.id.bytes().all(|b| b.is_ascii_hexdigit())
                    || !ids.insert(pane.id.clone())
                    || pane.label.len() > 128
                    || pane.label.chars().any(wire::unsafe_character)
                {
                    return Err("invalid terminal identity".into());
                }
                pane.writable &= self.control;
            }
            if tabs.iter().any(|id| !ids.contains(id)) {
                return Err("unknown tab destination".into());
            }
            let mut supported = BTreeSet::new();
            for id in chords {
                if !panes.iter().any(|p| p.writable && p.id == id) || !supported.insert(id) {
                    return Err("invalid terminal chord destination".into());
                }
            }
            Ok(Workspace {
                panes,
                windows: windows.into_iter().collect(),
                tabs: tabs.into_iter().collect(),
                chords: supported,
            })
        };
        let (send, receive) = mpsc::sync_channel::<Call>(1);
        let timeout = self.timeout();
        // Negotiate independently on each hop. Current peers return their
        // initial catalog in one round trip. v1 peers keep their original
        // strict grammar and never see a page request or a new frame field.
        let mut probe = |q: &Request| exchange(q, Instant::now() + timeout);
        let mut opening = None;
        if self.control {
            for request in [Request::chord_catalog(), Request::open_catalog()] {
                match probe(&request)? {
                    reply @ Reply::Workspace { .. } => {
                        opening = Some((check(reply, &request)?, request));
                        break;
                    }
                    Reply::Invalid | Reply::Catalog { .. } => {}
                    _ => return Err("invalid terminal capabilities".into()),
                }
            }
        }
        let (initial, poll, pages, codex) = match opening {
            Some((data, request)) => (data, request, true, true),
            None => match probe(&Request::codex_catalog())? {
                Reply::Invalid => match probe(&Request::paged_catalog())? {
                    Reply::Invalid => (
                        check(probe(&Request::List)?, &Request::List)?,
                        Request::List,
                        false,
                        false,
                    ),
                    reply => (
                        check(reply, &Request::paged_catalog())?,
                        Request::List,
                        true,
                        false,
                    ),
                },
                reply => (
                    check(reply, &Request::codex_catalog())?,
                    Request::List,
                    true,
                    true,
                ),
            },
        };
        let workspace = poll.wants_workspace();
        let lease = self.register(send, initial);
        let mut next = Instant::now() + REFRESH;
        while !stop.load(Ordering::Acquire) {
            if Instant::now() >= next {
                let panes = check(exchange(&poll, Instant::now() + timeout)?, &poll)?;
                lease.publish(panes);
                next = Instant::now() + REFRESH;
            }
            match receive.recv_timeout(Duration::from_millis(150)) {
                Ok(call) => lease.dispatch(call, stop, |request, expires| {
                    match request {
                        Request::Open { .. } if !workspace => return Ok(Reply::Unavailable),
                        Request::Open { .. } => next = Instant::now(),
                        Request::Read {
                            pane,
                            known,
                            pages: p,
                            codex: c,
                        } if (*p && !pages) || (*c && !codex) => {
                            return exchange(
                                &Request::Read {
                                    pane: pane.clone(),
                                    known: known.clone(),
                                    pages: *p && pages,
                                    codex: *c && codex,
                                },
                                expires,
                            );
                        }
                        Request::History { .. } if !pages => return Ok(Reply::Expired),
                        Request::Write {
                            input: wire::Input::Codex { .. },
                            ..
                        } if !codex => return Ok(Reply::Invalid),
                        _ => {}
                    }
                    exchange(request, expires)
                })?,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        }
        Ok(())
    }

    pub fn follow(self: &Arc<Self>, route: Route, stop: Arc<AtomicBool>) -> io::Result<()> {
        let directory = self.clone();
        thread::Builder::new()
            .name("terminal-peer".into())
            .spawn(move || {
                let mut delay = 1;
                while !stop.load(Ordering::Acquire) {
                    if let Ok(mut link) = route.connect() {
                        delay = 1;
                        let _ = directory.run(None, &stop, |request, _| link.exchange(request));
                    }
                    for _ in 0..delay * 10 {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    delay = (delay * 2).min(8);
                }
            })?;
        Ok(())
    }
}

struct Listener {
    app: App,
    path: PathBuf,
    listener: UnixListener,
    _lock: File,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Listener {
    fn bind(app: App) -> RemoteResult<Self> {
        let runtime = PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR")
                .ok_or("terminal sharing needs a private XDG_RUNTIME_DIR")?,
        );
        if !runtime.is_absolute() || !runtime.is_dir() {
            return Err("XDG_RUNTIME_DIR must be an existing absolute directory".into());
        }
        ensure_private_dir(&runtime)?;
        let dir = runtime.join(wire::SOCKET_DIR);
        ensure_private_dir(&dir)?;
        let path = dir.join(format!("{}.sock", app.name()));
        let lock = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.with_extension("lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(super::ShareConflict::Application(app).into());
            }
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        if let Ok(old) = fs::symlink_metadata(&path) {
            // Only remove a stale socket after acquiring its lifetime lock.
            if !old.file_type().is_socket() || old.uid() != unsafe { libc::geteuid() } {
                return Err("unexpected file in terminal runtime directory".into());
            }
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let guard = Self {
            app,
            path,
            listener,
            _lock: lock,
        };
        fs::set_permissions(&guard.path, Permissions::from_mode(0o600))?;
        guard.listener.set_nonblocking(true)?;
        Ok(guard)
    }
}

/// Keep guards on the main thread, so stopping the command removes all
/// listening names even if a worker is still finishing a bounded read.
pub(super) struct Local {
    // Drop the sibling socket before releasing the owning app's file lock.
    _sessions: Option<super::session::Server>,
    _listeners: Vec<Listener>,
    pub directory: Arc<Directory>,
}

impl Local {
    pub fn serve(apps: &BTreeSet<App>, control: bool, stop: Arc<AtomicBool>) -> RemoteResult<Self> {
        let listeners = apps
            .iter()
            .copied()
            .map(Listener::bind)
            .collect::<RemoteResult<Vec<_>>>()?;
        let directory = Directory::new(control, false);
        let sessions = listeners
            .first()
            .map(|listener| {
                super::session::Server::start(listener.app, directory.clone(), stop.clone())
            })
            .transpose()?;
        if !listeners.is_empty() {
            let sockets = listeners
                .iter()
                .map(|l| Ok((l.app, l.listener.try_clone()?)))
                .collect::<io::Result<Vec<_>>>()?;
            let dir = directory.clone();
            thread::Builder::new()
                .name("terminal-broker".into())
                .spawn(move || {
                    let mut workers = Vec::<thread::JoinHandle<()>>::new();
                    while !stop.load(Ordering::Acquire) {
                        workers.retain(|w| !w.is_finished());
                        for (app, socket) in &sockets {
                            if workers.len() >= MAX_PROCESSES {
                                break;
                            }
                            let Ok((mut stream, _)) = socket.accept() else {
                                continue;
                            };
                            let Ok((uid, pid)) = wire::peer(&stream) else {
                                continue;
                            };
                            if uid != unsafe { libc::geteuid() } {
                                continue;
                            }
                            let (dir, app, stop) = (dir.clone(), *app, stop.clone());
                            if let Ok(worker) = thread::Builder::new()
                                .name("terminal-app".into())
                                .spawn(move || {
                                    let _ = run_app(&dir, app, pid, &stop, &mut stream);
                                })
                            {
                                workers.push(worker);
                            }
                        }
                        thread::sleep(Duration::from_millis(60));
                    }
                })?;
        }
        Ok(Self {
            _listeners: listeners,
            _sessions: sessions,
            directory,
        })
    }
}

// Bound the whole local exchange, including any time spent in the queue.
// A fresh per-syscall timeout would keep a stalled registration alive as
// long as small fragments of a large frame continued to arrive.
struct LocalSocket<'a> {
    stream: &'a mut UnixStream,
    expires: Instant,
}

impl LocalSocket<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        self.expires
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
}

impl Read for LocalSocket<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(data)
    }
}

impl Write for LocalSocket<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn run_app(
    dir: &Directory,
    app: App,
    pid: u32,
    stop: &AtomicBool,
    stream: &mut UnixStream,
) -> RemoteResult<()> {
    dir.run(Some((app, pid)), stop, |request, expires| {
        let mut socket = LocalSocket { stream, expires };
        wire::send(&mut socket, request, wire::MAX_REQUEST)?;
        Ok(wire::receive(&mut socket, wire::MAX_REPLY)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phone::{http::read_terminal_request, session, terminal::Gateway};
    use serde_json::{Value, json};
    use std::sync::atomic::AtomicUsize;

    fn pane(writable: bool) -> Pane {
        Pane {
            app: App::Forge,
            id: "c".repeat(32),
            number: 4,
            pid: 123,
            writable,
            label: "work".into(),
        }
    }

    fn listen<'a>(dir: &'a Directory, writable: bool, writes: Arc<AtomicUsize>) -> Lease<'a> {
        listen_for(dir, writable, writes, false)
    }

    fn listen_for(
        dir: &Directory,
        writable: bool,
        writes: Arc<AtomicUsize>,
        native: bool,
    ) -> Lease<'_> {
        let (send, receive) = mpsc::sync_channel::<Call>(1);
        thread::spawn(move || {
            while let Ok(call) = receive.recv() {
                let response = match call.command {
                    Request::Open { .. } => Reply::Invalid,
                    Request::Read { known, .. } if known == "d".repeat(16) => Reply::Unchanged,
                    Request::Read { pages, codex, .. } => Reply::Frame {
                        frame: wire::Frame {
                            rows: if native {
                                vec![
                                    vec![wire::Run("▸ Worked for 1s".into(), -1, -1, 0)],
                                    vec![],
                                    vec![],
                                    vec![],
                                ]
                            } else {
                                vec![vec![wire::Run("test".into(), -1, -1, 0)]]
                            },
                            history: 0,
                            cols: 40,
                            alternate: native,
                            generation: 7,
                            writable: true,
                            revision: "d".repeat(16),
                            clipped: false,
                            codex: (codex && native).then(|| {
                                Box::new(wire::CodexView {
                                    mouse: true,
                                    prompt: false,
                                    latest: false,
                                    toggles: vec![wire::Disclosure {
                                        row: 0,
                                        id: "e".repeat(16),
                                    }],
                                })
                            }),
                            history_cursor: if pages && !native {
                                "page1".into()
                            } else {
                                String::new()
                            },
                        },
                    },
                    Request::History {
                        generation: 7,
                        cursor,
                        ..
                    } if matches!(cursor.as_str(), "page1" | "page2") => {
                        Reply::History(wire::HistoryPage {
                            rows: vec![vec![wire::Run("早先输出".into(), 1, -1, 1)]],
                            cols: 40,
                            cursor: if cursor == "page1" {
                                "page2".into()
                            } else {
                                String::new()
                            },
                            clipped: false,
                        })
                    }
                    Request::Write { .. } => {
                        writes.fetch_add(1, Ordering::Relaxed);
                        Reply::Accepted
                    }
                    Request::List | Request::History { .. } => unreachable!(),
                };
                if call.reply.send(response).is_err() {
                    break;
                }
            }
        });
        dir.register(send, vec![pane(writable)])
    }

    fn post(g: &mut Gateway, token: &str, path: &str, body: Value) -> (u16, Value) {
        let auth = if token.is_empty() {
            String::new()
        } else {
            format!("Authorization: Bearer {token}\r\n")
        };
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let data = format!(
            "POST /{path} HTTP/1.1\r\nHost: phone\r\nOrigin: https://phone\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let request = read_terminal_request(&mut data.as_bytes(), "phone").unwrap();
        match g.handle(request) {
            session::Reply::Status(code) => (code, Value::Null),
            session::Reply::Json(data) => (200, serde_json::from_slice(&data).unwrap()),
            _ => panic!("desktop reply on terminal channel"),
        }
    }

    fn gateway(dir: &Arc<Directory>, input: bool) -> (Gateway, String) {
        let mut g = Gateway::new(
            "65432109".into(),
            None,
            BTreeMap::from([("one".into(), dir.clone()), ("two".into(), dir.clone())]),
            input,
        );
        assert_eq!(post(&mut g, "", "list", Value::Null).0, 401);
        assert_eq!(post(&mut g, "", "pair", json!({"pin":"00000000"})).0, 401);
        let (status, data) = post(&mut g, "", "pair", json!({"pin":"65432109"}));
        assert_eq!(status, 200);
        assert_eq!(data["history"], true);
        assert_eq!(post(&mut g, "", "pair", json!({"pin":"65432109"})).0, 409);
        let token = data["token"].as_str().unwrap().to_owned();
        assert_eq!(
            post(&mut g, &token, "list", Value::Null).1["machines"][0]["id"],
            "one"
        );
        (g, token)
    }
    fn view(machine: &str, id: u32) -> Value {
        json!({"machine":machine, "pane":"c".repeat(32), "view":id})
    }
    fn key(machine: &str, id: u32, seq: u32) -> Value {
        json!({"machine":machine, "pane":"c".repeat(32), "view":id, "seq":seq,
            "generation":7, "input":{"kind":"key", "key":"enter"}})
    }

    fn page(id: u32, cursor: &str) -> Value {
        json!({"machine":"one", "pane":"c".repeat(32), "view":id,
            "generation":7, "cursor":cursor})
    }

    #[test]
    fn a_key_for_the_previous_screen_never_reaches_the_pty() {
        let dir = Directory::new(true, false);
        let writes = Arc::new(AtomicUsize::new(0));
        let _owner = listen(&dir, true, writes.clone());
        let (mut g, token) = gateway(&dir, true);
        let mut api = |path, data| post(&mut g, &token, path, data);
        assert_eq!(api("frame", view("one", 1)).1["frame"]["alternate"], false);
        let mut stale = key("one", 1, 1);
        stale["alternate"] = json!(true);
        assert_eq!(api("input", stale).0, 409);
        assert_eq!(api("input", key("one", 1, 1)).0, 409);
        assert_eq!(writes.load(Ordering::Relaxed), 0);
        let mut fresh = key("one", 1, 2);
        fresh["alternate"] = json!(false);
        assert_eq!(api("input", fresh).1["status"], "accepted");
        assert_eq!(api("input", key("one", 1, 3)).1["status"], "accepted");
        assert_eq!(writes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_chord_needs_the_current_writable_owner_and_displayed_screen() {
        let dir = Directory::new(true, false);
        let writes = Arc::new(AtomicUsize::new(0));
        let owner = listen(&dir, true, writes.clone());
        let (mut g, token) = gateway(&dir, true);
        let id = pane(true).id;
        let mut supported = Workspace::from(vec![pane(true)]);
        supported.chords.insert(id.clone());
        owner.publish(supported);
        // Opening a new tab is independently disabled.
        let catalog = poll(&mut g, &token, 0).1;
        let machine = &catalog["machines"][0];
        assert_eq!(machine["chords"], json!([id]));
        assert!(machine["tabs"].is_null());
        assert!(post(&mut g, &token, "list", Value::Null).1["machines"][0]["chords"].is_null());
        let (mut read_only, token_ro) = gateway(&dir, false);
        assert!(poll(&mut read_only, &token_ro, 0).1["machines"][0]["chords"].is_null());
        assert!(
            matches!(dir.handle(Request::open_catalog()), Reply::Workspace {chords,..} if chords.is_empty())
        );
        assert!(
            matches!(dir.handle(Request::chord_catalog()), Reply::Workspace {chords,..} if chords == [id.clone()])
        );
        let mut api = |path, data| post(&mut g, &token, path, data);
        assert_eq!(api("frame", view("one", 1)).1["frame"]["alternate"], false);
        let chord = |seq| {
            let mut packet = key("one", 1, seq);
            packet["input"] = json!({"kind":"chord","key":"left","shift":true});
            packet
        };
        assert_eq!(api("input", chord(1)).0, 409);
        let mut stale = chord(2);
        stale["alternate"] = json!(true);
        assert_eq!(api("input", stale).0, 409);
        let mut live = chord(3);
        live["alternate"] = json!(false);
        assert_eq!(api("input", live.clone()).1["status"], "accepted");
        assert_eq!(api("input", live).0, 409);
        owner.publish(vec![pane(true)]);
        let mut old = chord(4);
        old["alternate"] = json!(false);
        assert_eq!(api("input", old).1["status"], "invalid");
        assert_eq!(writes.load(Ordering::Relaxed), 1);
        assert!(poll(&mut g, &token, catalog["revision"].as_u64().unwrap() as u32).1["machines"][0]["chords"].is_null());
    }

    #[test]
    fn workspace_probes_downgrade_without_sending_chords_to_old_peers() {
        for supports_chords in [false, true] {
            let dir = Directory::new(true, true);
            let peer = dir.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let done = stop.clone();
            let worker = thread::spawn(move || {
                let mut initial = true;
                let mut writes = 0;
                peer.run(None, &done, |command, _| {
                    if std::mem::take(&mut initial) {
                        assert!(command.wants_chords());
                        if !supports_chords {
                            return Ok(Reply::Invalid);
                        }
                    }
                    if command.is_catalog() {
                        assert!(command.wants_workspace());
                        assert_eq!(command.wants_chords(), supports_chords);
                        return Ok(Reply::Workspace {
                            panes: vec![pane(true)],
                            windows: vec![],
                            tabs: vec![],
                            chords: if supports_chords {
                                vec![pane(true).id]
                            } else {
                                vec![]
                            },
                        });
                    }
                    match command {
                        Request::Write {
                            input: wire::Input::Chord { .. },
                            ..
                        } => assert!(supports_chords),
                        Request::Write {
                            input: wire::Input::Key { .. },
                            ..
                        } => {}
                        _ => panic!("unexpected command"),
                    }
                    writes += 1;
                    Ok(Reply::Accepted)
                })
                .unwrap();
                writes
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            let id = pane(true).id;
            while dir.owner(&id).is_none() && Instant::now() < deadline {
                thread::yield_now();
            }
            let write = |input| {
                dir.handle(Request::Write {
                    pane: id.clone(),
                    generation: 7,
                    input,
                })
            };
            let result = write(wire::Input::Chord {
                key: "left".into(),
                shift: true,
                alt: false,
                ctrl: false,
            });
            let normal = write(wire::Input::Key {
                key: wire::Key::Left,
            });
            stop.store(true, Ordering::Release);
            assert_eq!(worker.join().unwrap(), 1 + usize::from(supports_chords));
            assert!(matches!(normal, Reply::Accepted));
            assert!(matches!(
                (result, supports_chords),
                (Reply::Accepted, true) | (Reply::Invalid, false)
            ));
        }
    }

    #[test]
    fn history_reads_require_an_issued_cursor_and_drop_the_live_write_lease() {
        let dir = Directory::new(true, false);
        let writes = Arc::new(AtomicUsize::new(0));
        let owner = listen(&dir, true, writes.clone());
        let (mut g, token) = gateway(&dir, true);
        assert_eq!(post(&mut g, "", "history", page(1, "page1")).0, 401);
        let mut api = |path, data| post(&mut g, &token, path, data);
        assert_eq!(api("history", page(1, "page1")).0, 409);
        let (_, live) = api("frame", view("one", 1));
        assert_eq!(live["frame"]["history_cursor"], "page1");
        assert_eq!(api("history", page(2, "page1")).0, 409);
        let mut stale = page(1, "page1");
        stale["generation"] = json!(8);
        assert_eq!(api("history", stale).1["status"], "expired");
        assert_eq!(api("history", page(1, "page2")).1["status"], "expired");
        assert_eq!(api("history", page(1, "bad!")).0, 400);
        let mut extra = page(1, "page1");
        extra["input"] = key("one", 1, 1)["input"].take();
        assert_eq!(api("history", extra).0, 400);
        let (_, first) = api("history", page(1, "page1"));
        assert_eq!(first["status"], "history");
        assert_eq!(first["rows"][0][0], json!(["早先输出", 1, -1, 1]));
        assert_eq!(first["cursor"], "page2");
        assert_eq!(api("input", key("one", 1, 1)).0, 409);
        assert_eq!(api("history", page(1, "page2")).1["cursor"], "");
        assert_eq!(api("history", page(1, "page1")).1, first);
        assert_eq!(api("input", key("one", 1, 2)).0, 409);
        assert_eq!(writes.load(Ordering::Relaxed), 0);
        let mut late = view("one", 1);
        late["known"] = live["frame"]["revision"].clone();
        assert_eq!(api("frame", late).1["status"], "busy");
        assert_eq!(api("input", key("one", 1, 3)).0, 409);
        assert_eq!(api("history", page(1, "page2")).1["status"], "history");
        assert_eq!(api("frame", view("one", 1)).1["status"], "frame");
        assert_eq!(api("history", page(1, "page2")).1["status"], "expired");
        assert_eq!(api("input", key("one", 1, 4)).1["status"], "accepted");
        assert_eq!(writes.load(Ordering::Relaxed), 1);
        drop(owner);
        let _replacement = listen(&dir, true, writes.clone());
        assert_eq!(api("history", page(1, "page1")).1["status"], "gone");
        assert_eq!(api("frame", view("one", 1)).1["status"], "gone");
        assert_eq!(api("frame", view("one", 2)).1["status"], "frame");
        assert_eq!(api("history", page(1, "page1")).0, 409);
    }

    fn poll(g: &mut Gateway, token: &str, revision: u32) -> (u16, Value) {
        let data = format!(
            "POST /list HTTP/1.1\r\nHost: phone\r\nOrigin: https://phone\r\nContent-Type: application/json\r\nAuthorization: Bearer {token}\r\nX-JTerm-Catalog: {revision}\r\nContent-Length: 0\r\n\r\n"
        );
        let request = read_terminal_request(&mut data.as_bytes(), "phone").unwrap();
        match g.handle(request) {
            session::Reply::Status(code) => (code, Value::Null),
            session::Reply::Json(data) => (200, serde_json::from_slice(&data).unwrap()),
            _ => panic!("unexpected reply"),
        }
    }

    fn tabs(app: App) -> Workspace {
        Workspace {
            panes: vec![pane(true)],
            tabs: BTreeSet::from(["c".repeat(32)]),
            chords: BTreeSet::new(),
            windows: BTreeSet::from([app]),
        }
    }

    #[test]
    fn opening_requires_local_opt_in_and_the_exact_current_catalog() {
        let dir = Directory::new(true, true);
        let (send, rx) = mpsc::sync_channel::<Call>(1);
        let lease = dir.register(send, tabs(App::Forge));
        let (mut g, token) = gateway(&dir, true);
        let action = |revision, seq| {
            json!({"machine":"one","revision":revision,"seq":seq,
            "target":{"kind":"tab","pane":"c".repeat(32)},"start":"agy"})
        };
        let before = poll(&mut g, &token, 0).1;
        assert!(before["machines"][0].get("windows").is_none());
        assert!(before["machines"][0].get("tabs").is_none());
        assert_eq!(
            post(&mut g, &token, "open", action(1, 1)).1["status"],
            "read_only"
        );
        dir.allow_open(true, &BTreeSet::new(), false);
        assert_eq!(
            post(&mut g, &token, "open", action(1, 2)).1["status"],
            "gone"
        );
        let data = poll(&mut g, &token, 1).1;
        assert_eq!(data["revision"], 2);
        assert_eq!(data["machines"][0]["windows"], json!(["forge"]));
        assert_eq!(data["machines"][0]["tabs"], json!(["c".repeat(32)]));
        // Clients that did not opt into revisions still get the v1 shape.
        assert_eq!(
            post(&mut g, &token, "list", Value::Null).1["machines"],
            before["machines"]
        );
        assert_eq!(post(&mut g, &token, "open", action(1, 3)).0, 409);
        assert_eq!(post(&mut g, &token, "open", action(2, 2)).0, 409);
        let mut bad = action(2, 3);
        bad["target"]["command"] = json!("anything");
        assert_eq!(post(&mut g, &token, "open", bad).0, 400);
        let mut bad = action(2, 3);
        bad["target"]["pane"] = json!("not a pane id");
        assert_eq!(post(&mut g, &token, "open", bad).0, 400);
        let mut bad = action(2, 3);
        bad["start"] = json!("custom");
        assert_eq!(post(&mut g, &token, "open", bad).0, 400);
        assert_eq!(post(&mut g, "", "open", action(2, 3)).0, 401);
        let (mut reader, ro) = gateway(&dir, false);
        let visible = poll(&mut reader, &ro, 0).1;
        assert!(visible["machines"][0].get("tabs").is_none());
        assert!(visible["machines"][0].get("windows").is_none());
        assert_eq!(post(&mut reader, &ro, "open", action(1, 1)).0, 403);
        assert!(rx.try_recv().is_err());
        thread::scope(|s| {
            s.spawn(move || {
                let call = rx.recv_timeout(Duration::from_secs(2)).unwrap();
                lease.dispatch(call, &AtomicBool::new(false), |cmd,_| {
                    assert!(matches!(cmd, Request::Open {target: OpenTarget::Tab {pane}, start: wire::Start::Agy}
                    if *pane == "c".repeat(32)));
                    Ok(Reply::Opened{pane:"d".repeat(32)})
                }).unwrap();
            });
            assert_eq!(
                post(&mut g, &token, "open", action(2, 3)).1,
                json!({"status":"opened","pane":"d".repeat(32)})
            );
            assert_eq!(post(&mut g, &token, "open", action(2, 3)).0, 409);
            assert_eq!(post(&mut g, &token, "input", key("one", 1, 3)).0, 409);
        });
    }

    #[test]
    fn queued_open_respects_per_hop_revocation_and_process_replacement() {
        let dir = Directory::new(true, true);
        let (tx, rx) = mpsc::sync_channel(1);
        let lease = dir.register(tx.clone(), tabs(App::Forge));
        let cmd = || Request::Open {
            target: OpenTarget::Window { app: App::Forge },
            start: wire::Start::Block,
        };
        dir.allow_open(true, &BTreeSet::new(), false);
        assert!(dir.route(&cmd(), Some(lease.id)).is_ok());
        let second = dir.register(tx, tabs(App::Forge));
        assert!(matches!(
            dir.route(&cmd(), Some(lease.id)),
            Err(Reply::Gone)
        ));
        drop(second);
        let expected = lease.id;
        thread::scope(|s| {
            let handler = s.spawn(|| dir.handle(cmd()));
            let call = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            dir.allow_open(false, &BTreeSet::new(), false);
            lease
                .dispatch(call, &AtomicBool::new(false), |_, _| {
                    panic!("revoked launch reached a host")
                })
                .unwrap();
            assert!(matches!(handler.join().unwrap(), Reply::ReadOnly));
        });
        drop(lease);
        dir.allow_open(true, &BTreeSet::new(), false);
        let (tx, _) = mpsc::sync_channel(1);
        let _new = dir.register(tx, tabs(App::Forge));
        assert!(matches!(
            dir.route(&cmd(), Some(expected)),
            Err(Reply::Gone)
        ));
    }

    #[test]
    fn lost_or_mismatched_open_receipts_never_retry_or_pick_a_different_pane() {
        let app = App::Forge;
        let window = OpenTarget::Window { app };
        let tab = OpenTarget::Tab {
            pane: pane(true).id,
        };
        for (target, receipt) in [
            (window.clone(), None),
            (
                window.clone(),
                Some(Reply::Started {
                    app: App::Anvil,
                    pid: 5400,
                }),
            ),
            (window.clone(), Some(Reply::Started { app, pid: 123 })),
            (
                window,
                Some(Reply::Opened {
                    pane: "d".repeat(32),
                }),
            ),
            (tab.clone(), Some(Reply::Started { app, pid: 5400 })),
            (
                tab.clone(),
                Some(Reply::Opened {
                    pane: "c".repeat(32),
                }),
            ),
            (
                tab,
                Some(Reply::Opened {
                    pane: "b".repeat(32),
                }),
            ),
        ] {
            let dir = Directory::new(true, true);
            dir.allow_open(true, &BTreeSet::new(), false);
            let mut workspace = tabs(app);
            workspace.panes.push(Pane {
                id: "b".repeat(32),
                number: 5,
                ..pane(true)
            });
            let (send, rx) = mpsc::sync_channel::<Call>(1);
            let _lease = dir.register(send, workspace);
            let responder = thread::spawn(move || {
                let call = rx.recv_timeout(Duration::from_secs(2)).unwrap();
                if let Some(reply) = receipt {
                    call.reply.send(reply).unwrap();
                }
                rx
            });
            assert!(matches!(
                dir.handle(Request::Open {
                    target,
                    start: wire::Start::Chat
                }),
                Reply::Unconfirmed
            ));
            let rx = responder.join().unwrap();
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn conditional_catalog_tracks_owner_changes_without_caching_permissions() {
        let dir = Directory::new(true, true);
        let (send, _rx) = mpsc::sync_channel(1);
        let lease = dir.register(send.clone(), vec![pane(true)]);
        let (mut g, token) = gateway(&dir, true);
        let (code, snapshot) = poll(&mut g, &token, 0);
        assert_eq!(code, 200);
        assert_eq!(snapshot["revision"], 1);
        assert_eq!(snapshot["machines"][0]["panes"][0]["writable"], true);
        assert_eq!(poll(&mut g, "wrong", 1).0, 401);
        lease.publish(vec![pane(true)]);
        assert_eq!(poll(&mut g, &token, 1).0, 204);
        // A mismatching revision, a cold client or an older phone needs all rows.
        assert_eq!(poll(&mut g, &token, 2).1, snapshot);
        assert_eq!(poll(&mut g, &token, 0).1, snapshot);
        let (code, legacy) = post(&mut g, &token, "list", Value::Null);
        assert_eq!(code, 200);
        assert_eq!(legacy["machines"], snapshot["machines"]);
        assert!(legacy.get("revision").is_none());

        lease.publish(vec![pane(false)]);
        let (_, locked) = poll(&mut g, &token, 1);
        assert_eq!(locked["revision"], 2);
        assert_eq!(locked["machines"][1]["panes"][0]["writable"], false);
        let mut updated = pane(false);
        updated.label = "重命名".into();
        lease.publish(vec![updated.clone()]);
        assert_eq!(poll(&mut g, &token, 2).1["revision"], 3);
        let duplicate = dir.register(send.clone(), vec![updated.clone()]);
        let (_, ambiguous) = poll(&mut g, &token, 3);
        assert_eq!(ambiguous["machines"][0]["panes"], json!([]));
        drop(duplicate);
        assert_eq!(poll(&mut g, &token, 4).1["revision"], 5);
        drop(lease);
        assert_eq!(poll(&mut g, &token, 5).1["machines"][0]["online"], false);
        let _replacement = dir.register(send, vec![updated]);
        assert_eq!(poll(&mut g, &token, 6).1["revision"], 7);
        assert_eq!(poll(&mut g, &token, 7).0, 204);
        assert_eq!(post(&mut g, &token, "disconnect", Value::Null).0, 204);
        assert_eq!(poll(&mut g, &token, 7).0, 401);
    }

    #[test]
    fn codex_actions_must_match_the_observed_surface_and_control() {
        let dir = Directory::new(true, false);
        let count = Arc::new(AtomicUsize::new(0));
        let _owner = listen_for(&dir, true, count.clone(), true);
        let (mut g, token) = gateway(&dir, true);
        let mut api = |path, data| post(&mut g, &token, path, data);
        let read = api("frame", view("one", 1)).1;
        let marker = &read["frame"]["codex"]["toggles"][0];
        assert_eq!(marker["row"], 0);
        let toggle = json!({"name":"toggle","row":0,"id":marker["id"]});
        let mut send = |seq, alternate: Option<bool>, action| {
            let mut packet = key("one", 1, seq);
            if let Some(shown) = alternate {
                packet["alternate"] = json!(shown);
            }
            packet["input"] = json!({"kind":"codex","action":action});
            api("input", packet)
        };
        assert_eq!(send(1, None, toggle.clone()).0, 409);
        assert_eq!(send(2, Some(false), toggle.clone()).0, 409);
        let stale = json!({"name":"toggle","row":0,"id":"a".repeat(16)});
        assert_eq!(send(3, Some(true), stale).0, 409);
        assert_eq!(send(4, Some(true), json!({"name":"latest"})).0, 409);
        assert_eq!(
            send(
                5,
                Some(true),
                json!({"name":"paste","text":"a
b","submit":true})
            )
            .0,
            409
        );
        assert_eq!(send(6, Some(true), toggle.clone()).1["status"], "accepted");
        assert_eq!(send(6, Some(true), toggle).0, 409);
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn only_a_fresh_matching_frame_can_admit_each_sequence_once() {
        let dir = Directory::new(true, false);
        let count = Arc::new(AtomicUsize::new(0));
        let owner = listen(&dir, true, count.clone());
        let (mut g, token) = gateway(&dir, true);
        let mut api = |path, data| post(&mut g, &token, path, data);
        assert_eq!(api("input", key("one", 1, 1)).0, 409);
        assert_eq!(api("frame", view("one", 1)).1["status"], "frame");
        let mut known = view("one", 1);
        known["known"] = json!("d".repeat(16));
        assert_eq!(api("frame", known).1["status"], "unchanged");
        assert_eq!(api("input", key("one", 1, 2)).1["status"], "accepted");
        assert_eq!(api("input", key("one", 1, 2)).0, 409);
        assert_eq!(api("input", key("two", 1, 3)).0, 409);
        let mut stale = key("one", 1, 4);
        stale["generation"] = json!(6);
        assert_eq!(api("input", stale).0, 409);
        assert_eq!(api("frame", view("two", 1)).0, 409);
        assert_eq!(api("frame", view("two", 2)).1["status"], "frame");
        assert_eq!(api("frame", view("one", 1)).0, 409);
        assert_eq!(api("input", key("one", 1, 5)).0, 409);
        drop(owner);
        let _new_owner = listen(&dir, true, count.clone());
        assert_eq!(api("input", key("two", 2, 6)).1["status"], "gone");
        assert_eq!(api("input", key("two", 2, 7)).0, 409);
        // Even after the failed write cleared the frame, the old view
        // cannot bind to a different registration of the same pane.
        assert_eq!(api("frame", view("two", 2)).1["status"], "gone");
        assert_eq!(api("frame", view("two", 3)).1["status"], "frame");
        let mut unsafe_text = key("two", 2, 8);
        unsafe_text["input"] = json!({"kind":"text","text":"a\rb","submit":false});
        assert_eq!(api("input", unsafe_text).0, 400);
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(api("disconnect", Value::Null).0, 204);
        assert_eq!(api("list", Value::Null).0, 401);
        assert!(!g.active().unwrap());
    }

    #[test]
    fn relay_interruption_retires_even_a_local_view_without_replaying_input() {
        let dir = Directory::new(true, false);
        let writes = Arc::new(AtomicUsize::new(0));
        let owner = listen(&dir, true, writes.clone());
        let (mut g, token) = gateway(&dir, true);
        assert_eq!(
            post(&mut g, &token, "frame", view("one", 1)).1["status"],
            "frame"
        );
        g.interrupted.store(true, Ordering::Release);
        assert!(g.active().unwrap());
        assert_eq!(post(&mut g, &token, "input", key("one", 1, 1)).0, 409);
        assert_eq!(
            post(&mut g, &token, "frame", view("one", 1)).1,
            json!({"status":"gone", "retry_view":true})
        );
        // A retry hint never revives a view or extends its original cursor.
        g.interrupted.store(true, Ordering::Release);
        assert!(g.active().unwrap());
        assert_eq!(
            post(&mut g, &token, "frame", view("one", 1)).1,
            json!({"status":"gone"})
        );
        assert_eq!(
            post(&mut g, &token, "history", page(1, "page1")).1,
            json!({"status":"gone"})
        );
        assert_eq!(
            post(&mut g, &token, "frame", view("one", 2)).1["status"],
            "frame"
        );
        assert_eq!(post(&mut g, &token, "input", key("one", 2, 1)).0, 409);
        assert_eq!(
            post(&mut g, &token, "input", key("one", 2, 2)).1["status"],
            "accepted"
        );
        g.interrupted.store(true, Ordering::Release);
        assert!(g.active().unwrap());
        drop(owner);
        let _replaced = listen(&dir, true, writes.clone());
        assert_eq!(
            post(&mut g, &token, "frame", view("one", 2)).1,
            json!({"status":"gone"})
        );
        assert_eq!(post(&mut g, &token, "input", key("one", 2, 3)).0, 409);
        assert_eq!(writes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn any_one_read_only_layer_is_sufficient() {
        for (gateway_input, host_input, app_input) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let dir = Directory::new(host_input, false);
            let count = Arc::new(AtomicUsize::new(0));
            let _lease = listen(&dir, app_input, count.clone());
            let (mut g, token) = gateway(&dir, gateway_input);
            let (_, reply) = post(&mut g, &token, "frame", view("one", 1));
            assert_eq!(reply["frame"]["writable"], false);
            assert_eq!(post(&mut g, &token, "input", key("one", 1, 1)).0, 403);
            assert_eq!(
                post(&mut g, &token, "history", page(1, "page1")).1["status"],
                "history"
            );
            assert_eq!(count.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn ambiguous_or_lost_owners_do_not_redirect_or_retry_input() {
        let dir = Directory::new(true, true);
        assert!(!dir.catalog().0);
        let writes = Arc::new(AtomicUsize::new(0));
        let _lease = listen(&dir, true, writes.clone());
        let duplicate = listen(&dir, true, writes.clone());
        let command = || Request::Write {
            pane: "c".repeat(32),
            generation: 7,
            input: wire::Input::Key {
                key: wire::Key::Enter,
            },
        };
        assert!(dir.owner(&"c".repeat(32)).is_none());
        assert!(dir.catalog().1.is_empty());
        assert!(matches!(dir.handle(command()), Reply::Gone));
        drop(duplicate);
        assert_eq!(dir.catalog().1.len(), 1);
        assert!(matches!(dir.handle(command()), Reply::Accepted));
        assert_eq!(writes.load(Ordering::Relaxed), 1);

        let other = Directory::new(true, false);
        let (send, recv) = mpsc::sync_channel(1);
        let _lease = other.register(send, vec![pane(true)]);
        let worker = thread::spawn(move || {
            let call = recv.recv().unwrap();
            assert!(matches!(call.command, Request::Write { .. }));
            // Application exit after reading the request, before acknowledgement.
            drop(call);
            assert!(recv.try_recv().is_err());
        });
        assert!(matches!(other.handle(command()), Reply::Unconfirmed));
        worker.join().unwrap();
    }

    #[test]
    fn a_full_process_cannot_hide_other_apps_or_a_conflict_beyond_the_cap() {
        let dir = Directory::new(true, false);
        let (send, _receive) = mpsc::sync_channel(1);
        let full = |app, pid| {
            (0..wire::MAX_PANES)
                .map(|i| Pane {
                    id: format!("{pid:016x}{i:016x}"),
                    app,
                    pid,
                    number: i as u32,
                    ..pane(app == App::Forge)
                })
                .collect::<Vec<_>>()
        };
        let forge = full(App::Forge, 123);
        let mut ember = full(App::Ember, 456);
        ember[0].id.clone_from(&forge[0].id);
        let _first = dir.register(send.clone(), forge);
        let _second = dir.register(send, ember);
        let panes = dir.catalog().1;
        assert_eq!(panes.len(), wire::MAX_PANES);
        assert!(
            panes
                .iter()
                .all(|p| p.number != 0 && dir.owner(&p.id).is_some())
        );
        let mut other = panes.iter().filter(|p| p.app == App::Ember);
        assert_eq!(other.clone().count(), wire::MAX_PANES / 2);
        assert!(other.all(|p| !p.writable));
    }

    #[test]
    fn a_phone_write_or_reshare_invalidates_queued_participant_input() {
        let dir = Directory::new(true, false);
        let (send, _receive) = mpsc::sync_channel(1);
        let lease = dir.register(send, vec![pane(true)]);
        let id = pane(true).id;
        let counter = dir.track_input(&id, lease.id).unwrap();
        let dispatch = |turn, expected: Option<Reply>| {
            let (reply, result) = mpsc::sync_channel(1);
            let call = Call {
                command: Request::Write {
                    pane: id.clone(),
                    generation: 7,
                    input: wire::Input::Key {
                        key: wire::Key::Enter,
                    },
                },
                turn,
                expires: Instant::now() + LOCAL_TIMEOUT,
                reply,
            };
            lease
                .dispatch(call, &AtomicBool::new(false), |_, _| {
                    Ok(expected.expect("stale input must not reach the pane"))
                })
                .unwrap();
            result.recv().unwrap()
        };
        assert!(matches!(
            dispatch(None, Some(Reply::Accepted)),
            Reply::Accepted
        ));
        assert!(matches!(
            dispatch(Some((counter.clone(), 0)), None),
            Reply::Gone
        ));
        let current = Some((counter.clone(), 1));
        assert!(matches!(
            dispatch(current.clone(), Some(Reply::Busy)),
            Reply::Busy
        ));
        assert!(matches!(
            dispatch(current, Some(Reply::Unconfirmed)),
            Reply::Unconfirmed
        ));
        assert_eq!(counter.load(Ordering::Acquire), 2);
        let next = dir.track_input(&id, lease.id).unwrap();
        assert!(matches!(dispatch(Some((counter, 2)), None), Reply::Gone));
        assert_eq!(next.load(Ordering::Acquire), 0);
    }

    #[test]
    fn queued_writes_recheck_the_current_catalog_and_shutdown_flag() {
        let dir = Directory::new(true, false);
        let (send, _receive) = mpsc::sync_channel(1);
        let lease = dir.register(send.clone(), vec![pane(true)]);
        let stop = AtomicBool::new(false);
        let dispatch = |expires| {
            let (reply, result) = mpsc::sync_channel(1);
            let call = Call {
                turn: None,
                command: Request::Write {
                    pane: pane(true).id,
                    generation: 7,
                    input: wire::Input::Key {
                        key: wire::Key::Enter,
                    },
                },
                expires,
                reply,
            };
            lease
                .dispatch(call, &stop, |_, _| panic!("unexpected dispatch"))
                .unwrap();
            result.recv().unwrap()
        };
        assert!(matches!(dispatch(Instant::now()), Reply::Busy));
        let future = Instant::now() + LOCAL_TIMEOUT;
        stop.store(true, Ordering::Release);
        assert!(matches!(dispatch(future), Reply::Gone));
        stop.store(false, Ordering::Release);
        let duplicate = dir.register(send, vec![pane(true)]);
        assert!(matches!(dispatch(future), Reply::Gone));
        drop(duplicate);
        lease.publish(vec![pane(false)]);
        assert!(matches!(dispatch(future), Reply::ReadOnly));
    }

    #[test]
    fn partial_local_replies_do_not_extend_the_record_deadline() {
        let (mut broker, mut app) = UnixStream::pair().unwrap();
        let mut socket = LocalSocket {
            stream: &mut broker,
            expires: Instant::now() + LOCAL_TIMEOUT,
        };
        wire::send(&mut socket, &Request::List, wire::MAX_REQUEST).unwrap();
        assert!(matches!(
            wire::receive(&mut app, wire::MAX_REQUEST).unwrap(),
            Request::List
        ));
        app.write_all(b"ab").unwrap();
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'a']);
        socket.expires = Instant::now();
        // Even with more bytes ready to read, no new operation can start.
        assert_eq!(
            socket.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            socket.write(b"x").unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn pagination_is_negotiated_per_hop_and_old_v1_receives_only_legacy_reads() {
        for (supported, native) in [(false, false), (true, false), (true, true)] {
            let dir = Directory::new(false, true);
            let peer = dir.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let done = stop.clone();
            let worker = thread::spawn(move || {
                let mut initial = true;
                let mut page_reads = 0;
                peer.run(None, &done, |command, _| {
                    if std::mem::take(&mut initial) {
                        assert!(command.is_catalog());
                        assert!(!matches!(command, Request::List));
                        if !native {
                            return Ok(Reply::Invalid);
                        }
                    }
                    if command.is_catalog() {
                        if !supported && !matches!(command, Request::List) {
                            return Ok(Reply::Invalid);
                        }
                        return Ok(Reply::Catalog {
                            panes: vec![pane(false)],
                        });
                    }
                    Ok(match command {
                        Request::Read {
                            pages,
                            codex,
                            known,
                            ..
                        } => {
                            assert_eq!(*codex, native);
                            assert_eq!(*pages, supported);
                            assert_eq!(known, "abcdef");
                            Reply::Unchanged
                        }
                        Request::History { .. } if supported => {
                            page_reads += 1;
                            Reply::Expired
                        }
                        _ => panic!("sent unsupported command to a peer"),
                    })
                })
                .unwrap();
                page_reads
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            let id = pane(false).id;
            while dir.owner(&id).is_none() && Instant::now() < deadline {
                thread::yield_now();
            }
            let read = dir.handle(Request::Read {
                pane: id.clone(),
                known: "abcdef".into(),
                pages: true,
                codex: true,
            });
            let history = dir.handle(Request::History {
                pane: id,
                generation: 1,
                cursor: "older".into(),
            });
            stop.store(true, Ordering::Release);
            assert_eq!(worker.join().unwrap(), usize::from(supported));
            assert!(matches!(read, Reply::Unchanged));
            assert!(matches!(history, Reply::Expired));
        }
    }

    #[test]
    fn catalog_requires_real_app_and_pid_and_unique_pane_ids() {
        for (app, pid, count) in [
            (App::Anvil, 123, 1),
            (App::Forge, 45, 1),
            (App::Forge, 123, 2),
        ] {
            let dir = Directory::new(true, false);
            let stop = AtomicBool::new(true);
            assert!(
                dir.run(Some((app, pid)), &stop, |_, _| Ok(Reply::Catalog {
                    panes: vec![pane(true); count]
                }))
                .is_err()
            );
            assert!(dir.catalog().1.is_empty());
        }
    }
}
