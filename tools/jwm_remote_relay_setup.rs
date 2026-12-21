//! Relay onboarding: invite, enroll, autostart and `doctor --relay`.
//!
//! Transfer the encrypted invitation privately and convey its passphrase separately.
//!
//! ```text
//! controller$ jwm-remote invite office-pc --output office.jwminvite
//! new host$   jwm-remote enroll --file office.jwminvite
//! new host$   jwm-remote host --relay office-pc --once
//! ```

use super::{Cli, Command, profile_directory, profile_from_command, validated_profile};
use clap::{Args, Parser, Subcommand};
use jwm::remote::RemoteResult;
use jwm::remote::key::load_key_file;
use jwm::remote::profiles::{Profile, Store, validate_name};
use jwm::remote::relay::{self, HostStatus, RelayTarget};
use jwm::remote::relay_setup::{
    CONFIG_FILE, Invite, KeyInstall, RelayConfig, RelayRoute, Role, create_config,
    current_remote_dir, default_desktop_key, desktop_key_path, ensure_private_dir,
    host_key_for_invite, install_key, load_config, peer_key_path, relay_key_path, save_config,
    validate_id,
};
use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(super) const INVITE_HELP: &str = "\
Run on the controller. Use the same relay key as the relay server.
  jwm-remote invite office-pc --relay relay.example.org --output office.jwminvite

Transfer the reusable encrypted file privately. Send the passphrase separately.
It does not expire. Without --output the command prints a secret jwmr1-
line for direct transfer. Never put it in a command, screenshot or log.

The invitation includes the relay key and one desktop key. Reusing an ID
reuses that desktop key. Give each new desktop a unique ID. Removing a local
profile does not revoke keys already given to another computer.";

pub(super) const ENROLL_HELP: &str = "\
On the new desktop run 'jwm-remote enroll --file office.jwminvite' and enter
its passphrase. Without --file, paste a secret jwmr1- line when prompted.
Input is hidden in a terminal. You can also pipe one line on stdin.

This saves private relay.key, desktop.key and relay.toml files. It does not
start sharing. Only enroll invitations from a controller you trust.
  jwm-remote host --relay ID --once                # one view-only session
  jwm-remote host --relay ID --once --allow-input  # allow keyboard and mouse";

#[path = "jwm_remote_displays.rs"]
pub(crate) mod displays;

#[path = "jwm_remote_onboarding.rs"]
mod onboarding;
pub(super) use onboarding::{join_clipboard, onboarding_dialog, quick_invite};

const UNIT_NAME: &str = "jwm-remote-host.service";
const MAX_TOKEN_LINE: usize = 1024;

/// A dialog can return before the system resolver does. Count the worker
/// until it actually exits, including cancelled checks and backup receipts.
pub(super) fn spawn_setup_check(
    work: impl FnOnce() + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let mut active = ACTIVE.load(Ordering::Relaxed);
    loop {
        if active >= 2 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Previous relay checks are still finishing. Try again shortly.",
            ));
        }
        match ACTIVE.compare_exchange_weak(active, active + 1, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => break,
            Err(current) => active = current,
        }
    }
    let slot = Slot;
    std::thread::Builder::new()
        .name("relay-setup-check".into())
        .spawn(move || {
            let _slot = slot;
            work();
        })
}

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
    /// Save a passphrase-protected invitation. Never overwrites an existing file.
    #[arg(long, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Print a single-use two-minute code via this computer's idle automatic phone route.
    /// Keep the command open until the trusted desktop runs enroll.
    #[arg(long, conflicts_with = "output")]
    quick: bool,
    /// Local picker name (default: ID with dots replaced by dashes).
    #[arg(long, conflicts_with = "no_profile", value_name = "NAME")]
    name: Option<String>,
    /// Do not save a picker profile for the new host.
    #[arg(long)]
    no_profile: bool,
    /// Request view-only in a new local profile. The desktop grants permissions.
    #[arg(long, conflicts_with = "no_profile")]
    view_only: bool,
}

#[derive(Debug, Args)]
pub(super) struct EnrollArgs {
    /// Open an encrypted .jwminvite file instead of reading a secret invite line.
    #[arg(long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// Save the configuration without contacting the relay.
    #[arg(long)]
    offline: bool,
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
    let dir = current_remote_dir()?;
    let directory = profile_directory(None)?;
    let plan = InvitePlan::prepare(&args, &dir)?;
    if args.quick {
        let mut offer = crate::phone::join::Offer::open(plan.target.id())?;
        let invite = plan.issue(&dir, &directory, None, false)?;
        eprintln!(
            "Single-use desktop invitation for {}. Send privately. Keep open for up to 2 minutes.",
            plan.target.as_str()
        );
        println!("{}", offer.code.as_str());
        std::io::Write::flush(&mut io::stdout())?;
        loop {
            if let Some(result) = offer.poll(&invite) {
                result?;
                eprintln!("Invitation claimed. Check enrollment on the new desktop.");
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let invite = match &args.output {
        Some(file) => {
            ensure_new_file(file)?;
            let password = crate::backup::new_password()?;
            let invite = plan.issue(&dir, &directory, Some((file, &password)), false)?;
            eprintln!("Encrypted invite saved to {}", file.display());
            eprintln!(
                "Transfer privately. Send the passphrase separately. The file is reusable and does not expire."
            );
            eprintln!("On the new desktop run 'jwm-remote enroll --file FILE'.");
            invite
        }
        None => {
            let invite = plan.issue(&dir, &directory, None, false)?;
            eprintln!(
                "Secret invite for {}. Paste it into 'jwm-remote enroll' over a trusted channel.",
                invite.target.as_str()
            );
            println!("{}", invite.encode().as_str());
            invite
        }
    };
    if let Some(name) = plan.name {
        eprintln!(
            "In Remote Control, choose {name} to connect to {} once it is shared.",
            invite.target.id()
        );
    }
    Ok(())
}

fn ensure_new_file(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists. Choose a new file.", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

struct InvitePlan {
    target: RelayTarget,
    relay_key_file: PathBuf,
    relay_key: Zeroizing<Vec<u8>>,
    name: Option<String>,
    view_only: bool,
}

impl InvitePlan {
    fn prepare(args: &InviteArgs, dir: &Path) -> RemoteResult<Self> {
        validate_id(&args.id).map_err(invalid_input)?;
        let config = load_config(dir)?;
        let address = match (&args.relay, &config) {
            (Some(address), _) => {
                RelayConfig::new(address, None)
                    .map_err(invalid_input)?
                    .address
            }
            (None, Some(config)) => config.address.clone(),
            (None, None) if args.quick => crate::phone::join::default_relay()?,
            (None, None) => {
                return Err(invalid_input(format!(
                    "no default relay in {}. Pass --relay HOST[:PORT] once",
                    dir.join(CONFIG_FILE).display()
                ))
                .into());
            }
        };
        if config
            .as_ref()
            .is_some_and(|c| c.address == address && c.id.as_ref() == Some(&args.id))
        {
            return Err(invalid_input(
                "This computer already uses that relay ID. Choose another ID for the new desktop.",
            )
            .into());
        }
        let target =
            RelayTarget::try_from(format!("{}@{address}", args.id)).map_err(invalid_input)?;
        let relay_key_file = absolute(
            args.relay_key_file
                .clone()
                .unwrap_or_else(|| relay_key_path(dir)),
        )?;
        let name = (!args.no_profile).then(|| {
            args.name
                .clone()
                .unwrap_or_else(|| args.id.replace('.', "-"))
        });
        if let Some(name) = &name {
            validate_name(name)?;
        }
        let relay_key = Zeroizing::new(load_key_file(&relay_key_file).map_err(|error| {
            invalid_input(format!(
                "Cannot load {}. Use the private relay key from your relay administrator. {error}",
                relay_key_file.display()
            ))
        })?);
        Ok(Self {
            target,
            relay_key_file,
            relay_key,
            name,
            view_only: args.view_only,
        })
    }

    /// Keep a controller's display, input and clipboard choices on reissue.
    /// A matching name alone never authorizes switching to a different route.
    fn profile(
        &self,
        dir: &Path,
        directory: &Path,
        access_path: &Path,
    ) -> RemoteResult<Option<(Store, Profile)>> {
        let Some(name) = &self.name else {
            return Ok(None);
        };
        let profile = invite_profile(
            &self.target,
            access_path,
            &peer_key_path(dir, self.target.id()),
            self.view_only,
        )?;
        let store = Store::init(directory)?;
        match store.load(name) {
            Ok(existing) if existing.same_relay_identity(&profile) => {
                if existing.viewer != profile.viewer {
                    eprintln!("Keeping the existing permissions and viewer settings for {name}.");
                }
                Ok(None)
            }
            Ok(_) => Err(io::Error::new(io::ErrorKind::AlreadyExists, format!(
                "Connection {name} already points elsewhere. Choose another name with --name or in Remote Control."
            )).into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some((store, profile))),
            Err(error) => Err(error.into()),
        }
    }

    fn issue(
        &self,
        dir: &Path,
        directory: &Path,
        file: Option<(&Path, &str)>,
        import_relay_key: bool,
    ) -> RemoteResult<Invite> {
        // The Downloads file may have changed while the user verified the
        // relay and chose a passphrase. Never package a different key.
        if Zeroizing::new(load_key_file(&self.relay_key_file)?) != self.relay_key {
            return Err(invalid_input("The relay key changed. Start the invitation again.").into());
        }
        ensure_private_dir(dir)?;
        let current = load_config(dir)?;
        let config = RelayConfig::new(self.target.address(), None).map_err(invalid_input)?;
        let access_path = if import_relay_key {
            relay_key_path(dir)
        } else {
            self.relay_key_file.clone()
        };
        let profile = self.profile(dir, directory, &access_path)?;
        let (desktop_path, desktop_key, reused) = host_key_for_invite(dir, self.target.id())?;
        let mut installed = false;
        let mut saved = None;
        let mut created_default = false;
        let result = (|| -> RemoteResult<Invite> {
            let invite = Invite::new(self.target.clone(), &self.relay_key, &desktop_key)?;
            if import_relay_key {
                installed =
                    install_key(&access_path, &self.relay_key, false)? == KeyInstall::Created;
            }
            if let (Some((store, profile)), Some(name)) = (&profile, &self.name) {
                store.save(name, profile, false)?;
                saved = Some((store, name));
            }
            if current.is_none() {
                create_config(dir, &config)?;
                created_default = true;
            }
            if let Some((path, password)) = file {
                invite.write(path, password)?;
            }
            Ok(invite)
        })();
        if result.is_err() {
            if created_default {
                let _ = std::fs::remove_file(dir.join(CONFIG_FILE));
            }
            if let Some((store, name)) = saved {
                let _ = store.remove(name);
            }
            if installed {
                let _ = std::fs::remove_file(access_path);
            }
            if !reused {
                let _ = std::fs::remove_file(desktop_path);
            }
        } else if reused {
            eprintln!("Reusing the existing desktop key for {}.", self.target.id());
        }
        result
    }
}

fn invite_profile(
    target: &RelayTarget,
    relay_key_file: &Path,
    desktop_key_file: &Path,
    view_only: bool,
) -> RemoteResult<Profile> {
    let arguments: Vec<OsString> = vec![
        "jwm-remote".into(),
        "connect".into(),
        "--relay".into(),
        target.as_str().into(),
        "--relay-key-file".into(),
        relay_key_file.into(),
        "--key-file".into(),
        desktop_key_file.into(),
        if view_only {
            "--view-only"
        } else {
            "--grab-input"
        }
        .into(),
    ];
    validated_profile(profile_from_command(
        Cli::try_parse_from(arguments)?.command,
    )?)
}

pub(super) fn run_enroll(args: EnrollArgs) -> RemoteResult<()> {
    let invite = match &args.file {
        Some(path) => Invite::read(path, &read_secret_line("Invite passphrase: ")?)?,
        None => {
            let token = read_token()?;
            if token.starts_with(crate::phone::join::PREFIX) {
                if args.offline {
                    return Err("A quick invitation requires an online connection.".into());
                }
                crate::phone::join::Ticket::parse(&token)?.redeem()?
            } else {
                token.parse::<Invite>().map_err(invalid_input)?
            }
        }
    };
    let dir = current_remote_dir()?;
    enroll(&dir, &invite, args.force)?;
    let id = invite.target.id();
    eprintln!(
        "Default relay {}, this host's ID {id}.",
        invite.target.address()
    );
    if !args.offline {
        match relay::probe_status(&invite.target, &relay_key_path(&dir)) {
            Ok(HostStatus::Free) => eprintln!("Relay check: authenticated, ID {id} is free."),
            Ok(_) => eprintln!(
                "Relay check: authenticated. A host is already online as {id}. Stop that host before sharing."
            ),
            Err(error) => eprintln!(
                "Relay check failed: {error}\nKeys are saved. Check the relay address, port and firewalls, then run 'jwm-remote doctor --relay'."
            ),
        }
    }
    eprintln!(
        "To share one view-only session, run 'jwm-remote host --relay {id} --once'. Add --allow-input for control."
    );
    Ok(())
}

fn enroll(dir: &Path, invite: &Invite, force: bool) -> RemoteResult<()> {
    let id = invite.target.id();
    let address = invite.target.address();
    ensure_private_dir(dir)?;
    let existing = load_config(dir)?;
    let wanted = RelayConfig::new(address, Some(id.to_owned())).map_err(invalid_input)?;
    if let Some(existing) = &existing
        && !force
        && (existing.address != wanted.address
            || existing.id.as_deref().is_some_and(|old| old != id))
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "This computer is set up for {}{}. Nothing was replaced. Use 'enroll --force' only to switch to {id}@{address}.",
                existing.id.as_deref().map(|id| format!("{id}@")).unwrap_or_default(),
                existing.address
            ),
        ).into());
    }
    let keys = [
        (relay_key_path(dir), &invite.relay_key),
        (desktop_key_path(dir), &invite.desktop_key),
    ];
    // Preflight both paths, including dangling links, before installing either key.
    let mut previous = Vec::new();
    for (path, key) in &keys {
        let saved = match std::fs::symlink_metadata(path) {
            Ok(_) => Some(Zeroizing::new(load_key_file(path)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if !force && saved.as_ref().is_some_and(|prior| prior != *key) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!(
                "{} already holds a different key. Nothing was replaced. Use 'enroll --force' only to replace it.",
                path.display()
            )).into());
        }
        previous.push(saved);
    }
    let mut changed = Vec::new();
    let result = (|| -> RemoteResult<()> {
        for (index, (path, key)) in keys.iter().enumerate() {
            if install_key(path, key, force)? != KeyInstall::Unchanged {
                changed.push(index);
            }
        }
        if existing.is_none() {
            create_config(dir, &wanted)?;
        } else if existing.as_ref() != Some(&wanted) {
            save_config(dir, &wanted)?;
        }
        Ok(())
    })();
    if result.is_err() {
        for index in changed {
            let path = &keys[index].0;
            match &previous[index] {
                Some(key) => {
                    let _ = install_key(path, key, true);
                }
                None => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
    result
}

/// One token line from stdin; hidden while typing on a terminal.
fn read_token() -> io::Result<Zeroizing<String>> {
    let line = read_secret_line("Paste the JWM invitation: ")?;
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
            let executable = crate::child::installed_executable()?;
            if executable
                .to_str()
                .is_none_or(|s| s.chars().any(char::is_control))
            {
                return Err(invalid_input("The helper path must be a single UTF-8 line.").into());
            }
            let text = unit_text(&executable, &host_args);
            write_unit(&unit, &text, replace)?;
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
            if let Err(error) = systemctl(&["daemon-reload"]) {
                if !replace {
                    let _ = std::fs::remove_file(&unit);
                }
                return Err(error.into());
            }
            if let Err(error) = systemctl(&["enable", "--now", UNIT_NAME]) {
                if !replace {
                    systemctl(&["disable", "--now", UNIT_NAME]).map_err(|rollback| {
                        io::Error::other(format!("{error}. Could not confirm that sharing stopped ({rollback}). Check 'jwm-remote autostart status'."))
                    })?;
                    std::fs::remove_file(&unit)?;
                    systemctl(&["daemon-reload"])?;
                }
                return Err(error.into());
            }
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
            systemctl(&["disable", "--now", UNIT_NAME])?;
            std::fs::remove_file(&unit)?;
            systemctl(&["daemon-reload"])?;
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

pub(super) fn write_unit(unit: &Path, text: &str, replace: bool) -> io::Result<()> {
    use std::io::Write;
    let parent = unit
        .parent()
        .ok_or_else(|| invalid_input("Missing service directory."))?;
    std::fs::create_dir_all(parent)?;
    if let Ok(metadata) = unit.symlink_metadata() {
        if !metadata.is_file() {
            return Err(invalid_input("The service path must be a regular file."));
        }
        if !replace {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists. Pass --replace to rewrite it.", unit.display()),
            ));
        }
    }
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(text.as_bytes())?;
    temporary.as_file().sync_all()?;
    if replace {
        temporary.persist(unit)
    } else {
        temporary.persist_noclobber(unit)
    }
    .map_err(|error| error.error)?;
    Ok(())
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
    if args.iter().any(|arg| arg.chars().any(char::is_control)) {
        return Err(invalid_input("Service arguments cannot contain control characters.").into());
    }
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

pub(super) fn unit_path() -> io::Result<PathBuf> {
    // jwm/remote -> jwm -> config root
    let dir = current_remote_dir()?;
    let root = dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| invalid_input("cannot locate the configuration directory"))?;
    Ok(root.join("systemd/user").join(UNIT_NAME))
}

/// Quote one word for a systemd ExecStart line.
pub(super) fn systemd_quote(word: &str) -> String {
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

pub(super) fn systemctl(args: &[&str]) -> io::Result<()> {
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
    let access = report_key("relay key", &relay_key_file);
    let mut healthy = access.is_some();
    if id_given {
        let desktop = desktop_key_file.or_else(|| default_desktop_key(&dir, role, target.id()));
        match desktop {
            Some(path) => {
                let label = match role {
                    Role::Host => "desktop key (sharing)",
                    Role::Viewer => "desktop key (connecting)",
                };
                let key = report_key(label, &path);
                healthy &= key.is_some();
                if key.is_some() && key == access {
                    println!("  ERROR: the relay and desktop keys must be different");
                    healthy = false;
                }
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
    match relay::probe_status(&target, &relay_key_file) {
        Ok(status) => {
            println!("  relay authentication: ok");
            if id_given {
                match status {
                    HostStatus::HostOnline => println!("  ID {}: host online", target.id()),
                    HostStatus::Waiting => {
                        println!("  ID {}: host online (waiting for a viewer)", target.id())
                    }
                    HostStatus::Busy => println!(
                        "  ID {}: host online (busy, session in progress)",
                        target.id()
                    ),
                    HostStatus::Free => println!(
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

fn report_key(label: &str, path: &Path) -> Option<Zeroizing<Vec<u8>>> {
    match load_key_file(path) {
        Ok(key) => {
            println!("  {label}: ok {}", path.display());
            Some(Zeroizing::new(key))
        }
        Err(error) => {
            println!("  {label}: ERROR {} ({error})", path.display());
            None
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
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn example_invite() -> Invite {
        let target = "desk.a@127.0.0.1:48221".parse().unwrap();
        Invite::new(target, &[8; 32], &[2; 32]).unwrap()
    }

    #[test]
    fn unfinished_checks_are_bounded_and_release_their_slots() {
        let mut jobs = Vec::new();
        for _ in 0..2 {
            let (send, receive) = std::sync::mpsc::channel::<()>();
            let job = spawn_setup_check(move || {
                let _ = receive.recv();
            })
            .unwrap();
            jobs.push((send, job));
        }
        assert_eq!(
            spawn_setup_check(|| {}).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        for (send, job) in jobs {
            drop(send);
            job.join().unwrap();
        }
        spawn_setup_check(|| {}).unwrap().join().unwrap();
    }

    #[test]
    fn enrollment_rejects_a_collision_or_link_before_touching_either_key() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("remote");
        ensure_private_dir(&dir).unwrap();
        let key = desktop_key_path(&dir);
        let missing = tmp.path().join("missing");
        symlink(&missing, &key).unwrap();
        for force in [false, true] {
            assert!(enroll(&dir, &example_invite(), force).is_err());
            assert!(!relay_key_path(&dir).exists());
            assert!(load_config(&dir).unwrap().is_none());
            assert!(!missing.exists());
        }
        fs::remove_file(&key).unwrap();
        let relay = relay_key_path(&dir);
        install_key(&relay, &[1; 32], false).unwrap();
        assert!(enroll(&dir, &example_invite(), false).is_err());
        assert!(!key.exists());
        assert_eq!(load_key_file(&relay).unwrap(), vec![1; 32]);
        assert!(load_config(&dir).unwrap().is_none());
        fs::remove_file(relay).unwrap();
        install_key(&key, &[7; 32], false).unwrap();
        assert!(enroll(&dir, &example_invite(), false).is_err());
        assert!(!relay_key_path(&dir).exists());
        assert_eq!(load_key_file(&key).unwrap(), vec![7; 32]);
        enroll(&dir, &example_invite(), true).unwrap();
        enroll(&dir, &example_invite(), false).unwrap();
        assert_eq!(load_key_file(&key).unwrap(), vec![2; 32]);
        assert_eq!(
            load_config(&dir).unwrap().unwrap().id.as_deref(),
            Some("desk.a")
        );
    }

    #[test]
    fn invitation_checks_identity_and_private_key_before_publishing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("remote");
        let profiles = tmp.path().join("profiles");
        let key = tmp.path().join("server.key");
        install_key(&key, &[4; 32], false).unwrap();
        let args = InviteArgs {
            quick: false,
            id: "desk.a".into(),
            relay: Some("127.0.0.1".into()),
            relay_key_file: Some(key.clone()),
            no_profile: false,
            name: None,
            view_only: true,
            output: None,
        };
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(InvitePlan::prepare(&args, &dir).is_err());
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let plan = InvitePlan::prepare(&args, &dir).unwrap();
        install_key(&key, &[5; 32], true).unwrap();
        assert!(plan.issue(&dir, &profiles, None, true).is_err());
        assert!(!dir.exists() && !profiles.exists());
        enroll(&dir, &example_invite(), false).unwrap();
        assert!(InvitePlan::prepare(&args, &dir).is_err());
        assert!(!peer_key_path(&dir, &args.id).exists());
    }

    #[test]
    fn failed_invite_rolls_back_only_the_new_files_and_preserves_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("remote");
        let profiles = tmp.path().join("profiles");
        let key = tmp.path().join("relay.key");
        install_key(&key, &[4; 32], false).unwrap();
        let args = InviteArgs {
            quick: false,
            id: "desk.a".into(),
            relay: Some("127.0.0.1".into()),
            relay_key_file: Some(key.clone()),
            no_profile: false,
            name: None,
            view_only: true,
            output: None,
        };
        let mut plan = InvitePlan::prepare(&args, &dir).unwrap();
        assert_eq!(plan.name.as_deref(), Some("desk-a"));
        let output = tmp.path().join("invite");
        let fail = Some((output.as_path(), "too short"));
        assert!(plan.issue(&dir, &profiles, fail, true).is_err());
        assert!(!output.exists());
        assert!(!relay_key_path(&dir).exists());
        assert!(!peer_key_path(&dir, "desk.a").exists());
        assert!(load_config(&dir).unwrap().is_none());
        assert!(Store::open(&profiles).unwrap().list().unwrap().is_empty());
        let original = plan.issue(&dir, &profiles, None, true).unwrap();
        let store = Store::open(&profiles).unwrap();
        let mut local = store.load("desk-a").unwrap();
        let crate::Connection::Relay { prefer_lan, .. } = &mut local.connection else {
            panic!()
        };
        *prefer_lan = Some("192.168.9.4:49000".parse().unwrap());
        store.save("desk-a", &local, true).unwrap();
        drop(store);
        plan.view_only = false;
        plan.issue(&dir, &profiles, None, true).unwrap();
        assert_eq!(
            Store::open(&profiles).unwrap().load("desk-a").unwrap(),
            local
        );
        assert!(plan.issue(&dir, &profiles, fail, true).is_err());
        assert!(
            Store::open(&profiles)
                .unwrap()
                .load("desk-a")
                .unwrap()
                .viewer
                .view_only
        );
        assert_eq!(
            load_key_file(&peer_key_path(&dir, "desk.a"))
                .unwrap()
                .as_slice(),
            original.desktop_key.as_slice()
        );
        assert!(relay_key_path(&dir).exists());
        assert!(load_config(&dir).unwrap().is_some());
        assert!(key.exists());
    }

    #[test]
    fn service_install_is_no_clobber_and_never_follows_links() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("unit");
        let other = tmp.path().join("other");
        symlink(&other, &path).unwrap();
        for replace in [false, true] {
            assert!(write_unit(&path, "command", replace).is_err());
            assert!(!other.exists());
        }
        fs::remove_file(&path).unwrap();
        write_unit(&path, "original", false).unwrap();
        assert!(write_unit(&path, "new", false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        write_unit(&path, "new", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert!(
            autostart_host_args(
                vec![
                    "--relay".into(),
                    "x@h".into(),
                    "--key-file".into(),
                    "/k\npath".into()
                ],
                || Ok(tmp.path().to_owned())
            )
            .is_err()
        );
    }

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
