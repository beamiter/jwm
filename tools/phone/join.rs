//! Short-lived computer invitations over the existing phone TLS endpoint.
//! The issuing user must keep the private local socket open. No broker,
//! shared directory, browser, or phone pairing file contains desktop keys.
use super::{access, authority, device, public_host};
use base64::prelude::*;
use jwm::remote::{
    RemoteResult,
    relay_setup::{Invite, validate_id},
};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, StreamOwned,
    pki_types::{CertificateDer, ServerName},
};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub(crate) const PREFIX: &str = "jwmjoin1-";
const WINDOW: Duration = Duration::from_secs(120);
const TIMEOUT: Duration = Duration::from_secs(4);
const MAX_INVITE: usize = 1024;

fn address(binding: &str) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!("jwm-join-{}-{binding}", unsafe { libc::geteuid() }))
}

struct Pending {
    socket: UnixStream,
    secret: Zeroizing<String>,
    deadline: Instant,
}

pub(super) struct Gate {
    listener: UnixListener,
    pending: Option<Pending>,
}

impl Gate {
    pub fn bind(binding: &str) -> io::Result<Self> {
        let listener = UnixListener::bind_addr(&address(binding)?)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            pending: None,
        })
    }

    pub fn occupied(&self) -> bool {
        self.pending.is_some()
    }

    // Only an idle, unlocked automatic share accepts an invitation. While a
    // ticket exists no phone can capture its clipboard or operate the UI.
    pub fn poll(&mut self, idle: bool, reserve_display: impl FnOnce() -> bool) -> RemoteResult<()> {
        if let Some(pending) = &mut self.pending
            && (!idle
                || Instant::now() >= pending.deadline
                || !matches!(pending.socket.read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock))
        {
            self.pending = None;
        }
        let mut socket = match self.listener.accept() {
            Ok((socket, _)) => socket,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !idle
            || self.occupied()
            || jwm_ipc_transport::verify_same_user(&socket).is_err()
            || !reserve_display()
        {
            return Ok(());
        }
        socket.set_nonblocking(true)?;
        let secret = Zeroizing::new(jwm::remote::key::generate_session_key().1);
        if socket.write_all(secret.as_bytes()).is_ok() {
            self.pending = Some(Pending {
                socket,
                secret,
                deadline: Instant::now() + WINDOW,
            });
        }
        Ok(())
    }

    pub fn claim(&mut self, bearer: Option<&str>) -> Option<UnixStream> {
        let pending = self.pending.as_ref()?;
        if Instant::now() >= pending.deadline
            || !bool::from(pending.secret.as_bytes().ct_eq(bearer?.as_bytes()))
        {
            return None;
        }
        // Consume before requesting any key bytes. Retries cannot read them.
        Some(self.pending.take()?.socket)
    }
}

pub(super) fn collect(mut socket: UnixStream) -> RemoteResult<Zeroizing<Vec<u8>>> {
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    socket.write_all(&[1])?;
    let mut length = [0; 2];
    socket.read_exact(&mut length)?;
    let len = usize::from(u16::from_be_bytes(length));
    if !(1..=MAX_INVITE).contains(&len) {
        return Err("Invalid invitation length.".into());
    }
    let mut response = Zeroizing::new(vec![0; len]);
    socket.read_exact(&mut response)?;
    Ok(response)
}

/// The clipboard contains the controller's public TLS certificate, address,
/// new desktop ID and a short-lived bearer. No private key leaves until use.
pub(crate) struct Ticket {
    host: String,
    port: u16,
    pub id: String,
    certificate: Vec<u8>,
    secret: Zeroizing<String>,
}

impl Ticket {
    pub fn endpoint(&self) -> String {
        authority(&self.host, self.port)
    }

    fn encode(&self) -> RemoteResult<Zeroizing<String>> {
        let fields = Zeroizing::new(format!(
            "{}\n{}\n{}\n{}\n",
            self.host,
            self.port,
            self.id,
            self.secret.as_str()
        ));
        let mut bytes = Zeroizing::new(fields.as_bytes().to_vec());
        bytes.extend_from_slice(&self.certificate);
        let mut code = Zeroizing::new(String::from(PREFIX));
        BASE64_URL_SAFE_NO_PAD.encode_string(&bytes, &mut code);
        if code.len() > MAX_INVITE {
            return Err("Use an encrypted file for this long invitation.".into());
        }
        Ok(code)
    }

    pub fn parse(line: &str) -> RemoteResult<Self> {
        let invalid = "Copy the complete 2-minute JWM invitation.";
        if line.len() > MAX_INVITE {
            return Err(invalid.into());
        }
        let data = Zeroizing::new(
            BASE64_URL_SAFE_NO_PAD
                .decode(line.strip_prefix(PREFIX).ok_or(invalid)?)
                .map_err(|_| invalid)?,
        );
        let mut parts = data.splitn(5, |b| *b == b'\n');
        let mut field =
            || std::str::from_utf8(parts.next().unwrap_or_default()).map_err(|_| invalid);
        let host = public_host(field()?)?;
        let port = field()?.parse::<u16>().map_err(|_| invalid)?;
        let id = field()?.to_owned();
        validate_id(&id)?;
        let secret = Zeroizing::new(field()?.to_owned());
        let certificate = parts.next().ok_or(invalid)?.to_vec();
        if port == 0
            || secret.len() != 64
            || !secret.bytes().all(|c| c.is_ascii_hexdigit())
            || certificate.is_empty()
        {
            return Err(invalid.into());
        }
        RootCertStore::empty().add(CertificateDer::from(certificate.as_slice()))?;
        Ok(Self {
            host,
            port,
            id,
            certificate,
            secret,
        })
    }

    pub fn redeem(self) -> RemoteResult<Invite> {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(self.certificate.clone()))?;
        let tls =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(roots)
                .with_no_client_auth();
        let authority = self.endpoint();
        let address = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .find(|a| a.is_ipv4())
            .ok_or("No IPv4 address.")?;
        let mut socket = TcpStream::connect_timeout(&address, TIMEOUT)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let mut client = ClientConnection::new(Arc::new(tls), ServerName::try_from(self.host)?)?;
        client.complete_io(&mut socket)?;
        if client
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(|cert| cert.as_ref())
            != Some(self.certificate.as_slice())
        {
            return Err("The invitation certificate changed.".into());
        }
        let mut stream = StreamOwned::new(client, socket);
        write!(
            &mut stream,
            "POST /join HTTP/1.1\r\nHost: {authority}\r\nOrigin: https://{authority}\r\n\
            Connection: close\r\nContent-Type: application/json\r\nContent-Length: 0\r\nAuthorization: Bearer {}\r\n\r\n",
            self.secret.as_str()
        )?;
        stream.flush()?;
        let mut buf = Zeroizing::new(Vec::new());
        stream.take(8193).read_to_end(&mut buf)?;
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut response = httparse::Response::new(&mut headers);
        let invalid = "Invitation expired, cancelled or already used. Request a new one.";
        let httparse::Status::Complete(start) = response.parse(&buf)? else {
            return Err(invalid.into());
        };
        if response.code != Some(200) || buf.len() > 8192 || buf.len() - start > MAX_INVITE {
            return Err(invalid.into());
        }
        let invite = std::str::from_utf8(&buf[start..])?.parse::<Invite>()?;
        if invite.target.id() != self.id {
            return Err("Invitation ID changed.".into());
        }
        Ok(invite)
    }
}

pub(crate) struct Offer {
    socket: UnixStream,
    pub code: Zeroizing<String>,
    deadline: Instant,
}

const UNAVAILABLE: &str = "Start automatic phone access and disconnect active browsers, or use an encrypted .jwminvite file.";

fn local_host() -> RemoteResult<device::SavedPhone> {
    access::read()?
        .ok_or(UNAVAILABLE)?
        .saved_phone()?
        .ok_or_else(|| UNAVAILABLE.into())
}

pub(crate) fn default_relay() -> RemoteResult<String> {
    Ok(local_host()?.target.address().to_owned())
}

impl Offer {
    pub fn open(id: &str) -> RemoteResult<Self> {
        validate_id(id)?;
        let phone = local_host()?;
        let certificate = device::certificate(&phone)?;
        let mut socket =
            UnixStream::connect_addr(&address(&phone.binding)?).map_err(|_| UNAVAILABLE)?;
        jwm_ipc_transport::verify_same_user(&socket)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        let mut bytes = Zeroizing::new([0; 64]);
        socket.read_exact(&mut *bytes).map_err(|_| UNAVAILABLE)?;
        let ticket = Ticket {
            host: phone.host,
            port: phone.port,
            id: id.into(),
            certificate,
            secret: Zeroizing::new(std::str::from_utf8(&*bytes)?.to_owned()),
        };
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            code: ticket.encode()?,
            deadline: Instant::now() + WINDOW,
        })
    }

    pub fn poll(&mut self, invite: &Invite) -> Option<RemoteResult<()>> {
        if Instant::now() >= self.deadline {
            return Some(Err("Invitation expired.".into()));
        }
        let mut byte = [0];
        match self.socket.read(&mut byte) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            Ok(1) if byte[0] == 1 => Some((|| {
                let value = invite.encode();
                self.socket.write_all(&(value.len() as u16).to_be_bytes())?;
                self.socket.write_all(value.as_bytes())?;
                Ok(())
            })()),
            _ => Some(Err(
                "Invitation cancelled, expired or phone access stopped.".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_gate_is_single_use_and_rejects_replaced_or_cancelled_grants() {
        let binding = jwm::remote::key::generate_session_key().1;
        let mut gate = Gate::bind(&binding).unwrap();
        let connect = || UnixStream::connect_addr(&address(&binding).unwrap()).unwrap();
        let mut socket = connect();
        gate.poll(false, || panic!("busy")).unwrap();
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        let mut socket = connect();
        gate.poll(true, || false).unwrap();
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        let mut socket = connect();
        gate.poll(true, || true).unwrap();
        let mut key = [0; 64];
        socket.read_exact(&mut key).unwrap();
        let bearer = std::str::from_utf8(&key).unwrap();
        assert!(gate.claim(Some("wrong")).is_none());
        assert!(gate.claim(Some(bearer)).is_some());
        assert!(gate.claim(Some(bearer)).is_none());
        let socket = connect();
        gate.poll(true, || true).unwrap();
        drop(socket);
        gate.poll(true, || panic!("nothing pending")).unwrap();
        assert!(!gate.occupied());
    }

    #[test]
    fn clipboard_code_contains_no_long_term_keys_and_carries_only_the_public_leaf() {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let ticket = Ticket {
            host: "127.0.0.1".into(),
            port: 8445,
            id: "desktop".into(),
            certificate: cert.cert.der().to_vec(),
            secret: Zeroizing::new("a".repeat(64)),
        };
        let code = ticket.encode().unwrap();
        let read = Ticket::parse(&code).unwrap();
        assert_eq!(read.id, "desktop");
        assert_eq!(read.certificate, ticket.certificate);
        for bad in ["", "http://bad", "jwmjoin1-", "jwmjoin1-YWJj"] {
            assert!(Ticket::parse(bad).is_err());
        }
    }
}
