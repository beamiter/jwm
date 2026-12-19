//! One foreground browser session. A phone cannot enable control, choose a
//! different display, provision another viewer, or persist an invitation.
mod http;
mod lock;
mod session;
mod transport;

use clap::Args;
use jwm::remote::{RemoteResult, phone_desktop::PhoneDesktop};
use nix::net::if_::InterfaceFlags;
use qrcode::{QrCode, render::unicode::Dense1x2};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const DEFAULT_PORT: u16 = 48222;

#[derive(Debug, Args)]
#[command(
    after_help = "On a trusted Wi-Fi network: jwm-remote phone --allow-lan --allow-input\nScan the address, verify the certificate and enter the PIN shown here. Ctrl+C stops sharing.\nA monitor limits the picture and pointer. Keyboard input goes to the focused X11 window."
)]
pub(super) struct PhoneArgs {
    /// One local IPv4 address and port. Defaults to 127.0.0.1:48222 or a single private LAN address with --allow-lan.
    #[arg(long, value_name = "IP:PORT")]
    listen: Option<SocketAddrV4>,
    /// Share on a private network. Never binds a wildcard or public address.
    #[arg(long)]
    allow_lan: bool,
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
    let mut private: Vec<_> = nix::ifaddrs::getifaddrs()?
        .filter(|iface| iface.flags.contains(InterfaceFlags::IFF_UP))
        .filter_map(|iface| Some(iface.address?.as_sockaddr_in()?.ip()))
        .filter(Ipv4Addr::is_private)
        .collect();
    private.sort_unstable();
    private.dedup();
    match private.as_slice() {
        [ip] => Ok(SocketAddrV4::new(*ip, DEFAULT_PORT)),
        [] => Err("no active private IPv4 interface for phone sharing".into()),
        _ => Err(format!(
            "choose the phone's network with --listen IP:{DEFAULT_PORT} from {private:?}"
        )
        .into()),
    }
}

fn server_config(args: &PhoneArgs, ip: Ipv4Addr) -> RemoteResult<(Arc<ServerConfig>, String)> {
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
            let mut params = rcgen::CertificateParams::new(vec![ip.to_string()])?;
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
    let addr = address(&args)?;
    let (config, fingerprint) = server_config(&args, *addr.ip())?;
    let guard = lock::LockGuard::detect()?;
    let desktop = PhoneDesktop::connect(None, args.monitor.as_deref(), args.allow_input)?;
    let listener = TcpListener::bind(addr)?;
    let local = listener.local_addr()?;
    let authority = if local.port() == 443 {
        local.ip().to_string()
    } else {
        local.to_string()
    };
    let url = format!("https://{authority}/");
    let pin = format!("{:08}", rand::random_range(0..100_000_000u32));

    eprintln!(
        "JWM Remote • {} • Ctrl+C to stop",
        if args.allow_input {
            "pointer + keyboard control"
        } else {
            "view only"
        }
    );
    if local.ip().is_loopback() {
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
    let session = session::Session::new(pin, args.allow_input, desktop, guard);
    transport::serve(listener, config, &authority, session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_only_shares_an_explicit_private_address_after_opt_in() {
        let mut args = PhoneArgs {
            listen: None,
            allow_lan: false,
            allow_input: false,
            monitor: None,
            cert: None,
            tls_key: None,
        };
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
}
