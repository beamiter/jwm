use super::{
    Cli, Command, command_from_profile, picker_ui, profile_arguments, profile_directory,
    profile_error, profile_from_command, run, validated_profile,
};
use clap::{Args, Parser};
use jwm::remote::RemoteResult;
use jwm::remote::peer_history::{self, InboundPeer, OutboundPeer};
use jwm::remote::peer_probe::{ProbeResult, ProbeStatus, ProbeTarget, probe_all};
use jwm::remote::profiles::{Connection, Profile, Store};
use jwm::remote::ssh::validate_destination;
use jwm::remote::usability::{DEFAULT_PORT, normalize_address};
use std::cmp::Reverse;
use std::io::{self, IsTerminal};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Args)]
pub struct PickerArgs {
    /// Print the same probed list in the terminal without opening a chooser.
    #[arg(long)]
    list: bool,
    /// Use a different private connection profile directory.
    #[arg(long, value_name = "DIRECTORY")]
    directory: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Target {
    Lan(String),
    Ssh(String),
}

impl Target {
    fn from_profile(profile: &Profile) -> Self {
        match &profile.connection {
            Connection::Connect { address, .. } => Self::Lan(canonical_address(address)),
            Connection::Ssh { destination, .. } => Self::Ssh(destination.clone()),
        }
    }

    fn from_history(value: &str) -> Option<Self> {
        let (transport, address) = value.split_once(':')?;
        match transport {
            "lan" => Some(Self::Lan(canonical_address(
                &normalize_address(address).ok()?,
            ))),
            "ssh" => {
                validate_destination(address).ok()?;
                Some(Self::Ssh(address.to_owned()))
            }
            _ => None,
        }
    }

    fn address(&self) -> &str {
        match self {
            Self::Lan(address) | Self::Ssh(address) => address,
        }
    }

    fn ip(&self) -> Option<IpAddr> {
        match self {
            Self::Lan(address) => Some(address.parse::<SocketAddr>().ok()?.ip()),
            Self::Ssh(destination) => destination
                .rsplit('@')
                .next()?
                .trim_matches(['[', ']'])
                .parse()
                .ok(),
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::Lan(_) => "LAN",
            Self::Ssh(_) => "SSH",
        }
    }

    fn probe(&self) -> ProbeTarget {
        match self {
            Self::Lan(address) => ProbeTarget::Direct(address.clone()),
            Self::Ssh(destination) => ProbeTarget::Ssh(destination.clone()),
        }
    }
}

fn canonical_address(address: &str) -> String {
    if address.contains('%') {
        return address.to_owned();
    }
    address.parse::<SocketAddr>().map_or_else(
        |_| address.to_ascii_lowercase(),
        |parsed| parsed.to_string(),
    )
}

struct Candidate {
    target: Target,
    saved: Option<(String, Profile)>,
    outbound: u64,
    inbound: u64,
}

impl Candidate {
    fn row(&self, probe: &ProbeResult, now: u64) -> String {
        let address: String = self.target.address().chars().take(240).collect();
        let mut row = if let Some((name, _)) = &self.saved {
            format!("{name} · {} {address}", self.target.label())
        } else {
            format!("{} {address}", self.target.label())
        };
        row.push_str("  |  ");
        row.push_str(probe.status.label());
        if let Some(latency) = probe.latency_ms {
            row.push_str(&format!(" ({latency} ms)"));
        }
        if let ProbeStatus::Unchecked(reason) | ProbeStatus::Failed(reason) = &probe.status {
            row.push_str(&format!(
                " ({})",
                reason
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(80)
                    .collect::<String>()
            ));
        }
        if self.outbound != 0 {
            row.push_str(&format!("  |  connected {}", age(now, self.outbound)));
        }
        if self.inbound != 0 {
            row.push_str(&format!("  |  connected here {}", age(now, self.inbound)));
        }
        row
    }
}

fn age(now: u64, timestamp: u64) -> String {
    match now.saturating_sub(timestamp) {
        0..=59 => "just now".to_owned(),
        seconds @ 60..=3599 => format!("{}m ago", seconds / 60),
        seconds @ 3600..=86399 => format!("{}h ago", seconds / 3600),
        seconds => format!("{}d ago", seconds / 86_400),
    }
}

fn candidates(
    profiles: Vec<(String, Profile)>,
    inbound: &[InboundPeer],
    outbound: &[OutboundPeer],
) -> Vec<Candidate> {
    let mut entries = Vec::new();
    let by_target: std::collections::HashMap<_, _> = outbound
        .iter()
        .filter_map(|peer| {
            Some((
                Target::from_history(&peer.target)?,
                peer.last_connected_unix,
            ))
        })
        .collect();
    let by_ip: std::collections::HashMap<_, _> = inbound
        .iter()
        .map(|peer| (peer.address, peer.last_connected_unix))
        .collect();
    let make = |target: Target, saved| Candidate {
        outbound: by_target.get(&target).copied().unwrap_or(0),
        inbound: target
            .ip()
            .and_then(|ip| by_ip.get(&ip).copied())
            .unwrap_or(0),
        target,
        saved,
    };
    for (name, profile) in profiles {
        entries.push(make(Target::from_profile(&profile), Some((name, profile))));
    }
    for target in by_target.keys().cloned() {
        if !entries.iter().any(|entry| entry.target == target) {
            entries.push(make(target, None));
        }
    }
    for peer in inbound {
        let direct = Target::Lan(SocketAddr::new(peer.address, DEFAULT_PORT).to_string());
        if !entries.iter().any(|entry| entry.target == direct) {
            entries.push(make(direct, None));
        }
        if !entries.iter().any(|entry| {
            matches!(entry.target, Target::Ssh(_)) && entry.target.ip() == Some(peer.address)
        }) {
            entries.push(make(Target::Ssh(peer.address.to_string()), None));
        }
    }
    entries
}

fn load_profiles(directory: &Path) -> RemoteResult<Vec<(String, Profile)>> {
    let store = match Store::open(directory) {
        Ok(store) => store,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    store
        .list()?
        .into_iter()
        .map(|name| Ok((name.clone(), validated_profile(store.load(&name)?)?)))
        .collect()
}

fn history_or_empty<T>(result: io::Result<Vec<T>>) -> Vec<T> {
    result.unwrap_or_else(|error| {
        eprintln!("jwm-remote: could not load peer history: {error}");
        Vec::new()
    })
}

fn compare_recency(a: &Candidate, b: &Candidate) -> std::cmp::Ordering {
    (Reverse(a.outbound), Reverse(a.inbound)).cmp(&(Reverse(b.outbound), Reverse(b.inbound)))
}

pub fn run_picker(args: PickerArgs) -> RemoteResult<()> {
    let directory = profile_directory(args.directory)?;
    loop {
        let mut entries = candidates(
            load_profiles(&directory)?,
            &history_or_empty(peer_history::recent_inbound()),
            &history_or_empty(peer_history::recent_outbound()),
        );
        entries.sort_by(|a, b| {
            compare_recency(a, b)
                .then_with(|| a.target.address().cmp(b.target.address()))
                .then_with(|| a.target.label().cmp(b.target.label()))
        });
        let targets: Vec<_> = entries
            .iter()
            .map(|candidate| candidate.target.probe())
            .collect();
        let probes = probe_all(&targets, Duration::from_millis(800));
        let mut checked: Vec<_> = entries.into_iter().zip(probes).collect();
        checked.sort_by(|(a, first), (b, second)| {
            compare_recency(a, b).then_with(|| {
                (second.status == ProbeStatus::Reachable)
                    .cmp(&(first.status == ProbeStatus::Reachable))
            })
        });

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut rows: Vec<_> = checked
            .iter()
            .map(|(candidate, probe)| candidate.row(probe, now))
            .collect();
        if args.list {
            for row in rows {
                println!("{row}");
            }
            return Ok(());
        }
        let add = rows.len();
        rows.extend([
            "Add connection…".to_owned(),
            "Refresh reachability".to_owned(),
        ]);
        let Some(index) = picker_ui::choose("JWM Remote", &rows)? else {
            return Ok(());
        };
        if index == add {
            add_connection(&directory)?;
        } else if index < add {
            let (candidate, _) = checked.swap_remove(index);
            if let Some((_, profile)) = candidate.saved {
                return open(&profile);
            }
            if let Some(command) = new_command(Some(candidate.target))? {
                return open(&validated_profile(profile_from_command(command)?)?);
            }
        }
    }
}

fn open(profile: &Profile) -> RemoteResult<()> {
    if !matches!(profile.connection, Connection::Ssh { .. }) || io::stdin().is_terminal() {
        return run(command_from_profile(profile)?);
    }
    // A keybinding has no terminal for OpenSSH's host-key and login prompts.
    let viewer = std::env::current_exe()?;
    let arguments = profile_arguments(profile)?;
    for (terminal, flags) in [
        ("gnome-terminal", &["--wait", "--"][..]),
        ("x-terminal-emulator", &["-e"][..]),
    ] {
        match std::process::Command::new(terminal)
            .args(flags)
            .arg(&viewer)
            .arg("--notify")
            .args(&arguments[1..])
            .status()
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(_) => {
                return Err(io::Error::other(
                    "SSH remote desktop ended with an error; see the terminal",
                )
                .into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::other("open jwm-remote pick in a terminal to answer SSH prompts").into())
}

fn new_command(target: Option<Target>) -> RemoteResult<Option<Command>> {
    let (ssh, initial) = if let Some(target) = target {
        (
            matches!(target, Target::Ssh(_)),
            target.address().to_owned(),
        )
    } else {
        let modes = [
            "SSH (requires an SSH login)".to_owned(),
            "LAN (requires a JWM host and key)".to_owned(),
        ];
        let Some(index) = picker_ui::choose("Connection type", &modes)? else {
            return Ok(None);
        };
        (index == 0, String::new())
    };
    let title = if ssh {
        "SSH destination (user@host or alias)"
    } else {
        "LAN address (host or host:port)"
    };
    let Some(address) = picker_ui::prompt(title, &initial)? else {
        return Ok(None);
    };
    let address = address.trim();
    if ssh {
        validate_destination(address)?;
    } else if address.starts_with('-') {
        return Err(profile_error("LAN address cannot start with '-'").into());
    }
    let mut argv = vec![
        "jwm-remote".to_owned(),
        if ssh { "ssh" } else { "connect" }.to_owned(),
        address.to_owned(),
        "--grab-input".to_owned(),
    ];
    if !ssh {
        let Some(path) = picker_ui::prompt("Local key file (blank uses the default)", "")? else {
            return Ok(None);
        };
        if !path.is_empty() {
            argv.extend(["--key-file".to_owned(), path]);
        }
    }
    Ok(Some(Cli::try_parse_from(argv)?.command))
}

fn add_connection(directory: &Path) -> RemoteResult<()> {
    let Some(command) = new_command(None)? else {
        return Ok(());
    };
    let profile = validated_profile(profile_from_command(command)?)?;
    let target = Target::from_profile(&profile);
    let default_name: String = target
        .address()
        .chars()
        .take(60)
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let Some(name) = picker_ui::prompt("Name this connection", &default_name)? else {
        return Ok(());
    };
    Store::init(directory)?.save(name.trim(), &profile, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_and_observed_targets_are_kept_with_successful_outbound_first() {
        let profile = |name: &str, transport: &str, address: &str| {
            let command = Cli::try_parse_from(["jwm-remote", transport, address, "--view-only"])
                .unwrap()
                .command;
            (name.to_owned(), profile_from_command(command).unwrap())
        };
        let mut entries = candidates(
            vec![
                profile("desk", "connect", "192.0.2.10"),
                profile("laptop", "ssh", "user@198.51.100.29"),
            ],
            &[
                InboundPeer {
                    address: "198.51.100.29".parse().unwrap(),
                    last_connected_unix: 200,
                },
                InboundPeer {
                    address: "192.0.2.10".parse().unwrap(),
                    last_connected_unix: 150,
                },
            ],
            &[OutboundPeer {
                target: "lan:192.0.2.10:48221".to_owned(),
                last_connected_unix: 100,
            }],
        );
        entries.sort_by(compare_recency);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].saved.as_ref().unwrap().0, "desk");
        assert_eq!(entries[0].outbound, 100);
        assert_eq!(entries[0].inbound, 150);
        assert_eq!(entries[1].saved.as_ref().unwrap().0, "laptop");
        assert_eq!(entries[1].inbound, 200);
        assert!(
            entries
                .iter()
                .all(|entry| entry.target.address() != "198.51.100.29")
        );
    }
}
