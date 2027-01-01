//! Optional background terminal access through the user's existing phone port.
//! The desktop grant selects the route. Only a separate terminal pairing for
//! the exact local app set and permissions can authorize the terminal worker.
mod check;
mod manage;
mod setup;

use super::{
    App, Directory, Gateway, Local, Selection, apps, device, mode, names, shared, terminal_dir,
};
use crate::phone::{access as desktop, lock::LockGuard};
use crate::relay_cli::{systemctl, systemd_quote, unit_path, write_unit};
use jwm::remote::RemoteResult;
use jwm::remote::relay_setup::{ensure_private_dir, validate_id};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};

const UNIT: &str = "jwm-remote-terminals.service";
const SETTINGS: &str = "automatic.json";
// Never read by service startup. Only an explicit local resume can reuse it.
const PAUSED: &str = "paused.json";
// This optional local decision follows exactly one browser binding, which
// already covers the machine, app set, input permission and lock policy.
// It cannot be set by pairing, a phone request, or an upgrade.
const OPENING: &str = "opening.json";
const CONNECTED: &str = "Terminal browser connected";
const WAITING: &str = "Waiting for terminal browser";

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Pair once and start at login on the existing JWM phone route.
    Enable {
        /// Local machine label, defaulting to the desktop phone ID.
        #[arg(long, value_name = "ID")]
        name: Option<String>,
        /// Comma-separated anvil,forge,ember,frost,aether or all.
        #[arg(long, value_parser = apps)]
        apps: Selection,
        /// Allow the paired phone to send input to the selected live PTYs.
        #[arg(long)]
        allow_input: bool,
        /// Keep terminal access available while JWM is locked. No desktop access.
        #[arg(long)]
        allow_locked: bool,
        /// Write a private, one-use invitation instead of showing the QR on X11.
        #[arg(long, value_name = "PATH")]
        pair_file: Option<PathBuf>,
    },
    /// Show the fixed phone bookmark, selected applications and service state.
    Status {
        /// Machine-readable state, fixed address and public TLS fingerprint.
        #[arg(long)]
        json: bool,
        /// Display the same Chinese instructions as the desktop manager.
        #[arg(long, conflicts_with = "json")]
        zh: bool,
    },
    /// Fetch only the fixed terminal landing page through the paired relay.
    Check {
        /// Display the same Chinese instructions as the desktop manager.
        #[arg(long)]
        zh: bool,
    },
    /// Allow or stop the current paired browser opening native windows and tabs.
    Open {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Manage paired terminal access on the local JWM desktop.
    Manage,
    /// Stop the terminal worker and turn off login startup. Retain the pairing.
    Disable,
    /// Resume the exact paused terminal permissions. Never issues an invitation.
    Resume,
    /// Disable automatic access and revoke the shared-port terminal pairing.
    Forget,
    /// Private service entry point. Never creates a grant on its own.
    #[command(hide = true)]
    Run,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    name: String,
    apps: BTreeSet<App>,
    input: bool,
    locked: bool,
}

impl Profile {
    pub(super) fn new(
        name: String,
        apps: BTreeSet<App>,
        input: bool,
        locked: bool,
    ) -> RemoteResult<Self> {
        let profile = Self {
            name,
            apps,
            input,
            locked,
        };
        profile.check()?;
        Ok(profile)
    }

    fn check(&self) -> RemoteResult<()> {
        validate_id(&self.name)?;
        if self.apps.is_empty() {
            return Err("select at least one terminal application".into());
        }
        Ok(())
    }

    fn scope(&self, binding: &str) -> String {
        device::digest(format!(
            "jterm-attached-v1\n{binding}\n{}\n{}\n{}\n{}",
            self.name,
            names(&self.apps),
            self.input,
            self.locked
        ))
    }

    pub(super) fn device(&self, route: &shared::Route) -> RemoteResult<device::Device> {
        self.check()?;
        device::Device::load_shared_terminal(
            &directory()?,
            &route.target,
            &route.authority,
            &route.fingerprint,
            self.scope(&route.binding),
            self.input,
        )
    }

    fn description(&self) -> String {
        format!(
            "{} · {} · {} · {}",
            self.name,
            names(&self.apps),
            mode(self.input, false),
            if self.locked {
                "including while locked"
            } else {
                "unlocked only"
            }
        )
    }
}

pub(super) fn bookmark(authority: &str) -> String {
    format!("https://{authority}/terminal/connect")
}

fn directory() -> RemoteResult<PathBuf> {
    let path = terminal_dir()?.join("shared-phone");
    ensure_private_dir(&path)?;
    Ok(path)
}

pub(super) fn ready_route() -> RemoteResult<shared::Route> {
    let route = shared::Route::current()?;
    if !route.probe()? {
        return Err("The shared terminal endpoint is unavailable. Check that the upgraded JWM phone-access service is running on the same account and connected to its relay.".into());
    }
    Ok(route)
}

#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Access {
    profile: Profile,
    // Includes the browser public key, route, TLS identity and terminal scope.
    binding: String,
}

fn read() -> RemoteResult<Option<Access>> {
    device::read(&directory()?.join(SETTINGS))
}

fn paused(route: &shared::Route) -> RemoteResult<Option<Access>> {
    let Some(saved) = device::read::<Access>(&directory()?.join(PAUSED))? else {
        return Ok(None);
    };
    Ok(saved
        .matches(&saved.profile.device(route)?)
        .then_some(saved))
}

impl Access {
    fn matches(&self, device: &device::Device) -> bool {
        device.pairing_binding().is_ok_and(|b| b == self.binding)
    }
}

fn opening_allowed(access: &Access) -> bool {
    access.profile.input
        && !access.binding.is_empty()
        && directory()
            .ok()
            .and_then(|dir| device::read::<String>(&dir.join(OPENING)).ok().flatten())
            .is_some_and(|binding| binding == access.binding)
}

fn set_opening(enable: bool, expected: Option<&Profile>) -> RemoteResult<()> {
    let dir = directory()?;
    let path = dir.join(OPENING);
    if !enable {
        remove_file(&path)?;
        println!("已停止手机新建窗口和标签。已打开的终端保持运行。");
        return Ok(());
    }
    let mut guard = LockGuard::require_jwm()?;
    let route = ready_route()?;
    let access = read()?.ok_or("请先在电脑上开启五终端手机远控。")?;
    if !access.profile.input
        || expected.is_some_and(|profile| profile != &access.profile)
        || !access.matches(&access.profile.device(&route)?)
    {
        return Err("请先核对当前的手机配对和终端输入权限。".into());
    }
    guard.check()?;
    if read()?.as_ref() != Some(&access) {
        return Err("终端配对已改变，请重新核对。".into());
    }
    device::save(&path, &access.binding, true)?;
    println!(
        "允许已配对的手机在 {} 新建窗口和标签。",
        access.profile.app_names()
    );
    Ok(())
}

pub(super) struct Service {
    access: Access,
    pending: Option<setup::Pending>,
    checked: Instant,
    directory: Arc<Directory>,
    reported: Option<(bool, u64)>,
}

impl Service {
    // Called only after a signed proof or a local resume of a trusted browser.
    // The grant names the exact next pairing. It cannot authorize the old one.
    pub(super) fn prepare(&mut self, binding: String) -> RemoteResult<()> {
        let pending = self.pending.as_mut().ok_or("Terminal setup closed.")?;
        pending.enable_startup()?;
        self.access.binding = binding;
        device::save(&directory()?.join(SETTINGS), &self.access, false)?;
        Ok(())
    }

    // A restarted unit has neither a setup stream nor permission to re-enrol.
    pub(super) fn approve(&mut self, device: &device::Device) -> RemoteResult<()> {
        if self.pending.is_some() && self.access.binding.is_empty() {
            self.prepare(device.pairing_binding()?)?;
        }
        if !self.access.matches(device) || read()?.as_ref() != Some(&self.access) {
            return Err("Terminal authorization changed.".into());
        }
        if let Some(mut pending) = self.pending.take()
            && let Err(error) = pending.done()
        {
            remove_file(&directory()?.join(SETTINGS))?;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn current(&mut self) -> RemoteResult<bool> {
        if let Some(pending) = &mut self.pending {
            return Ok(pending.check().is_ok());
        }
        let current = read()?.as_ref() == Some(&self.access);
        self.directory.allow_open(
            current && opening_allowed(&self.access),
            &self.access.profile.apps,
            true,
        );
        Ok(current)
    }

    pub(super) fn active(
        &mut self,
        device: &device::Device,
        connected: bool,
    ) -> RemoteResult<bool> {
        if self.pending.is_some() {
            if !device.trusted() {
                return self.current();
            }
            // Re-enabling an existing pairing also waits for the shared
            // listener. Never confirm success if the port is already in use.
            self.approve(device)?;
        }
        let refresh = self.checked.elapsed() >= Duration::from_millis(500);
        if refresh {
            self.checked = Instant::now();
            if !self.current()? {
                return Ok(false);
            }
        }
        // The user can check for an empty list before leaving the computer.
        // Reuse the local service status, without opening a phone session or
        // reading a terminal. Publish just the size of the visible catalog.
        if (refresh || self.reported.map(|s| s.0) != Some(connected))
            && self.reported != Some((connected, self.directory.revision()))
        {
            let (revision, _, tabs) = self.directory.snapshot();
            let state = if connected { CONNECTED } else { WAITING };
            desktop::status(&format!("{state} | tabs={}", tabs.len()));
            self.reported = Some((connected, revision));
        }
        Ok(true)
    }
}

fn serve() -> RemoteResult<()> {
    let (access, mut pending) = match read()? {
        Some(grant) => (grant, None),
        None => {
            // An unpaired service may only start at the request of a live
            // foreground controller. No auto-generated invitation at login.
            let Some((profile, pending)) = setup::Pending::connect()? else {
                return Ok(());
            };
            (
                Access {
                    profile,
                    binding: String::new(),
                },
                Some(pending),
            )
        }
    };
    let route = match shared::Route::current() {
        Ok(route) => route,
        Err(error) if pending.is_none() => {
            // Missing or changed local authorization is not a network outage.
            // Re-enabling requires a local decision, not a systemd restart loop.
            eprintln!("Terminal access stopped. {error}");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let profile = &access.profile;
    let device = profile.device(&route)?;
    if pending.is_none() && !access.matches(&device) {
        eprintln!("Terminal pairing changed. Review access before re-enabling.");
        return Ok(());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let local = Local::serve(&profile.apps, profile.input, stop.clone())?;
    let route = route.reserve()?;
    if let Some(controller) = &mut pending {
        controller.invite(&route, &device)?;
    }
    let locked = profile.locked;
    let input = profile.input;
    let machines = BTreeMap::from([(profile.name.clone(), local.directory.clone())]);
    let service = Service {
        access,
        pending,
        checked: Instant::now(),
        directory: local.directory.clone(),
        reported: None,
    };
    if !device.trusted() {
        desktop::status("Waiting for a terminal QR scan");
    }
    let mut gateway = Gateway::new(String::new(), Some(device), machines, input);
    gateway.relayed = true;
    gateway.automatic = Some(service);
    route.serve(gateway, &stop, locked)
}

fn unit_text(executable: &Path) -> RemoteResult<String> {
    let path = executable
        .to_str()
        .filter(|s| executable.is_absolute() && !s.chars().any(char::is_control))
        .ok_or("The helper path must be an absolute UTF-8 path on a single line.")?;
    Ok(format!(
        "# Managed by jwm-remote terminal access\n\
         [Unit]\n\
         Description=JWM paired terminal access\n\
         StartLimitIntervalSec=0\n\n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} terminal access run\n\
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
        return Err("Custom terminal service found. Check jwm-remote-terminals.service in your systemd user settings.".into());
    }
    Ok((path, text))
}

fn lock() -> RemoteResult<fs::File> {
    // Separate from the paired.json directory lock used by Device::verify.
    let lock = fs::File::open(terminal_dir()?)?;
    lock.try_lock()
        .map_err(|_| "Terminal settings are busy. Close the pairing window first.")?;
    Ok(lock)
}

fn enable(profile: Profile, route: &shared::Route, pair_file: Option<PathBuf>) -> RemoteResult<()> {
    let _lock = lock()?;
    if let Some(access) = read()? {
        if access.profile == profile && access.matches(&profile.device(route)?) {
            let (unit, text) = managed_unit()?;
            if !unit.exists() {
                write_unit(&unit, &text, false)?;
                systemctl(&["daemon-reload"])?;
            }
            systemctl(&["enable", "--now", UNIT])?;
            println!(
                "Terminal access already enabled.\n{}",
                bookmark(&route.authority)
            );
            return Ok(());
        }
        return Err(
            "Disable previous terminal access before changing its route or permissions.".into(),
        );
    }
    activate(profile, route, pair_file, None)
}

fn resume(expected: Option<&Profile>) -> RemoteResult<()> {
    let _lock = lock()?;
    if read()?.is_some() {
        return Err("Terminal access is already enabled. Check its status.".into());
    }
    let route = ready_route()?;
    let saved = paused(&route)?
        .ok_or("No matching paused terminal pairing. Review permissions on the computer.")?;
    if expected.is_some_and(|profile| profile != &saved.profile) {
        return Err("The paused permissions changed. Check them again.".into());
    }
    activate(saved.profile, &route, None, Some(saved.binding))
}

fn activate(
    profile: Profile,
    route: &shared::Route,
    pair_file: Option<PathBuf>,
    previous: Option<String>,
) -> RemoteResult<()> {
    let guard = LockGuard::require_jwm()?;
    let (unit, text) = managed_unit()?;
    let created = !unit.exists();
    let controller = setup::Controller::bind()?;
    if created {
        write_unit(&unit, &text, false)?;
    }
    let result = (|| -> RemoteResult<()> {
        systemctl(&["daemon-reload"])?;
        systemctl(&["start", UNIT])?;
        controller.wait(&profile, route, pair_file, guard, previous)?;
        let grant = read()?.ok_or("Terminal pairing was cancelled.")?;
        if grant.profile != profile || !grant.matches(&profile.device(route)?) {
            return Err("Terminal pairing changed during setup.".into());
        }
        Ok(())
    })();
    if let Err(error) = result {
        // Remove the authorization first, including if systemctl is unavailable.
        remove_file(&directory()?.join(SETTINGS))?;
        let _ = systemctl(&["disable", "--now", UNIT]);
        if created {
            remove_file(&unit)?;
            let _ = systemctl(&["daemon-reload"]);
        }
        return Err(error);
    }
    let _ = remove_file(&directory()?.join(PAUSED));
    println!(
        "Terminal access enabled.\n{}\n{}",
        profile.description(),
        bookmark(&route.authority)
    );
    Ok(())
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn disable(forget: bool) -> RemoteResult<()> {
    let _lock = lock()?;
    let dir = directory()?;
    let settings = dir.join(SETTINGS);
    let retained = dir.join(PAUSED);
    // Atomically take the live grant out of the service's startup path.
    // Never leave access enabled if the resume hint cannot be saved.
    if !forget {
        if let Err(e) = fs::rename(&settings, &retained)
            && e.kind() != io::ErrorKind::NotFound
        {
            remove_file(&settings)?;
            eprintln!("Previous permissions could not be saved. Re-select them to resume.");
        }
    } else {
        remove_file(&settings)?;
    }
    if forget {
        let pairing = fs::File::open(&dir)?;
        pairing.lock()?;
        remove_file(&dir.join("paired.json"))?;
        remove_file(&dir.join(OPENING))?;
        remove_file(&retained)?;
    }
    let (unit, _) = managed_unit()?;
    if unit.exists() {
        systemctl(&["disable", "--now", UNIT])?;
        fs::remove_file(&unit)?;
        systemctl(&["daemon-reload"])?;
    }
    println!(
        "{}",
        if forget {
            "Shared terminal pairing revoked. Desktop phone access unchanged."
        } else {
            "Automatic terminal access off. Terminal pairing retained."
        }
    );
    Ok(())
}

/// Safe to display or serialize. Never contains browser keys, proofs, the
/// route binding, or a one-use invitation.
#[derive(Serialize)]
struct Overview {
    profile: Option<Profile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    paused_profile: Option<Profile>,
    pairing_saved: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    opening: bool,
    service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tab_count: Option<usize>,
    endpoint_ready: bool,
    bookmark: Option<String>,
    certificate_sha256: Option<String>,
    issue: Option<String>,
}

impl Overview {
    fn collect() -> RemoteResult<Self> {
        let grant = read()?;
        let (service, tab_count) = service_state();
        let mut info = Self {
            profile: grant.as_ref().map(|g| g.profile.clone()),
            opening: grant.as_ref().is_some_and(opening_allowed),
            paused_profile: None,
            tab_count: tab_count.filter(|_| grant.is_some()),
            pairing_saved: device::read_private(&directory()?.join("paired.json"))?.is_some(),
            service: if grant.is_some() || service == "Waiting for a terminal QR scan" {
                service
            } else {
                "Off".into()
            },
            endpoint_ready: false,
            bookmark: None,
            certificate_sha256: None,
            issue: None,
        };
        match shared::Route::current() {
            Ok(route) => {
                if let Some(grant) = grant
                    && !grant.matches(&grant.profile.device(&route)?)
                {
                    info.issue =
                        Some("Terminal pairing changed. Review access before re-enabling.".into());
                } else {
                    info.bookmark = Some(bookmark(&route.authority));
                    info.certificate_sha256 = Some(route.fingerprint.clone());
                    info.endpoint_ready = route.probe()?;
                    if !info.endpoint_ready {
                        info.issue = Some("Desktop phone endpoint is not ready.".into());
                    } else if info.service == "Off" && info.pairing_saved {
                        // A stale pause hint cannot authorize a different browser.
                        // Keep Forget available even if it is unreadable.
                        let saved = paused(&route).ok().flatten();
                        info.opening = saved.as_ref().is_some_and(opening_allowed);
                        info.paused_profile = saved.map(|s| s.profile);
                    }
                }
            }
            Err(error) => info.issue = Some(format!("Desktop phone endpoint unavailable. {error}")),
        }
        Ok(info)
    }

    fn print(self, json: bool, zh: bool) -> RemoteResult<()> {
        if json {
            println!("{}", serde_json::to_string(&self)?);
            return Ok(());
        }
        if zh {
            println!("{}", self.details());
            return Ok(());
        }
        if let Some(profile) = &self.profile {
            println!("{}\n{}", profile.description(), self.service);
            if self.opening {
                println!("Native windows and tabs allowed for this pairing.");
            }
            if let Some(count) = self.tab_count {
                println!("Registered terminal tabs: {count}");
            }
        } else if self.service == "Waiting for a terminal QR scan" {
            println!("{}", self.service);
        } else {
            println!("Automatic terminal access off.");
            if self.pairing_saved {
                println!("Terminal pairing retained.");
            }
            if let Some(profile) = &self.paused_profile {
                println!(
                    "Paused · {}\nRun jterm-phone resume to restore these permissions.",
                    profile.description()
                );
            }
        }
        if let Some(url) = self.bookmark {
            println!("{url}");
        }
        if let Some(problem) = self.issue {
            println!("{problem}");
        }
        Ok(())
    }
}

fn service_state() -> (String, Option<usize>) {
    let state = Command::new("systemctl")
        .args(["--user", "show", UNIT, "--property=ActiveState,StatusText"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    parse_state(&state)
}

fn parse_state(state: &str) -> (String, Option<usize>) {
    if state.lines().any(|line| line == "ActiveState=active") {
        let status = state
            .lines()
            .find_map(|s| s.strip_prefix("StatusText="))
            .filter(|s| !s.is_empty())
            .unwrap_or("Starting");
        if let Some((name @ (CONNECTED | WAITING), raw)) = status.split_once(" | tabs=") {
            let count = raw
                .parse::<usize>()
                .ok()
                .filter(|n| *n <= super::wire::MAX_PANES);
            return (name.into(), count);
        }
        (status.into(), None)
    } else if state.lines().any(|line| line == "ActiveState=activating") {
        ("Reconnecting".into(), None)
    } else {
        ("Not running".into(), None)
    }
}

pub(super) fn run(action: Action) -> RemoteResult<()> {
    match action {
        Action::Enable {
            name,
            apps,
            allow_input,
            allow_locked,
            pair_file,
        } => {
            let route = ready_route()?;
            let profile = Profile::new(
                name.unwrap_or_else(|| route.target.id().to_owned()),
                apps.0,
                allow_input,
                allow_locked,
            )?;
            enable(profile, &route, pair_file)
        }
        Action::Status { json, zh } => Overview::collect()?.print(json, zh),
        Action::Check { zh } => {
            println!("{}", check::run(zh)?);
            Ok(())
        }
        Action::Open { state } => set_opening(state == "on", None),
        Action::Manage => manage::open(),
        Action::Disable => disable(false),
        Action::Resume => resume(None),
        Action::Forget => disable(true),
        Action::Run => serve(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn tab_count_is_optional_and_only_from_a_running_worker() {
        let waiting = format!("StatusText={WAITING} | tabs=0");
        let active = "ActiveState=active\n";
        assert_eq!(
            parse_state(&format!("{active}{waiting}")),
            (WAITING.into(), Some(0))
        );
        assert_eq!(
            parse_state(&format!("ActiveState=inactive\n{waiting}")),
            ("Not running".into(), None)
        );
        assert_eq!(
            parse_state(&format!("{active}StatusText={CONNECTED} | tabs=5")),
            (CONNECTED.into(), Some(5))
        );
        assert_eq!(
            parse_state(&format!("{active}StatusText={WAITING}")),
            (WAITING.into(), None)
        );
        for invalid in ["", "-1", "129", "5 extra"] {
            assert_eq!(
                parse_state(&format!("{active}StatusText={WAITING} | tabs={invalid}")).1,
                None
            );
        }
    }

    #[test]
    fn exact_scope_changes_with_identity_apps_and_each_permission() {
        let baseline = Profile::new("desk".into(), apps("all").unwrap().0, false, false).unwrap();
        let same = Profile::new(
            "desk".into(),
            apps("frost,aether,forge,anvil,ember").unwrap().0,
            false,
            false,
        )
        .unwrap();
        assert_eq!(baseline, same);
        assert_eq!(baseline.scope("route"), same.scope("route"));
        let mut scopes = BTreeSet::from([baseline.scope("route"), baseline.scope("other")]);
        assert_eq!(scopes.len(), 2);
        for changed in [
            Profile {
                name: "work".into(),
                ..baseline.clone()
            },
            Profile {
                apps: apps("frost").unwrap().0,
                ..baseline.clone()
            },
            Profile {
                input: true,
                ..baseline.clone()
            },
            Profile {
                locked: true,
                ..baseline.clone()
            },
            Profile {
                input: true,
                locked: true,
                ..baseline.clone()
            },
        ] {
            assert!(scopes.insert(changed.scope("route")));
        }
        assert!(Profile::new("invalid/name".into(), baseline.apps, false, false).is_err());
        assert!(Profile::new("desk".into(), BTreeSet::new(), true, true).is_err());
    }

    #[test]
    fn service_never_enables_input_or_enrollment_from_unit_arguments() {
        let unit = unit_text(Path::new("/a $b/100%/jwm-remote")).unwrap();
        assert!(unit.contains("ExecStart=\"/a $$b/100%%/jwm-remote\" terminal access run\n"));
        assert!(unit.contains("UMask=0077\n"));
        assert!(unit.contains("NoNewPrivileges=true\n"));
        for field in [
            "--allow-input",
            "--allow-locked",
            "--pair-file",
            "--apps",
            "#pair=",
        ] {
            assert!(!unit.contains(field));
        }
        assert!(unit_text(Path::new("relative")).is_err());
        assert!(unit_text(Path::new("/bin/client\nOther=1")).is_err());
    }

    #[test]
    fn private_state_is_version_strict_and_bookmark_has_no_ticket() {
        let settings = serde_json::json!({
            "profile": {"name":"demo", "apps":["ember"], "input":true, "locked":true},
            "binding":"demo"
        });
        let saved: Access = serde_json::from_value(settings.clone()).unwrap();
        saved.profile.check().unwrap();
        for pointer in ["", "/profile"] {
            let mut corrupted = settings.clone();
            corrupted.pointer_mut(pointer).unwrap()["unknown"] = true.into();
            assert!(serde_json::from_value::<Access>(corrupted).is_err());
        }
        assert_eq!(
            bookmark("relay.example:443"),
            "https://relay.example:443/terminal/connect"
        );
    }

    #[test]
    fn only_a_selected_profile_can_enable_the_automatic_worker() {
        let parse = |extra: &[&str]| {
            crate::Cli::try_parse_from(
                ["jwm-remote", "terminal", "access"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        let crate::Command::Terminal {
            action:
                super::super::Action::Access {
                    action:
                        Action::Enable {
                            name,
                            apps: selected,
                            allow_input,
                            allow_locked,
                            pair_file,
                        },
                },
        } = parse(&["enable", "--apps", "all"]).unwrap().command
        else {
            panic!()
        };
        assert_eq!(selected.0, apps("all").unwrap().0);
        assert!(!allow_input && !allow_locked && name.is_none() && pair_file.is_none());
        for extra in [
            &["enable"][..],
            &["enable", "--apps", "all", "--relay", "other"],
            &["enable", "--apps", "none"],
            &["run", "--allow-locked"],
            &["status", "--allow-input"],
            &["status", "--zh", "--json"],
            &["forget", "--apps", "frost"],
        ] {
            assert!(parse(extra).is_err(), "{extra:?}");
        }
    }

    #[test]
    fn shared_route_excludes_independent_listeners_and_requires_trust_when_locked() {
        let parse = |extra: &[&str]| {
            crate::Cli::try_parse_from(
                ["jwm-remote", "terminal", "serve", "--apps", "all"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        for extra in [
            &["--remember"][..],
            &["--allow-locked"],
            &["--allow-locked", "--via-phone"],
            &["--via-phone", "--relay", "other"],
            &["--via-phone", "--listen", "127.0.0.1:0"],
            &["--via-phone", "--allow-lan"],
            &["--via-phone", "--peer", "away"],
            &["--via-phone", "--relay-key-file", "k"],
            &["--via-phone", "--public-host", "other.example"],
            &["--via-phone", "--cert", "c", "--tls-key", "k"],
            &["--via-phone", "--gui", "--pair-file", "f"],
            &["--relay", "other", "--remember", "--allow-locked"],
        ] {
            assert!(parse(extra).is_err(), "{extra:?}");
        }
        for extra in [
            &["--via-phone", "--gui"][..],
            &[
                "--via-phone",
                "--remember",
                "--allow-locked",
                "--allow-input",
                "--gui",
            ],
            &["--via-phone", "--remember", "--pair-file", "f"],
            &["--relay", "mobile", "--remember", "--peer", "office"],
            &["--allow-lan", "--allow-input", "--gui"],
        ] {
            assert!(parse(extra).is_ok(), "{extra:?}");
        }
    }
}
