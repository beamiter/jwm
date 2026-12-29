use super::{
    Cli, Command, SeamlessInput, StreamQuality, command_from_profile, load_profiles, picker_ui,
    profile_directory, profile_error, profile_from_command, run_with_ssh_prompt, validated_profile,
};
use crate::{
    access_ui::{Clipboard, CopyPreset, Side},
    checks::{Checks, Computer, Registration},
    picker_ui::Selection,
};
use clap::{Args, Parser, ValueEnum};
use jwm::remote::RemoteResult;
use jwm::remote::key::load_key_file;
use jwm::remote::peer_history::{self, InboundPeer, OutboundPeer};
use jwm::remote::peer_probe::{ProbeResult, ProbeStatus, ProbeTarget};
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
    /// Also authenticate saved relay routes and check desktop availability.
    #[arg(long, requires = "list")]
    check_status: bool,
    /// Use a different private connection profile directory.
    #[arg(long, value_name = "DIRECTORY")]
    directory: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Target {
    Lan(String),
    Relay(RelayTarget),
    Ssh {
        destination: String,
        wayland_desktop: bool,
    },
}

impl Target {
    fn from_profile(profile: &Profile) -> Self {
        match &profile.connection {
            Connection::Connect { address, .. } => Self::Lan(canonical_address(address)),
            Connection::Relay { target, .. } => Self::Relay(target.clone()),
            Connection::Ssh {
                destination,
                wayland_desktop,
                ..
            } => Self::Ssh {
                destination: destination.clone(),
                wayland_desktop: *wayland_desktop,
            },
        }
    }

    fn from_history(value: &str) -> Option<Self> {
        let (transport, address) = value.split_once(':')?;
        match transport {
            "lan" => Some(Self::Lan(canonical_address(
                &normalize_address(address).ok()?,
            ))),
            "relay" => Some(Self::Relay(address.parse().ok()?)),
            "ssh" | "ssh-wayland" => {
                validate_destination(address).ok()?;
                Some(Self::Ssh {
                    destination: address.to_owned(),
                    wayland_desktop: transport == "ssh-wayland",
                })
            }
            _ => None,
        }
    }

    fn address(&self) -> &str {
        match self {
            Self::Lan(address)
            | Self::Ssh {
                destination: address,
                ..
            } => address,
            Self::Relay(target) => target.as_str(),
        }
    }

    fn ip(&self) -> Option<IpAddr> {
        match self {
            Self::Lan(address) => Some(address.parse::<SocketAddr>().ok()?.ip()),
            Self::Relay(_) => None,
            Self::Ssh { destination, .. } => destination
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
            Self::Ssh {
                wayland_desktop: true,
                ..
            } => "SSH · Wayland",
            Self::Ssh { .. } => "SSH",
        }
    }

    fn probe(&self) -> ProbeTarget {
        match self {
            Self::Lan(address) => ProbeTarget::Direct(address.clone()),
            Self::Relay(target) => ProbeTarget::Direct(target.address().to_owned()),
            Self::Ssh { destination, .. } => ProbeTarget::Ssh(destination.clone()),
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
                prefer_lan,
                ..
            } = &profile.connection
            {
                relay = Some((target.clone(), relay_key_file.clone()));
                if prefer_lan.is_some() {
                    detail.push_str(" · LAN first");
                }
            }
            if profile.viewer.view_only {
                detail.push_str(" · View only");
            }
            if profile.viewer.clipboard {
                detail.push_str(match profile.viewer.clipboard_direction {
                    crate::ClipboardDirection::FromHost => " · Clipboard receive only",
                    crate::ClipboardDirection::ToHost => " · Clipboard send only",
                    crate::ClipboardDirection::Both => " · Clipboard both ways",
                });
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

    fn row(&self, probe: &ProbeResult, status: Option<Registration>, now: u64) -> String {
        let address: String = self.target.address().chars().take(240).collect();
        let mut row = if let Some((name, _)) = &self.saved {
            format!("{name} · {} {address}", self.target.label())
        } else {
            format!("{} {address}", self.target.label())
        };
        row.push_str("  |  ");
        if status.is_some() && probe.status == ProbeStatus::Reachable {
            row.push_str("Relay TCP reachable");
        } else if matches!(self.target, Target::Relay(_)) && probe.status == ProbeStatus::Reachable
        {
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
        if let Some(status) = status {
            row.push_str(&format!("  |  Desktop: {}", status.label()));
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
            matches!(entry.target, Target::Ssh { .. }) && entry.target.ip() == Some(peer.address)
        }) {
            entries.push(make(
                Target::Ssh {
                    destination: peer.address.to_string(),
                    wayland_desktop: false,
                },
                None,
            ));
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
    let mut resume: Option<(Option<String>, Target)> = None;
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
        let computers: Vec<_> = entries
            .iter()
            .map(|candidate| candidate.computer(now))
            .collect();
        if args.list {
            let mut checked: Vec<_> = entries
                .into_iter()
                .zip(Checks::list(&computers, args.check_status))
                .collect();
            checked.sort_by(|(a, (first, _)), (b, (second, _))| {
                compare_recency(a, b).then_with(|| {
                    (second.status == ProbeStatus::Reachable)
                        .cmp(&(first.status == ProbeStatus::Reachable))
                })
            });
            for (candidate, (probe, status)) in checked {
                let row = candidate.row(&probe, status, now);
                if let Some((_, profile)) = &candidate.saved {
                    println!("{row}  |  {}", quality_label(profile));
                } else {
                    println!("{row}");
                }
            }
            return Ok(());
        }
        let mut rows: Vec<_> = computers
            .iter()
            .map(|c| format!("{}  |  {}", c.name, c.detail))
            .collect();
        let setup = rows.len();
        rows.push(
            "Set up a computer…  |  Invite a desktop, join with an invite or move connections"
                .to_owned(),
        );
        let add = rows.len();
        rows.push(
            "Add connection…  |  Use a local desktop ID, SSH, LAN or an Internet relay".to_owned(),
        );
        let phone = rows.len();
        rows.push("Share with phone…  |  Use trusted Wi-Fi or an Internet relay".to_owned());
        let wake = rows.len();
        rows.push("Wake a computer…  |  Send or set up Wake-on-LAN".to_owned());
        let join = rows.len();
        rows.push("Join from clipboard   Ctrl+V  |  Single-use computer invitation".to_owned());
        let devices = rows.len();
        rows.push("Devices   Ctrl+D  |  Manage computers, browsers and wake targets".to_owned());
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
        let guide = rows.len();
        rows.push(
            "Quick guide   F1  |  Find computers, check status and use keyboard shortcuts"
                .to_owned(),
        );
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
        let mut shortcuts = vec![
            (devices, b'd', "Devices   Ctrl+D"),
            (join, b'v', "Join   Ctrl+V"),
            (restore, b'r', "Restore   Ctrl+R"),
        ];
        if let Some(backup) = backup {
            shortcuts.push((backup, b'b', "Back up   Ctrl+B"));
        }
        shortcuts.extend([
            (add, b'n', "+ Add   Ctrl+N"),
            (phone, b'p', "Phone   Ctrl+P"),
            (setup, b'j', "Set up   Ctrl+J"),
        ]);
        // A refresh can reorder history. Restore by identity, never by row.
        let selected = resume.take().and_then(|(name, target)| {
            entries.iter().position(|c| {
                c.target == target && c.saved.as_ref().map(|(n, _)| n) == name.as_ref()
            })
        });
        let Some(selection) = picker_ui::choose_computer(
            &rows,
            computers,
            &mut qualities,
            shortcuts,
            selected,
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
            Selection::Open(index) if index == setup => "Could not set up a computer",
            Selection::Open(index) if Some(index) == displays => "Could not change shared displays",
            Selection::Open(index) if index == restore || Some(index) == backup => {
                "Connection transfer failed"
            }
            _ => "Remote Control needs attention",
        };
        let result = match selection {
            Selection::Open(index) if index == add => add_connection(&directory, &entries),
            Selection::Open(index) if index == wake => super::phone::wake::dialog(),
            Selection::Open(index) if index == join || index == devices => {
                let result = if index == join {
                    super::relay_cli::join_clipboard()
                } else {
                    manage_devices(&directory, &entries, now)
                };
                if !super::phone::can_return_to_hub() {
                    return Ok(());
                }
                result
            }
            Selection::Open(index) if index == phone => {
                let result = super::phone::share_dialog();
                if !super::phone::can_return_to_hub() {
                    return Ok(());
                }
                result
            }
            Selection::Open(index) if index == setup => {
                let result = super::relay_cli::onboarding_dialog(&directory);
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
            Selection::Open(index) if index == guide => quick_guide(),
            Selection::Guide => quick_guide(),
            Selection::Open(index) if index == edit_quality => edit_saved_quality(&directory),
            Selection::Options(index) => {
                let candidate = &entries[index];
                let (name, original) = candidate
                    .saved
                    .as_ref()
                    .expect("only saved entries have options");
                resume = Some((Some(name.clone()), candidate.target.clone()));
                let result = manage(&directory, name, original, candidate.computer(now));
                if !super::phone::can_return_to_hub() {
                    return Ok(());
                }
                result
            }
            Selection::Open(index) | Selection::View(index) | Selection::Copies(index, _) => {
                let candidate = entries.swap_remove(index);
                let (name, profile) = match candidate.saved {
                    Some((name, profile)) => (Some(name), Ok(Some(profile))),
                    None => (
                        None,
                        new_profile(Some(candidate.target.clone()), Some(qualities[index]), &[]),
                    ),
                };
                resume = Some((name.clone(), candidate.target));
                match profile {
                    Ok(Some(profile)) => {
                        match connect(&directory, name.as_deref(), &profile, selection) {
                            Ok(true) => return Ok(()),
                            Ok(false) => continue,
                            Err(error) => Err(error),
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

fn manage_devices(directory: &Path, entries: &[Candidate], now: u64) -> RemoteResult<()> {
    use super::phone::{PairedBrowser, wake};
    let saved: Vec<_> = entries
        .iter()
        .filter_map(|c| {
            let (name, profile) = c.saved.as_ref()?;
            Some((name, profile, c.computer(now)))
        })
        .collect();
    let mut rows: Vec<_> = saved
        .iter()
        .map(|(name, _, computer)| format!("Computer · {name}  |  {}", computer.detail))
        .collect();
    let first_browser = rows.len();
    let browsers = PairedBrowser::all();
    if let Ok(list) = &browsers {
        rows.extend(list.iter().map(PairedBrowser::row));
    } else {
        rows.push("Browsers unavailable  |  See details".into());
    }
    let first_wake = rows.len();
    let targets = wake::targets();
    if let Ok(list) = &targets {
        rows.extend(
            list.iter()
                .map(|(id, ip)| format!("Wake · {id}  |  Via {ip}")),
        );
    } else {
        rows.push("Wake targets unavailable  |  See details".into());
    }
    let actions = rows.len();
    rows.extend([
        "Quick invite…  |  Copy a two-minute code for a new desktop".to_owned(),
        "Join from clipboard…   Ctrl+V  |  Use a single-use invitation".to_owned(),
        "Add connection…   Ctrl+N  |  Save a computer".to_owned(),
        "Phone connection…   Ctrl+P  |  Pair a browser or change automatic access".to_owned(),
        "Add a wake target…  |  Register a computer on this LAN".to_owned(),
    ]);
    let Some(index) = picker_ui::choose_device(
        &rows,
        [first_browser, first_wake, actions],
        vec![
            (actions + 1, b'v', "Join   Ctrl+V"),
            (actions + 2, b'n', "+ Add   Ctrl+N"),
            (actions + 3, b'p', "Phone   Ctrl+P"),
        ],
    )?
    else {
        return Ok(());
    };
    if index < first_browser {
        let (name, profile, computer) = saved.into_iter().nth(index).unwrap();
        return manage(directory, name, profile, computer);
    }
    if index < first_wake {
        return browsers?[index - first_browser].manage();
    }
    if index < actions {
        return wake::manage(&targets?[index - first_wake].0);
    }
    match index - actions {
        0 => super::relay_cli::quick_invite(directory),
        1 => super::relay_cli::join_clipboard(),
        2 => add_connection(directory, entries),
        3 => super::phone::share_dialog(),
        _ => wake::add_dialog(),
    }
}

fn quick_guide() -> RemoteResult<()> {
    picker_ui::notice(
        "Remote Control guide",
        "\
Ctrl+J   Set up a computer, invite another desktop or move connections.\n\
Ctrl+D   Manage computers, browsers and wake targets.    Ctrl+V   Join by code.\n\
In Devices, Tab switches categories and keeps your search. Esc clears it.\n\
Ctrl+P   Share with a phone. Choose permissions before scanning the QR code.\n\
Ctrl+N   Add a known ID, SSH destination, LAN address or relay route.\n\
Ctrl+B   Back up saved relay connections.    Ctrl+R   Restore a backup.\n\n\
F5   Check saved relay IDs. Opening the list checks network ports only.\n\
Ready means waiting for a viewer. Busy means a viewer is connected.\n\
Older relays only report Online. Offline means no host is registered.\n\
Unknown includes unchecked routes. Status expires after one minute.\n\
Try a search like via:relay is:ready or in:saved is:busy. Esc clears the search.\n\n\
Enter   Connect or open a tool.    Ctrl+Enter   View once without input or clipboard.\n\
F2   Change saved settings including clipboard sharing, check, rename or remove.\n\
F3   Receive copies only.    F4   Share copies both ways for one connection.\n\
← →   Adjust image quality.    Tab   Switch between Saved, Recent and Tools.",
    )
}

/// Retry is explicit, never holds the store across a dialog or a session,
/// and reuses the exact one-session permission choice on every attempt.
fn connect(
    directory: &Path,
    name: Option<&str>,
    original: &Profile,
    selection: Selection,
) -> RemoteResult<bool> {
    let temporary = match selection {
        Selection::Open(_) => None,
        Selection::View(_) => Some(view_once(original)),
        Selection::Copies(_, preset) => {
            let name =
                name.ok_or_else(|| profile_error("Select a saved desktop to share copies."))?;
            let session = copies_once(original, preset);
            let title = match preset {
                CopyPreset::FromHost => "Receive copies here?",
                CopyPreset::BothWays => "Share copies both ways?",
            };
            if !picker_ui::confirm_action(title, &copies_review(name, &session), "Connect once")? {
                return Ok(false);
            }
            if !super::phone::can_return_to_hub() {
                return Ok(true);
            }
            Some(session)
        }
        _ => unreachable!("only connection actions start a session"),
    };
    let session = temporary.as_ref().unwrap_or(original);
    loop {
        if let Some(name) = name {
            unchanged_profile(directory, name, original)?;
        }
        let error = match open(session, name) {
            Ok(opened) => return Ok(opened || !super::phone::can_return_to_hub()),
            Err(error) => error,
        };
        if !super::phone::can_return_to_hub() {
            return Ok(true);
        }
        let target = Target::from_profile(session);
        let access = if session.viewer.view_only {
            "View only"
        } else {
            "Control requested"
        };
        let hint = if name.is_some() {
            "Back returns to this computer. Use F2 to check the connection."
        } else {
            "Back returns to the recent list."
        };
        let retry = picker_ui::confirm_choice(
            "Connection failed",
            &format!(
                "{} · {} · {access}\n\n{error}\n\n{hint}",
                name.unwrap_or(target.label()),
                target.address()
            ),
            "Back",
            "Retry",
        )?;
        if !super::phone::can_return_to_hub() {
            return Ok(true);
        }
        if !retry {
            return Ok(false);
        }
    }
}

fn copies_once(profile: &Profile, preset: CopyPreset) -> Profile {
    let mut session = profile.clone();
    let copies = preset.for_session(&profile.viewer);
    session.viewer.clipboard = copies.enabled;
    session.viewer.clipboard_mode = copies.mode;
    session.viewer.clipboard_direction = copies.direction;
    session
}

fn copies_review(name: &str, session: &Profile) -> String {
    let target = Target::from_profile(session);
    let copies = Clipboard::viewer(&session.viewer);
    let access = if session.viewer.view_only {
        "Keyboard and mouse off"
    } else {
        "Keyboard and mouse requested"
    };
    let mut scope = copies.summary(Side::Viewer);
    if copies.mode == crate::ClipboardMode::All {
        let limit = jwm::remote::clipboard_files::human_bytes(session.viewer.clipboard_file_limit);
        scope.push_str(&format!(" · Up to {limit} per file copy"));
    }
    let notice = match copies.direction {
        crate::ClipboardDirection::FromHost => {
            "New remote copies replace your clipboard. Nothing on your clipboard is sent back."
        }
        crate::ClipboardDirection::Both => "Your current clipboard may be sent immediately.",
        crate::ClipboardDirection::ToHost => {
            unreachable!("one-session shortcuts always request receiving")
        }
    };
    format!(
        "{notice}\n{scope}\n\n{name} · {access}\n{} · {}\n\nThe desktop must allow sharing. Your saved settings stay unchanged.",
        target.label(),
        target.address(),
    )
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

fn manage(
    directory: &Path,
    name: &str,
    original: &Profile,
    computer: Computer,
) -> RemoteResult<()> {
    let target = Target::from_profile(original);
    let access = if original.viewer.view_only {
        "View only"
    } else {
        "Control requested"
    };
    let mut copies = Clipboard::viewer(&original.viewer);
    let clipboard = copies.summary(Side::Viewer);
    let mut actions = vec![
        format!("Connection details  |  {access} · {}", target.label()),
        "Rename connection…  |  Change its local name only".into(),
        if computer.is_relay {
            "Check connection…  |  Verify this relay ID and local key permissions".into()
        } else {
            "Check connection…  |  Test this address without opening a desktop".into()
        },
        format!("Clipboard…  |  {clipboard}"),
    ];
    if let Connection::Relay { prefer_lan, .. } = &original.connection {
        let route = prefer_lan.map_or_else(
            || "Relay only".into(),
            |a| format!("Prefer {a} · Relay fallback"),
        );
        actions.push(format!("Network route…  |  {route}"));
    }
    let options = (!matches!(original.connection, Connection::Ssh { .. })).then_some(actions.len());
    if options.is_some() {
        actions
            .push("Connect with options…  |  Sound or automatic recovery for this session".into());
    }
    actions.push("Remove from Saved…  |  Keep desktop keys and history".into());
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
        2 => {
            unchanged_profile(directory, name, original)?;
            return check_connection(original, computer);
        }
        3 => {
            let mut profile = original.clone();
            if !copies.choose(Side::Viewer, original.viewer.clipboard_file_limit > 0)? {
                return Ok(());
            }
            profile.viewer.clipboard = copies.enabled;
            profile.viewer.clipboard_mode = copies.mode;
            profile.viewer.clipboard_direction = copies.direction;
            if profile == *original {
                return Ok(());
            }
            return confirm_change(
                directory,
                name,
                original,
                profile,
                "Change clipboard sharing?",
                &format!(
                    "{}\nApplies on the next connection. The desktop must also allow this. Copied contents may be shared automatically.",
                    copies.summary(Side::Viewer)
                ),
            );
        }
        4 if computer.is_relay => return change_route(directory, name, original),
        index if Some(index) == options => {
            let rows = [
                "Sound  |  Listen to desktop output if allowed".to_owned(),
                "Automatic recovery  |  Retry up to twice after transport loss".to_owned(),
                "Sound + automatic recovery  |  Both, for this session only".to_owned(),
            ];
            let Some(mode) = picker_ui::choose("Connection options", &rows)? else {
                return Ok(());
            };
            let sound = if mode == 1 {
                "Sound off"
            } else {
                "Request system sound including calls. Requires a recent host."
            };
            let recovery = if mode == 0 {
                "Recovery off"
            } else {
                "Retry twice after transport loss and clean teardown. Each attempt checks the routes and authenticates again."
            };
            if picker_ui::confirm_action(
                "Connect with options?",
                &format!(
                    "{name} · {access} · {clipboard}\n{sound}\n{recovery}\nThese options apply to this session only."
                ),
                "Connect",
            )? {
                unchanged_profile(directory, name, original)?;
                let mut command = picker_command(original)?;
                if let Command::Connect {
                    reconnect_attempts,
                    audio,
                    ..
                } = &mut command
                {
                    if mode != 0 {
                        *reconnect_attempts = 2;
                    }
                    *audio = mode != 1;
                    return open_desktop(command, original, Some(name)).map(|_| ());
                }
            }
            return Ok(());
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

fn confirm_change(
    directory: &Path,
    name: &str,
    original: &Profile,
    updated: Profile,
    title: &str,
    detail: &str,
) -> RemoteResult<()> {
    let updated = validated_profile(updated)?;
    if updated != *original
        && picker_ui::confirm_action(title, &format!("{name}\n{detail}"), "Save")?
    {
        unchanged_profile(directory, name, original)?.save(name, &updated, true)?;
    }
    Ok(())
}

fn change_route(directory: &Path, name: &str, original: &Profile) -> RemoteResult<()> {
    let mut updated = original.clone();
    let Connection::Relay { prefer_lan, .. } = &mut updated.connection else {
        return Ok(());
    };
    let choices = [
        "Relay only  |  Never try a local address".into(),
        "Prefer LAN…  |  Use the relay when the desktop LAN is unreachable".into(),
    ];
    let Some(index) =
        picker_ui::choose_at("Network route", &choices, usize::from(prefer_lan.is_some()))?
    else {
        return Ok(());
    };
    let detail = if index == 1 {
        let current = prefer_lan.map(|a| a.to_string()).unwrap_or_default();
        let Some(address) = picker_ui::prompt("Private desktop IPv4 address or IP:port", &current)?
        else {
            return Ok(());
        };
        let endpoint = jwm::remote::lan::address(address.trim())?;
        *prefer_lan = Some(endpoint);
        format!(
            "Try {endpoint} on this LAN before the relay.\nEnable LAN + relay on the desktop. Both routes require its usual desktop key."
        )
    } else {
        *prefer_lan = None;
        "Use the relay only.".to_owned()
    };
    confirm_change(
        directory,
        name,
        original,
        updated,
        "Change network route?",
        &detail,
    )
}

fn check_connection(profile: &Profile, computer: Computer) -> RemoteResult<()> {
    let target = Target::from_profile(profile);
    let heading = format!(
        "{} · {} · {}",
        computer.name,
        target.label(),
        target.address()
    );
    let computers = [computer];
    let mut checks = Checks::new(&computers);
    checks.refresh(&computers, true);
    let finished = picker_ui::wait_for(
        "Checking connection",
        &format!("{heading}\n\nChecking this route only. No desktop session will open."),
        || {
            checks.update();
            (!checks.pending()).then_some(())
        },
    )?;
    if finished.is_none() || !super::phone::can_return_to_hub() {
        return Ok(());
    }
    let tcp = checks.tcp(0);
    let reachability = match tcp.map(|r| &r.status) {
        Some(ProbeStatus::Reachable) => "TCP reachable",
        Some(status) => status.label(),
        None => "TCP check timed out",
    };
    let latency = tcp
        .and_then(|r| r.latency_ms)
        .map_or_else(String::new, |n| format!(" · {n} ms"));
    let mut result = format!("{heading}\n\nNetwork · {reachability}{latency}");
    let registration = checks.registration(0);
    if let Some(state) = registration {
        result.push_str(&format!("\nDesktop · {}", state.label()));
    }
    if let Command::Connect {
        key_file, relay, ..
    } = command_from_profile(profile)?
    {
        let metadata = relay
            .desktop_key(key_file, super::Role::Viewer)
            .and_then(|path| {
                jwm::remote::usability::key_metadata(&path, unsafe { libc::geteuid() })
            });
        match metadata {
            Ok(_) => result.push_str("\nDesktop key · Private local file. Contents not checked."),
            Err(error) => result.push_str(&format!("\nDesktop key · {error}\nCheck the saved key path and permissions before connecting.")),
        }
    }
    let hint = match registration {
        Some(Registration::Ready) => {
            "The host is waiting. Connect or choose View only to verify desktop access."
        }
        Some(Registration::Busy) => {
            "Another viewer is connected. Wait for them to disconnect, then press F5."
        }
        Some(Registration::Online) => {
            "This relay confirms the host is online. It does not report whether the desktop is busy."
        }
        Some(Registration::Offline) => {
            "The relay is working. Start sharing on the remote computer and check its ID."
        }
        Some(Registration::Key) => {
            "Verify the relay address and access key. The desktop key is a separate file."
        }
        _ => match tcp.map(|r| &r.status) {
            Some(ProbeStatus::Reachable) if computers[0].is_relay => {
                "No confirmed desktop status. Check the relay key, server address and service, then retry."
            }
            Some(ProbeStatus::Reachable) => {
                "The port responded. Sign-in and desktop access are checked when you connect."
            }
            Some(ProbeStatus::Refused) => {
                "Check that the service is listening on this address and port."
            }
            Some(ProbeStatus::Unresolved) => "Check the host name and DNS settings.",
            Some(ProbeStatus::Unchecked(_)) => {
                "This route cannot be checked directly. Review its settings before connecting."
            }
            _ => "Check the network, destination port and firewall, then retry.",
        },
    };
    result.push_str(&format!("\n\n{hint}"));
    picker_ui::notice("Connection check", &result)
}

fn open(profile: &Profile, name: Option<&str>) -> RemoteResult<bool> {
    let command = picker_command(profile)?;
    if matches!(profile.connection, Connection::Ssh { .. }) {
        let askpass = crate::child::installed_executable()?;
        run_with_ssh_prompt(command, Some(&askpass)).map(|_| true)
    } else {
        open_desktop(command, profile, name)
    }
}

fn open_desktop(mut command: Command, profile: &Profile, name: Option<&str>) -> RemoteResult<bool> {
    super::select_session_viewer(&mut command);
    let target = Target::from_profile(profile);
    let access = if profile.viewer.view_only {
        "View only"
    } else {
        "Control requested"
    };
    let label = format!(
        "{} · {access}\n{}",
        name.unwrap_or(target.label()),
        target.address()
    );
    super::run_connect(command, Some(label))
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
        prefer_lan: None,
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
    let (ssh, relay, wayland_desktop) = if let Some(target) = &target {
        (
            matches!(target, Target::Ssh { .. }),
            matches!(target, Target::Relay(_)),
            matches!(
                target,
                Target::Ssh {
                    wayland_desktop: true,
                    ..
                }
            ),
        )
    } else {
        let mut modes: Vec<_> = ids
            .iter()
            .map(|id| format!("{id}  |  My relay · Use the keys already on this computer"))
            .collect();
        modes.extend([
            "SSH  |  Connect to the remote X11 desktop".to_owned(),
            "LAN  |  Connect to a JWM host with its desktop key".to_owned(),
            "Internet relay  |  Enter a device ID, or ID@host for manual setup".to_owned(),
            "SSH · Wayland  |  Request the remote JWM Wayland desktop".to_owned(),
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
        let native = index == ids.len() + 3;
        (index == ids.len() || native, index == ids.len() + 2, native)
    };
    let title = if wayland_desktop {
        "Wayland SSH destination (remote approval required)"
    } else if ssh {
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
    if wayland_desktop {
        argv.push("--wayland-desktop".to_owned());
    }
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
        .take(64)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '-'
            }
        })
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
    fn ssh_history_and_one_shot_actions_preserve_the_requested_desktop() {
        let native = Target::from_history("ssh-wayland:user@192.0.2.25").unwrap();
        let legacy = Target::from_history("ssh:user@192.0.2.25").unwrap();
        assert_ne!(native, legacy);
        assert_eq!(native.label(), "SSH · Wayland");
        assert_eq!(native.address(), legacy.address());
        assert_eq!(native.ip().unwrap(), legacy.ip().unwrap());
        assert!(matches!(native.probe(),ProbeTarget::Ssh(name) if name=="user@192.0.2.25"));
        assert!(Target::from_history("ssh-wayland:-option").is_none());
        let saved = profile_from_command(
            Cli::try_parse_from([
                "jwm-remote",
                "ssh",
                native.address(),
                "--wayland-desktop",
                "--grab-input",
                "--clipboard",
            ])
            .unwrap()
            .command,
        )
        .unwrap();
        assert_eq!(Target::from_profile(&saved), native);
        assert!(matches!(
            picker_command(&view_once(&saved)).unwrap(),
            Command::Ssh {
                wayland_desktop: true,
                view_only: true,
                clipboard: false,
                grab_input: false,
                ..
            }
        ));
    }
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
    fn receive_once_preserves_input_and_never_enables_files_from_an_off_or_send_only_profile() {
        use crate::{ClipboardDirection::*, ClipboardMode::*};
        let profile = profile_from_command(
            Cli::try_parse_from(["jwm-remote", "connect", "localhost", "--grab-input"])
                .unwrap()
                .command,
        )
        .unwrap();
        for (enabled, direction, mode, limit, expected) in [
            (false, Both, All, 1024, TextImages),
            (false, FromHost, Text, 1024, Text),
            (true, ToHost, All, 1024, TextImages),
            (true, Both, All, 0, TextImages),
            (true, Both, All, 1024, All),
            (true, FromHost, All, 1024, All),
            (true, FromHost, Text, 1024, Text),
            (true, FromHost, TextImages, 1024, TextImages),
        ] {
            let mut original = profile.clone();
            original.viewer.clipboard = enabled;
            original.viewer.clipboard_direction = direction;
            original.viewer.clipboard_mode = mode;
            original.viewer.clipboard_file_limit = limit;
            let session = copies_once(&original, CopyPreset::FromHost);
            let mut wanted = original.clone();
            wanted.viewer.clipboard = true;
            wanted.viewer.clipboard_direction = FromHost;
            wanted.viewer.clipboard_mode = expected;
            assert_eq!(session, wanted);
            assert_eq!(validated_profile(session.clone()).unwrap(), session);
            assert!(matches!(
                picker_command(&session).unwrap(),
                Command::Connect {
                    clipboard: true, clipboard_direction: FromHost, clipboard_mode,
                    clipboard_file_limit, grab_input: true, view_only: false,
                    seamless_input: Some(SeamlessInput::ClickIfAvailable), ..
                } if clipboard_mode == expected && clipboard_file_limit == limit
            ));
            let review = copies_review("study", &session);
            assert!(review.contains("Receive from desktop only"));
            assert_eq!(review.contains("1.0 KiB"), expected == All);
            assert_eq!(original.viewer.clipboard_direction, direction);
            assert_eq!(original.viewer.clipboard, enabled);
        }
    }

    #[test]
    fn both_ways_once_respects_saved_limits_and_keeps_view_only_over_ssh() {
        use crate::{ClipboardDirection::*, ClipboardMode::*};
        let mut saved = profile_from_command(
            Cli::try_parse_from(["jwm-remote", "ssh", "test@localhost", "--view-only"])
                .unwrap()
                .command,
        )
        .unwrap();
        for (enabled, direction, mode, limit, expected) in [
            (false, Both, All, 1024, TextImages),
            (false, FromHost, Text, 1024, Text),
            (true, ToHost, All, 1024, TextImages),
            (true, FromHost, All, 1024, TextImages),
            (true, Both, All, 0, TextImages),
            (true, Both, All, 1024, All),
            (true, FromHost, Text, 1024, Text),
        ] {
            saved.viewer.clipboard = enabled;
            saved.viewer.clipboard_direction = direction;
            saved.viewer.clipboard_mode = mode;
            saved.viewer.clipboard_file_limit = limit;
            let session = copies_once(&saved, CopyPreset::BothWays);
            assert_eq!(validated_profile(session.clone()).unwrap(), session);
            assert!(matches!(
                picker_command(&session).unwrap(),
                Command::Ssh {
                    clipboard: true, clipboard_direction: Both, clipboard_mode,
                    clipboard_file_limit, grab_input: false, view_only: true, ..
                } if clipboard_mode == expected && clipboard_file_limit == limit
            ));
            let review = copies_review("study", &session);
            assert!(review.contains("Both ways"));
            assert!(review.starts_with("Your current clipboard may be sent"));
            assert!(!review.contains("Nothing on your clipboard"));
            assert_eq!(review.contains("1.0 KiB"), expected == All);
        }
    }

    #[test]
    fn receive_once_over_ssh_keeps_keyboard_and_mouse_off_for_a_view_only_profile() {
        let saved = profile_from_command(
            Cli::try_parse_from(["jwm-remote", "ssh", "test@localhost", "--view-only"])
                .unwrap()
                .command,
        )
        .unwrap();
        let temporary = copies_once(&saved, CopyPreset::FromHost);
        assert!(matches!(
            picker_command(&temporary).unwrap(),
            Command::Ssh {
                view_only: true,
                grab_input: false,
                clipboard: true,
                clipboard_direction: crate::ClipboardDirection::FromHost,
                clipboard_mode: crate::ClipboardMode::TextImages,
                ..
            }
        ));
        assert!(copies_review("study", &temporary).contains("Keyboard and mouse off"));
        assert!(!saved.viewer.clipboard);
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
            ..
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
