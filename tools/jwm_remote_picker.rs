use super::{
    Cli, Command, SeamlessInput, StreamQuality, command_from_profile, load_profiles, picker_ui,
    profile_directory, profile_error, profile_from_command, run, run_with_ssh_prompt,
    validated_profile,
};
use clap::{Args, Parser, ValueEnum};
use jwm::remote::RemoteResult;
use jwm::remote::peer_history::{self, InboundPeer, OutboundPeer};
use jwm::remote::peer_probe::{ProbeResult, ProbeStatus, ProbeTarget, probe_all};
use jwm::remote::profiles::{Connection, Profile, Store};
use jwm::remote::relay::RelayTarget;
use jwm::remote::ssh::validate_destination;
use jwm::remote::usability::{DEFAULT_PORT, canonical_address, normalize_address};
use std::cmp::Reverse;
use std::io;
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
    Relay(RelayTarget),
    Ssh(String),
}

impl Target {
    fn from_profile(profile: &Profile) -> Self {
        match &profile.connection {
            Connection::Connect { address, .. } => Self::Lan(canonical_address(address)),
            Connection::Relay { target, .. } => Self::Relay(target.clone()),
            Connection::Ssh { destination, .. } => Self::Ssh(destination.clone()),
        }
    }

    fn from_history(value: &str) -> Option<Self> {
        let (transport, address) = value.split_once(':')?;
        match transport {
            "lan" => Some(Self::Lan(canonical_address(
                &normalize_address(address).ok()?,
            ))),
            "relay" => Some(Self::Relay(address.parse().ok()?)),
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
            Self::Relay(target) => target.as_str(),
        }
    }

    fn ip(&self) -> Option<IpAddr> {
        match self {
            Self::Lan(address) => Some(address.parse::<SocketAddr>().ok()?.ip()),
            Self::Relay(_) => None,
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
            Self::Relay(_) => "Relay",
            Self::Ssh(_) => "SSH",
        }
    }

    fn probe(&self) -> ProbeTarget {
        match self {
            Self::Lan(address) => ProbeTarget::Direct(address.clone()),
            Self::Relay(target) => ProbeTarget::Direct(target.address().to_owned()),
            Self::Ssh(destination) => ProbeTarget::Ssh(destination.clone()),
        }
    }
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
        if matches!(self.target, Target::Relay(_)) && probe.status == ProbeStatus::Reachable {
            row.push_str("Relay TCP reachable · desktop unchecked");
        } else {
            row.push_str(probe.status.label());
        }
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
    let mut recent_settings = std::collections::HashMap::new();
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
            for (row, (candidate, _)) in rows.iter().zip(&checked) {
                if let Some((_, profile)) = &candidate.saved {
                    println!("{row}  |  {}", quality_label(profile));
                } else {
                    println!("{row}");
                }
            }
            return Ok(());
        }
        let add = rows.len();
        rows.extend([
            "Add connection…".to_owned(),
            "Refresh reachability".to_owned(),
        ]);
        let phone = rows.len();
        rows.push("Share with phone…  |  Use trusted Wi-Fi or an Internet relay".to_owned());
        let restore = rows.len();
        rows.push(
            "Restore connections…  |  Set up this computer from an encrypted backup".to_owned(),
        );
        let backup = checked
            .iter()
            .any(|(candidate, _)| {
                candidate.saved.is_some() && matches!(candidate.target, Target::Relay(_))
            })
            .then(|| {
                rows.push(
                    "Back up connections…  |  Take your relay desktops to another computer"
                        .to_owned(),
                );
                rows.len() - 1
            });
        let displays = super::relay_cli::displays::available().then(|| {
            rows.push("Shared displays…  |  Choose which screens this computer shares".to_owned());
            rows.len() - 1
        });
        let edit_quality = rows.len();
        if checked
            .iter()
            .any(|(candidate, _)| candidate.saved.is_some())
        {
            rows.push("Image quality…  |  Change a saved connection".to_owned());
        }
        let mut qualities: Vec<_> = checked
            .iter()
            .map(|(candidate, _)| {
                candidate
                    .saved
                    .as_ref()
                    .map(|(_, profile)| profile.viewer.quality)
                    .or_else(|| recent_settings.get(&candidate.target).copied())
                    .unwrap_or(StreamQuality::High)
            })
            .collect();
        let Some(index) = picker_ui::choose_computer(
            &rows,
            &mut qualities,
            restore,
            backup,
            |index, quality| {
                let candidate = &mut checked[index].0;
                if let Some((name, profile)) = &mut candidate.saved {
                    *profile = save_quality(&directory, name, profile, quality)?;
                } else {
                    recent_settings.insert(candidate.target.clone(), quality);
                }
                Ok(())
            },
        )?
        else {
            return Ok(());
        };
        if index == add {
            add_connection(&directory)?;
        } else if index == phone {
            let result = super::phone::share_dialog();
            if !super::phone::can_return_to_hub() {
                return Ok(());
            }
            if let Err(error) = result {
                picker_ui::notice("Phone sharing failed", &error.to_string())?;
            }
        } else if index == restore || Some(index) == backup {
            let result = if index == restore {
                super::backup::restore_dialog(&directory)
            } else {
                super::backup::backup_dialog(&directory)
            };
            if let Err(error) = result {
                picker_ui::notice("Connection transfer failed", &error.to_string())?;
            }
        } else if Some(index) == displays {
            if let Err(error) = super::relay_cli::displays::choose() {
                picker_ui::notice("Could not change shared displays", &error.to_string())?;
            }
        } else if index == edit_quality {
            edit_saved_quality(&directory)?;
        } else if index < add {
            let (candidate, _) = checked.swap_remove(index);
            if let Some((_, profile)) = candidate.saved {
                return open(&profile);
            }
            if let Some(profile) = new_profile(Some(candidate.target), Some(qualities[index]))? {
                return open(&profile);
            }
        }
    }
}

fn open(profile: &Profile) -> RemoteResult<()> {
    let command = picker_command(profile)?;
    if matches!(profile.connection, Connection::Ssh { .. }) {
        let askpass = std::env::current_exe()?;
        run_with_ssh_prompt(command, Some(&askpass))
    } else {
        run(command)
    }
}

fn picker_command(profile: &Profile) -> RemoteResult<Command> {
    let mut command = command_from_profile(profile)?;
    match &mut command {
        Command::Connect {
            grab_input: true,
            seamless_input,
            ..
        }
        | Command::Ssh {
            grab_input: true,
            seamless_input,
            ..
        } => *seamless_input = Some(SeamlessInput::ClickIfAvailable),
        _ => {}
    }
    Ok(command)
}

fn new_profile(
    target: Option<Target>,
    quality: Option<StreamQuality>,
) -> RemoteResult<Option<Profile>> {
    let (ssh, relay) = if let Some(target) = &target {
        (
            matches!(target, Target::Ssh(_)),
            matches!(target, Target::Relay(_)),
        )
    } else {
        let modes = [
            "SSH (requires an SSH login)".to_owned(),
            "LAN (requires a JWM host and key)".to_owned(),
            "Internet relay (requires relay and desktop keys)".to_owned(),
        ];
        let Some(index) = picker_ui::choose("Connection type", &modes)? else {
            return Ok(None);
        };
        (index == 0, index == 2)
    };
    let title = if ssh {
        "SSH destination (user@host or alias)"
    } else if relay {
        "Internet relay (ID@host or ID@host:port)"
    } else {
        "LAN address (host or host:port)"
    };
    let initial = target.as_ref().map_or("", Target::address);
    let Some(address) = picker_ui::prompt(title, initial)? else {
        return Ok(None);
    };
    let address = address.trim();
    if ssh {
        validate_destination(address)?;
    } else if relay {
        address
            .parse::<RelayTarget>()
            .map_err(|error| profile_error(&error))?;
    } else if address.starts_with('-') {
        return Err(profile_error("LAN address cannot start with '-'").into());
    }
    let mut argv = vec![
        "jwm-remote".to_owned(),
        if ssh { "ssh" } else { "connect" }.to_owned(),
        "--grab-input".to_owned(),
    ];
    if relay {
        let Some(path) = picker_ui::prompt("Relay access key file (absolute path)", "")? else {
            return Ok(None);
        };
        argv.extend([
            "--relay".to_owned(),
            address.to_owned(),
            "--relay-key-file".to_owned(),
            path,
        ]);
    } else {
        argv.push(address.to_owned());
    }
    if !ssh {
        let Some(path) = picker_ui::prompt("Desktop key file (blank uses the default)", "")? else {
            return Ok(None);
        };
        if !path.is_empty() {
            argv.extend(["--key-file".to_owned(), path]);
        }
    }
    let mut profile = profile_from_command(Cli::try_parse_from(argv)?.command)?;
    profile.viewer.quality = match quality {
        Some(quality) => quality,
        None => match choose_quality(StreamQuality::High, &profile.connection)? {
            Some(quality) => quality,
            None => return Ok(None),
        },
    };
    Ok(Some(validated_profile(profile)?))
}

fn quality_label(profile: &Profile) -> &'static str {
    if profile.viewer.quality.is_auto()
        && matches!(
            profile.connection,
            Connection::Ssh {
                low_bandwidth: true,
                ..
            }
        )
    {
        return "Auto · fit viewer · SSH low bandwidth";
    }
    profile.viewer.quality.label()
}

fn choose_quality(
    current: StreamQuality,
    connection: &Connection,
) -> RemoteResult<Option<StreamQuality>> {
    let modes = StreamQuality::value_variants();
    let rows: Vec<_> = modes.iter().map(|mode| mode.label().to_owned()).collect();
    let selected = modes.iter().position(|mode| *mode == current).unwrap_or(0);
    let title = match connection {
        Connection::Ssh { .. } => "SSH image quality",
        Connection::Connect { .. } => "LAN image quality · host limits apply",
        Connection::Relay { .. } => "Internet relay image quality · host limits apply",
    };
    Ok(picker_ui::choose_at(title, &rows, selected)?.map(|index| modes[index]))
}

fn edit_saved_quality(directory: &Path) -> RemoteResult<()> {
    let saved = load_profiles(directory)?;
    let rows: Vec<_> = saved
        .iter()
        .map(|(name, profile)| {
            let target = Target::from_profile(profile);
            format!(
                "{name} · {} {}  |  {}",
                target.label(),
                target.address().chars().take(240).collect::<String>(),
                quality_label(profile)
            )
        })
        .collect();
    let Some(index) = picker_ui::choose("Image quality · choose a connection", &rows)? else {
        return Ok(());
    };
    let (name, original) = &saved[index];
    let Some(quality) = choose_quality(original.viewer.quality, &original.connection)? else {
        return Ok(());
    };
    save_quality(directory, name, original, quality)?;
    Ok(())
}

fn save_quality(
    directory: &Path,
    name: &str,
    original: &Profile,
    quality: StreamQuality,
) -> RemoteResult<Profile> {
    // The chooser can stay open while another process edits the profile.
    // Apply just this field to the latest settings while holding the store lock.
    let store = Store::open(directory)?;
    let mut profile = store.load(name)?;
    if Target::from_profile(&validated_profile(profile.clone())?) != Target::from_profile(original)
    {
        return Err(
            profile_error("connection changed while choosing quality; reopen the picker").into(),
        );
    }
    profile.viewer.quality = quality;
    store.save(name, &profile, true)?;
    Ok(profile)
}

fn add_connection(directory: &Path) -> RemoteResult<()> {
    let Some(profile) = new_profile(None, None)? else {
        return Ok(());
    };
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
    fn relayed_desktops_are_distinct_from_the_server_and_each_other() {
        let saved = profile_from_command(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "--relay",
                "A@server.EXAMPLE",
                "--relay-key-file",
                "/keys/relay",
                "--grab-input",
            ])
            .unwrap()
            .command,
        )
        .unwrap();
        let outbound = [
            "relay:A@server.example:48221",
            "relay:a@server.example:48221",
            "lan:server.example:48221",
        ]
        .map(|target| OutboundPeer {
            target: target.to_owned(),
            last_connected_unix: 1,
        });
        let entries = candidates(vec![("home".into(), saved)], &[], &outbound);
        assert_eq!(entries.len(), 3);
        let home = &entries[0];
        assert_eq!(home.outbound, 1);
        assert_eq!(home.target.address(), "A@server.example:48221");
        assert!(home.target.ip().is_none());
        assert!(
            matches!(home.target.probe(), ProbeTarget::Direct(addr) if addr == "server.example:48221")
        );
        assert!(Target::from_history("relay:not-an-id").is_none());
        assert!(
            matches!(picker_command(&home.saved.as_ref().unwrap().1).unwrap(),
            Command::Connect { relay, seamless_input: Some(SeamlessInput::ClickIfAvailable), .. }
                if relay.relay.is_some())
        );
    }

    #[test]
    fn picker_enables_click_edge_release_for_x11_grab_profiles() {
        fn mode(command: Command) -> Option<SeamlessInput> {
            match command {
                Command::Connect { seamless_input, .. } | Command::Ssh { seamless_input, .. } => {
                    seamless_input
                }
                _ => unreachable!("a picker profile must launch a viewer"),
            }
        }

        for transport in ["connect", "ssh"] {
            for (options, expected) in [
                (&["--grab-input"][..], Some(SeamlessInput::ClickIfAvailable)),
                (&["--view-only"][..], None),
                (&[][..], None),
            ] {
                let args = ["jwm-remote", transport, "localhost"]
                    .into_iter()
                    .chain(options.iter().copied());
                let profile =
                    profile_from_command(Cli::try_parse_from(args).unwrap().command).unwrap();
                let saved = serde_json::to_vec(&profile).unwrap();
                let loaded = validated_profile(Profile::decode(&saved).unwrap()).unwrap();

                assert_eq!(
                    mode(picker_command(&loaded).unwrap()),
                    expected,
                    "{transport} {options:?}"
                );
                assert_eq!(mode(command_from_profile(&loaded).unwrap()), None);
                assert_eq!(loaded, profile);
            }
        }
    }

    #[test]
    fn image_quality_roundtrips_for_both_transports_and_legacy_profiles() {
        for transport in ["ssh", "connect"] {
            for quality in StreamQuality::value_variants() {
                let original =
                    Cli::try_parse_from(["jwm-remote", transport, "localhost", "--view-only"])
                        .unwrap()
                        .command;
                let old = profile_from_command(original).unwrap();
                let legacy = serde_json::to_value(&old).unwrap();
                assert!(legacy["viewer"].get("quality").is_none());
                let mut selected: Profile = serde_json::from_value(legacy).unwrap();
                selected.viewer.quality = *quality;
                let roundtrip =
                    profile_from_command(command_from_profile(&selected).unwrap()).unwrap();
                assert_eq!(selected, roundtrip);
                selected.viewer.quality = StreamQuality::Auto;
                assert_eq!(selected, old);
            }
        }
    }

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
