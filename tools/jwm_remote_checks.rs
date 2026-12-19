//! Background status for known destinations. Opening the hub never loads a
//! key. Only an explicit status check authenticates to saved relay routes.
use jwm::remote::peer_probe::{ProbeResult, ProbeStatus, ProbeTarget, probe_all};
use jwm::remote::relay::{self, RelayTarget};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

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
    Online,
    Offline,
    Key,
    Unknown,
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

pub(super) struct Checks {
    status: Vec<Status>,
    tcp: Option<Batch>,
    relay: Option<Batch>,
}

impl Checks {
    pub fn new(computers: &[Computer]) -> Self {
        let mut checks = Self {
            status: (0..computers.len()).map(|_| Status::default()).collect(),
            tcp: None,
            relay: None,
        };
        checks.refresh(computers, false);
        checks
    }

    pub fn pending(&self) -> bool {
        self.tcp.is_some() || self.relay.is_some()
    }

    pub fn checking_relays(&self) -> bool {
        self.relay.is_some()
    }

    /// Only an authenticated registration check establishes whether a
    /// desktop is online. TCP reachability describes the server alone.
    pub fn online(&self, index: usize) -> Option<bool> {
        match self.status[index].registration {
            Some(Registration::Online) => Some(true),
            Some(Registration::Offline) => Some(false),
            _ => None,
        }
    }

    pub fn refresh(&mut self, computers: &[Computer], authenticated: bool) {
        if self.relay.is_some() || computers.is_empty() {
            return;
        }
        if self.tcp.is_none() {
            for status in &mut self.status {
                status.tcp = None;
            }
            let targets: Vec<_> = computers.iter().map(|c| c.probe.clone()).collect();
            let (tx, rx) = mpsc::channel();
            self.tcp = Some(Batch {
                rx,
                deadline: Instant::now() + Duration::from_secs(1),
            });
            let _ = std::thread::Builder::new()
                .name("hub-tcp".into())
                .spawn(move || {
                    let _ = tx.send(Update::Reachability(probe_all(
                        &targets,
                        Duration::from_millis(800),
                    )));
                });
        }
        if !authenticated {
            return;
        }
        let mut jobs = Vec::<(RelayTarget, PathBuf, Vec<usize>)>::new();
        for (i, c) in computers.iter().enumerate() {
            let Some((route, key)) = &c.relay else {
                continue;
            };
            self.status[i].registration = Some(Registration::Checking);
            // Never probe the same ID twice concurrently. Two checks of a free
            // ID could otherwise mistake each other's short registration for a host.
            if let Some((_, first, indices)) = jobs.iter_mut().find(|(r, _, _)| r == route) {
                if first == key {
                    indices.push(i)
                } else {
                    self.status[i].registration = Some(Registration::Unknown)
                }
            } else {
                jobs.push((route.clone(), key.clone(), vec![i]));
            }
        }
        if jobs.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(4);
        self.relay = Some(Batch { rx, deadline });
        let workers = jobs.len().min(4);
        for i in 0..workers {
            let work: Vec<_> = jobs.iter().skip(i).step_by(workers).cloned().collect();
            let tx = tx.clone();
            let _ = std::thread::Builder::new()
                .name("hub-relay".into())
                .spawn(move || {
                    for (route, key, indices) in work {
                        if Instant::now() >= deadline {
                            break;
                        }
                        let state = match relay::probe(&route, &key) {
                            Ok(relay::ProbeStatus::HostOnline) => Registration::Online,
                            Ok(relay::ProbeStatus::Free) => Registration::Offline,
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
        dirty
    }

    pub fn label(&self, index: usize, relay: bool) -> (&'static str, Option<u64>) {
        let row = &self.status[index];
        let latency = row.tcp.as_ref().and_then(|r| r.latency_ms);
        if let Some(state) = row.registration {
            return match state {
                Registration::Online => ("Online", latency),
                Registration::Offline => ("Offline", None),
                Registration::Checking => ("Checking…", None),
                Registration::Key => ("Check relay key", None),
                Registration::Unknown => ("Unverified", None),
            };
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
        assert!(checks.status.iter().all(|s| s.registration.is_none()));
        assert_eq!(checks.label(0, true).0, "Relay reachable");
        assert_eq!(checks.online(0), None);
        checks.refresh(&computers, true);
        settle(&mut checks);
        assert_eq!(checks.label(0, true).0, "Check relay key");
        assert_eq!(checks.label(1, true).0, "Check relay key");
        assert_eq!(checks.label(2, true).0, "Unverified");
        assert_eq!(checks.online(0), None);
        assert_eq!(checks.online(2), None);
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
            relay: Some(Batch {
                rx,
                deadline: Instant::now(),
            }),
        };
        assert!(checks.update());
        assert!(!checks.pending());
        assert_eq!(checks.label(0, true), ("Unverified", None));
        assert_eq!(checks.online(0), None);
    }
}
