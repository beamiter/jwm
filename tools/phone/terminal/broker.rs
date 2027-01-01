//! Private Linux runtime sockets. Only applications explicitly selected by the
//! local user get a listener. No shell is created and there is no fallback to
//! desktop input. Registrations disappear on disconnect, including crashes.
use super::wire::{self, App, Pane, Reply, Request};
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
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_secs(2);
const LOCAL_TIMEOUT: Duration = Duration::from_millis(1500);
const PEER_TIMEOUT: Duration = Duration::from_millis(4500);
const MAX_PROCESSES: usize = 32;

struct Call {
    command: Request,
    expires: Instant,
    reply: mpsc::SyncSender<Reply>,
}

#[derive(Default)]
struct State {
    owners: BTreeMap<u64, Owner>,
    // Changed on registration, retirement or any published pane difference.
    // A heartbeat with an identical catalog must not wake the phone UI.
    revision: u64,
}

struct Owner {
    panes: Vec<Pane>,
    channel: mpsc::SyncSender<Call>,
}

impl State {
    fn lookup(&self, id: &str) -> Option<(u64, &Owner, &Pane)> {
        let mut matches = self.owners.iter().filter_map(|(lease, owner)| {
            let pane = owner.panes.iter().find(|pane| pane.id == id)?;
            Some((*lease, owner, pane))
        });
        let found = matches.next()?;
        matches.next().is_none().then_some(found)
    }

    fn panes(&self) -> Vec<Pane> {
        if self.owners.len() == 1 {
            // Each individual catalog already passed the size and ID checks.
            return self.owners.values().next().unwrap().panes.clone();
        }
        // Filter conflicts before capping the list. Even a duplicate beyond
        // the cap would prevent dispatch, and forwarding both IDs would make
        // a remote gateway reject the entire machine's catalog.
        let mut seen = BTreeSet::new();
        let mut conflicts = BTreeSet::new();
        for pane in self.owners.values().flat_map(|owner| &owner.panes) {
            if !seen.insert(&pane.id) {
                conflicts.insert(&pane.id);
            }
        }
        let mut panes: Vec<_> = self
            .owners
            .values()
            .flat_map(|owner| {
                owner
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
    fn publish(&self, panes: Vec<Pane>) {
        let mut state = self.directory.state.lock().unwrap();
        let owner = state.owners.get_mut(&self.id).unwrap();
        if owner.panes != panes {
            owner.panes = panes;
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
        let state = self.state.lock().unwrap();
        let revision = state.revision;
        let online = !self.remote || !state.owners.is_empty();
        let mut panes = state.panes();
        drop(state);
        panes.sort_by_key(|pane| (pane.app, pane.pid, pane.number));
        (revision, online, panes)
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
        Ok((owner.channel.clone(), writable))
    }

    pub fn handle(&self, command: Request) -> Reply {
        self.bound(command, None)
    }

    pub fn bound(&self, command: Request, expected: Option<u64>) -> Reply {
        if !command.valid() {
            return Reply::Invalid;
        }
        let write = matches!(command, Request::Write { .. });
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
            command,
            expires: Instant::now() + timeout,
            reply,
        };
        if channel.try_send(call).is_err() {
            return Reply::Busy;
        }
        // Never replay a write whose receipt was lost.
        match result.recv_timeout(timeout) {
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

    fn register(&self, channel: mpsc::SyncSender<Call>, panes: Vec<Pane>) -> Lease<'_> {
        let mut state = self.state.lock().unwrap();
        state.revision += 1;
        let id = state.revision;
        state.owners.insert(id, Owner { panes, channel });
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
        let check = |reply| -> RemoteResult<Vec<Pane>> {
            let Reply::Catalog { mut panes } = reply else {
                return Err("invalid terminal catalog".into());
            };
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
            Ok(panes)
        };
        let (send, receive) = mpsc::sync_channel::<Call>(1);
        let timeout = self.timeout();
        // Negotiate independently on each hop. Current peers return their
        // initial catalog in one round trip. v1 peers keep their original
        // strict grammar and never see a page request or a new frame field.
        let mut probe = |q: &Request| exchange(q, Instant::now() + timeout);
        let (initial, pages, codex) = match probe(&Request::codex_catalog())? {
            Reply::Invalid => match probe(&Request::paged_catalog())? {
                Reply::Invalid => (check(probe(&Request::List)?)?, false, false),
                reply => (check(reply)?, true, false),
            },
            reply => (check(reply)?, true, true),
        };
        let lease = self.register(send, initial);
        let mut next = Instant::now() + REFRESH;
        while !stop.load(Ordering::Acquire) {
            if Instant::now() >= next {
                let panes = check(exchange(&Request::List, Instant::now() + timeout)?)?;
                lease.publish(panes);
                next = Instant::now() + REFRESH;
            }
            match receive.recv_timeout(Duration::from_millis(150)) {
                Ok(call) => lease.dispatch(call, stop, |request, expires| {
                    match request {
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

    #[test]
    fn conditional_catalog_tracks_owner_changes_without_caching_permissions() {
        let dir = Directory::new(true, true);
        let (send, _rx) = mpsc::sync_channel(1);
        let lease = dir.register(send.clone(), vec![pane(true)]);
        let (mut g, token) = gateway(&dir, true);
        let poll = |g: &mut Gateway, token: &str, revision: u32| {
            let data = format!(
                "POST /list HTTP/1.1\r\nHost: phone\r\nOrigin: https://phone\r\nContent-Type: application/json\r\nAuthorization: Bearer {token}\r\nX-JTerm-Catalog: {revision}\r\nContent-Length: 0\r\n\r\n"
            );
            let request = read_terminal_request(&mut data.as_bytes(), "phone").unwrap();
            match g.handle(request) {
                session::Reply::Status(code) => (code, Value::Null),
                session::Reply::Json(data) => (200, serde_json::from_slice(&data).unwrap()),
                _ => panic!("unexpected reply"),
            }
        };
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
    fn queued_writes_recheck_the_current_catalog_and_shutdown_flag() {
        let dir = Directory::new(true, false);
        let (send, _receive) = mpsc::sync_channel(1);
        let lease = dir.register(send.clone(), vec![pane(true)]);
        let stop = AtomicBool::new(false);
        let dispatch = |expires| {
            let (reply, result) = mpsc::sync_channel(1);
            let call = Call {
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
