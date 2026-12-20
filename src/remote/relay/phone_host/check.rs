//! A short-lived, authenticated self-test of a configured phone listener.
//! No X11, desktop keys, stored TLS identity, pairing tickets or input.
use super::*;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};
use std::io::{Read, Write};
use std::sync::Arc;
use std::thread;

const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

impl PhoneRelay {
    /// Consume the first slot and check the same public path a phone would
    /// take. Both ends are local to the caller. The relay never dials out.
    /// This does not test the phone's own network or its certificate trust.
    pub fn check_https(self, host: &str, cancel: &AtomicBool) -> RemoteResult<()> {
        let address = format!("{host}:{}", self.port);
        let name = ServerName::try_from(host.to_owned())?;
        let slot = self
            .first
            .into_inner()
            .unwrap()
            .ok_or("phone slot already used")?;
        if cancel.load(Ordering::Acquire) {
            return Err("phone check cancelled".into());
        }
        let public = connect_with_timeout(&address, CHECK_TIMEOUT).map_err(|error| {
            io::Error::other(format!(
                "Cannot reach {address}. Check the public host, cloud inbound rules and server firewall for TCP {}. Allow the desktop's source IP for this check and the phone's source IP for sharing.\n{error}",
                self.port
            ))
        })?;
        // A DNS record or a port forward may point elsewhere. Never wait
        // indefinitely for the authenticated slot to receive PAIRED.
        let guard = TcpStreamDeadline::arm(slot.socket(), CHECK_TIMEOUT)?;
        let paired = slot.wait_for_pairing(cancel).map_err(|error| {
            io::Error::other(format!("TCP {address} connected but the relay did not pair it. Check DNS and port forwarding.\n{error}"))
        })?.ok_or("phone check cancelled")?;
        drop(guard);
        check_tls(public, paired, name, &address).map_err(|error| {
            io::Error::other(format!(
                "TCP {address} connected but end-to-end TLS failed. Forward raw TCP without an HTTP proxy or TLS termination.\n{error}"
            )).into()
        })
    }
}

fn check_tls(
    public: TcpStream,
    paired: TcpStream,
    name: ServerName<'static>,
    address: &str,
) -> RemoteResult<()> {
    for socket in [&public, &paired] {
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(CHECK_TIMEOUT))?;
        socket.set_write_timeout(Some(CHECK_TIMEOUT))?;
    }
    let _outer = TcpStreamDeadline::arm(&public, CHECK_TIMEOUT)?;
    let _inner = TcpStreamDeadline::arm(&paired, CHECK_TIMEOUT)?;
    let identity = rcgen::generate_simple_self_signed(vec![name.to_str().into_owned()])?;
    let leaf = CertificateDer::from(identity.cert);
    let mut roots = RootCertStore::empty();
    roots.add(leaf.clone())?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let protocol = &[&rustls::version::TLS13];
    let client = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(protocol)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(protocol)?
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf],
            PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into(),
        )?;
    let mut client = StreamOwned::new(ClientConnection::new(Arc::new(client), name)?, public);
    let mut server = StreamOwned::new(ServerConnection::new(Arc::new(server))?, paired);
    let request = format!("GET /connect HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    const RESPONSE: &[u8] = b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
    thread::scope(|scope| {
        let expected = request.as_bytes();
        let reply = thread::Builder::new()
            .name("phone-https-check".into())
            .spawn_scoped(scope, move || -> io::Result<()> {
                let mut buf = vec![0; expected.len()];
                server.read_exact(&mut buf)?;
                if buf != expected {
                    return Err(invalid_response());
                }
                server.write_all(RESPONSE)?;
                server.flush()
            })?;
        let mut buf = [0; RESPONSE.len()];
        client.write_all(expected)?;
        client.flush()?;
        client.read_exact(&mut buf)?;
        if buf != RESPONSE {
            return Err(invalid_response().into());
        }
        reply.join().map_err(|_| "phone check worker stopped")??;
        Ok(())
    })
}
