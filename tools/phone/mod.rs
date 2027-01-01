//! Foreground phone sharing and opt-in access for remembered browsers.
//! Only the local user chooses the display and input permissions.
pub(super) mod access;
mod device;
#[cfg(feature = "remote-direct")]
mod direct;
mod files;
mod http;
pub(crate) mod join;
pub(crate) mod lock;
mod lock_keyboard;
mod media;
mod permissions;
mod pinned;
mod services;
mod session;
mod setup;
mod shared;
mod shortcuts;
pub(crate) mod terminal;
mod transport;
pub(crate) mod wake;

use super::{RelayArgs, picker_ui::PhoneWindow};
use clap::Args;
use jwm::remote::RemoteResult;
use jwm::remote::relay::{Endpoint, PhoneRelay};
use jwm::remote::relay_setup::{current_remote_dir, relay_key_path};
use nix::net::if_::InterfaceFlags;
use qrcode::{QrCode, render::unicode::Dense1x2};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject};
pub(super) use setup::{PairedBrowser, share_dialog};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use transport::Incoming;

const DEFAULT_PORT: u16 = 48222;

// Hub dialogs grab the keyboard. Do not show a notice over a lock screen
// or reopen the picker after a termination request.
pub(super) fn can_return_to_hub() -> bool {
    !transport::exit_requested() && lock::LockGuard::detect().is_ok()
}

#[derive(Debug, Args, Default)]
#[command(
    after_help = "On a trusted Wi-Fi network: jwm-remote phone --allow-lan --allow-input\nVia a phone-enabled relay: jwm-remote phone --relay home@relay.example.org --relay-key-file relay.key --remember --allow-input\nVerify the certificate. Scan to pair in remembered mode, or enter the PIN for one session. Ctrl+C stops sharing.\nA monitor limits the picture and pointer. Keyboard input goes to the focused window. On JWM Wayland, use the local keyboard to approve control with Ctrl+Shift+F12."
)]
pub(super) struct PhoneArgs {
    /// Show the QR, PIN and Stop button on the local X11 or JWM Wayland desktop.
    #[arg(long)]
    gui: bool,
    /// One local IPv4 address and port. Defaults to 127.0.0.1:48222 or a single private LAN address with --allow-lan.
    #[arg(long, value_name = "IP:PORT", conflicts_with = "relay")]
    listen: Option<SocketAddrV4>,
    /// Share on a private network. Never binds a wildcard or public address.
    #[arg(long, conflicts_with = "relay")]
    allow_lan: bool,
    #[command(flatten)]
    relay: RelayArgs,
    /// Pair a browser by QR. Use phone-access add-browser for more browsers.
    /// Run again with the same route and scope to reuse the pairing.
    #[arg(long, requires = "relay", conflicts_with = "forget")]
    remember: bool,
    /// Revoke all saved browsers for this relay route.
    #[arg(long, requires = "relay", conflicts_with_all = ["gui", "allow_input", "monitor", "cert", "public_host"])]
    forget: bool,
    /// Public DNS name or IPv4 for the phone's HTTPS URL and certificate.
    /// Defaults to the relay host. The server supplies the port.
    #[arg(long, requires = "relay", value_name = "HOST", value_parser = public_host)]
    public_host: Option<String>,
    /// Grant pointer and keyboard control. Omit for view-only.
    #[arg(long)]
    allow_input: bool,
    /// Optional services for a temporary control session. For remembered
    /// browsers use phone-access set-permissions.
    #[command(flatten)]
    permissions: permissions::Permissions,
    /// Share only this active monitor (default: entire desktop).
    #[arg(long, value_name = "NAME")]
    monitor: Option<String>,
    /// PEM certificate chain trusted by the phone. Default: temporary self-signed certificate.
    #[arg(long, requires = "tls_key", value_name = "PATH")]
    cert: Option<PathBuf>,
    /// Owner-only PEM key for --cert.
    #[arg(long, requires = "cert", value_name = "PATH")]
    tls_key: Option<PathBuf>,
}

fn address(args: &PhoneArgs) -> RemoteResult<SocketAddrV4> {
    if let Some(address) = args.listen {
        if address.ip().is_loopback() || (args.allow_lan && address.ip().is_private()) {
            return Ok(address);
        }
        return Err(
            "phone sharing requires loopback or --allow-lan with one private IPv4 address".into(),
        );
    }
    if !args.allow_lan {
        return Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, DEFAULT_PORT));
    }
    choose_lan(&lan_addresses()?)
}

fn choose_lan(private: &[Ipv4Addr]) -> RemoteResult<SocketAddrV4> {
    match private {
        [ip] => Ok(SocketAddrV4::new(*ip, DEFAULT_PORT)),
        [] => Err("no active private IPv4 interface for phone sharing".into()),
        _ => {
            let choices = private
                .iter()
                .map(|ip| format!("--listen {ip}:{DEFAULT_PORT}"))
                .collect::<Vec<_>>()
                .join(" or ");
            Err(format!("choose the phone's network with {choices}").into())
        }
    }
}

// Administrative UP alone also includes disconnected Ethernet ports and
// empty container bridges. A listener there cannot reach a phone on Wi-Fi.
fn lan_candidate(flags: InterfaceFlags, ip: Ipv4Addr) -> bool {
    flags.contains(InterfaceFlags::IFF_UP | InterfaceFlags::IFF_RUNNING)
        && !flags.contains(InterfaceFlags::IFF_LOOPBACK)
        && ip.is_private()
}

fn lan_addresses() -> RemoteResult<Vec<Ipv4Addr>> {
    Ok(lan_interfaces()?.into_iter().map(|(ip, _)| ip).collect())
}

fn lan_interfaces() -> RemoteResult<Vec<(Ipv4Addr, String)>> {
    let mut private: Vec<_> = nix::ifaddrs::getifaddrs()?
        .filter_map(|iface| {
            let ip = iface.address?.as_sockaddr_in()?.ip();
            lan_candidate(iface.flags, ip).then_some((ip, iface.interface_name))
        })
        .collect();
    private.sort_unstable();
    private.dedup_by_key(|item| item.0);
    Ok(private)
}

// Use a canonical browser host for certificate generation, QR and same-origin
// validation. Never interpolate arbitrary routing strings into the HTTPS URL.
pub(crate) fn public_host(value: &str) -> Result<String, String> {
    if let Ok(ip) = value.parse::<Ipv4Addr>()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
    {
        return Ok(ip.to_string());
    }
    let valid_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let last = value.rsplit('.').next().unwrap_or_default();
    if value.len() > 253
        || !value.split('.').all(valid_label)
        || last.bytes().all(|b| b.is_ascii_digit())
        || last
            .to_ascii_lowercase()
            .strip_prefix("0x")
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(
            "use --public-host with a DNS name or IPv4 address, without scheme, port or path"
                .into(),
        );
    }
    Ok(value.to_ascii_lowercase())
}

fn authority(host: &str, port: u16) -> String {
    if port == 443 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    }
}

fn server_config(
    args: &PhoneArgs,
    host: &str,
    dir: Option<&Path>,
) -> RemoteResult<(Arc<ServerConfig>, String)> {
    let (chain, key) = match (&args.cert, &args.tls_key) {
        (Some(cert), Some(key)) => {
            let key = std::fs::File::open(key)?;
            let metadata = key.metadata()?;
            if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
                return Err("phone TLS key must be private (chmod 600)".into());
            }
            let chain = CertificateDer::pem_file_iter(cert)?.collect::<Result<Vec<_>, _>>()?;
            (chain, PrivateKeyDer::from_pem_reader(key)?)
        }
        (None, None) => {
            let create = || -> RemoteResult<device::Identity> {
                let signing_key = rcgen::KeyPair::generate()?;
                let now = SystemTime::now();
                let mut params = rcgen::CertificateParams::new(vec![host.to_owned()])?;
                params
                    .distinguished_name
                    .push(rcgen::DnType::CommonName, "JWM Remote");
                params.not_before = (now - Duration::from_secs(300)).into();
                let lifetime = if dir.is_some() { 365 * 86400 } else { 3600 };
                let expires = now + Duration::from_secs(lifetime);
                params.not_after = expires.into();
                params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
                let cert = params.self_signed(&signing_key)?;
                Ok(device::Identity {
                    certificate: cert.der().to_vec(),
                    key: signing_key.serialize_der().into(),
                    expires,
                })
            };
            let identity = match dir {
                Some(dir) => device::identity(dir, host, create)?,
                None => create()?,
            };
            (
                vec![CertificateDer::from(identity.certificate)],
                PrivatePkcs8KeyDer::from(identity.key.to_vec()).into(),
            )
        }
        _ => return Err("--cert and --tls-key must be supplied together".into()),
    };
    let fingerprint = Sha256::digest(chain.first().ok_or("missing TLS certificate")?);
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(chain, key)?;
    let mut hex = String::with_capacity(64);
    for byte in fingerprint {
        write!(hex, "{byte:02x}")?;
    }
    Ok((Arc::new(config), hex))
}

pub(super) fn run(args: PhoneArgs) -> RemoteResult<()> {
    if !args.permissions.empty() {
        if args.remember || args.forget || !args.allow_input {
            return Err("Extra services require --allow-input for a temporary session. For saved browsers use phone-access set-permissions.".into());
        }
        args.permissions.check()?;
    }
    if args.gui
        && args.remember
        && let Some(access) = access::read()?
        && let Endpoint::Relay { target, .. } = args.relay.endpoint(None)?
        && target.as_str() == access.target
    {
        lock::LockGuard::require_jwm()?;
        return setup::manage(&access);
    }
    run_share(args, Start::Manual)
}

enum Start {
    Manual,
    Reopen,
    AddBrowser,
    Automatic(access::Access, lock::LockGuard, ServiceMode),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ServiceMode {
    Desktop,
    LockedKeyboard,
    LockedTerminals,
}

fn run_share(args: PhoneArgs, start: Start) -> RemoteResult<()> {
    if args.forget {
        let Endpoint::Relay { target, .. } = args.relay.endpoint(None)? else {
            return Err("select a phone relay to forget".into());
        };
        if device::forget(&target)? {
            eprintln!("Phone pairing revoked.");
        } else {
            eprintln!("No saved phone for this relay ID.");
        }
        return Ok(());
    }
    let wayland = crate::wayland_session();
    if wayland && matches!(start, Start::Automatic(..)) {
        return Err("Wayland phone sharing needs confirmation from an unlocked desktop.".into());
    }
    let manual = matches!(start, Start::Manual);
    let adding = matches!(start, Start::AddBrowser);
    let (access, mut guard, mode) = match start {
        Start::Automatic(grant, guard, mode) => (Some(grant), guard, mode),
        _ => (None, lock::LockGuard::detect()?, ServiceMode::Desktop),
    };
    let locked = mode != ServiceMode::Desktop;
    let automatic = access.is_some();
    let mut desktop = session::Desktop::new(args.monitor.clone(), args.allow_input);
    if wayland {
        desktop.native_services(args.permissions.clipboard, args.permissions.audio);
    }
    if !(automatic || wayland && args.remember) {
        desktop.acquire()?;
    }
    let mut device = None;
    let (incoming, config, fingerprint, authority, loopback) = if args.relay.relay.is_some() {
        let Endpoint::Relay {
            target, key_file, ..
        } = args.relay.endpoint(None)?
        else {
            return Err("missing phone relay target".into());
        };
        let host = match &args.public_host {
            Some(name) => name.clone(),
            None => public_host(
                target
                    .address()
                    .rsplit_once(':')
                    .ok_or("missing relay port")?
                    .0,
            )?,
        };
        let dir = args
            .remember
            .then(|| device::directory(&target))
            .transpose()?;
        let (config, fingerprint) = server_config(&args, &host, dir.as_deref())?;
        let relay = PhoneRelay::connect(target.clone(), &key_file)?;
        let authority = authority(&host, relay.port());
        if let Some(dir) = dir {
            let mut paired = device::Device::load(
                &dir,
                &target,
                &authority,
                &fingerprint,
                args.monitor.clone(),
                args.allow_input,
            )?;
            if !manual && !paired.trusted() {
                return Err("The saved pairing or relay address changed. Select Internet relay to scan a new QR.".into());
            }
            if wayland {
                let (clipboard, audio) = paired.desktop_services();
                desktop.native_services(clipboard, audio);
                desktop.acquire()?;
            }
            paired.start_adding = adding;
            if let Some(access) = access {
                paired.use_access(access, locked)?;
            } else if args.cert.is_none() && key_file == relay_key_path(&current_remote_dir()?) {
                paired.remember_route(&target, &host, relay.port());
            }
            device = Some(paired);
        }
        (
            Incoming::Relay(Box::new(relay)),
            config,
            fingerprint,
            authority,
            false,
        )
    } else {
        let addr = address(&args)?;
        let host = addr.ip().to_string();
        let (config, fingerprint) = server_config(&args, &host, None)?;
        let listener = TcpListener::bind(addr)?;
        let port = listener.local_addr()?.port();
        (
            Incoming::Local(listener),
            config,
            fingerprint,
            authority(&host, port),
            addr.ip().is_loopback(),
        )
    };
    let shared = device
        .as_ref()
        .and_then(|phone| phone.access.as_ref())
        .and_then(|grant| {
            // Never interrupt an existing desktop or its keyboard if a local
            // readiness marker is unavailable.
            match shared::Frontend::open(grant, &authority, &fingerprint, locked) {
                Ok(frontend) => Some(frontend),
                Err(_) => {
                    eprintln!("JWM phone terminal sharing is unavailable on this route.");
                    None
                }
            }
        });
    if mode == ServiceMode::LockedTerminals {
        let owner = shared::Locked::new(
            guard,
            device.ok_or("Missing automatic phone route")?,
            shared
                .as_ref()
                .ok_or("Locked terminal sharing unavailable")?,
        )?;
        access::status("Locked · Waiting for paired terminal browser");
        return transport::serve(
            incoming,
            config,
            &authority,
            transport::Handler::LockedTerminals(Box::new(owner)),
            shared,
        );
    }
    if mode == ServiceMode::LockedKeyboard {
        let keyboard =
            lock_keyboard::Keyboard::new(device.ok_or("Missing paired lock keyboard")?, guard)?;
        access::status("Locked · Waiting for paired phone keyboard");
        return transport::serve(
            incoming,
            config,
            &authority,
            transport::Handler::Locked(Box::new(keyboard)),
            shared,
        );
    }
    // Capture setup or relay registration may have taken several round trips.
    // Verify again before revealing the invitation or changing keyboard focus.
    guard.check()?;
    if automatic {
        // No PIN or invitation while waiting. A local Add browser request
        // can open a fresh QR on the unlocked desktop. The
        // session creates its stop strip before issuing a browser token.
        let device = device
            .filter(|d| d.access.is_some())
            .ok_or("Missing saved phone access")?;
        let session =
            session::Session::new(String::new(), desktop, guard, None, true, Some(device));
        access::status("Waiting for phone");
        return transport::serve(
            incoming,
            config,
            &authority,
            transport::Handler::Desktop(Box::new(session)),
            shared,
        );
    }
    let url = if args.remember {
        format!("https://{authority}/connect")
    } else {
        format!("https://{authority}/")
    };
    // The secret exists only in the QR fragment. Never print it in the URL,
    // persist it, or put it in a window property.
    let qr = zeroize::Zeroizing::new(match device.as_ref().and_then(device::Device::ticket) {
        Some(ticket) => format!("{url}#pair={ticket}"),
        None => url.clone(),
    });
    let standby = device.as_ref().is_some_and(device::Device::trusted);
    let pin = format!("{:08}", rand::random_range(0..100_000_000u32));
    let relayed = matches!(incoming, Incoming::Relay(_));
    let window = if args.gui {
        // No PIN, QR or certificate material in the Hub's inherited logs.
        Some(PhoneWindow::new(
            &qr,
            crate::picker_ui::PhoneCode::Temporary(&pin),
            &fingerprint,
            args.allow_input,
            args.relay.relay.as_ref().map(|route| route.id()),
            loopback,
        )?)
    } else {
        announce(&args, loopback, &qr, &fingerprint, &pin, standby)?;
        None
    };
    drop(qr);
    let session = session::Session::new(pin, desktop, guard, window, relayed, device)
        .temporary_permissions(args.permissions);
    transport::serve(
        incoming,
        config,
        &authority,
        transport::Handler::Desktop(Box::new(session)),
        None,
    )
}

fn announce(
    args: &PhoneArgs,
    loopback: bool,
    url: &str,
    fingerprint: &str,
    pin: &str,
    standby: bool,
) -> RemoteResult<()> {
    eprintln!(
        "JWM Remote • {} • Ctrl+C to stop",
        if args.allow_input {
            "pointer + keyboard control"
        } else {
            "view only"
        }
    );
    if let Some(route) = &args.relay.relay {
        eprintln!("Phone relay ID: {}", route.id());
    }
    if loopback {
        eprintln!("Local only. To connect from Wi-Fi, restart with --allow-lan.");
    } else if !standby && io::stderr().is_terminal() {
        let qr = QrCode::new(url.as_bytes())?.render::<Dense1x2>().build();
        for line in qr.lines() {
            eprintln!("\x1b[30;107m{line}\x1b[0m");
        }
    }
    let address = url.split('#').next().unwrap();
    eprintln!("{address}");
    if args.remember {
        eprintln!("Remembered phone mode. Verify the certificate and bookmark this address.");
    } else if args.cert.is_none() {
        eprintln!("Temporary certificate. Verify its fingerprint on the phone before pairing.");
    }
    eprintln!("Certificate SHA-256: {fingerprint}");
    if standby {
        eprintln!("Ready for paired browsers. Ctrl+C stops sharing.");
        return Ok(());
    }
    if args.remember {
        eprintln!("Scan once to remember this browser. PIN access lasts one session only.");
    }
    eprintln!("One phone • pair within 2 minutes • 5 attempts • session up to 30 minutes");
    eprintln!("PIN: {pin}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_ignores_a_disconnected_bridge_but_never_guesses_between_active_lans() {
        let admin = InterfaceFlags::IFF_UP;
        let active = admin | InterfaceFlags::IFF_RUNNING;
        let bridge = Ipv4Addr::new(172, 17, 0, 1);
        let home = Ipv4Addr::new(192, 168, 42, 10);
        assert!(!lan_candidate(admin, bridge));
        assert!(!lan_candidate(InterfaceFlags::IFF_RUNNING, home));
        assert!(!lan_candidate(active | InterfaceFlags::IFF_LOOPBACK, home));
        assert!(!lan_candidate(active, Ipv4Addr::new(203, 0, 113, 1)));
        assert!(lan_candidate(active, home));
        assert_eq!(choose_lan(&[home]).unwrap(), SocketAddrV4::new(home, 48222));
        assert!(choose_lan(&[]).is_err());
        let message = choose_lan(&[bridge, home]).unwrap_err().to_string();
        assert!(message.contains("--listen 172.17.0.1:48222"));
        assert!(message.contains("--listen 192.168.42.10:48222"));
    }

    #[test]
    fn phone_only_shares_an_explicit_private_address_after_opt_in() {
        let mut args = PhoneArgs::default();
        assert_eq!(address(&args).unwrap().to_string(), "127.0.0.1:48222");
        args.listen = Some("192.168.1.2:0".parse().unwrap());
        assert!(address(&args).is_err());
        args.allow_lan = true;
        assert!(address(&args).is_ok());
        for ip in ["0.0.0.0:48222", "224.0.0.1:443", "203.0.113.1:80"] {
            args.listen = Some(ip.parse().unwrap());
            assert!(address(&args).is_err());
        }
    }

    #[test]
    fn browser_url_uses_canonical_host_and_authenticated_port() {
        assert_eq!(public_host("PC.Example.org").unwrap(), "pc.example.org");
        assert_eq!(public_host("203.0.113.5").unwrap(), "203.0.113.5");
        assert_eq!(authority("host.example", 443), "host.example");
        assert_eq!(authority("host.example", 8443), "host.example:8443");
        for invalid in [
            "",
            "https://host",
            "bad/id",
            "host:8443",
            "host?query",
            "host#pin",
            "guest@host",
            r"bad\host",
            "-bad",
            "a..b",
            "[::1]",
            "127.1",
            "0x7f000001",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "bad\nname",
        ] {
            assert!(public_host(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn relay_and_direct_modes_are_disjoint() {
        use crate::Cli;
        use clap::Parser;
        for args in [
            "phone --relay lab@relay.example.org --listen 127.0.0.1:0",
            "phone --relay lab@relay.example.org --allow-lan",
            "phone --public-host mobile.example.org",
            "phone --relay-key-file test.key",
            "phone --remember",
            "phone --forget",
            "phone --relay lab@relay.example.org --remember --forget",
            "phone --relay lab@relay.example.org --forget --allow-input",
            "relay --relay-key-file test.key --phone-id lab",
            "relay --relay-key-file test.key --phone-listen 127.0.0.1:0",
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("jwm-remote").chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
    }
}
