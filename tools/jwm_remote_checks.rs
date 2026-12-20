//! Background status for known destinations. Opening the hub never loads a
//! key. Only an explicit status check authenticates to saved relay routes.
use jwm::remote::peer_probe::{ProbeResult, ProbeStatus, ProbeTarget, probe_all};
use jwm::remote::relay::{self, HostStatus, RelayTarget};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Forget old observations without polling a public relay while Alt+R is idle.
const FRESH_FOR: Duration = Duration::from_secs(60);

pub(super) struct Computer {
    pub name: String,
    pub detail: String,
    pub saved: bool,
    pub is_relay: bool,
    pub probe: ProbeTarget,
    pub relay: Option<(RelayTarget, PathBuf)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Registration {
    Checking,
    Ready,
    Busy,
    Online,
    Offline,
    Key,
    Unknown,
}

impl From<HostStatus> for Registration {
    fn from(status: HostStatus) -> Self {
        match status {
            HostStatus::Waiting => Self::Ready,
            HostStatus::Busy => Self::Busy,
            HostStatus::HostOnline => Self::Online,
            HostStatus::Free => Self::Offline,
        }
    }
}

impl Registration {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Busy => "Busy",
            Self::Online => "Online",
            Self::Offline => "Offline",
            Self::Checking => "Checking…",
            Self::Key => "Check relay key",
            Self::Unknown => "Unverified",
        }
    }

    // Both an available host and a host in use are online. Legacy relays
    // can't distinguish them, so never present their answer as "Ready".
    pub fn online(self) -> Option<bool> {
        match self {
            Self::Ready | Self::Busy | Self::Online => Some(true),
            Self::Offline => Some(false),
            _ => None,
        }
    }
}

// Several saved IDs commonly share one relay. Probe that endpoint only once,
// retaining the order of the rows. SSH aliases need their own resolution.
fn distinct_targets(computers: &[Computer]) -> (Vec<ProbeTarget>, Vec<usize>) {
    let mut targets = Vec::new();
    let mut by_endpoint = HashMap::new();
    let indices = computers
        .iter()
        .map(|c| {
            let endpoint = match &c.probe {
                ProbeTarget::Direct(address) => (false, address),
                ProbeTarget::Ssh(alias) => (true, alias),
            };
            *by_endpoint.entry(endpoint).or_insert_with(|| {
                targets.push(c.probe.clone());
                targets.len() - 1
            })
        })
        .collect();
    (targets, indices)
}

#[derive(Default)]
struct Status {
    tcp: Option<ProbeResult>,
    registration: Option<Registration>,
}

enum Update {
    Reachability(Vec<ProbeResult>),
    Relay(Vec<usize>, Registration),
}

struct Batch {
    rx: Receiver<Update>,
    deadline: Instant,
}

type RelayJob = (RelayTarget, PathBuf, Vec<usize>);

// Give independent servers a turn even when the first several IDs all use
// one stalled relay. Keep the existing global limit and share idle workers.
#[derive(Default)]
struct RelayQueue {
    pending: Vec<RelayJob>,
    active: HashMap<String, usize>,
}

impl RelayQueue {
    fn take(&mut self) -> Option<RelayJob> {
        let (index, _) = self
            .pending
            .iter()
            .enumerate()
            .min_by_key(|(_, (route, _, _))| {
                self.active
                    .get(route.address())
                    .copied()
                    .unwrap_or_default()
            })?;
        let job = self.pending.remove(index);
        *self.active.entry(job.0.address().to_owned()).or_default() += 1;
        Some(job)
    }

    fn finish(&mut self, route: &RelayTarget) {
        if let Some(active) = self.active.get_mut(route.address()) {
            *active -= 1;
        }
    }
}

pub(super) struct Checks {
    status: Vec<Status>,
    tcp: Option<Batch>,
    relay: Option<Batch>,
    expires: Option<Instant>,
}

impl Checks {
    pub fn new(computers: &[Computer]) -> Self {
        let mut checks = Self {
            status: (0..computers.len()).map(|_| Status::default()).collect(),
            tcp: None,
            relay: None,
            expires: None,
        };
        checks.refresh(computers, false);
        checks
    }

    pub fn pending(&self) -> bool {
        self.tcp.is_some() || self.relay.is_some()
    }

    pub fn wake_after_ms(&self) -> Option<u16> {
        if self.pending() {
            return Some(50);
        }
        self.expires.map(|expires| {
            let ms = expires
                .saturating_duration_since(Instant::now())
                .as_millis();
            ms.clamp(1, u16::MAX as u128) as u16
        })
    }

    /// The text interface uses exactly the same work budget and credentials
    /// as the chooser. Its default remains TCP only.
    pub fn list(
        computers: &[Computer],
        authenticated: bool,
    ) -> Vec<(ProbeResult, Option<Registration>)> {
        let mut checks = Self::new(computers);
        if authenticated {
            checks.refresh(computers, true);
        }
        while checks.pending() {
            checks.update();
            if checks.pending() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        checks
            .status
            .into_iter()
            .map(|row| {
                (
                    row.tcp.unwrap_or(ProbeResult {
                        status: ProbeStatus::TimedOut,
                        latency_ms: None,
                    }),
                    row.registration,
                )
            })
            .collect()
    }

    pub fn checking_relays(&self) -> bool {
        self.relay.is_some()
    }

    /// Only an authenticated registration check establishes whether a
    /// desktop is online. TCP reachability describes the server alone.
    pub fn registration(&self, index: usize) -> Option<Registration> {
        self.status[index].registration
    }

    pub fn tcp(&self, index: usize) -> Option<&ProbeResult> {
        self.status[index].tcp.as_ref()
    }

    pub fn refresh(&mut self, computers: &[Computer], authenticated: bool) {
        if self.relay.is_some() || computers.is_empty() {
            return;
        }
        self.expires = Some(Instant::now() + FRESH_FOR);
        if self.tcp.is_none() {
            for status in &mut self.status {
                status.tcp = None;
            }
            let (targets, indices) = distinct_targets(computers);
            let (tx, rx) = mpsc::channel();
            self.tcp = Some(Batch {
                rx,
                deadline: Instant::now() + Duration::from_secs(1),
            });
            let _ = std::thread::Builder::new()
                .name("hub-tcp".into())
                .spawn(move || {
                    let results = probe_all(&targets, Duration::from_millis(800));
                    let rows = indices.into_iter().map(|i| results[i].clone()).collect();
                    let _ = tx.send(Update::Reachability(rows));
                });
        }
        if !authenticated {
            return;
        }
        let mut queue = RelayQueue::default();
        for (i, c) in computers.iter().enumerate() {
            let Some((route, key)) = &c.relay else {
                continue;
            };
            self.status[i].registration = Some(Registration::Checking);
            // Never probe the same ID twice concurrently. Two checks of a free
            // ID could otherwise mistake each other's short registration for a host.
            if let Some((_, first, indices)) = queue.pending.iter_mut().find(|(r, _, _)| r == route)
            {
                if first == key {
                    indices.push(i)
                } else {
                    self.status[i].registration = Some(Registration::Unknown)
                }
            } else {
                queue.pending.push((route.clone(), key.clone(), vec![i]));
            }
        }
        if queue.pending.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(4);
        self.relay = Some(Batch { rx, deadline });
        let workers = queue.pending.len().min(4);
        let queue = Arc::new(Mutex::new(queue));
        for _ in 0..workers {
            let work = queue.clone();
            let tx = tx.clone();
            let _ = std::thread::Builder::new()
                .name("hub-relay".into())
                .spawn(move || {
                    while Instant::now() < deadline {
                        let Some((route, key, indices)) = work.lock().unwrap().take() else {
                            break;
                        };
                        let state = match relay::probe_status(&route, &key) {
                            Ok(status) => Registration::from(status),
                            Err(err)
                                if err.downcast_ref::<io::Error>().is_some_and(|e| {
                                    matches!(
                                        e.kind(),
                                        io::ErrorKind::NotFound
                                            | io::ErrorKind::PermissionDenied
                                            | io::ErrorKind::InvalidData
                                    )
                                }) =>
                            {
                                Registration::Key
                            }
                            Err(_) => Registration::Unknown,
                        };
                        work.lock().unwrap().finish(&route);
                        if tx.send(Update::Relay(indices, state)).is_err() {
                            break;
                        }
                    }
                });
        }
    }

    pub fn update(&mut self) -> bool {
        let mut dirty = false;
        for slot in [&mut self.tcp, &mut self.relay] {
            let Some(batch) = slot else { continue };
            loop {
                match batch.rx.try_recv() {
                    Ok(Update::Reachability(results)) => {
                        for (row, result) in self.status.iter_mut().zip(results) {
                            row.tcp = Some(result);
                        }
                    }
                    Ok(Update::Relay(indices, result)) => {
                        for i in indices {
                            self.status[i].registration = Some(result);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) if Instant::now() < batch.deadline => break,
                    Err(_) => {
                        *slot = None;
                        dirty = true;
                        break;
                    }
                }
                dirty = true;
            }
        }
        if dirty && self.relay.is_none() {
            for row in &mut self.status {
                if row.registration == Some(Registration::Checking) {
                    row.registration = Some(Registration::Unknown);
                }
            }
        }
        if self.expires.is_some_and(|time| Instant::now() >= time) {
            self.expires = None;
            for row in &mut self.status {
                *row = Status::default();
            }
            dirty = true;
        }
        dirty
    }

    pub fn label(&self, index: usize, relay: bool) -> (&'static str, Option<u64>) {
        let row = &self.status[index];
        if self.expires.is_none() {
            return ("Refresh · F5", None);
        }
        let latency = row.tcp.as_ref().and_then(|r| r.latency_ms);
        if let Some(state) = row.registration {
            return (
                state.label(),
                latency.filter(|_| state.online() == Some(true)),
            );
        }
        match row.tcp.as_ref().map(|r| &r.status) {
            Some(ProbeStatus::Reachable) if relay => ("Relay reachable", latency),
            Some(ProbeStatus::Reachable) => ("TCP reachable", latency),
            Some(ProbeStatus::Refused) => ("Refused", None),
            Some(ProbeStatus::TimedOut) => ("Timed out", None),
            Some(ProbeStatus::Unresolved) => ("No address", None),
            None if self.tcp.is_some() => ("Checking…", None),
            _ => ("Unchecked", None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn settle(checks: &mut Checks) {
        let start = Instant::now();
        while checks.pending() {
            assert!(start.elapsed() < Duration::from_secs(6));
            checks.update();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn opening_does_not_read_keys_and_status_requires_authentication() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let computers = ["missing.key", "missing.key", "other.key"].map(|file| Computer {
            name: file.into(),
            detail: String::new(),
            saved: true,
            is_relay: true,
            probe: ProbeTarget::Direct(endpoint.to_string()),
            relay: Some((
                format!("Desk@{endpoint}").parse().unwrap(),
                dir.path().join(file),
            )),
        });
        let mut checks = Checks::new(&computers);
        settle(&mut checks);
        let (targets, mapping) = distinct_targets(&computers);
        assert_eq!(targets.len(), 1);
        assert_eq!(mapping, [0, 0, 0]);
        assert!(checks.status.iter().all(|s| s.registration.is_none()));
        assert_eq!(checks.label(0, true).0, "Relay reachable");
        assert_eq!(checks.registration(0), None);
        checks.refresh(&computers, true);
        settle(&mut checks);
        assert_eq!(checks.label(0, true).0, "Check relay key");
        assert_eq!(checks.label(1, true).0, "Check relay key");
        assert_eq!(checks.label(2, true).0, "Unverified");
        assert_eq!(checks.registration(0).and_then(Registration::online), None);
        assert_eq!(checks.registration(2).and_then(Registration::online), None);
    }

    #[test]
    fn a_stalled_endpoint_cannot_take_all_workers_ahead_of_other_servers() {
        let mut queue = RelayQueue::default();
        for i in 0..10 {
            let port = if i < 6 { 5001 } else { 5002 };
            queue.pending.push((
                format!("D{i}@127.0.0.1:{port}").parse().unwrap(),
                PathBuf::new(),
                vec![i],
            ));
        }
        let (first, _, _) = queue.take().unwrap();
        assert_eq!(first.address(), "127.0.0.1:5001");
        for _ in 0..4 {
            let (next, _, _) = queue.take().unwrap();
            assert_eq!(next.address(), "127.0.0.1:5002");
            queue.finish(&next);
        }
        queue.finish(&first);
        assert_eq!(queue.pending.len(), 5);
    }

    #[test]
    fn stale_results_expire_without_a_new_probe() {
        let mut checks = Checks {
            status: vec![Status {
                tcp: Some(ProbeResult {
                    status: ProbeStatus::Reachable,
                    latency_ms: Some(15),
                }),
                registration: Some(Registration::Ready),
            }],
            tcp: None,
            relay: None,
            expires: Some(Instant::now() + FRESH_FOR),
        };
        assert_eq!(checks.label(0, true), ("Ready", Some(15)));
        assert!(checks.wake_after_ms().is_some());
        checks.expires = Some(Instant::now());
        assert!(checks.update());
        assert_eq!(checks.registration(0), None);
        assert!(checks.tcp(0).is_none());
        assert_eq!(checks.label(0, true), ("Refresh · F5", None));
        assert_eq!(checks.wake_after_ms(), None);
        assert!(!checks.pending());
        assert!(!checks.update());
    }

    #[test]
    fn legacy_hosts_are_online_without_claiming_availability() {
        for (raw, label, online) in [
            (HostStatus::Waiting, "Ready", true),
            (HostStatus::Busy, "Busy", true),
            (HostStatus::HostOnline, "Online", true),
            (HostStatus::Free, "Offline", false),
        ] {
            let registration = Registration::from(raw);
            assert_eq!(registration.label(), label);
            assert_eq!(registration.online(), Some(online));
        }
    }

    #[test]
    fn expired_checks_do_not_report_an_offline_desktop() {
        let (_tx, rx) = mpsc::channel();
        let mut checks = Checks {
            status: vec![Status {
                tcp: None,
                registration: Some(Registration::Checking),
            }],
            tcp: None,
            expires: Some(Instant::now() + FRESH_FOR),
            relay: Some(Batch {
                rx,
                deadline: Instant::now(),
            }),
        };
        assert!(checks.update());
        assert!(!checks.pending());
        assert_eq!(checks.label(0, true), ("Unverified", None));
        assert_eq!(checks.registration(0).and_then(Registration::online), None);
    }
}
