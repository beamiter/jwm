//! An opt-in pair of desktops. The directory can only list published
//! summaries. Each publication owns a fresh random namespace of independently
//! authenticated, role-limited mirror connections on the existing relay.
use super::*;
use crate::phone::device;
use jwm::remote::{
    key::load_key_file,
    protocol::ProtocolError,
    relay::{ShareProgress, terminal::Route},
    relay_setup::{self as cfg, RelayRoute},
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::Instant;
use zeroize::Zeroizing;

const PROBE: &str = "session-pool-list-v1";
const PROBE_MULTI: &str = "session-pool-list-v2";
const MAX_PUBLISHED: usize = 32;
pub(super) const MAX_MIRRORS: usize = 4;

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Pair {
    pub local: String,
    pub peer: String,
}

impl Pair {
    pub fn load() -> RemoteResult<Option<Self>> {
        let path = cfg::current_remote_dir()?.join("session-pool.json");
        let Some(pair) = device::read::<Self>(&path)? else {
            return Ok(None);
        };
        if pair.local == pair.peer
            || [&pair.local, &pair.peer]
                .iter()
                .any(|id| id.len() > 36 || cfg::validate_id(id).is_err())
        {
            return Err("invalid session-pool.json device names".into());
        }
        Ok(Some(pair))
    }

    pub fn required() -> RemoteResult<Self> {
        Self::load()?.ok_or_else(|| "尚未配置共享池配对".into())
    }

    fn directory(&self, host: bool) -> RemoteResult<Route> {
        let id = format!("pool-{}", if host { &self.local } else { &self.peer });
        Ok(routes(&id, 1)?.remove(0))
    }

    pub fn probe(&self) -> RemoteResult<Vec<Entry>> {
        let route = self.directory(false)?;
        let mut link = route.connect()?;
        let rows: Vec<Entry> = match link.exchange_record(&PROBE_MULTI) {
            Ok(rows) => rows,
            // A v1 directory closes the authenticated link on an unknown
            // query. Retry only this read-only lookup on a *fresh* link.
            Err(error)
                if matches!(error.downcast_ref::<ProtocolError>(),
                Some(ProtocolError::Io(e)) if matches!(e.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset)) =>
            {
                drop(link);
                route.connect()?.exchange_record(&PROBE)?
            }
            Err(error) => return Err(error),
        };
        validate(&rows)?;
        Ok(rows)
    }
}

// Resolve the address and keys once, including for listeners started later.
// Route zero retains the v1 ID. All routes have the same publication lifetime.
fn routes(id: &str, count: usize) -> RemoteResult<Vec<Route>> {
    let dir = cfg::current_remote_dir()?;
    let target = id.parse::<RelayRoute>()?.resolve(cfg::current_remote_dir)?;
    let relay = Zeroizing::new(load_key_file(&cfg::relay_key_path(&dir))?);
    let key = Zeroizing::new(load_key_file(&dir.join("session-pool.key"))?);
    let mut routes = vec![Route::session(&target, &relay, &key)?];
    for i in 1..count {
        let sibling = format!("{id}-{i}@{}", target.address()).parse()?;
        routes.push(Route::session(&sibling, &relay, &key)?);
    }
    Ok(routes)
}

// A publication normally fills in order. The count is only a first guess:
// participants may leave holes or join after discovery.
pub(super) fn mirrors_near(slot: &str, preferred: Option<usize>) -> RemoteResult<relay::Routes> {
    Ok(relay::Routes::new(mirrors(slot)?, preferred))
}

fn mirrors(slot: &str) -> RemoteResult<Vec<Route>> {
    if !valid_id(slot) {
        return Err("invalid pool slot".into());
    }
    routes(&format!("tab-{slot}"), MAX_MIRRORS)
}

fn valid_id(id: &str) -> bool {
    wire::valid_pane(id) && !id.bytes().any(|b| b.is_ascii_uppercase())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub id: String,
    pub slot: String,
    pub app: wire::App,
    pub number: u32,
    pub title: String,
    pub role: Role,
    pub occupied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<usize>,
    pub paused: bool,
    pub remaining_seconds: Option<u64>,
}

fn validate(rows: &[Entry]) -> RemoteResult<()> {
    let mut ids = BTreeSet::new();
    let mut slots = BTreeSet::new();
    if rows.len() > MAX_PUBLISHED
        || !rows.iter().all(|e| {
            valid_id(&e.id)
                && valid_id(&e.slot)
                && label(&e.title, 96)
                && ids.insert(&e.id)
                && slots.insert(&e.slot)
                && e.connections
                    .is_none_or(|n| n <= MAX_MIRRORS && (n < MAX_MIRRORS || e.occupied))
                && e.remaining_seconds.is_none_or(|s| s <= 86400)
        })
    {
        return Err("invalid session pool directory".into());
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Action {
    Inspect,
    Publish { role: Role, peer: String },
    Withdraw,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Status {
    pub role: Option<Role>,
    pub ready: bool,
    pub occupied: bool,
}

#[derive(Default)]
struct Channel {
    stop: AtomicBool,
    ready: AtomicBool,
}
impl Channel {
    fn progress(&self, progress: ShareProgress) {
        self.ready.store(
            matches!(progress, ShareProgress::Waiting),
            Ordering::Release,
        );
    }
    fn live(&self) -> bool {
        !self.stop.load(Ordering::Acquire)
    }
    fn ready(&self) -> bool {
        self.live() && self.ready.load(Ordering::Acquire)
    }
    fn close(&self) {
        self.stop.store(true, Ordering::Release)
    }
}

#[derive(Default)]
struct Listener {
    channel: Channel,
    occupied: AtomicBool,
}

#[derive(Default)]
struct Listeners {
    slots: Vec<Arc<Listener>>,
    idle: Option<Instant>,
}

impl Listeners {
    fn connections(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.occupied.load(Ordering::Acquire))
            .count()
    }

    fn ready(&self) -> bool {
        self.slots.iter().any(|s| s.channel.ready())
    }

    // Reclaim extra relay registrations after the reconnect grace period.
    // Keep the original route waiting even when no one is attached.
    fn trim(&mut self, now: Instant) {
        if self.slots.len() < 2 || self.connections() != 0 || !self.slots[0].channel.ready() {
            self.idle = None;
        } else if now.duration_since(*self.idle.get_or_insert(now)) >= Duration::from_secs(20) {
            for listener in self.slots.drain(1..) {
                listener.channel.close();
            }
            self.idle = None;
        }
    }
}

struct Publication {
    entry: Entry,
    broker: wire::App,
    routes: Vec<Route>,
    listeners: Mutex<Listeners>,
    revoked: AtomicBool,
    // Withdraw drains already admitted operations without serializing polls
    // from different viewers or holding any lock over the relay handshake.
    flight: RwLock<()>,
}

impl Publication {
    fn live(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
            && self
                .listeners
                .lock()
                .unwrap()
                .slots
                .iter()
                .any(|s| s.channel.live())
    }

    // Refuse operations immediately, but let each authenticated viewer receive
    // an explicit end on its next poll instead of a transport retry.
    fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        for listener in &self.listeners.lock().unwrap().slots {
            if !listener.occupied.load(Ordering::SeqCst) {
                listener.channel.close();
            }
        }
    }

    // One waiting listener per publication at first. Grow only on a successful
    // Join, so listing many idle publications does not fill the relay.
    fn listen(self: &Arc<Self>) -> RemoteResult<()> {
        let mut listeners = self.listeners.lock().unwrap();
        if self.revoked.load(Ordering::Acquire)
            || listeners
                .slots
                .iter()
                .any(|s| s.channel.live() && !s.occupied.load(Ordering::Acquire))
        {
            return Ok(());
        }
        let index = listeners
            .slots
            .iter()
            .position(|s| !s.channel.live())
            .unwrap_or(listeners.slots.len());
        if index == self.routes.len() {
            return Ok(());
        }
        let listener = Arc::new(Listener::default());
        let slot = listener.clone();
        let publication = self.clone();
        thread::Builder::new()
            .name("pool-mirror".into())
            .spawn(move || {
                let result = publication.serve(index, &slot);
                slot.channel.close();
                if let Err(e) = result {
                    eprintln!("Session pool mirror stopped: {e}");
                }
            })?;
        if index == listeners.slots.len() {
            listeners.slots.push(listener);
        } else {
            listeners.slots[index] = listener;
        }
        Ok(())
    }

    fn serve(self: &Arc<Self>, index: usize, slot: &Listener) -> RemoteResult<()> {
        self.routes[index].serve_with_progress(
            &slot.channel.stop,
            |s| slot.channel.progress(s),
            || {
                // Serialize admission with trimming the set of idle listeners.
                let mut listeners = self.listeners.lock().unwrap();
                listeners.idle = None;
                slot.occupied.store(true, Ordering::SeqCst);
                drop(listeners);
                let busy = Connection {
                    publication: self,
                    slot,
                };
                let mut client = None;
                move |request| {
                    let _keep = &busy;
                    let _guard = self.flight.read().unwrap();
                    if self.revoked.load(Ordering::Acquire) || !slot.channel.live() {
                        slot.channel.close();
                        return Ok(Response::error("publication withdrawn"));
                    }
                    let joining = client.is_none();
                    let response = relay::forward(
                        &mut client,
                        self.broker,
                        &self.entry.id,
                        self.entry.role,
                        request,
                    )?;
                    if joining
                        && client.is_some()
                        && let Err(e) = self.listen()
                    {
                        eprintln!("Could not start another session pool mirror: {e}");
                    }
                    Ok(response)
                }
            },
        )
    }

    fn offer(&self, info: &Activity, multi: bool) -> Option<Entry> {
        let listeners = self.listeners.lock().unwrap();
        if self.revoked.load(Ordering::Acquire) {
            return None;
        }
        let (occupied, connections) = if multi {
            if !listeners.ready() {
                return None;
            }
            let n = listeners.connections();
            (
                n == MAX_MIRRORS
                    || !listeners
                        .slots
                        .iter()
                        .any(|s| s.channel.live() && !s.occupied.load(Ordering::Acquire)),
                Some(n),
            )
        } else {
            // A legacy client can only join route zero and rejects extra fields.
            let first = listeners.slots.first()?;
            if !first.channel.ready() {
                return None;
            }
            (first.occupied.load(Ordering::Acquire), None)
        };
        Some(Entry {
            occupied: occupied || info.members.len() >= MAX_PEOPLE,
            connections,
            remaining_seconds: info.remaining_seconds,
            paused: info.input_paused.unwrap_or(false),
            ..self.entry.clone()
        })
    }
}

struct Connection<'a> {
    publication: &'a Publication,
    slot: &'a Listener,
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.slot.occupied.store(false, Ordering::SeqCst);
        if self.publication.revoked.load(Ordering::SeqCst) {
            self.slot.channel.close();
        }
    }
}

type Registry = Arc<Mutex<BTreeMap<String, Arc<Publication>>>>;

#[derive(Default)]
pub(super) struct Pool {
    entries: Registry,
    directory: Option<(Pair, Arc<Channel>)>,
    idle: Option<Instant>,
}

// A display in power save may service JWM IPC only once per second.
// Check independent rooms concurrently. Every room still has to pass its
// own fresh lock/expiry check. Reserve broker connections for active mirrors.
pub(super) fn activities<'a>(
    broker: wire::App,
    has_admission: bool,
    ids: impl Iterator<Item = &'a str>,
) -> BTreeMap<String, Activity> {
    let ids: Vec<_> = ids.collect();
    let mut result = BTreeMap::new();
    for batch in ids.chunks(16) {
        thread::scope(|scope| {
            let jobs: Vec<_> = batch
                .iter()
                .filter_map(|&id| {
                    thread::Builder::new()
                        .name("pool-status".into())
                        .spawn_scoped(scope, move || {
                            let Response::Activity(info) = Client::connect(broker)
                                .ok()?
                                .exchange(Request::Control {
                                    id: id.into(),
                                    action: if has_admission {
                                        Control::Members
                                    } else {
                                        Control::Inspect
                                    },
                                })
                                .ok()?
                            else {
                                return None;
                            };
                            if info.id != id || (has_admission && info.admission.as_ref()?.sealed) {
                                return None;
                            }
                            Some((info.id.clone(), info))
                        })
                        .ok()
                })
                .collect();
            result.extend(jobs.into_iter().filter_map(|job| job.join().ok().flatten()));
        });
    }
    result
}

fn directory(entries: &Registry, broker: wire::App, multi: bool) -> Vec<Entry> {
    let offers: Vec<_> = entries
        .lock()
        .unwrap()
        .values()
        .filter(|p| p.listeners.lock().unwrap().ready())
        .cloned()
        .collect();
    let checked = activities(broker, true, offers.iter().map(|p| p.entry.id.as_str()));
    offers
        .into_iter()
        .filter_map(|p| {
            let info = checked.get(&p.entry.id)?;
            // A withdrawal may race the lock checks. Never expose a stale offer,
            // member names, history, terminal contents or credentials.
            p.offer(info, multi)
        })
        .collect()
}

impl Pool {
    pub fn retain(&mut self, live: impl Fn(&str) -> bool) {
        let mut entries = self.entries.lock().unwrap();
        let healthy = self.directory.as_ref().is_some_and(|(_, d)| d.live());
        entries.retain(|id, p| {
            if healthy && live(id) && p.live() {
                p.listeners.lock().unwrap().trim(Instant::now());
                return true;
            }
            p.revoke();
            false
        });
        if entries.is_empty()
            && (!healthy
                || self.idle.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(3))
            && let Some((_, dir)) = self.directory.take()
        {
            dir.close();
        }
    }

    pub fn status(&self, id: &str) -> Status {
        let entries = self.entries.lock().unwrap();
        let Some(p) = entries.get(id) else {
            return Status::default();
        };
        let listeners = p.listeners.lock().unwrap();
        Status {
            role: Some(p.entry.role),
            ready: listeners.ready() && self.directory.as_ref().is_some_and(|(_, d)| d.ready()),
            occupied: listeners.connections() > 0,
        }
    }

    pub fn withdraw(&mut self, id: &str) {
        let p = self.entries.lock().unwrap().remove(id);
        if let Some(p) = p {
            p.revoke();
            drop(p.flight.write().unwrap());
        }
        // The next sweep closes an empty directory. This also handles a
        // quick withdraw + republish without racing relay deregistration.
    }

    fn start_directory(&mut self, pair: Pair, broker: wire::App) -> RemoteResult<()> {
        if let Some((active, channel)) = &self.directory {
            if active != &pair || !channel.live() {
                return Err("共享池配置已变化，请先撤回旧的发布".into());
            }
            return Ok(());
        }
        let route = pair.directory(true)?;
        let entries = self.entries.clone();
        let channel = Arc::new(Channel::default());
        let d = channel.clone();
        thread::Builder::new()
            .name("pool-directory".into())
            .spawn(move || {
                let result = route.serve_with_progress(
                    &d.stop,
                    |s| d.progress(s),
                    || {
                        |query: String| {
                            if query != PROBE && query != PROBE_MULTI {
                                return Err("invalid directory request".into());
                            }
                            Ok(directory(&entries, broker, query == PROBE_MULTI))
                        }
                    },
                );
                d.close();
                if let Err(e) = result {
                    eprintln!("Session pool directory stopped: {e}");
                }
            })?;
        self.directory = Some((pair, channel));
        Ok(())
    }

    pub fn publish(
        &mut self,
        broker: wire::App,
        room: &Summary,
        pane: &wire::Pane,
        role: Role,
        peer: &str,
    ) -> RemoteResult<()> {
        if room.role < role || room.pane != pane.id {
            return Err("不能超出源会话权限".into());
        }
        let pair = Pair::required()?;
        if pair.peer != peer {
            return Err("配对设备已变化，请重新确认".into());
        }
        {
            let entries = self.entries.lock().unwrap();
            if entries.contains_key(&room.id) {
                return Err("已在公网池，请先撤回原发布".into());
            }
            if entries.len() >= MAX_PUBLISHED {
                return Err("共享池已满".into());
            }
        }
        let entry = Entry {
            id: room.id.clone(),
            slot: format!("{:032x}", rand::random::<u128>()),
            app: pane.app,
            number: pane.number,
            title: room.title.clone(),
            role,
            occupied: false,
            connections: None,
            paused: false,
            remaining_seconds: None,
        };
        let routes = mirrors(&entry.slot)?;
        self.start_directory(pair, broker)?;
        self.idle = None;
        let publication = Arc::new(Publication {
            entry,
            broker,
            routes,
            listeners: Mutex::default(),
            revoked: AtomicBool::new(false),
            flight: RwLock::default(),
        });
        publication.listen()?;
        self.entries
            .lock()
            .unwrap()
            .insert(room.id.clone(), publication);
        Ok(())
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        if let Some((_, dir)) = self.directory.take() {
            dir.close()
        }
        self.retain(|_| false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Entry {
        Entry {
            id: "a".repeat(32),
            slot: "b".repeat(32),
            app: wire::App::Ember,
            number: 2,
            title: "job".into(),
            role: Role::Edit,
            occupied: false,
            connections: None,
            paused: false,
            remaining_seconds: Some(60),
        }
    }

    fn publication(n: usize) -> Publication {
        let slots = (0..MAX_MIRRORS)
            .map(|i| {
                let slot = Arc::new(Listener::default());
                slot.channel.progress(ShareProgress::Waiting);
                slot.occupied.store(i < n, Ordering::Release);
                slot
            })
            .collect();
        Publication {
            entry: entry(),
            broker: wire::App::Ember,
            routes: vec![],
            listeners: Mutex::new(Listeners { slots, idle: None }),
            revoked: AtomicBool::new(false),
            flight: RwLock::default(),
        }
    }

    #[test]
    fn v1_tracks_only_the_original_route_while_v2_counts_all_viewers() {
        let info = Activity {
            id: entry().id,
            members: vec!["private-name".into()],
            focus: None,
            proposal_count: 2,
            remaining_seconds: Some(44),
            input_paused: Some(true),
            admission: None,
        };
        for n in 0..=MAX_MIRRORS {
            let p = publication(n);
            let legacy = p.offer(&info, false).unwrap();
            let json = serde_json::to_value(&legacy).unwrap();
            assert!(json.get("connections").is_none());
            assert!(!json.to_string().contains("private-name"));
            assert_eq!(legacy.occupied, n > 0);
            let offer = p.offer(&info, true).unwrap();
            assert_eq!(offer.slot, legacy.slot);
            assert_eq!(offer.connections, Some(n));
            assert_eq!(offer.occupied, n == MAX_MIRRORS);
            assert!(offer.paused);
            validate(&[legacy]).unwrap();
            validate(&[offer]).unwrap();
            p.revoke();
            assert!(p.offer(&info, true).is_none());
            assert!(p.offer(&info, false).is_none());
        }
        let full = Activity {
            members: vec!["local".into(); MAX_PEOPLE],
            ..info
        };
        let p = publication(0);
        assert!(p.offer(&full, false).unwrap().occupied);
        assert!(p.offer(&full, true).unwrap().occupied);
        assert_eq!(p.offer(&full, true).unwrap().connections, Some(0));
    }

    #[test]
    fn trim_reclaims_only_spare_listeners_after_reconnect_grace() {
        let p = publication(1);
        let mut listeners = p.listeners.lock().unwrap();
        let slots = listeners.slots.clone();
        let now = Instant::now();
        listeners.trim(now);
        listeners.trim(now + Duration::from_secs(30));
        slots[0].occupied.store(false, Ordering::Release);
        listeners.trim(now + Duration::from_secs(31));
        listeners.trim(now + Duration::from_secs(46));
        assert_eq!(listeners.slots.len(), MAX_MIRRORS);
        listeners.trim(now + Duration::from_secs(52));
        assert_eq!(listeners.slots.len(), 1);
        assert!(slots[0].channel.ready());
        assert!(slots[1..].iter().all(|s| !s.channel.live()));
    }

    #[test]
    fn revoke_stops_idle_routes_and_ends_every_active_viewer() {
        let p = publication(2);
        let slots = p.listeners.lock().unwrap().slots.clone();
        p.revoke();
        assert!(!p.live());
        for slot in &slots[..2] {
            assert!(slot.channel.live());
            drop(Connection {
                publication: &p,
                slot,
            });
        }
        assert!(slots.iter().all(|s| !s.channel.live()));
    }

    #[test]
    fn validate_complete_directory_before_display_or_selection() {
        let mut entry = entry();
        entry.connections = Some(MAX_MIRRORS);
        assert!(validate(std::slice::from_ref(&entry)).is_err());
        entry.occupied = true;
        entry.connections = Some(MAX_MIRRORS + 1);
        assert!(validate(std::slice::from_ref(&entry)).is_err());
        entry.connections = None;
        let mut other = entry.clone();
        other.id = "c".repeat(32);
        assert!(validate(&[entry.clone(), other.clone()]).is_err());
        other.slot = "d".repeat(32);
        validate(&[entry.clone(), other.clone()]).unwrap();
        other.id = entry.id.clone();
        assert!(validate(&[entry, other.clone()]).is_err());
        other.title.push('\x1b');
        assert!(validate(&[other]).is_err());
    }
}
