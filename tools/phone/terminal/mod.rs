//! Terminal-only phone sharing. Keep broker sockets, host keys, remembered
//! browsers and the HTTP allowlist separate from the desktop service.
mod access;
mod broker;
mod gateway;
mod opening;
mod session;

use super::{Incoming, PhoneArgs, device, shared, transport};
use crate::RelayArgs;
use crate::picker_ui::{PhoneCode, PhoneWindow};
use broker::{Directory, Local};
use clap::{Args, Subcommand};
pub(super) use gateway::Gateway;
use jwm::remote::RemoteResult;
use jwm::remote::key::load_key_file;
use jwm::remote::relay::terminal::{Route, wire};
use jwm::remote::relay::{Endpoint, PhoneRelay, RelayTarget};
use jwm::remote::relay_setup::{self, ensure_private_dir};
use qrcode::{QrCode, render::unicode::Dense1x2};
use serde::{Deserialize, Serialize};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    flag,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, IsTerminal};
use std::net::{SocketAddrV4, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use wire::App;
use zeroize::Zeroizing;

const APPS: [App; 5] = [App::Anvil, App::Forge, App::Ember, App::Frost, App::Aether];

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Share a single live pane with other terminals and agents.
    Session {
        #[command(subcommand)]
        action: Option<session::Action>,
    },
    /// Serve one HTTPS page for local apps and/or invited machines.
    Serve(Serve),
    /// Pair and manage always-on terminals on the existing JWM phone route.
    Access {
        #[command(subcommand)]
        action: access::Action,
    },
    /// Create a private invitation on the gateway, one per remote machine.
    Invite {
        #[command(flatten)]
        relay: RelayArgs,
        /// New owner-only file. Transfer it securely to this one host.
        #[arg(long, short)]
        output: PathBuf,
    },
    /// Share selected local apps through an outbound JWM terminal route.
    Host {
        /// Owner-only invitation from "terminal invite" on the gateway.
        #[arg(long)]
        invite: PathBuf,
        /// Comma-separated anvil,forge,ember,frost,aether or all.
        #[arg(long, value_parser = apps)]
        apps: Selection,
        /// Permit writes if the app and gateway also allow them.
        #[arg(long)]
        allow_input: bool,
        /// Allow native windows and tabs for the selected apps, also requires gateway opt-in.
        #[arg(long, requires = "allow_input")]
        allow_open: bool,
    },
    /// Revoke the saved terminal browser for this route, including live access.
    Forget {
        #[arg(long, value_name = "ID[@HOST[:PORT]]")]
        relay: relay_setup::RelayRoute,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct Selection(BTreeSet<App>);

fn apps(value: &str) -> Result<Selection, String> {
    if value == "all" {
        return Ok(Selection(APPS.into_iter().collect()));
    }
    let mut selected = BTreeSet::new();
    for name in value.split(',') {
        let app = APPS
            .into_iter()
            .find(|app| app.name() == name)
            .ok_or("choose anvil,forge,ember,frost,aether or all")?;
        if !selected.insert(app) {
            return Err(format!("duplicate application {name}"));
        }
    }
    Ok(Selection(selected))
}

#[derive(Debug, Args)]
#[command(
    group(clap::ArgGroup::new("remote_phone").args(["relay", "via_phone"])),
    after_help = "On Wi-Fi: jwm-remote terminal serve --apps all --allow-lan --allow-input\nVia JWM: jwm-remote terminal serve --relay phone@relay.example.org:48221 --peer office --apps all --remember --allow-input\nOnly the chosen live PTYs are shared unless --allow-open is set. Input can run commands as their owner. Ctrl+C stops sharing."
)]
pub(crate) struct Serve {
    /// Local machine label, using JWM ID syntax.
    #[arg(long, default_value = "local", value_name = "ID")]
    name: String,
    /// Share these local apps. Omit for a gateway with only remote peers.
    #[arg(long, value_parser = apps)]
    apps: Option<Selection>,
    /// Invited machine on the same relay. Repeat for more machines.
    #[arg(long, requires = "relay", value_name = "ID")]
    peer: Vec<String>,
    /// View one invited machine on loopback only. Uses the default relay key,
    /// without registering a public phone endpoint or sharing local terminals.
    #[arg(long, value_name = "ID[@HOST[:PORT]]",
        conflicts_with_all = ["apps", "peer", "relay", "allow_lan", "remember", "public_host"])]
    view_peer: Option<relay_setup::RelayRoute>,
    /// Listen on one IPv4 address. Defaults to loopback port 48222.
    #[arg(long, conflicts_with = "relay", value_name = "IP:PORT")]
    listen: Option<SocketAddrV4>,
    /// Opt in to one private Wi-Fi/LAN address.
    #[arg(long, conflicts_with = "relay")]
    allow_lan: bool,
    #[command(flatten)]
    relay: RelayArgs,
    /// Share the existing JWM phone-access port at /terminal/connect. Separate pairing.
    #[arg(long, requires = "apps", conflicts_with_all = [
        "listen", "allow_lan", "view_peer", "peer", "public_host", "relay_key_file", "cert", "tls_key"
    ])]
    via_phone: bool,
    /// Allow the paired terminal browser to use PTYs while JWM is locked.
    #[arg(long, requires_all = ["via_phone", "remember"], conflicts_with_all = [
        "relay", "listen", "allow_lan", "view_peer", "peer", "public_host", "relay_key_file", "cert", "tls_key"
    ])]
    allow_locked: bool,
    /// Public DNS name or IPv4 for the relay URL and certificate.
    #[arg(long, requires = "relay", value_parser = super::public_host)]
    public_host: Option<String>,
    /// Remember a browser after QR pairing for this exact route and scope.
    #[arg(long, requires = "remote_phone")]
    remember: bool,
    /// Permit PTY input. Read-only unless every participant opts in.
    #[arg(long)]
    allow_input: bool,
    /// Allow native windows and tabs. A remote host must also opt in.
    #[arg(long, requires = "allow_input")]
    allow_open: bool,
    /// PEM certificate chain trusted by the phone.
    #[arg(long, requires = "tls_key", value_name = "PATH")]
    cert: Option<PathBuf>,
    /// Owner-only PEM private key for --cert.
    #[arg(long, requires = "cert", value_name = "PATH")]
    tls_key: Option<PathBuf>,
    /// Show pairing and a Stop button in an X11 window. No desktop capture.
    #[arg(long, conflicts_with = "pair_file")]
    gui: bool,
    /// Write the short-lived invitation to a new private JSON file instead of a TTY.
    #[arg(long, value_name = "PATH")]
    pair_file: Option<PathBuf>,
}

fn terminal_dir() -> RemoteResult<PathBuf> {
    let dir = relay_setup::current_remote_dir()?;
    ensure_private_dir(&dir)?;
    let dir = dir.join("terminals");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn phone_dir(target: &RelayTarget) -> RemoteResult<PathBuf> {
    let dir = terminal_dir()?.join("phones");
    ensure_private_dir(&dir)?;
    let dir = dir.join(device::digest(target.as_str()));
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn endpoint(args: &RelayArgs) -> RemoteResult<(RelayTarget, PathBuf)> {
    let Endpoint::Relay {
        target, key_file, ..
    } = args.endpoint(None)?
    else {
        return Err("select a terminal relay with --relay ID@HOST:PORT".into());
    };
    Ok((target, key_file))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Invitation {
    jterm_version: u8,
    target: RelayTarget,
    relay_key: Zeroizing<Vec<u8>>,
    terminal_key: Zeroizing<Vec<u8>>,
}

impl Invitation {
    fn route(&self) -> RemoteResult<Route> {
        if self.jterm_version != 1 {
            return Err("unsupported terminal invitation version".into());
        }
        Route::new(&self.target, &self.relay_key, &self.terminal_key)
    }
}

fn save_new(path: &Path, data: &impl Serialize) -> RemoteResult<()> {
    // A bare filename has an empty parent. Use "." for directory fsync.
    device::save(&std::env::current_dir()?.join(path), data, false)
}

fn invite(relay: RelayArgs, output: PathBuf) -> RemoteResult<()> {
    let (target, key_file) = endpoint(&relay)?;
    let relay_key = Zeroizing::new(load_key_file(&key_file)?);
    let dir = terminal_dir()?;
    if target.id().len() > 43 {
        return Err("terminal ID must be at most 43 characters".into());
    }
    let (_, terminal_key, reused) = relay_setup::host_key_for_invite(&dir, target.id())?;
    let invite = Invitation {
        jterm_version: 1,
        target,
        relay_key,
        terminal_key,
    };
    invite.route()?;
    save_new(&output, &invite)?;
    eprintln!(
        "Private invitation for {} written to {}. Transfer securely and keep mode 600.",
        invite.target.id(),
        output.display()
    );
    if reused {
        eprintln!("Reused the existing terminal host key for this machine ID.");
    }
    Ok(())
}

#[derive(Debug)]
enum ShareConflict {
    Application(App),
    Address(SocketAddrV4),
}

impl std::fmt::Display for ShareConflict {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Application(app) => write!(
                out,
                "{} is already shared in this session. Check 'jwm-remote terminal access status' or close the previous temporary share.",
                app.name(),
            ),
            Self::Address(addr) => write!(
                out,
                "{addr} is already in use. Check the previous sharing window or select another port with --listen {}:0.",
                addr.ip(),
            ),
        }
    }
}

impl std::error::Error for ShareConflict {}

impl ShareConflict {
    fn explain(&self) -> RemoteResult<()> {
        let guide = &crate::picker_ui::ZH_CN;
        match self {
            Self::Application(app) => guide.notice(
                "已有终端共享",
                &format!(
                    "{} 已在共享，原连接保持不变。\n如果开通了公网远控，请在已配对的手机上打开五终端书签。\n运行 jterm-phone status 可查看状态和地址。\n如需切换，请先暂停公网远控或关闭之前的临时共享窗口。",
                    app.name(),
                ),
            ),
            Self::Address(addr) => guide.notice(
                "共享端口已被占用",
                &format!(
                    "{addr} 正在使用中。\n请检查之前打开的共享窗口。若是其他程序占用端口，可用下方参数自动选择空闲端口。\n\n--listen {}:0",
                    addr.ip(),
                ),
            ),
        }
    }
}

pub(crate) fn run(action: Action) -> RemoteResult<()> {
    match action {
        Action::Session { action } => session::run(action),
        Action::Serve(args) => {
            let gui = args.gui;
            let result = serve(args);
            // Drop this attempt's sockets and reservations before waiting for
            // the user. Preserve the original CLI error if no display is up.
            if gui
                && let Err(error) = &result
                && let Some(conflict) = error.downcast_ref::<ShareConflict>()
            {
                let _ = conflict.explain();
            }
            result
        }
        Action::Access { action } => access::run(action),
        Action::Invite { relay, output } => invite(relay, output),
        Action::Forget { relay } => {
            let target = relay.resolve(relay_setup::current_remote_dir)?;
            let dir = phone_dir(&target)?;
            let lock = fs::File::open(&dir)?;
            lock.lock()?;
            match fs::remove_file(dir.join("paired.json")) {
                Ok(()) => eprintln!("Terminal browser revoked."),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    eprintln!("No saved terminal browser for this route.")
                }
                Err(e) => return Err(e.into()),
            }
            Ok(())
        }
        Action::Host {
            invite,
            apps,
            allow_input,
            allow_open,
        } => {
            let invitation: Invitation =
                device::read(&invite)?.ok_or("missing terminal invitation")?;
            let route = invitation.route()?;
            let stop = Arc::new(AtomicBool::new(false));
            for signal in [SIGINT, SIGTERM, SIGHUP] {
                flag::register(signal, stop.clone())?;
            }
            let local = Local::serve(&apps.0, allow_input, stop.clone())?;
            local.directory.allow_open(allow_open, &apps.0, false);
            eprintln!(
                "JTerm • {} • {} • {} • Ctrl+C to stop",
                invitation.target.id(),
                names(&apps.0),
                mode(allow_input, allow_open)
            );
            let result = route.serve(&stop, |request| local.directory.handle(request));
            stop.store(true, Ordering::Release);
            result
        }
    }
}

fn mode(input: bool, opening: bool) -> &'static str {
    if input && opening {
        "PTY input and native windows/tabs enabled"
    } else if input {
        "PTY input enabled"
    } else {
        "read only"
    }
}

fn names(apps: &BTreeSet<App>) -> String {
    apps.iter()
        .map(|app| app.name())
        .collect::<Vec<_>>()
        .join(",")
}

fn peer_key(dir: &Path, id: &str) -> RemoteResult<Zeroizing<Vec<u8>>> {
    relay_setup::validate_id(id)?;
    let path = relay_setup::peer_key_path(dir, id);
    Ok(Zeroizing::new(load_key_file(&path).map_err(|e| {
        format!("missing or invalid terminal key for {id}, run terminal invite first ({e})")
    })?))
}

enum Entry {
    Own(Incoming, Arc<rustls::ServerConfig>),
    Shared(Box<shared::Route>),
}

fn serve(args: Serve) -> RemoteResult<()> {
    let Serve {
        name,
        apps,
        peer,
        view_peer,
        listen,
        allow_lan,
        relay,
        via_phone,
        allow_locked,
        public_host,
        remember,
        allow_input,
        allow_open,
        cert,
        tls_key,
        gui,
        pair_file,
    } = args;
    let selected = apps.map(|selection| selection.0).unwrap_or_default();
    if selected.is_empty() && peer.is_empty() && view_peer.is_none() {
        return Err("select --apps, --peer or --view-peer".into());
    }
    if peer.len() > 16 {
        return Err("a gateway supports up to 16 remote machines".into());
    }
    relay_setup::validate_id(&name)?;
    let args = PhoneArgs {
        listen,
        allow_lan,
        relay,
        public_host,
        remember,
        allow_input,
        cert,
        tls_key,
        ..Default::default()
    };
    let mut device = None;
    let mut routes = BTreeMap::new();
    let (entry, fingerprint, authority) = if via_phone {
        let route = access::ready_route()?;
        if remember {
            let profile =
                access::Profile::new(name.clone(), selected.clone(), allow_input, allow_locked)?;
            device = Some(profile.device(&route)?);
        }
        let fingerprint = route.fingerprint.clone();
        let authority = route.authority.clone();
        (
            Entry::Shared(Box::new(route.reserve()?)),
            fingerprint,
            authority,
        )
    } else if args.relay.relay.is_some() {
        let (target, key_file) = endpoint(&args.relay)?;
        let host = match &args.public_host {
            Some(host) => host.clone(),
            None => super::public_host(
                target
                    .address()
                    .rsplit_once(':')
                    .ok_or("missing relay port")?
                    .0,
            )?,
        };
        let dir = remember.then(|| phone_dir(&target)).transpose()?;
        let (config, fingerprint) = super::server_config(&args, &host, dir.as_deref())?;
        let mut scope = format!("jterm-v1\n{name}\n{}\n{allow_input}", names(&selected));
        if allow_open {
            scope.push_str("\nallow-open");
        }
        if !peer.is_empty() {
            let keys = terminal_dir()?;
            let relay_key = Zeroizing::new(load_key_file(&key_file)?);
            let mut ids = peer;
            ids.sort();
            for id in ids {
                if (!selected.is_empty() && id == name) || routes.contains_key(&id) {
                    return Err(format!("duplicate machine ID {id}").into());
                }
                let key = peer_key(&keys, &id)?;
                let machine = format!("{id}@{}", target.address()).parse::<RelayTarget>()?;
                scope.push_str(&format!("\n{id}\n{}", device::digest(&*key)));
                routes.insert(id, Route::new(&machine, &relay_key, &key)?);
            }
        }
        let relay = PhoneRelay::connect(target.clone(), &key_file)?;
        let authority = super::authority(&host, relay.port());
        if let Some(dir) = dir {
            device = Some(device::Device::load(
                &dir,
                &target,
                &authority,
                &fingerprint,
                Some(device::digest(scope)),
                allow_input,
            )?);
        }
        (
            Entry::Own(Incoming::Relay(Box::new(relay)), config),
            fingerprint,
            authority,
        )
    } else {
        let addr = if gui && args.allow_lan && args.listen.is_none() {
            let Some(ip) = super::setup::wifi_address(
                "选择与手机同一网络的电脑地址",
                &crate::picker_ui::ZH_CN,
            )?
            else {
                return Ok(());
            };
            SocketAddrV4::new(ip, super::DEFAULT_PORT)
        } else {
            super::address(&args)?
        };
        if let Some(peer) = view_peer {
            if !addr.ip().is_loopback() {
                return Err("--view-peer requires a loopback address".into());
            }
            let dir = relay_setup::current_remote_dir()?;
            let target = peer.resolve(|| Ok(dir.clone()))?;
            let relay_key = Zeroizing::new(load_key_file(&relay_setup::relay_key_path(&dir))?);
            let key = peer_key(&terminal_dir()?, target.id())?;
            routes.insert(
                target.id().to_owned(),
                Route::new(&target, &relay_key, &key)?,
            );
        }
        let host = addr.ip().to_string();
        let (config, fingerprint) = super::server_config(&args, &host, None)?;
        let listener = match TcpListener::bind(addr) {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                return Err(ShareConflict::Address(addr).into());
            }
            result => result?,
        };
        let authority = super::authority(&host, listener.local_addr()?.port());
        (
            Entry::Own(Incoming::Local(listener), config),
            fingerprint,
            authority,
        )
    };
    let stop = Arc::new(AtomicBool::new(false));
    let local = Local::serve(&selected, allow_input, stop.clone())?;
    local.directory.allow_open(allow_open, &selected, false);
    let mut machines = BTreeMap::new();
    if !selected.is_empty() {
        machines.insert(name, local.directory.clone());
    }
    for (id, route) in routes {
        let remote = Directory::new(allow_input, true);
        remote.allow_open(allow_open, &BTreeSet::new(), false);
        remote.follow(route, stop.clone())?;
        machines.insert(id, remote);
    }
    let pin = format!("{:08}", rand::random_range(0..100_000_000u32));
    let address = if via_phone {
        access::bookmark(&authority)
    } else {
        format!("https://{authority}/connect")
    };
    eprintln!(
        "JTerm • {} • {} • Ctrl+C to stop",
        machines.keys().cloned().collect::<Vec<_>>().join(", "),
        mode(allow_input, allow_open)
    );
    let mut window = None;
    if !gui {
        eprintln!("{address}\nCertificate SHA-256: {fingerprint}");
    }
    let relay_id = match &entry {
        Entry::Shared(route) => Some(route.target.id()),
        Entry::Own(..) => args.relay.relay.as_ref().map(|route| route.id()),
    };
    let trusted = device.as_ref().is_some_and(device::Device::trusted);
    // The desktop relay can stay online for a separately authorized lock
    // keyboard. Presence of that route alone cannot authorize an invitation
    // or a new window on the lock screen.
    if via_phone && (gui || !trusted) {
        super::lock::LockGuard::require_jwm()?;
    }
    if trusted {
        eprintln!("Waiting for the paired browser.");
        if gui {
            window = Some(PhoneWindow::terminal_standby(
                relay_id.ok_or("remembered access requires a relay")?,
                allow_input,
            )?);
        }
    } else {
        let url = Zeroizing::new(match device.as_ref().and_then(device::Device::ticket) {
            Some(ticket) => format!("{address}#pair={ticket}"),
            None => address,
        });
        if gui {
            let loopback = match &entry {
                Entry::Own(Incoming::Local(listener), _) => {
                    listener.local_addr()?.ip().is_loopback()
                }
                _ => false,
            };
            window = Some(PhoneWindow::new(
                &url,
                if via_phone {
                    PhoneCode::SharedTerminals(&pin)
                } else {
                    PhoneCode::Terminals(&pin)
                },
                &fingerprint,
                allow_input,
                relay_id,
                loopback,
            )?);
        } else if let Some(path) = pair_file {
            save_new(
                &path,
                &serde_json::json!({"url":url.as_str(), "pin":pin, "fingerprint":fingerprint}),
            )?;
            eprintln!(
                "Private 2-minute invitation written to {}. Remove it after pairing.",
                path.display()
            );
        } else if via_phone {
            return Err(
                "first pairing through JWM requires --gui or --pair-file PATH to keep the invitation out of terminal history"
                    .into(),
            );
        } else if io::stderr().is_terminal() {
            let qr = QrCode::new(url.as_bytes())?.render::<Dense1x2>().build();
            for line in qr.lines() {
                eprintln!("\x1b[30;107m{line}\x1b[0m");
            }
            if remember {
                eprintln!("Scan to remember this browser. PIN access lasts one session.");
            }
            eprintln!("Verify the certificate. Pair within 2 minutes • 5 attempts • PIN: {pin}");
        } else {
            return Err(
                "pairing requires an interactive TTY, --gui or --pair-file PATH for a private invitation"
                    .into(),
            );
        }
    }
    if allow_open && let Some(dialog) = &mut window {
        dialog.show_terminal_open_permission();
    }
    let mut gateway = Gateway::new(pin, device, machines, allow_input);
    gateway.window = window;
    gateway.relayed = relay_id.is_some();
    match entry {
        Entry::Own(incoming, config) => {
            transport::serve_terminals(incoming, config, &authority, gateway, &stop)
        }
        Entry::Shared(route) => route.serve(gateway, &stop, allow_locked),
    }
}

pub(super) fn asset(path: &str) -> (u16, &'static str, &'static [u8]) {
    match path {
        "/" | "/connect" => (
            200,
            "text/html; charset=utf-8",
            include_bytes!("index.html"),
        ),
        "/terminal.css" => (
            200,
            "text/css; charset=utf-8",
            include_bytes!("terminal.css"),
        ),
        "/terminal.js" => (
            200,
            "text/javascript; charset=utf-8",
            include_bytes!("terminal.js"),
        ),
        "/icon.svg" => (200, "image/svg+xml", include_bytes!("icon.svg")),
        "/app.webmanifest" => (
            200,
            "application/manifest+json",
            include_bytes!("app.webmanifest"),
        ),
        _ => (404, "text/plain", &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phone::http::{read_request, read_terminal_request};

    #[test]
    fn viewer_uses_loopback_without_a_phone_route_or_local_shares() {
        use clap::Parser;
        let parse = |extra: &[&str]| {
            crate::Cli::try_parse_from(
                [
                    "jwm-remote",
                    "terminal",
                    "serve",
                    "--view-peer",
                    "home@relay.example",
                ]
                .into_iter()
                .chain(extra.iter().copied()),
            )
        };
        let crate::Command::Terminal {
            action: Action::Serve(args),
        } = parse(&["--listen", "127.0.0.1:0"]).unwrap().command
        else {
            panic!()
        };
        assert!(!args.allow_input && !args.remember && args.apps.is_none());
        assert!(args.relay.relay.is_none());
        for extra in [
            &["--allow-lan"][..],
            &["--apps", "all"],
            &["--relay", "mobile"],
            &["--peer", "other"],
            &["--remember"],
            &["--view-peer", "other"],
        ] {
            assert!(parse(extra).is_err());
        }
        let crate::Command::Terminal { action } =
            parse(&["--listen", "192.168.1.1:443"]).unwrap().command
        else {
            panic!()
        };
        assert!(run(action).unwrap_err().to_string().contains("loopback"));
    }

    #[test]
    fn new_windows_are_an_explicit_addition_to_input_at_each_hop() {
        use clap::Parser;
        for args in [
            &["serve", "--apps", "all"][..],
            &["host", "--invite", "test.jterm", "--apps", "all"],
        ] {
            let parse = |extra: &[&str]| {
                crate::Cli::try_parse_from(
                    ["jwm-remote", "terminal"]
                        .into_iter()
                        .chain(args.iter().copied())
                        .chain(extra.iter().copied()),
                )
            };
            assert!(parse(&["--allow-open"]).is_err());
            let allows = |cmd: crate::Cli| match cmd.command {
                crate::Command::Terminal {
                    action: Action::Serve(s),
                } => s.allow_open,
                crate::Command::Terminal {
                    action: Action::Host { allow_open, .. },
                } => allow_open,
                _ => panic!(),
            };
            assert!(!allows(parse(&["--allow-input"]).unwrap()));
            assert!(allows(parse(&["--allow-input", "--allow-open"]).unwrap()));
        }
    }

    #[test]
    fn strict_app_selection_and_invitation_versions() {
        for choice in [
            "",
            "all,ember",
            "shell",
            "anvil,anvil",
            "ember,",
            "aether/..",
        ] {
            assert!(apps(choice).is_err());
        }
        assert_eq!(apps("all").unwrap().0.len(), 5);
        assert_eq!(
            apps("ember,forge").unwrap().0,
            BTreeSet::from([App::Ember, App::Forge])
        );
        let mut invitation = Invitation {
            jterm_version: 1,
            target: "office@relay.example:48221".parse().unwrap(),
            relay_key: Zeroizing::new(vec![1; 32]),
            terminal_key: Zeroizing::new(vec![2; 32]),
        };
        assert!(invitation.route().is_ok());
        invitation.jterm_version = 2;
        assert!(invitation.route().is_err());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("invite.jterm");
        save_new(&file, &invitation).unwrap();
        assert!(save_new(&file, &invitation).is_err());
        assert_eq!(
            device::read::<Invitation>(&file)
                .unwrap()
                .unwrap()
                .target
                .id(),
            "office"
        );
    }

    #[test]
    fn catalog_validator_is_bounded_and_only_for_terminal_lists() {
        for (path, value) in [
            ("list", "-1"),
            ("list", "4294967296"),
            ("list", "00000000000"),
            ("list", "2\r\nX-JTerm-Catalog: 1"),
            ("disconnect", "1"),
            ("challenge", "1"),
        ] {
            let data = format!(
                "POST /{path} HTTP/1.1\r\nHost: phone\r\nOrigin: https://phone\r\nContent-Type: application/json\r\nX-JTerm-Catalog: {value}\r\n\r\n"
            );
            assert!(read_terminal_request(&mut data.as_bytes(), "phone").is_err());
            assert!(read_request(&mut data.as_bytes(), "phone").is_err());
        }
    }

    #[test]
    fn desktop_and_terminal_have_disjoint_http_contracts() {
        let packet = |path: &str, len: usize, host: &str| {
            format!(
                "POST /{path} HTTP/1.1\r\nHost: phone\r\nOrigin: https://{host}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\n\r\n{}",
                "x".repeat(len)
            )
        };
        for path in [
            "join",
            "direct",
            "files",
            "clipboard",
            "audio",
            "stream",
            "wake",
            "input?x=y",
        ] {
            assert!(
                read_terminal_request(&mut packet(path, 0, "phone").as_bytes(), "phone").is_err()
            );
        }
        let lock_keys = packet("lock-keys", 1, "phone");
        assert!(read_request(&mut lock_keys.as_bytes(), "phone").is_ok());
        assert!(read_terminal_request(&mut lock_keys.as_bytes(), "phone").is_err());
        for (path, len) in [("frame", 10), ("input", 8000), ("list", 0), ("open", 380)] {
            let p = packet(path, len, "phone");
            assert!(read_terminal_request(&mut p.as_bytes(), "phone").is_ok());
            assert!(read_request(&mut p.as_bytes(), "phone").is_err());
            assert!(
                read_terminal_request(&mut packet(path, len, "other").as_bytes(), "phone").is_err()
            );
        }
        for (path, len) in [
            ("frame", 0),
            ("input", 16385),
            ("open", 0),
            ("open", 1025),
            ("challenge", 1),
            ("list", 1),
        ] {
            assert!(
                read_terminal_request(&mut packet(path, len, "phone").as_bytes(), "phone").is_err()
            );
        }
        for path in [
            "/",
            "/terminal.css",
            "/terminal.js",
            "/icon.svg",
            "/app.webmanifest",
            "/connect",
        ] {
            let get = format!("GET {path} HTTP/1.1\r\nHost: phone\r\n\r\n");
            let parsed = read_terminal_request(&mut get.as_bytes(), "phone").unwrap();
            let response = asset(&parsed.path);
            assert_eq!(response.0, 200);
            assert!(!response.2.is_empty());
        }
    }
}
