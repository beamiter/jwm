//! One foreground browser session. A phone cannot enable control, choose a
//! different display, provision another viewer, or persist an invitation.
mod http;
mod lock;
mod session;
mod setup;
mod transport;

use super::{RelayArgs, picker_ui::PhoneWindow};
use clap::Args;
use jwm::remote::relay::{Endpoint, PhoneRelay};
use jwm::remote::{RemoteResult, phone_desktop::PhoneDesktop};
use nix::net::if_::InterfaceFlags;
use qrcode::{QrCode, render::unicode::Dense1x2};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject};
pub(super) use setup::share_dialog;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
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
    after_help = "On a trusted Wi-Fi network: jwm-remote phone --allow-lan --allow-input\nVia a phone-enabled relay: jwm-remote phone --relay home@relay.example.org --relay-key-file relay.key --allow-input\nScan the address, verify the certificate and enter the PIN shown here. Ctrl+C stops sharing.\nA monitor limits the picture and pointer. Keyboard input goes to the focused X11 window."
)]
pub(super) struct PhoneArgs {
    /// Show the QR, PIN and Stop button in an X11 window instead of the terminal.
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
    /// Public DNS name or IPv4 for the phone's HTTPS URL and certificate.
    /// Defaults to the relay host. The server supplies the port.
    #[arg(long, requires = "relay", value_name = "HOST", value_parser = public_host)]
    public_host: Option<String>,
    /// Grant pointer and keyboard control. Omit for view-only.
    #[arg(long)]
    allow_input: bool,
    /// Share only this active RandR monitor (default: entire X11 desktop).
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
    let private = lan_addresses()?;
    match private.as_slice() {
        [ip] => Ok(SocketAddrV4::new(*ip, DEFAULT_PORT)),
        [] => Err("no active private IPv4 interface for phone sharing".into()),
        _ => Err(format!(
            "choose the phone's network with --listen IP:{DEFAULT_PORT} from {private:?}"
        )
        .into()),
    }
}

fn lan_addresses() -> RemoteResult<Vec<Ipv4Addr>> {
    let mut private: Vec<_> = nix::ifaddrs::getifaddrs()?
        .filter(|iface| iface.flags.contains(InterfaceFlags::IFF_UP))
        .filter_map(|iface| Some(iface.address?.as_sockaddr_in()?.ip()))
        .filter(Ipv4Addr::is_private)
        .collect();
    private.sort_unstable();
    private.dedup();
    Ok(private)
}

// Use a canonical browser host for certificate generation, QR and same-origin
// validation. Never interpolate arbitrary routing strings into the HTTPS URL.
fn public_host(value: &str) -> Result<String, String> {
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

fn server_config(args: &PhoneArgs, host: &str) -> RemoteResult<(Arc<ServerConfig>, String)> {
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
            let signing_key = rcgen::KeyPair::generate()?;
            let now = SystemTime::now();
            let mut params = rcgen::CertificateParams::new(vec![host.to_owned()])?;
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "JWM Remote");
            params.not_before = (now - Duration::from_secs(300)).into();
            params.not_after = (now + Duration::from_secs(3600)).into();
            params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            let cert = params.self_signed(&signing_key)?;
            let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
            (vec![cert.der().clone()], key.into())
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
    if std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind.eq_ignore_ascii_case("wayland"))
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    {
        return Err("phone sharing requires an X11 session, not Xwayland".into());
    }
    let mut guard = lock::LockGuard::detect()?;
    let desktop = PhoneDesktop::connect(None, args.monitor.as_deref(), args.allow_input)?;
    let (incoming, config, fingerprint, authority, loopback) = if args.relay.relay.is_some() {
        let Endpoint::Relay { target, key_file } = args.relay.endpoint(None)? else {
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
        let (config, fingerprint) = server_config(&args, &host)?;
        let relay = PhoneRelay::connect(target, &key_file)?;
        let authority = authority(&host, relay.port());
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
        let (config, fingerprint) = server_config(&args, &host)?;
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
    // Capture setup or relay registration may have taken several round trips.
    // Verify again before revealing the invitation or changing keyboard focus.
    guard.check()?;
    let url = format!("https://{authority}/");
    let pin = format!("{:08}", rand::random_range(0..100_000_000u32));
    let relayed = matches!(incoming, Incoming::Relay(_));
    let window = if args.gui {
        // No PIN, QR or certificate material in the Hub's inherited logs.
        Some(PhoneWindow::new(
            &url,
            &pin,
            &fingerprint,
            args.allow_input,
            relayed,
            loopback,
        )?)
    } else {
        announce(&args, loopback, &url, &fingerprint, &pin)?;
        None
    };
    let session = session::Session::new(pin, args.allow_input, desktop, guard, window, relayed);
    transport::serve(incoming, config, &authority, session)
}

fn announce(
    args: &PhoneArgs,
    loopback: bool,
    url: &str,
    fingerprint: &str,
    pin: &str,
) -> RemoteResult<()> {
    eprintln!(
        "JWM Remote • {} • Ctrl+C to stop",
        if args.allow_input {
            "pointer + keyboard control"
        } else {
            "view only"
        }
    );
    if loopback {
        eprintln!("Local only. To connect from Wi-Fi, restart with --allow-lan.");
    } else if io::stderr().is_terminal() {
        // Only the public address appears in the QR. Keep the PIN separate.
        let qr = QrCode::new(url.as_bytes())?.render::<Dense1x2>().build();
        for line in qr.lines() {
            eprintln!("\x1b[30;107m{line}\x1b[0m");
        }
    }
    eprintln!("{url}");
    if args.cert.is_none() {
        eprintln!("Temporary certificate. Verify its fingerprint on the phone before pairing.");
    }
    eprintln!("Certificate SHA-256: {fingerprint}");
    eprintln!("One phone • pair within 2 minutes • 5 attempts • session up to 30 minutes");
    eprintln!("PIN: {pin}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
