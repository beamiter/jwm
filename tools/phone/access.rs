//! Automatic access is separate from enrollment. A user service may resume
//! one saved route and its approved browsers, with an explicit permission ceiling. Deleting
//! the grant stops access even if the service manager is unavailable.
use super::device::{self, SavedPhone};
use super::{ServiceMode, Start, lock::LockGuard, run_share, setup::saved_args, shared};
use crate::relay_cli::{systemctl, systemd_quote, unit_path, write_unit};
use jwm::remote::RemoteResult;
use jwm::remote::relay::RelayTarget;
use jwm::remote::relay_setup::{current_remote_dir, ensure_private_dir, relay_key_path};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::process::Command;

const UNIT: &str = "jwm-remote-phone.service";
const SETTINGS: &str = "phone-access.json";

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Start at login for a saved phone. Defaults to view only.
    Enable {
        /// Saved phone ID, or ID@HOST:PORT when multiple servers use that ID.
        id: String,
        /// Allow keyboard and pointer input if this pairing already allows it.
        #[arg(long)]
        allow_input: bool,
        /// Let this paired control browser type at JWM's session lock. PAM still verifies the password.
        #[arg(long, requires = "allow_input", value_name = "BROWSER")]
        lock_keyboard: Option<String>,
    },
    /// Display a single-use QR on the unlocked desktop of a running share.
    AddBrowser { id: String },
    /// List the browser IDs shown in phone connection details.
    Browsers { id: String },
    /// Replace optional grants for one control browser. Omit all flags to revoke extras.
    SetPermissions {
        id: String,
        browser: String,
        #[command(flatten)]
        permissions: super::permissions::Permissions,
    },
    /// Revoke one browser while keeping other browsers connected.
    RevokeBrowser { id: String, browser: String },
    /// Show the selected phone, permission and service status.
    Status,
    /// Stop automatic access and keep the saved pairing.
    Disable,
    /// User service entry point. Never creates a grant.
    #[command(hide = true)]
    Serve,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Access {
    pub target: String,
    pub binding: String,
    pub control: bool,
    // Bind this extra grant to a full public-key fingerprint, never a label or route alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_keyboard: Option<String>,
}

impl Access {
    fn new(phone: &SavedPhone, control: bool) -> RemoteResult<Self> {
        if control && !phone.control {
            return Err("This pairing allows viewing only. Pair again to grant control.".into());
        }
        Ok(Self {
            target: phone.target.as_str().to_owned(),
            binding: phone.binding.clone(),
            control,
            lock_keyboard: None,
        })
    }

    pub fn current(&self) -> RemoteResult<bool> {
        Ok(read()?.as_ref() == Some(self))
    }

    pub fn matches(&self, phone: &SavedPhone) -> bool {
        phone.target.as_str() == self.target
            && phone.binding == self.binding
            && (!self.control || phone.control)
    }

    pub fn saved_phone(&self) -> RemoteResult<Option<SavedPhone>> {
        Ok(SavedPhone::list(&current_remote_dir()?)
            .into_iter()
            .find(|p| self.matches(p)))
    }

    pub fn details(&self) -> RemoteResult<String> {
        let Some(phone) = self.saved_phone()? else {
            return Ok("Saved phone changed. Turn off automatic access and review pairing.".into());
        };
        Ok(format!(
            "{} · {}\n{} · {}{}\n{}",
            phone.target.id(),
            state(),
            self.permission(),
            phone.monitor.as_deref().unwrap_or("All screens"),
            if self.allows_lock_keyboard(&phone)? {
                " · Lock keyboard enabled"
            } else {
                ""
            },
            phone.bookmark()
        ))
    }

    fn allows_lock_keyboard(&self, phone: &SavedPhone) -> RemoteResult<bool> {
        let Some(key) = &self.lock_keyboard else {
            return Ok(false);
        };
        Ok(self.control
            && phone.control
            && self.matches(phone)
            && phone
                .browsers()?
                .iter()
                .any(|b| b.control && b.fingerprint() == *key))
    }

    pub fn permission(&self) -> &'static str {
        if self.control { "Control" } else { "View only" }
    }
}

pub(super) fn read() -> RemoteResult<Option<Access>> {
    device::read(&current_remote_dir()?.join(SETTINGS))
}

fn unit_text(executable: &Path) -> RemoteResult<String> {
    let path = executable
        .to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or("The helper path must be a single UTF-8 line.")?;
    // Some JWM logins never start graphical-session.target. Start the user
    // helper at login and verify the actual JWM desktop before registering.
    Ok(format!(
        "# Managed by jwm-remote phone-access\n\
         [Unit]\n\
         Description=JWM paired phone access\n\
         StartLimitIntervalSec=0\n\n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} phone-access serve\n\
         NotifyAccess=main\n\
         Restart=on-failure\n\
         RestartSec=5s\n\
         UMask=0077\n\
         NoNewPrivileges=true\n\n\
         [Install]\n\
         WantedBy=default.target\n",
        systemd_quote(path)
    ))
}

fn managed_unit() -> RemoteResult<(PathBuf, String)> {
    let path = unit_path()?.with_file_name(UNIT);
    let text = unit_text(&crate::child::installed_executable()?)?;
    let drop_in = path.with_file_name(format!("{UNIT}.d"));
    if !drop_in
        .symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        || device::read_private(&path)?.is_some_and(|bytes| bytes.as_slice() != text.as_bytes())
    {
        return Err("Custom phone service found. Check jwm-remote-phone.service in your systemd user settings.".into());
    }
    Ok((path, text))
}

// Serialize Hub, CLI and stop-strip changes without holding a lock during
// normal sharing. A late cleanup must never delete a newly approved grant.
fn lock_settings(dir: &Path) -> RemoteResult<fs::File> {
    ensure_private_dir(dir)?;
    let lock = fs::File::open(dir)?;
    lock.try_lock()
        .map_err(|_| "Phone settings are busy. Try again.")?;
    Ok(lock)
}

pub(super) fn enable(
    phone: &SavedPhone,
    control: bool,
    lock_keyboard: Option<&str>,
) -> RemoteResult<()> {
    let mut grant = Access::new(phone, control)?;
    if let Some(id) = lock_keyboard {
        let browsers = phone.browsers()?;
        let mut matches = browsers.iter().filter(|b| b.id() == id);
        let browser = matches.next().ok_or("No matching paired browser.")?;
        if !control || !browser.control || matches.next().is_some() {
            return Err(
                "The lock keyboard requires one paired control browser and --allow-input.".into(),
            );
        }
        grant.lock_keyboard = Some(browser.fingerprint());
    }
    let dir = current_remote_dir()?;
    let _lock = lock_settings(&dir)?;
    if read()?.is_some() {
        return Err("Turn off existing automatic phone access before changing it.".into());
    }
    // Consent may have been open while a pairing was replaced.
    if grant.saved_phone()?.is_none() {
        return Err("Saved phone changed. Reopen Phone connection.".into());
    }
    saved_args(phone)?;
    jwm::remote::usability::key_metadata(&relay_key_path(&dir), unsafe { libc::geteuid() })?;
    LockGuard::require_jwm()?;
    if !jwm::remote::session_env::jwm_desktop(None)
        || jwm::remote::session_env::discover_single()?.display != std::env::var("DISPLAY")?
    {
        return Err("Enable phone access from your unlocked JWM X11 desktop.".into());
    }
    let (unit, text) = managed_unit()?;
    let created = !unit.exists();
    if created {
        write_unit(&unit, &text, false)?;
    }
    let path = dir.join(SETTINGS);
    if let Err(error) = device::save(&path, &grant, false) {
        if created {
            fs::remove_file(&unit)?;
        }
        return Err(error);
    }
    if let Err(error) =
        systemctl(&["daemon-reload"]).and_then(|()| systemctl(&["enable", "--now", UNIT]))
    {
        // Remove permission before contacting systemd again. A delayed or
        // partially successful start must not keep accepting the phone.
        fs::remove_file(&path)?;
        let _ = systemctl(&["disable", "--now", UNIT]);
        if created {
            fs::remove_file(&unit)?;
            let _ = systemctl(&["daemon-reload"]);
        }
        return Err(error.into());
    }
    Ok(())
}

pub(super) fn disable(grant: &Access, from_service: bool) -> RemoteResult<()> {
    let dir = current_remote_dir()?;
    let _lock = lock_settings(&dir)?;
    if !grant.current()? {
        return Err("Phone access settings changed. Check the current phone.".into());
    }
    fs::remove_file(dir.join(SETTINGS))?;
    let (unit, _) = managed_unit()?;
    if unit.exists() {
        if from_service {
            systemctl(&["disable", UNIT])?;
        } else {
            systemctl(&["disable", "--now", UNIT])?;
        }
        fs::remove_file(&unit)?;
        systemctl(&["daemon-reload"])?;
    }
    Ok(())
}

pub(super) fn forget(target: &RelayTarget) -> RemoteResult<()> {
    if let Some(grant) = read()?
        && grant.target == target.as_str()
    {
        disable(&grant, false)?;
    }
    Ok(())
}

// Report only a fixed state and optional count. No titles, URLs or grants.
pub(super) fn status(message: &str) {
    if message.chars().any(char::is_control) {
        return;
    }
    if let Some(path) = std::env::var_os("NOTIFY_SOCKET")
        && let Ok(socket) = UnixDatagram::unbound()
    {
        let address = match path.as_bytes().strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name),
            None => SocketAddr::from_pathname(path),
        };
        // Status is informational. A slow or full notification queue must
        // never stall the phone service or a pending terminal operation.
        if let Ok(address) = address
            && socket.set_nonblocking(true).is_ok()
        {
            let _ = socket.send_to_addr(format!("STATUS={message}").as_bytes(), &address);
        }
    }
}

pub(super) fn state() -> String {
    Command::new("systemctl")
        .args(["--user", "show", UNIT, "--property=ActiveState,StatusText"])
        .output()
        .ok()
        .filter(|r| r.status.success())
        .and_then(|r| String::from_utf8(r.stdout).ok())
        .map(|s| {
            if s.lines().any(|line| line == "ActiveState=active") {
                s.lines()
                    .find_map(|line| line.strip_prefix("StatusText="))
                    .filter(|text| !text.is_empty())
                    .unwrap_or("Starting")
                    .to_owned()
            } else if s.lines().any(|line| line == "ActiveState=activating") {
                "Reconnecting".to_owned()
            } else {
                "Not running".to_owned()
            }
        })
        .unwrap_or_else(|| "Not ready".into())
}

fn serve() -> RemoteResult<()> {
    let Some(grant) = read()? else { return Ok(()) };
    let Some(phone) = grant.saved_phone()? else {
        // A replaced pairing needs local approval. A retry cannot fix it.
        eprintln!("Saved phone changed. Turn off automatic access and review pairing.");
        return Ok(());
    };
    let lock_keyboard = grant.allows_lock_keyboard(&phone)?;
    let terminals = shared::locked_endpoint(&grant, &phone);
    status(if lock_keyboard {
        "Waiting for JWM desktop"
    } else {
        "Waiting for unlocked JWM desktop"
    });
    // Login may precede the WM, and the same user manager may survive logout.
    // Wait without opening a listener or registering any public route.
    while grant.current()? {
        let allow_locked = lock_keyboard || terminals.as_ref().is_some_and(|present| present());
        if let Ok((guard, locked)) = LockGuard::for_service(allow_locked)
            && let Some(display) = crate::resolve_host_display(Some("auto-single".to_owned()))?
        {
            // SAFETY: this service entry point is still single threaded. Both
            // the capture and the local stop strip must use the verified X11.
            unsafe { std::env::set_var("DISPLAY", display) };
            let mut args = saved_args(&phone)?;
            args.allow_input = grant.control;
            status("Connecting to relay");
            let mode = if !locked {
                ServiceMode::Desktop
            } else if lock_keyboard {
                ServiceMode::LockedKeyboard
            } else {
                ServiceMode::LockedTerminals
            };
            return run_share(args, Start::Automatic(grant, guard, mode));
        }
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    Ok(())
}

fn saved(id: &str) -> RemoteResult<SavedPhone> {
    let mut choices = SavedPhone::list(&current_remote_dir()?)
        .into_iter()
        .filter(|p| p.target.id() == id || p.target.as_str() == id);
    let phone = choices
        .next()
        .ok_or("No matching phone. Pair using Internet relay with the default relay key first.")?;
    if choices.next().is_some() {
        return Err("Multiple phones have this ID. Specify ID@HOST:PORT.".into());
    }
    Ok(phone)
}

pub(crate) fn run(action: Action) -> RemoteResult<()> {
    match action {
        Action::Serve => serve(),
        Action::AddBrowser { id } => {
            let phone = saved(&id)?;
            if phone.browsers()?.len() >= device::MAX_BROWSERS {
                return Err("Browser limit reached. Revoke a browser first.".into());
            }
            if !phone.request_add(false)? {
                return Err("Reopen this phone share first, or enable automatic access.".into());
            }
            println!(
                "Open the saved link and enter the browser code, or scan the QR on the computer within two minutes."
            );
            Ok(())
        }
        Action::Browsers { id } => {
            for b in saved(&id)?.browsers()? {
                println!(
                    "{}  {}  {}",
                    b.display_name(),
                    if b.control { "Control" } else { "View only" },
                    b.permissions.summary()
                );
            }
            Ok(())
        }
        Action::SetPermissions {
            id,
            browser,
            permissions,
        } => {
            saved(&id)?.set_permissions(&browser, permissions, None)?;
            println!(
                "{} · {}. Reconnect this browser to continue.",
                browser,
                permissions.summary()
            );
            Ok(())
        }
        Action::RevokeBrowser { id, browser } => {
            saved(&id)?.revoke(&browser)?;
            println!("Browser revoked.");
            Ok(())
        }
        Action::Enable {
            id,
            allow_input,
            lock_keyboard,
        } => {
            let phone = saved(&id)?;
            enable(&phone, allow_input, lock_keyboard.as_deref())?;
            println!(
                "Automatic phone access enabled for {}. Close any previous foreground share.\n{}",
                phone.target.id(),
                phone.bookmark()
            );
            Ok(())
        }
        Action::Disable => {
            if let Some(grant) = read()? {
                disable(&grant, false)?;
            }
            println!("Automatic phone access off. Saved pairing retained.");
            Ok(())
        }
        Action::Status => {
            if let Some(grant) = read()? {
                println!("{}", grant.details()?);
            } else {
                println!("Automatic phone access off.");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn phone() -> SavedPhone {
        SavedPhone {
            target: "office@relay.example".parse().unwrap(),
            host: "relay.example".into(),
            port: 8443,
            monitor: Some("left".into()),
            control: false,
            binding: "a".repeat(64),
        }
    }

    #[test]
    fn permission_is_capped_and_cannot_follow_a_replacement_browser() {
        let mut phone = phone();
        assert!(Access::new(&phone, true).is_err());
        let access = Access::new(&phone, false).unwrap();
        assert!(access.matches(&phone));
        phone.binding = "b".repeat(64);
        assert!(!access.matches(&phone));
        phone.control = true;
        let access = Access::new(&phone, true).unwrap();
        phone.control = false;
        assert!(!access.matches(&phone));
        phone.control = true;
        phone.target = "office@other.example".parse().unwrap();
        assert!(!access.matches(&phone));
    }

    #[test]
    fn enabling_defaults_to_view_only_and_serving_has_no_route_overrides() {
        let parse = |args: &[&str]| {
            crate::Cli::try_parse_from(
                ["jwm-remote", "phone-access"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        assert!(matches!(
            parse(&["enable", "office"]).unwrap().command,
            crate::Command::PhoneAccess {
                action: Action::Enable {
                    allow_input: false,
                    ..
                }
            }
        ));
        assert!(parse(&["enable"]).is_err());
        assert!(parse(&["serve", "--allow-input"]).is_err());
        assert!(parse(&["serve", "--relay", "other"]).is_err());
    }

    #[test]
    fn service_uses_the_installed_helper_without_persisting_invites_or_flags() {
        let unit = unit_text(Path::new("/a b/100%/$x/jwm-remote")).unwrap();
        assert!(unit.contains(r#"ExecStart="/a b/100%%/$$x/jwm-remote" phone-access serve"#));
        assert!(unit.contains("Restart=on-failure"));
        assert!(!unit.contains("--allow-input"));
        assert!(!unit.contains("--remember"));
        assert!(unit_text(Path::new("/tmp/a\nb")).is_err());
    }
}
