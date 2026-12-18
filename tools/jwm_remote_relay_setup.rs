//! Relay onboarding: invite, enroll, autostart and `doctor --relay`.
//!
//! The usual flow for a new machine is one line on each side:
//!
//! ```text
//! controller$ jwm-remote invite office-pc      # prints jwmr1-...
//! new host$   jwm-remote enroll                # paste the line
//! new host$   jwm-remote autostart install --allow-input
//! ```

use super::{Cli, Command, profile_directory, profile_from_command, validated_profile};
use clap::{Args, Parser, Subcommand};
use jwm::remote::RemoteResult;
use jwm::remote::key::load_key_file;
use jwm::remote::profiles::Store;
use jwm::remote::relay::{self, ProbeStatus, RelayTarget};
use jwm::remote::relay_setup::{
    Invite, KeyInstall, RelayConfig, RelayRoute, Role, current_remote_dir, default_desktop_key,
    desktop_key_path, ensure_private_dir, host_key_for_invite, install_key, load_config,
    relay_key_path, save_config, validate_id,
};
use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(super) const INVITE_HELP: &str = "\
Run this on a machine that already reaches the relay (normally the controller).
It creates jwm/remote/hosts/ID.key, saves a picker profile named ID, and prints
one line starting with jwmr1-. That line contains the relay key and the new
desktop key: send it only over a trusted channel (SSH session, password manager,
end-to-end encrypted chat). Running invite again for the same ID reprints the
same keys. To revoke a host, delete its hosts/ID.key and profile.

First time on this machine:
  jwm-remote keygen --output ~/.config/jwm/remote/relay.key   # the relay server's key
  jwm-remote invite office-pc --relay 203.0.113.10:48221";

pub(super) const ENROLL_HELP: &str = "\
Paste the jwmr1- line from 'jwm-remote invite' when asked (input is hidden on a
terminal), or pipe it in. Writes jwm/remote/relay.key, desktop.key and
relay.toml with private permissions. Existing different keys or a different
default relay are kept unless --force is given.

Afterwards:
  jwm-remote host --relay ID --allow-input          # share now
  jwm-remote autostart install --allow-input        # share in every session";

#[path = "jwm_remote_displays.rs"]
pub(crate) mod displays;

const UNIT_NAME: &str = "jwm-remote-host.service";
const MAX_TOKEN_LINE: usize = 1024;

#[derive(Debug, Args)]
pub(super) struct InviteArgs {
    /// Relay ID for the new host: 1..48 ASCII letters, digits, '.', '-' or '_'.
    id: String,
    /// Relay HOST[:PORT]. Saved as this machine's default when none is set yet.
    #[arg(long, value_name = "HOST[:PORT]")]
    relay: Option<String>,
    /// Relay access key (default: jwm/remote/relay.key).
    #[arg(long, value_name = "PATH")]
    relay_key_file: Option<PathBuf>,
    /// Do not save a picker profile for the new host.
    #[arg(long)]
    no_profile: bool,
    /// Save the profile as view-only instead of grabbing input.
    #[arg(long, conflicts_with = "no_profile")]
    view_only: bool,
}

#[derive(Debug, Args)]
pub(super) struct EnrollArgs {
    /// Replace existing different keys or default relay.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Subcommand)]
pub(super) enum AutostartAction {
    /// Install and start a systemd user service running 'jwm-remote host'.
    ///
    /// HOST_ARGS are ordinary 'host' options. Without --relay, the ID from
    /// relay.toml (written by enroll) is used. --display auto is added unless
    /// --display is given, so the service follows the running JWM session.
    #[command(
        after_help = "Example:\n  jwm-remote autostart install --allow-input\n  jwm-remote autostart install --allow-input --share-all-monitors\n  jwm-remote autostart install --replace -- --relay office-pc --allow-input --allow-clipboard"
    )]
    Install {
        /// Replace an existing service file.
        #[arg(long)]
        replace: bool,
        /// Write the service file only; do not enable or start it.
        #[arg(long)]
        no_enable: bool,
        #[arg(value_name = "HOST_ARGS", num_args = 0.., trailing_var_arg = true, allow_hyphen_values = true)]
        host_args: Vec<String>,
    },
    /// Stop, disable and delete the service.
    Remove,
    /// Show the service file and its systemd state.
    Status,
}

pub(super) fn run_invite(args: InviteArgs) -> RemoteResult<()> {
    validate_id(&args.id).map_err(invalid_input)?;
    let dir = current_remote_dir()?;
    ensure_private_dir(&dir)?;
    let config = load_config(&dir)?;
    let address = match (&args.relay, &config) {
        (Some(address), _) => {
            RelayConfig::new(address, None)
                .map_err(invalid_input)?
                .address
        }
        (None, Some(config)) => config.address.clone(),
        (None, None) => {
            return Err(invalid_input(format!(
                "no default relay in {}; pass --relay HOST[:PORT] once",
                dir.join(jwm::remote::relay_setup::CONFIG_FILE).display()
            ))
            .into());
        }
    };
    let target = RelayTarget::try_from(format!("{}@{address}", args.id)).map_err(invalid_input)?;
    let relay_key_file = absolute(args.relay_key_file.unwrap_or_else(|| relay_key_path(&dir)))?;
    let relay_key = Zeroizing::new(load_key_file(&relay_key_file).map_err(|error| {
        invalid_input(format!(
            "cannot load relay key {}: {error}. Create it once with 'jwm-remote keygen --output {}' and install the same file on the relay server",
            relay_key_file.display(),
            relay_key_file.display()
        ))
    })?);
    let (desktop_key_file, desktop_key, reused) = host_key_for_invite(&dir, &args.id)?;
    let invite = Invite::new(target.clone(), &relay_key, &desktop_key)?;

    if let Some(default) = config {
        if default.address != address {
            eprintln!(
                "Note: the default relay stays {}; this invite uses {address}.",
                default.address
            );
        }
    } else {
        save_config(
            &dir,
            &RelayConfig::new(&address, None).map_err(invalid_input)?,
        )?;
        eprintln!("Saved default relay {address}.");
    }
    if reused {
        eprintln!(
            "Reusing the existing desktop key {}.",
            desktop_key_file.display()
        );
    } else {
        eprintln!("Created desktop key {}.", desktop_key_file.display());
    }
    if !args.no_profile {
        save_invite_profile(
            &args.id,
            &target,
            &relay_key_file,
            &desktop_key_file,
            args.view_only,
        )?;
    }
    eprintln!(
        "\nInvite for {} via {address}. It contains secret keys: send it only over a trusted channel.\n\
         On the new machine run 'jwm-remote enroll' and paste this line:\n",
        args.id
    );
    println!("{}", invite.encode().as_str());
    eprintln!(
        "\nThen on the new machine:\n  jwm-remote host --relay {id} --allow-input\n  jwm-remote autostart install --allow-input   # optional: share in every session\n\
         Here: jwm-remote connect --relay {id} --grab-input, or pick it in 'jwm-remote pick'.",
        id = args.id
    );
    Ok(())
}

fn save_invite_profile(
    id: &str,
    target: &RelayTarget,
    relay_key_file: &Path,
    desktop_key_file: &Path,
    view_only: bool,
) -> RemoteResult<()> {
    let mut arguments: Vec<OsString> = vec![
        "jwm-remote".into(),
        "connect".into(),
        "--relay".into(),
        target.as_str().into(),
        "--relay-key-file".into(),
        relay_key_file.into(),
        "--key-file".into(),
        desktop_key_file.into(),
    ];
    arguments.push(
        if view_only {
            "--view-only"
        } else {
            "--grab-input"
        }
        .into(),
    );
    let profile = validated_profile(profile_from_command(
        Cli::try_parse_from(arguments)?.command,
    )?)?;
    let store = Store::init(&profile_directory(None)?)?;
    match store.load(id) {
        Ok(existing) if existing == profile => eprintln!("Picker profile {id} is up to date."),
        Ok(_) => eprintln!(
            "Picker profile {id} already exists with other settings; left unchanged. Remove it with 'jwm-remote profile remove {id}' and run invite again to refresh it."
        ),
        Err(_) => {
            store.save(id, &profile, false)?;
            eprintln!("Saved picker profile {id}.");
        }
    }
    Ok(())
}

pub(super) fn run_enroll(args: EnrollArgs) -> RemoteResult<()> {
    let line = read_token()?;
    let invite: Invite = line.parse().map_err(invalid_input)?;
    let id = invite.target.id().to_owned();
    let address = invite.target.address().to_owned();
    let dir = current_remote_dir()?;
    ensure_private_dir(&dir)?;

    let existing = load_config(&dir)?;
    let wanted = RelayConfig {
        address: address.clone(),
        id: Some(id.clone()),
    };
    if let Some(existing) = &existing {
        let conflict = existing.address != wanted.address
            || existing.id.as_ref().is_some_and(|old| *old != id);
        if conflict && !args.force {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "this machine is already set up for {}{}; pass --force to switch to {id}@{address}",
                    existing.id.as_deref().map(|id| format!("{id}@")).unwrap_or_default(),
                    existing.address
                ),
            )
            .into());
        }
    }
    // Check every key before writing anything, so a refusal changes nothing.
    let relay_path = relay_key_path(&dir);
    let desktop_path = desktop_key_path(&dir);
    if !args.force {
        for (path, key) in [
            (&relay_path, &invite.relay_key),
            (&desktop_path, &invite.desktop_key),
        ] {
            if path.exists() && load_key_file(path)?.as_slice() != key.as_slice() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} already holds a different key; pass --force to replace it",
                        path.display()
                    ),
                )
                .into());
            }
        }
    }
    for (label, path, key) in [
        ("relay key", &relay_path, &invite.relay_key),
        ("desktop key", &desktop_path, &invite.desktop_key),
    ] {
        let action = match install_key(path, key, args.force)? {
            KeyInstall::Created => "installed",
            KeyInstall::Unchanged => "already present",
            KeyInstall::Replaced => "replaced",
        };
        eprintln!("{label} {action}: {}", path.display());
    }
    if existing.as_ref() != Some(&wanted) {
        save_config(&dir, &wanted)?;
    }
    eprintln!("Default relay {address}, this host's ID {id}.");
    match relay::probe(&invite.target, &relay_path) {
        Ok(ProbeStatus::Free) => eprintln!("Relay check: authenticated, ID {id} is free."),
        Ok(ProbeStatus::HostOnline) => {
            eprintln!("Relay check: authenticated; warning: a host is already online as {id}.")
        }
        Err(error) => eprintln!(
            "Relay check failed: {error}\n  Keys are saved; check the relay address, port 48221 and firewalls, then run 'jwm-remote doctor --relay'."
        ),
    }
    eprintln!(
        "\nShare this desktop now:\n  jwm-remote host --relay {id} --allow-input\nOr in every graphical session:\n  jwm-remote autostart install --allow-input"
    );
    Ok(())
}

/// One token line from stdin; hidden while typing on a terminal.
fn read_token() -> io::Result<Zeroizing<String>> {
    let line = read_secret_line("Paste the jwmr1- invite line: ")?;
    if line.trim().is_empty() {
        return Err(invalid_input("no invite was given on standard input"));
    }
    Ok(line)
}

/// Keep credentials out of argv and fail closed if terminal echo cannot be disabled.
pub(super) fn read_secret_line(prompt: &str) -> io::Result<Zeroizing<String>> {
    let stdin = io::stdin();
    let echo = if stdin.is_terminal() {
        let guard =
            EchoGuard::disable().ok_or_else(|| io::Error::other("cannot hide terminal input"))?;
        eprint!("{prompt}");
        Some(guard)
    } else {
        None
    };
    let mut line = Zeroizing::new(String::with_capacity(MAX_TOKEN_LINE + 2));
    stdin
        .lock()
        .take((MAX_TOKEN_LINE + 2) as u64)
        .read_line(&mut line)?;
    if echo.is_some() {
        eprintln!();
    }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    if line.len() > MAX_TOKEN_LINE {
        return Err(invalid_input("secret input exceeds 1024 bytes"));
    }
    Ok(line)
}

use std::io::Read as _;

struct EchoGuard(libc::termios);

impl EchoGuard {
    fn disable() -> Option<Self> {
        // SAFETY: tcgetattr/tcsetattr only read and write the termios value.
        unsafe {
            let mut original = std::mem::zeroed::<libc::termios>();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                return None;
            }
            let mut hidden = original;
            hidden.c_lflag &= !libc::ECHO;
            hidden.c_lflag |= libc::ECHONL;
            (libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &hidden) == 0)
                .then_some(Self(original))
        }
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        // SAFETY: restores the attributes read in `disable`.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0);
        }
    }
}

pub(super) fn run_autostart(action: AutostartAction) -> RemoteResult<()> {
    let unit = unit_path()?;
    match action {
        AutostartAction::Install {
            replace,
            no_enable,
            host_args,
        } => {
            let host_args = autostart_host_args(host_args, current_remote_dir)?;
            if unit.exists() && !replace {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists; pass --replace to rewrite it", unit.display()),
                )
                .into());
            }
            let executable = std::env::current_exe()?;
            let text = unit_text(&executable, &host_args);
            if let Some(parent) = unit.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&unit, text)?;
            eprintln!("Wrote {}", unit.display());
            eprintln!(
                "  ExecStart: {} host {}",
                executable.display(),
                host_args.join(" ")
            );
            if no_enable {
                eprintln!(
                    "Enable later: systemctl --user daemon-reload && systemctl --user enable --now {UNIT_NAME}"
                );
                return Ok(());
            }
            systemctl(&["daemon-reload"])?;
            systemctl(&["enable", "--now", UNIT_NAME])?;
            eprintln!("Enabled and started {UNIT_NAME}. Logs: journalctl --user -u {UNIT_NAME} -f");
            if !systemctl_quiet(&["is-active", "--quiet", "graphical-session.target"]) {
                eprintln!(
                    "Note: graphical-session.target is not active in this session, so the service will not start by itself at the next login.\n  Start it after logging in with: systemctl --user start {UNIT_NAME}"
                );
            }
            Ok(())
        }
        AutostartAction::Remove => {
            if !unit.exists() {
                eprintln!("{} is not installed.", unit.display());
                return Ok(());
            }
            let _ = systemctl(&["disable", "--now", UNIT_NAME]);
            std::fs::remove_file(&unit)?;
            let _ = systemctl(&["daemon-reload"]);
            eprintln!("Removed {}", unit.display());
            Ok(())
        }
        AutostartAction::Status => {
            println!("{}", autostart_state(&unit));
            if unit.exists() {
                print!("{}", std::fs::read_to_string(&unit)?);
            }
            Ok(())
        }
    }
}

fn autostart_state(unit: &Path) -> String {
    if !unit.exists() {
        return format!("not installed ({})", unit.display());
    }
    let query = |verb: &str| {
        Process::new("systemctl")
            .args(["--user", verb, UNIT_NAME])
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|state| !state.is_empty())
            .unwrap_or_else(|| "unknown".into())
    };
    format!(
        "{} ({}, {})",
        unit.display(),
        query("is-enabled"),
        query("is-active")
    )
}

/// Validate `host` options for a service and make them self-contained.
fn autostart_host_args(
    mut args: Vec<String>,
    dir: impl Fn() -> io::Result<PathBuf>,
) -> RemoteResult<Vec<String>> {
    if !args
        .iter()
        .any(|arg| arg == "--relay" || arg.starts_with("--relay="))
    {
        let dir = dir()?;
        let id = load_config(&dir)?
            .and_then(|config| config.id)
            .ok_or_else(|| {
                invalid_input(
                    "no host ID in relay.toml; run 'jwm-remote enroll' first or pass --relay ID",
                )
            })?;
        args.splice(0..0, ["--relay".to_owned(), id]);
    }
    if !args
        .iter()
        .any(|arg| arg == "--display" || arg.starts_with("--display="))
    {
        args.extend(["--display".to_owned(), "auto".to_owned()]);
    }
    let parsed = Cli::try_parse_from(
        ["jwm-remote", "host"]
            .into_iter()
            .map(str::to_owned)
            .chain(args.iter().cloned()),
    )?;
    let Command::Host {
        relay,
        key_file,
        once,
        ..
    } = &parsed.command
    else {
        unreachable!("parsed as host");
    };
    if relay.relay.is_none() {
        return Err(invalid_input("autostart only shares through a relay; pass --relay ID").into());
    }
    if *once {
        return Err(
            invalid_input("--once would stop sharing after the first session; omit it").into(),
        );
    }
    for path in [relay.relay_key_file.as_ref(), key_file.as_ref()]
        .into_iter()
        .flatten()
    {
        if !path.is_absolute() {
            return Err(invalid_input(format!(
                "key paths in a service must be absolute: {}",
                path.display()
            ))
            .into());
        }
    }
    Ok(args)
}

fn unit_path() -> io::Result<PathBuf> {
    // jwm/remote -> jwm -> config root
    let dir = current_remote_dir()?;
    let root = dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| invalid_input("cannot locate the configuration directory"))?;
    Ok(root.join("systemd/user").join(UNIT_NAME))
}

/// Quote one word for a systemd ExecStart line.
fn systemd_quote(word: &str) -> String {
    let mut quoted = String::with_capacity(word.len() + 2);
    quoted.push('"');
    for character in word.chars() {
        match character {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '$' => quoted.push_str("$$"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

fn unit_text(executable: &Path, host_args: &[String]) -> String {
    let command = std::iter::once(executable.to_string_lossy().into_owned())
        .chain(std::iter::once("host".to_owned()))
        .chain(host_args.iter().cloned())
        .map(|word| systemd_quote(&word))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "# Written by 'jwm-remote autostart install'. Remove with 'jwm-remote autostart remove'.\n\
         [Unit]\n\
         Description=JWM remote desktop sharing through a relay\n\
         Documentation=https://github.com/beamiter/jwm/blob/master/docs/remote-control.md\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target\n\
         StartLimitIntervalSec=300\n\
         StartLimitBurst=10\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={command}\n\
         Restart=on-failure\n\
         RestartSec=10\n\
         UMask=0077\n\
         NoNewPrivileges=true\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n"
    )
}

fn systemctl(args: &[&str]) -> io::Result<()> {
    let status = Process::new("systemctl")
        .arg("--user")
        .args(args)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "systemctl --user {} failed ({status})",
            args.join(" ")
        )))
    }
}

fn systemctl_quiet(args: &[&str]) -> bool {
    Process::new("systemctl")
        .arg("--user")
        .args(args)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// `doctor --relay`: offline checks first, then one authenticated probe.
pub(super) fn run_relay_doctor(
    route: Option<RelayRoute>,
    relay_key_file: Option<PathBuf>,
    desktop_key_file: Option<PathBuf>,
) -> RemoteResult<()> {
    let dir = current_remote_dir()?;
    println!("Relay setup: {}", dir.display());
    let config = match load_config(&dir) {
        Ok(config) => config,
        Err(error) => {
            println!("  relay.toml: ERROR {error}");
            None
        }
    };
    match &config {
        Some(config) => println!(
            "  default relay: {}{}",
            config.address,
            config
                .id
                .as_deref()
                .map(|id| format!(" (this host's ID: {id})"))
                .unwrap_or_default()
        ),
        None => println!("  default relay: not set (enroll or invite --relay writes it)"),
    }
    let (target, role, id_given) = match route {
        Some(route) => {
            let role = if config.as_ref().and_then(|c| c.id.as_deref()) == Some(route.id()) {
                Role::Host
            } else {
                Role::Viewer
            };
            (route.resolve(|| Ok(dir.clone()))?, role, true)
        }
        None => match &config {
            Some(RelayConfig { id: Some(id), .. }) => (
                config.as_ref().unwrap().target(id).map_err(invalid_input)?,
                Role::Host,
                true,
            ),
            Some(config) => {
                // Credentials only: a random ID nobody uses.
                let id = format!("doctor-{:08x}", rand::random::<u32>());
                (
                    config.target(&id).map_err(invalid_input)?,
                    Role::Viewer,
                    false,
                )
            }
            None => {
                return Err(
                    invalid_input("no default relay; use doctor --relay ID@HOST[:PORT]").into(),
                );
            }
        },
    };
    let relay_key_file = relay_key_file.unwrap_or_else(|| relay_key_path(&dir));
    let mut healthy = report_key("relay key", &relay_key_file);
    if id_given {
        let desktop = desktop_key_file.or_else(|| default_desktop_key(&dir, role, target.id()));
        match desktop {
            Some(path) => {
                let label = match role {
                    Role::Host => "desktop key (sharing)",
                    Role::Viewer => "desktop key (connecting)",
                };
                healthy &= report_key(label, &path);
            }
            None => println!(
                "  desktop key: none for {} (expected {} or {})",
                target.id(),
                jwm::remote::relay_setup::peer_key_path(&dir, target.id()).display(),
                desktop_key_path(&dir).display()
            ),
        }
        println!("  route: {target}");
    }
    let started = Instant::now();
    match tcp_check(target.address()) {
        Ok(()) => println!(
            "  TCP {}: ok ({} ms)",
            target.address(),
            started.elapsed().as_millis()
        ),
        Err(error) => {
            println!(
                "  TCP {}: FAILED {error}\n    Check the address, that jwm-remote-relay runs on the server, the cloud security group and the server firewall for TCP {}.",
                target.address(),
                target.address().rsplit(':').next().unwrap_or("48221")
            );
            return Err(io::Error::other("relay is not reachable").into());
        }
    }
    if !healthy {
        return Err(io::Error::other("fix the key problems above").into());
    }
    match relay::probe(&target, &relay_key_file) {
        Ok(status) => {
            println!("  relay authentication: ok");
            if id_given {
                match status {
                    ProbeStatus::HostOnline => println!("  ID {}: host online", target.id()),
                    ProbeStatus::Free => println!(
                        "  ID {}: no host registered (start 'jwm-remote host --relay {}' on that machine)",
                        target.id(),
                        target.id()
                    ),
                }
            }
        }
        Err(error) => {
            println!("  relay authentication: FAILED {error}");
            return Err(io::Error::other("relay check failed").into());
        }
    }
    if matches!(role, Role::Host) {
        println!(
            "  autostart: {}",
            unit_path().map_or_else(|e| e.to_string(), |unit| autostart_state(&unit))
        );
    }
    Ok(())
}

fn report_key(label: &str, path: &Path) -> bool {
    match load_key_file(path) {
        Ok(_) => {
            println!("  {label}: ok {}", path.display());
            true
        }
        Err(error) => {
            println!("  {label}: ERROR {} ({error})", path.display());
            false
        }
    }
}

fn tcp_check(address: &str) -> io::Result<()> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "address did not resolve");
    for socket in address.to_socket_addrs()? {
        match TcpStream::connect_timeout(&socket, Duration::from_secs(5)) {
            Ok(_) => return Ok(()),
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn absolute(path: PathBuf) -> io::Result<PathBuf> {
    std::path::absolute(path)
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_arguments_are_relay_only_and_self_contained() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let lookup = || Ok(path.clone());
        let owned = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert!(autostart_host_args(owned(&["--allow-input"]), lookup).is_err());
        save_config(
            dir.path(),
            &RelayConfig::new("203.0.113.10", Some("desk".into())).unwrap(),
        )
        .unwrap();
        assert_eq!(
            autostart_host_args(owned(&["--allow-input"]), lookup).unwrap(),
            owned(&["--relay", "desk", "--allow-input", "--display", "auto"])
        );
        assert_eq!(
            autostart_host_args(owned(&["--relay", "x@h", "--display", ":1"]), lookup).unwrap(),
            owned(&["--relay", "x@h", "--display", ":1"])
        );
        assert!(autostart_host_args(owned(&["--relay", "x", "--once"]), lookup).is_err());
        assert!(
            autostart_host_args(owned(&["--relay", "x", "--key-file", "rel.key"]), lookup).is_err()
        );
        assert!(autostart_host_args(owned(&["--relay", "x", "--allow-lan"]), lookup).is_err());
    }

    #[test]
    fn unit_quotes_arguments_for_systemd() {
        assert_eq!(systemd_quote(r#"a b"$%\"#), r#""a b\"$$%%\\""#);
        let text = unit_text(
            Path::new("/opt/jwm remote"),
            &["--relay".into(), "desk".into()],
        );
        assert!(text.contains(r#"ExecStart="/opt/jwm remote" "host" "--relay" "desk""#));
        assert!(text.contains("WantedBy=graphical-session.target"));
    }

    #[test]
    fn invite_and_bare_relay_ids_parse() {
        let parsed =
            Cli::try_parse_from(["jwm-remote", "invite", "office-pc", "--relay", "h"]).unwrap();
        assert!(matches!(parsed.command, Command::Invite(_)));
        assert!(Cli::try_parse_from(["jwm-remote", "invite", "bad id"]).is_ok());
        let host = Cli::try_parse_from(["jwm-remote", "host", "--relay", "office-pc"]).unwrap();
        let Command::Host { relay, .. } = host.command else {
            unreachable!()
        };
        assert_eq!(relay.relay, Some(RelayRoute::Id("office-pc".into())));
        assert!(Cli::try_parse_from(["jwm-remote", "doctor", "--relay"]).is_ok());
        assert!(Cli::try_parse_from(["jwm-remote", "doctor", "--relay", "a@h"]).is_ok());
        assert!(
            Cli::try_parse_from(["jwm-remote", "autostart", "install", "--", "--allow-input"])
                .is_ok()
        );
    }
}
