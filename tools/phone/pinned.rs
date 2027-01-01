//! TLS client shared by the invitation flow and the local bookmark check.
//! Only the supplied endpoint certificate is trusted. Check the DNS/IP
//! name, validity and exact leaf before writing application data.
use jwm::remote::RemoteResult;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, StreamOwned,
    pki_types::{CertificateDer, ServerName},
};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

pub(super) fn connect(
    host: String,
    port: u16,
    certificate: &[u8],
    timeout: Duration,
) -> RemoteResult<StreamOwned<ClientConnection, TcpStream>> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(certificate))?;
    let tls =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth();
    let address = (host.as_str(), port)
        .to_socket_addrs()?
        .find(|a| a.is_ipv4())
        .ok_or("No IPv4 address.")?;
    let mut socket = TcpStream::connect_timeout(&address, timeout)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    let mut client = ClientConnection::new(Arc::new(tls), ServerName::try_from(host)?)?;
    client.complete_io(&mut socket)?;
    if client
        .peer_certificates()
        .and_then(|chain| chain.first())
        .map(|cert| cert.as_ref())
        != Some(certificate)
    {
        return Err("The phone endpoint certificate changed.".into());
    }
    Ok(StreamOwned::new(client, socket))
}
