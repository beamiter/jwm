//! Private Linux runtime sockets. Only applications explicitly selected by the
//! local user get a listener. No shell is created and there is no fallback to
//! desktop input. Registrations disappear on disconnect, including crashes.
use super::wire::{self, App, Pane, Reply, Request};
use jwm::remote::RemoteResult;
use jwm::remote::relay::terminal::Route;
use jwm::remote::relay_setup::ensure_private_dir;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io;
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
    next: u64,
}

struct Owner {
    panes: Vec<Pane>,
    channel: mpsc::SyncSender<Call>,
}

struct Lease<'a> {
    id: u64,
    directory: &'a Directory,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.directory.state.lock().unwrap().owners.remove(&self.id);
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
        let state = self.state.lock().unwrap();
        let online = !self.remote || !state.owners.is_empty();
        let mut panes: Vec<_> = state
            .owners
            .values()
            .flat_map(|owner| owner.panes.iter().cloned())
            .take(wire::MAX_PANES)
            .collect();
        panes.sort_by_key(|pane| (pane.app, pane.pid, pane.number));
        (online, panes)
    }

    pub fn owner(&self, pane: &str) -> Option<u64> {
        let state = self.state.lock().unwrap();
        let mut owners = state
            .owners
            .iter()
            .filter(|(_, owner)| owner.panes.iter().any(|p| p.id == pane));
        let id = *owners.next()?.0;
        owners.next().is_none().then_some(id)
    }

    pub fn handle(&self, command: Request) -> Reply {
        self.bound(command, None)
    }

    pub fn bound(&self, command: Request, expected: Option<u64>) -> Reply {
        if !command.valid() {
            return Reply::Invalid;
        }
        let write = matches!(command, Request::Write { .. });
        let id = match &command {
            Request::List => {
                return Reply::Catalog {
                    panes: self.catalog().1,
                };
            }
            Request::Read { pane, .. } | Request::Write { pane, .. } => pane,
        };
        let (channel, writable) = {
            let state = self.state.lock().unwrap();
            let mut matching = state.owners.iter().filter_map(|(lease, owner)| {
                let pane = owner.panes.iter().find(|p| &p.id == id)?;
                Some((*lease, owner.channel.clone(), self.control && pane.writable))
            });
            let Some(owner) = matching.next() else {
                return Reply::Gone;
            };
            if matching.next().is_some() || expected.is_some_and(|id| id != owner.0) {
                return Reply::Gone;
            }
            (owner.1, owner.2)
        };
        if write && !writable {
            return Reply::ReadOnly;
        }
        let timeout = if self.remote {
            PEER_TIMEOUT
        } else {
            LOCAL_TIMEOUT
        };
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
            Ok(Reply::Frame { mut frame }) if !write && frame.valid() => {
                frame.writable &= writable;
                Reply::Frame { frame }
            }
            Ok(Reply::Accepted) if write => Reply::Accepted,
            Ok(Reply::Unchanged) if !write => Reply::Unchanged,
            Ok(r @ (Reply::Busy | Reply::Gone | Reply::Invalid | Reply::ReadOnly)) => r,
            _ if write => Reply::Unconfirmed,
            _ => Reply::Gone,
        }
    }

    fn register(&self, channel: mpsc::SyncSender<Call>, panes: Vec<Pane>) -> Lease<'_> {
        let mut state = self.state.lock().unwrap();
        state.next += 1;
        let id = state.next;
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
        mut exchange: impl FnMut(&Request) -> RemoteResult<Reply>,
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
        let lease = self.register(send, check(exchange(&Request::List)?)?);
        let mut next = Instant::now() + REFRESH;
        while !stop.load(Ordering::Acquire) {
            if Instant::now() >= next {
                let panes = check(exchange(&Request::List)?)?;
                self.state
                    .lock()
                    .unwrap()
                    .owners
                    .get_mut(&lease.id)
                    .unwrap()
                    .panes = panes;
                next = Instant::now() + REFRESH;
            }
            match receive.recv_timeout(Duration::from_millis(150)) {
                Ok(call) if Instant::now() >= call.expires => {
                    let _ = call.reply.send(Reply::Busy);
                }
                Ok(call) => {
                    let _ = call.reply.send(exchange(&call.command)?);
                }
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
                        let _ = directory.run(None, &stop, |request| link.exchange(request));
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
        lock.try_lock()
            .map_err(|_| format!("{} is already shared in this session", app.name()))?;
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

fn run_app(
    dir: &Directory,
    app: App,
    pid: u32,
    stop: &AtomicBool,
    stream: &mut UnixStream,
) -> RemoteResult<()> {
    stream.set_read_timeout(Some(LOCAL_TIMEOUT))?;
    stream.set_write_timeout(Some(LOCAL_TIMEOUT))?;
    dir.run(Some((app, pid)), stop, |request| {
        wire::send(stream, request, wire::MAX_REQUEST)?;
        Ok(wire::receive(stream, wire::MAX_REPLY)?)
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
        let (send, receive) = mpsc::sync_channel::<Call>(1);
        thread::spawn(move || {
            while let Ok(call) = receive.recv() {
                let response = match call.command {
                    Request::Read { known, .. } if known == "d".repeat(16) => Reply::Unchanged,
                    Request::Read { .. } => Reply::Frame {
                        frame: wire::Frame {
                            rows: vec![vec![wire::Run("test".into(), -1, -1, 0)]],
                            history: 0,
                            cols: 40,
                            alternate: false,
                            generation: 7,
                            writable: true,
                            revision: "d".repeat(16),
                            clipped: false,
                        },
                    },
                    Request::Write { .. } => {
                        writes.fetch_add(1, Ordering::Relaxed);
                        Reply::Accepted
                    }
                    Request::List => unreachable!(),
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
        let _owner = listen(&dir, true, writes.clone());
        let (mut g, token) = gateway(&dir, true);
        assert_eq!(
            post(&mut g, &token, "frame", view("one", 1)).1["status"],
            "frame"
        );
        g.interrupted.store(true, Ordering::Release);
        assert!(g.active().unwrap());
        assert_eq!(post(&mut g, &token, "input", key("one", 1, 1)).0, 409);
        assert_eq!(
            post(&mut g, &token, "frame", view("one", 1)).1["status"],
            "gone"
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
        assert!(matches!(dir.handle(command()), Reply::Gone));
        drop(duplicate);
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
    fn catalog_requires_real_app_and_pid_and_unique_pane_ids() {
        for (app, pid, count) in [
            (App::Anvil, 123, 1),
            (App::Forge, 45, 1),
            (App::Forge, 123, 2),
        ] {
            let dir = Directory::new(true, false);
            let stop = AtomicBool::new(true);
            assert!(
                dir.run(Some((app, pid)), &stop, |_| Ok(Reply::Catalog {
                    panes: vec![pane(true); count]
                }))
                .is_err()
            );
            assert!(dir.catalog().1.is_empty());
        }
    }
}
