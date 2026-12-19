use super::{
    Cli, Command, SeamlessInput, StreamQuality, command_from_profile, load_profiles, picker_ui,
    profile_directory, profile_error, profile_from_command, run, run_with_ssh_prompt,
    validated_profile,
};
use crate::{checks::Computer, picker_ui::Selection};
use clap::{Args, Parser, ValueEnum};
use jwm::remote::RemoteResult;
use jwm::remote::key::load_key_file;
use jwm::remote::peer_history::{self, InboundPeer, OutboundPeer};
use jwm::remote::peer_probe::{ProbeResult, ProbeStatus, ProbeTarget, probe_all};
use jwm::remote::profiles::{Connection, Profile, Store};
use jwm::remote::relay::RelayTarget;
use jwm::remote::relay_setup::{
    HOSTS_DIR, RelayRoute, current_remote_dir, load_config, peer_key_path, relay_key_path,
};
use jwm::remote::ssh::validate_destination;
use jwm::remote::usability::{DEFAULT_PORT, canonical_address, normalize_address};
use std::cmp::Reverse;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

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
    fn computer(&self, now: u64) -> Computer {
        let address: String = self.target.address().chars().take(240).collect();
        let mut detail = self.target.label().to_string();
        let mut relay = None;
        let name = if let Some((name, profile)) = &self.saved {
            if let Connection::Relay {
                target,
                relay_key_file,
                ..
            } = &profile.connection
            {
                relay = Some((target.clone(), relay_key_file.clone()));
            }
            if profile.viewer.view_only {
                detail.push_str(" · View only");
            }
            if profile.viewer.clipboard {
                detail.push_str(" · Clipboard on");
            }
            detail.push_str(&format!(" · {address}"));
            name.clone()
        } else {
            address
        };
        if self.outbound != 0 {
            detail.push_str(&format!(" · {}", age(now, self.outbound)));
        } else if self.inbound != 0 {
            detail.push_str(&format!(" · Incoming {}", age(now, self.inbound)));
        }
        Computer {
            name,
            detail,
            saved: self.saved.is_some(),
            is_relay: matches!(self.target, Target::Relay(_)),
            probe: self.target.probe(),
            relay,
        }
    }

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
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if args.list {
            // Keep the text interface synchronous, TCP-only and compatible.
            let targets: Vec<_> = entries
                .iter()
                .map(|candidate| candidate.target.probe())
                .collect();
            let mut checked: Vec<_> = entries
                .into_iter()
                .zip(probe_all(&targets, Duration::from_millis(800)))
                .collect();
            checked.sort_by(|(a, first), (b, second)| {
                compare_recency(a, b).then_with(|| {
                    (second.status == ProbeStatus::Reachable)
                        .cmp(&(first.status == ProbeStatus::Reachable))
                })
            });
            for (candidate, probe) in checked {
                let row = candidate.row(&probe, now);
                if let Some((_, profile)) = &candidate.saved {
                    println!("{row}  |  {}", quality_label(profile));
                } else {
                    println!("{row}");
                }
            }
            return Ok(());
        }
        let computers: Vec<_> = entries
            .iter()
            .map(|candidate| candidate.computer(now))
            .collect();
        let mut rows: Vec<_> = computers
            .iter()
            .map(|c| format!("{}  |  {}", c.name, c.detail))
            .collect();
        let add = rows.len();
        rows.push(
            "Add connection…  |  Use a local desktop ID, SSH, LAN or an Internet relay".to_owned(),
        );
        let phone = rows.len();
        rows.push("Share with phone…  |  Use trusted Wi-Fi or an Internet relay".to_owned());
        let restore = rows.len();
        rows.push(
            "Restore connections…  |  Set up this computer from an encrypted backup".to_owned(),
        );
        let backup = entries
            .iter()
            .any(|candidate| {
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
        if entries.iter().any(|candidate| candidate.saved.is_some()) {
            rows.push("Image quality…  |  Change a saved connection".to_owned());
        }
        let mut qualities: Vec<_> = entries
            .iter()
            .map(|candidate| {
                candidate
                    .saved
                    .as_ref()
                    .map(|(_, profile)| profile.viewer.quality)
                    .or_else(|| recent_settings.get(&candidate.target).copied())
                    .unwrap_or(StreamQuality::High)
            })
            .collect();
        let Some(selection) = picker_ui::choose_computer(
            &rows,
            computers,
            &mut qualities,
            restore,
            backup,
            |index, quality| {
                let candidate = &mut entries[index];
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
        let error_title = match selection {
            Selection::Open(index) if index == phone => "Phone sharing failed",
            Selection::Open(index) if Some(index) == displays => "Could not change shared displays",
            Selection::Open(index) if index == restore || Some(index) == backup => {
                "Connection transfer failed"
            }
            _ => "Remote Control needs attention",
        };
        let result = match selection {
            Selection::Open(index) if index == add => add_connection(&directory, &entries),
            Selection::Open(index) if index == phone => {
                let result = super::phone::share_dialog();
                if !super::phone::can_return_to_hub() {
                    return Ok(());
                }
                result
            }
            Selection::Open(index) if index == restore => super::backup::restore_dialog(&directory),
            Selection::Open(index) if Some(index) == backup => {
                super::backup::backup_dialog(&directory)
            }
            Selection::Open(index) if Some(index) == displays => {
                super::relay_cli::displays::choose()
            }
            Selection::Open(index) if index == edit_quality => edit_saved_quality(&directory),
            Selection::Options(index) => {
                let (name, original) = entries[index]
                    .saved
                    .as_ref()
                    .expect("only saved entries have options");
                manage(&directory, name, original)
            }
            Selection::Open(index) | Selection::View(index) => {
                let candidate = entries.swap_remove(index);
                let profile = match candidate.saved {
                    Some((name, profile)) => {
                        unchanged_profile(&directory, &name, &profile).map(|_| Some(profile))
                    }
                    None => new_profile(Some(candidate.target), Some(qualities[index]), &[]),
                };
                match profile {
                    Ok(Some(profile)) => {
                        let session = if matches!(selection, Selection::View(_)) {
                            view_once(&profile)
                        } else {
                            profile
                        };
                        match open(&session) {
                            Ok(()) => return Ok(()),
                            Err(error) => {
                                picker_ui::notice(
                                    "Connection failed",
                                    &format!(
                                        "{}\n\nReturn to Remote Control to check the destination or try again.",
                                        error
                                    ),
                                )?;
                                continue;
                            }
                        }
                    }
                    Ok(None) => continue,
                    Err(error) => Err(error),
                }
            }
        };
        if let Err(error) = result {
            picker_ui::notice(error_title, &error.to_string())?;
        }
    }
}

fn view_once(profile: &Profile) -> Profile {
    let mut temporary = profile.clone();
    temporary.viewer.view_only = true;
    temporary.viewer.grab_input = false;
    temporary.viewer.clipboard = false;
    temporary
}

// Even a short-lived "profile show" reader owns the exclusive directory
// lock. Retry only acquisition, never an action that may already have run.
fn open_for_action(directory: &Path) -> io::Result<Store> {
    for delay in [2, 4, 8, 16, 32] {
        match Store::open(directory) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    Store::open(directory)
}

// Recheck permissions and destination after the dialog, holding the lock
// only while reading or updating disk, never across a session.
fn unchanged_profile(directory: &Path, name: &str, original: &Profile) -> RemoteResult<Store> {
    let store = open_for_action(directory)?;
    if validated_profile(store.load(name)?)? != *original {
        return Err(
            profile_error("This connection changed. Review it again before continuing.").into(),
        );
    }
    Ok(store)
}

fn manage(directory: &Path, name: &str, original: &Profile) -> RemoteResult<()> {
    let target = Target::from_profile(original);
    let access = if original.viewer.view_only {
        "View only"
    } else {
        "Control requested"
    };
    let clipboard = if original.viewer.clipboard {
        "Clipboard on"
    } else {
        "Clipboard off"
    };
    let actions = [
        format!("Connection details  |  {access} · {clipboard}"),
        "Rename connection…  |  Change its local name only".into(),
        "Remove from Saved…  |  Keep desktop keys and history".into(),
    ];
    let Some(choice) = picker_ui::choose(&format!("Options · {name}"), &actions)? else {
        return Ok(());
    };
    let rename = match choice {
        0 => {
            return picker_ui::notice(
                "Connection details",
                &format!(
                    "{name}\n{} · {}\n\n{access} · {clipboard}\n{}\n\nUse View only for a session without input or clipboard sharing.",
                    target.label(),
                    target.address(),
                    quality_label(original)
                ),
            );
        }
        1 => {
            let Some(new_name) = picker_ui::prompt("Rename connection", name)? else {
                return Ok(());
            };
            Some(new_name.trim().to_owned())
        }
        _ => {
            if !picker_ui::confirm_action(
                "Remove saved connection?",
                &format!(
                    "Remove {name} from Saved?\n{}\n\nKeys and history stay on this computer. The remote host is unchanged.",
                    target.address()
                ),
                "Remove",
            )? {
                return Ok(());
            }
            None
        }
    };
    let store = unchanged_profile(directory, name, original)?;
    match rename {
        Some(next) => store
            .rename(name, &next)
            .map_err(|error| match error.kind() {
                io::ErrorKind::AlreadyExists => {
                    profile_error("That name is already saved. Choose a different name.")
                }
                _ => error,
            })?,
        None => store.remove(name)?,
    }
    Ok(())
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

/// A short ID can only use the configured relay and its own per-device key.
/// The manual route stays available for custom keys and other relays.
fn local_profile(dir: &Path, id: &str, quality: StreamQuality) -> RemoteResult<Profile> {
    let route: RelayRoute = id.parse().map_err(|why: String| profile_error(&why))?;
    if !matches!(route, RelayRoute::Id(_)) {
        return Err(profile_error("Use a device ID without an address for My relay.").into());
    }
    let target = route.resolve(|| Ok(dir.to_owned()))?;
    let relay = relay_key_path(dir);
    let desktop = peer_key_path(dir, id);
    let access = Zeroizing::new(load_key_file(&relay).map_err(|_| {
        profile_error("Cannot read the relay key. Restore your backup or use manual setup.")
    })?);
    let key = Zeroizing::new(load_key_file(&desktop).map_err(|_| {
        profile_error("No usable desktop key for that ID. Restore a backup or use manual setup.")
    })?);
    if access == key {
        return Err(profile_error("The relay and desktop must use different keys.").into());
    }
    let mut profile = profile_from_command(
        Cli::try_parse_from([
            "jwm-remote",
            "connect",
            "--relay",
            target.as_str(),
            "--grab-input",
        ])?
        .command,
    )?;
    profile.connection = Connection::Relay {
        target,
        relay_key_file: relay,
        key_file: Some(desktop),
    };
    profile.viewer.quality = quality;
    validated_profile(profile)
}

fn known_ids(dir: &Path, entries: &[Candidate]) -> Vec<String> {
    let Ok(Some(config)) = load_config(dir) else {
        return Vec::new();
    };
    if !relay_key_path(dir).is_file() {
        return Vec::new();
    }
    let Ok(files) = std::fs::read_dir(dir.join(HOSTS_DIR)) else {
        return Vec::new();
    };
    let mut ids: Vec<_> = files
        .take(256)
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let file = entry.file_name();
            let id = file.to_str()?.strip_suffix(".key")?;
            let target = Target::Relay(config.target(id).ok()?);
            let saved = entries
                .iter()
                .any(|entry| entry.saved.is_some() && entry.target == target);
            (!saved && config.id.as_deref() != Some(id)).then(|| id.to_owned())
        })
        .collect();
    ids.sort();
    ids
}

fn new_profile(
    target: Option<Target>,
    quality: Option<StreamQuality>,
    ids: &[String],
) -> RemoteResult<Option<Profile>> {
    let (ssh, relay) = if let Some(target) = &target {
        (
            matches!(target, Target::Ssh(_)),
            matches!(target, Target::Relay(_)),
        )
    } else {
        let mut modes: Vec<_> = ids
            .iter()
            .map(|id| format!("{id}  |  My relay · Use the keys already on this computer"))
            .collect();
        modes.extend([
            "SSH  |  Use a login or SSH alias".to_owned(),
            "LAN  |  Connect to a JWM host with its desktop key".to_owned(),
            "Internet relay  |  Enter a device ID, or ID@host for manual setup".to_owned(),
        ]);
        let Some(index) = picker_ui::choose("Connection type", &modes)? else {
            return Ok(None);
        };
        if let Some(id) = ids.get(index) {
            return Ok(Some(local_profile(
                &current_remote_dir()?,
                id,
                StreamQuality::Auto,
            )?));
        }
        (index == ids.len(), index == ids.len() + 2)
    };
    let title = if ssh {
        "SSH destination (user@host or alias)"
    } else if relay {
        "My relay ID or ID@host:port"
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
        if !address.contains('@') {
            return Ok(Some(local_profile(
                &current_remote_dir()?,
                address,
                quality.unwrap_or(StreamQuality::Auto),
            )?));
        }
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
    let store = unchanged_profile(directory, name, original)?;
    let mut profile = original.clone();
    profile.viewer.quality = quality;
    store.save(name, &profile, true)?;
    Ok(profile)
}

fn add_connection(directory: &Path, entries: &[Candidate]) -> RemoteResult<()> {
    let ids = known_ids(&current_remote_dir()?, entries);
    let Some(profile) = new_profile(None, None, &ids)? else {
        return Ok(());
    };
    let target = Target::from_profile(&profile);
    let label = match &target {
        Target::Relay(route) => route.id(),
        _ => target.address(),
    };
    let default_name: String = label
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
    fn preset_changes_cannot_bypass_a_busy_store_or_overwrite_a_newer_profile() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("profiles");
        let store = Store::init(&directory).unwrap();
        let original = profile_from_command(
            Cli::try_parse_from(["jwm-remote", "connect", "localhost"])
                .unwrap()
                .command,
        )
        .unwrap();
        store.save("desk", &original, false).unwrap();
        let save = || save_quality(&directory, "desk", &original, StreamQuality::Economy);
        let busy = save().unwrap_err();
        assert_eq!(
            busy.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        let newer = view_once(&original);
        assert_ne!(newer, original);
        store.save("desk", &newer, true).unwrap();
        drop(store);
        assert!(save().is_err());
        assert_eq!(
            Store::open(&directory).unwrap().load("desk").unwrap(),
            newer
        );
    }

    #[test]
    fn one_shot_preview_reduces_permissions_without_editing_saved_settings() {
        let saved = profile_from_command(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "localhost",
                "--grab-input",
                "--clipboard",
            ])
            .unwrap()
            .command,
        )
        .unwrap();
        assert!(matches!(
            picker_command(&view_once(&saved)).unwrap(),
            Command::Connect {
                view_only: true,
                grab_input: false,
                clipboard: false,
                seamless_input: None,
                ..
            }
        ));
        assert!(saved.viewer.grab_input && saved.viewer.clipboard && !saved.viewer.view_only);
    }

    #[test]
    fn local_ids_require_their_own_keys_and_the_default_relay() {
        use jwm::remote::relay_setup::{RelayConfig, ensure_private_dir, save_config};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        ensure_private_dir(&dir.join(HOSTS_DIR)).unwrap();
        save_config(dir, &RelayConfig::new("localhost:48221", None).unwrap()).unwrap();
        super::super::generate_key_file(&relay_key_path(dir)).unwrap();
        super::super::generate_key_file(&peer_key_path(dir, "desk")).unwrap();
        assert_eq!(known_ids(dir, &[]), ["desk"]);
        let saved = local_profile(dir, "desk", StreamQuality::Auto).unwrap();
        let Connection::Relay {
            target,
            key_file,
            relay_key_file,
        } = &saved.connection
        else {
            panic!("expected relay connection")
        };
        assert_eq!(target.as_str(), "desk@localhost:48221");
        assert_eq!(key_file.as_ref(), Some(&peer_key_path(dir, "desk")));
        assert_eq!(*relay_key_file, relay_key_path(dir));
        let entries = candidates(vec![("custom-name".into(), saved)], &[], &[]);
        assert!(known_ids(dir, &entries).is_empty());
        for unknown in ["Desk", "missing", "../desk", "desk@other"] {
            assert!(local_profile(dir, unknown, StreamQuality::Auto).is_err());
        }
    }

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
