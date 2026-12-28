//! Recent authenticated peers and usable outgoing sessions, stored without credentials.
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_PEERS: usize = 128;
const MAX_BYTES: usize = 64 * 1024;
const ALTERNATE_PC_MAPS: &str = "x11-pc-compat.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundPeer {
    pub address: IpAddr,
    pub last_connected_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundPeer {
    pub target: String,
    pub last_connected_unix: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    version: u32,
    peers: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    target: String,
    // Used only in displays.json. Keep outbound.json readable by older clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display: Option<String>,
    last_connected_unix: u64,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn history_path() -> io::Result<PathBuf> {
    let root = match std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| invalid("HOME is missing"))?)
            .join(".local/state"),
    };
    if !root.is_absolute() {
        return Err(invalid("peer history state directory must be absolute"));
    }
    Ok(root.join("jwm/remote-peers"))
}

struct Directory(File);

impl Directory {
    fn open(path: &Path, create: bool) -> io::Result<Self> {
        let mut directory = File::open("/")?;
        for component in path.components() {
            let name = match component {
                Component::RootDir | Component::CurDir => continue,
                Component::Normal(name) => name,
                _ => return Err(invalid("peer history path must be absolute without '..'")),
            };
            let child =
                PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(name);
            let open = || {
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&child)
            };
            directory = match open() {
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    match fs::DirBuilder::new().mode(0o700).create(&child) {
                        Ok(()) => directory.sync_all()?,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error),
                    }
                    open()?
                }
                result => result?,
            };
        }
        let metadata = directory.metadata()?;
        // SAFETY: geteuid only reads the effective process identity.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer history directory must be private and owned by you",
            ));
        }
        // SAFETY: directory owns this live descriptor. Closing it releases the lock.
        if unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(directory))
    }

    fn path(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd())).join(name)
    }

    fn read(&self, name: &str) -> io::Result<Vec<Entry>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(self.path(name))
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            result => result?,
        };
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != self.0.metadata()?.uid()
            || metadata.mode() & 0o077 != 0
            || metadata.len() > MAX_BYTES as u64
        {
            return Err(invalid("unsafe or oversized peer history file"));
        }
        let mut bytes = Vec::new();
        file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("peer history exceeds 64 KiB"));
        }
        let history: History = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if history.version != 1 || history.peers.len() > MAX_PEERS {
            return Err(invalid("unsupported or oversized peer history"));
        }
        let mut seen = std::collections::HashSet::new();
        for entry in &history.peers {
            validate_target(name, &entry.target)?;
            if entry.display.is_some() != (name == "displays.json")
                || entry.display.as_ref().is_some_and(|label| {
                    label.is_empty()
                        || label.len() > super::source_wire::MAX_SOURCE_LABEL_LEN
                        || label.chars().any(char::is_control)
                })
            {
                return Err(invalid("invalid display preference"));
            }
            if !seen.insert(&entry.target) {
                return Err(invalid("duplicate peer history target"));
            }
        }
        Ok(history.peers)
    }

    fn record(&self, name: &str, target: String, timestamp: u64) -> io::Result<()> {
        self.save_entry(name, target, timestamp, None)
    }

    fn save_entry(
        &self,
        name: &str,
        target: String,
        timestamp: u64,
        display: Option<String>,
    ) -> io::Result<()> {
        validate_target(name, &target)?;
        let mut peers = self.read(name)?;
        peers.retain(|entry| entry.target != target);
        peers.insert(
            0,
            Entry {
                target,
                display,
                last_connected_unix: timestamp,
            },
        );
        peers.truncate(MAX_PEERS);
        self.write_entries(name, peers)
    }

    fn write_entries(&self, name: &str, peers: Vec<Entry>) -> io::Result<()> {
        let mut history = History { version: 1, peers };
        let mut bytes = serde_json::to_vec(&history).map_err(io::Error::other)?;
        while name == "displays.json" && bytes.len() > MAX_BYTES && history.peers.len() > 1 {
            history.peers.pop();
            bytes = serde_json::to_vec(&history).map_err(io::Error::other)?;
        }
        if bytes.len() > MAX_BYTES {
            return Err(invalid("peer history exceeds 64 KiB"));
        }
        let temporary = self.path(&format!(".write-{:032x}", rand::random::<u128>()));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, self.path(name))?;
            self.0.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

fn valid_inbound(address: IpAddr) -> bool {
    !address.is_loopback()
        && !address.is_unspecified()
        && !address.is_multicast()
        && !matches!(address, IpAddr::V6(address) if address.to_ipv4_mapped().is_some_and(|ip| !valid_inbound(IpAddr::V4(ip))))
}

fn validate_target(name: &str, target: &str) -> io::Result<()> {
    let valid = if name == "inbound.json" {
        target.parse().is_ok_and(valid_inbound)
    } else {
        target.len() <= 320
            && !target.chars().any(char::is_control)
            && ["lan:", "ssh:", "ssh-wayland:", "relay:"]
                .iter()
                .any(|prefix| {
                    target
                        .strip_prefix(prefix)
                        .is_some_and(|value| !value.is_empty())
                })
    };
    if !valid {
        return Err(invalid("invalid peer history target"));
    }
    Ok(())
}

fn recent(name: &str) -> io::Result<Vec<Entry>> {
    let directory = match Directory::open(&history_path()?, false) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let mut entries = directory.read(name)?;
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.last_connected_unix));
    Ok(entries)
}

pub fn recent_inbound() -> io::Result<Vec<InboundPeer>> {
    recent("inbound.json")?
        .into_iter()
        .map(|entry| {
            Ok(InboundPeer {
                address: entry.target.parse().map_err(io::Error::other)?,
                last_connected_unix: entry.last_connected_unix,
            })
        })
        .collect()
}

pub fn recent_outbound() -> io::Result<Vec<OutboundPeer>> {
    Ok(recent("outbound.json")?
        .into_iter()
        .map(|entry| OutboundPeer {
            target: entry.target,
            last_connected_unix: entry.last_connected_unix,
        })
        .collect())
}

fn record(name: &str, target: String) -> io::Result<()> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    Directory::open(&history_path()?, true)?.record(name, target, timestamp)
}

pub(super) fn last_display(target: &str) -> Option<String> {
    recent("displays.json")
        .ok()?
        .into_iter()
        .find(|peer| peer.target == target)?
        .display
}

// Keep this independent of saved profiles and outbound.json so older
// installations can still read both. Membership is a wire-format hint only.
pub(super) fn use_alternate_pc_map(target: &str) -> bool {
    recent(ALTERNATE_PC_MAPS).is_ok_and(|peers| peers.iter().any(|entry| entry.target == target))
}

pub(super) fn remember_alternate_pc_map(target: &str, alternate: bool) -> io::Result<()> {
    if alternate {
        return record(ALTERNATE_PC_MAPS, target.to_owned());
    }
    let directory = Directory::open(&history_path()?, false)?;
    let mut peers = directory.read(ALTERNATE_PC_MAPS)?;
    peers.retain(|entry| entry.target != target);
    directory.write_entries(ALTERNATE_PC_MAPS, peers)
}

pub(super) fn remember_display(target: &str, label: &str) -> io::Result<()> {
    Directory::open(&history_path()?, true)?.save_entry(
        "displays.json",
        target.to_owned(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs(),
        Some(label.to_owned()),
    )
}

pub fn record_inbound(address: IpAddr) -> io::Result<()> {
    if valid_inbound(address) {
        record("inbound.json", address.to_string())?;
    }
    Ok(())
}

pub fn record_outbound(target: &str) -> io::Result<()> {
    validate_target("outbound.json", target)?;
    record("outbound.json", target.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn loopback_and_nonunicast_are_not_discovery_candidates() {
        for ip in [
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "0.0.0.0",
            "::",
            "224.0.0.1",
            "ff02::1",
        ] {
            assert!(!valid_inbound(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["192.0.2.10", "198.51.100.29", "2001:db8::1"] {
            assert!(valid_inbound(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn history_keeps_recent_unique_peers_and_rejects_unsafe_storage() {
        let root =
            std::env::temp_dir().join(format!("jwm-peer-history-{:032x}", rand::random::<u128>()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let directory = Directory::open(&root, false).unwrap();
        directory
            .record("inbound.json", "192.0.2.10".into(), 10)
            .unwrap();
        directory
            .record("inbound.json", "198.51.100.29".into(), 20)
            .unwrap();
        directory
            .record("inbound.json", "192.0.2.10".into(), 30)
            .unwrap();
        directory
            .record("outbound.json", "lan:192.0.2.10:48221".into(), 40)
            .unwrap();
        directory
            .record("outbound.json", "ssh:user@198.51.100.29".into(), 50)
            .unwrap();
        let outgoing = directory.read("outbound.json").unwrap();
        assert_eq!(outgoing.len(), 2);
        assert_eq!(outgoing[0].target, "ssh:user@198.51.100.29");
        assert!(
            directory
                .record("outbound.json", "ssh:bad\naddress".into(), 60)
                .is_err()
        );
        let entries = directory.read("inbound.json").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].target, "192.0.2.10");
        assert_eq!(entries[0].last_connected_unix, 30);
        assert!(
            Directory::open(&root, false).is_err(),
            "concurrent writers must acquire the directory lock"
        );
        fs::set_permissions(
            directory.path("inbound.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(directory.read("inbound.json").is_err());
        fs::remove_file(directory.path("inbound.json")).unwrap();
        symlink("/etc/passwd", directory.path("inbound.json")).unwrap();
        assert!(directory.read("inbound.json").is_err());
        drop(directory);
        fs::remove_dir_all(root).unwrap();
    }
}
