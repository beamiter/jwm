//! An opt-in pair of desktops. The directory can only list published
//! summaries. Each publication owns a fresh relay slot and a single
//! independently authenticated, role-limited mirror connection.
use super::*;
use crate::phone::device;
use jwm::remote::{
    key::load_key_file,
    relay::{ShareProgress, terminal::Route},
    relay_setup::{self as cfg, RelayRoute},
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use zeroize::Zeroizing;

const PROBE: &str = "session-pool-list-v1";
const MAX_PUBLISHED: usize = 32;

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
        route(&format!(
            "pool-{}",
            if host { &self.local } else { &self.peer }
        ))
    }

    pub fn probe(&self) -> RemoteResult<Vec<Entry>> {
        let rows: Vec<Entry> = self.directory(false)?.connect()?.exchange_record(&PROBE)?;
        validate(&rows)?;
        Ok(rows)
    }
}

fn route(id: &str) -> RemoteResult<Route> {
    let dir = cfg::current_remote_dir()?;
    let target = id.parse::<RelayRoute>()?.resolve(cfg::current_remote_dir)?;
    let relay = Zeroizing::new(load_key_file(&cfg::relay_key_path(&dir))?);
    let key = Zeroizing::new(load_key_file(&dir.join("session-pool.key"))?);
    Route::session(&target, &relay, &key)
}

pub(super) fn mirror(slot: &str) -> RemoteResult<Route> {
    if !valid_id(slot) {
        return Err("invalid pool slot".into());
    }
    route(&format!("tab-{slot}"))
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

struct Publication {
    entry: Entry,
    channel: Channel,
    occupied: AtomicBool,
    revoked: AtomicBool,
    // Withdraw waits for an already admitted operation, never for a new poll.
    flight: Mutex<()>,
}
impl Publication {
    // Refuse operations immediately, but let an authenticated viewer receive
    // an explicit end on its next poll instead of a transport retry.
    fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        if !self.occupied.load(Ordering::SeqCst) {
            self.channel.close();
        }
    }
}

struct Connection<'a>(&'a Publication);
impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.0.occupied.store(false, Ordering::SeqCst);
        if self.0.revoked.load(Ordering::SeqCst) {
            self.0.channel.close();
        }
    }
}

type Registry = Arc<Mutex<BTreeMap<String, Arc<Publication>>>>;

#[derive(Default)]
pub(super) struct Pool {
    entries: Registry,
    directory: Option<(Pair, Arc<Channel>)>,
    idle: Option<std::time::Instant>,
}

// A display in power save may service JWM IPC only once per second.
// Check independent rooms concurrently. Every room still has to pass its
// own fresh lock/expiry check. Reserve broker connections for active mirrors.
pub(super) fn activities<'a>(
    broker: wire::App,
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
                                    action: Control::Inspect,
                                })
                                .ok()?
                            else {
                                return None;
                            };
                            (info.id == id).then_some((info.id.clone(), info))
                        })
                        .ok()
                })
                .collect();
            result.extend(jobs.into_iter().filter_map(|job| job.join().ok().flatten()));
        });
    }
    result
}

fn directory(entries: &Registry, broker: wire::App) -> Vec<Entry> {
    let offers: Vec<_> = entries
        .lock()
        .unwrap()
        .values()
        .filter(|p| p.channel.ready())
        .cloned()
        .collect();
    let checked = activities(broker, offers.iter().map(|p| p.entry.id.as_str()));
    offers
        .into_iter()
        .filter_map(|p| {
            let info = checked.get(&p.entry.id)?;
            // A withdrawal may race the lock checks. Never expose a stale offer,
            // member names, history, terminal contents or credentials.
            if !p.channel.live() || p.revoked.load(Ordering::Acquire) {
                return None;
            }
            Some(Entry {
                occupied: p.occupied.load(Ordering::Acquire),
                remaining_seconds: info.remaining_seconds,
                paused: info.input_paused.unwrap_or(false),
                ..p.entry.clone()
            })
        })
        .collect()
}

impl Pool {
    pub fn retain(&mut self, live: impl Fn(&str) -> bool) {
        let mut entries = self.entries.lock().unwrap();
        let healthy = self.directory.as_ref().is_some_and(|(_, d)| d.live());
        entries.retain(|id, p| {
            if healthy && live(id) && p.channel.live() {
                return true;
            }
            p.revoke();
            false
        });
        if entries.is_empty()
            && (!healthy
                || self
                    .idle
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed()
                    >= Duration::from_secs(3))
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
        Status {
            role: Some(p.entry.role),
            ready: p.channel.ready() && self.directory.as_ref().is_some_and(|(_, d)| d.ready()),
            occupied: p.occupied.load(Ordering::Acquire),
        }
    }

    pub fn withdraw(&mut self, id: &str) {
        let p = self.entries.lock().unwrap().remove(id);
        if let Some(p) = p {
            p.revoke();
            drop(p.flight.lock().unwrap());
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
                            if query != PROBE {
                                return Err("invalid directory request".into());
                            }
                            Ok(directory(&entries, broker))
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
            paused: false,
            remaining_seconds: None,
        };
        let route = mirror(&entry.slot)?;
        self.start_directory(pair, broker)?;
        self.idle = None;
        let publication = Arc::new(Publication {
            entry,
            channel: Channel::default(),
            occupied: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            flight: Mutex::new(()),
        });
        let p = publication.clone();
        thread::Builder::new()
            .name("pool-mirror".into())
            .spawn(move || {
                let result = route.serve_with_progress(
                    &p.channel.stop,
                    |s| p.channel.progress(s),
                    || {
                        let mut client = None;
                        let busy = Connection(&p);
                        p.occupied.store(true, Ordering::SeqCst);
                        let publication = &p;
                        move |request| {
                            let _keep = &busy;
                            let _guard = publication.flight.lock().unwrap();
                            if publication.revoked.load(Ordering::Acquire)
                                || !publication.channel.live()
                            {
                                publication.channel.close();
                                return Ok(Response::error("publication withdrawn"));
                            }
                            relay::forward(
                                &mut client,
                                broker,
                                &publication.entry.id,
                                role,
                                request,
                            )
                        }
                    },
                );
                p.channel.close();
                if let Err(e) = result {
                    eprintln!("Session pool mirror stopped: {e}");
                }
            })?;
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

    #[test]
    fn validate_complete_directory_before_display_or_selection() {
        let entry = Entry {
            id: "a".repeat(32),
            slot: "b".repeat(32),
            app: wire::App::Ember,
            number: 2,
            title: "job".into(),
            role: Role::Edit,
            occupied: false,
            paused: false,
            remaining_seconds: Some(60),
        };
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
