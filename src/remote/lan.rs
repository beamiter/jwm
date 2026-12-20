//! Explicit private IPv4 routes. A saved address is a preference, never
//! consent to send the same traffic through an arbitrary Internet interface.
use super::RemoteResult;
use nix::net::if_::InterfaceFlags;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

pub fn address(value: &str) -> Result<SocketAddrV4, String> {
    let addr: SocketAddrV4 = super::usability::normalize_address(value)?
        .parse()
        .map_err(|_| "Use a private IPv4 address with an optional port.")?;
    if addr.ip().is_loopback() || addr.ip().is_private() {
        Ok(addr)
    } else {
        Err("Select a private LAN address. Wildcard and public addresses are not supported.".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    pub source: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub broadcast: Ipv4Addr,
}

impl Network {
    /// Select only an address present on this host. Loopback is useful for
    /// testing or a local tunnel and never permits another interface.
    pub fn for_source(ip: Ipv4Addr) -> RemoteResult<Self> {
        if ip.is_loopback() {
            return Ok(Self {
                source: ip,
                mask: Ipv4Addr::BROADCAST,
                broadcast: ip,
            });
        }
        networks()?
            .into_iter()
            .find(|net| net.source == ip)
            .ok_or_else(|| "Selected LAN is unavailable".into())
    }

    pub fn allows(&self, peer: SocketAddr) -> bool {
        let SocketAddr::V4(peer) = peer else {
            return false;
        };
        if peer.port() == 0 {
            return false;
        }
        let ip = *peer.ip();
        if self.source.is_loopback() {
            return ip.is_loopback();
        }
        let base = self.source.to_bits() & self.mask.to_bits();
        ip.is_private()
            && (ip.to_bits() & self.mask.to_bits()) == base
            && ip.to_bits() != base
            && ip != self.broadcast
            && ip != self.source
    }
}

pub fn networks() -> RemoteResult<Vec<Network>> {
    let mut result = Vec::new();
    for iface in nix::ifaddrs::getifaddrs()? {
        if !iface
            .flags
            .contains(InterfaceFlags::IFF_UP | InterfaceFlags::IFF_BROADCAST)
        {
            continue;
        }
        let Some(source) = iface
            .address
            .and_then(|a| a.as_sockaddr_in().map(|i| i.ip()))
        else {
            continue;
        };
        let Some(mask) = iface
            .netmask
            .and_then(|a| a.as_sockaddr_in().map(|i| i.ip()))
        else {
            continue;
        };
        let prefix = mask.to_bits().leading_ones();
        if !source.is_private()
            || !(8..=30).contains(&prefix)
            || mask.to_bits() != u32::MAX << (32 - prefix)
        {
            continue;
        }
        let broadcast = Ipv4Addr::from_bits(source.to_bits() | !mask.to_bits());
        if !broadcast.is_private()
            || broadcast == source
            || !Ipv4Addr::from_bits(source.to_bits() & mask.to_bits()).is_private()
        {
            continue;
        }
        result.push(Network {
            source,
            mask,
            broadcast,
        });
    }
    result.sort_unstable_by_key(|net| (net.source, net.mask));
    result.dedup();
    Ok(result)
}

pub(super) fn try_connect(peer: SocketAddrV4) -> Option<std::net::TcpStream> {
    let peer = SocketAddr::V4(peer);
    if !peer.ip().is_loopback() && !networks().ok()?.iter().any(|net| net.allows(peer)) {
        return None;
    }
    let stream =
        std::net::TcpStream::connect_timeout(&peer, std::time::Duration::from_millis(450)).ok()?;
    let SocketAddr::V4(local) = stream.local_addr().ok()? else {
        return None;
    };
    Network::for_source(*local.ip())
        .ok()?
        .allows(peer)
        .then_some(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_selected_local_unicast_peers() {
        let net = Network {
            source: [192, 168, 4, 5].into(),
            mask: [255, 255, 255, 0].into(),
            broadcast: [192, 168, 4, 255].into(),
        };
        assert!(net.allows("192.168.4.6:26601".parse().unwrap()));
        for addr in [
            "192.168.4.6:0",
            "192.168.4.0:1234",
            "192.168.4.255:1025",
            "192.168.5.6:1024",
            "127.0.0.1:2000",
            "192.168.4.5:2001",
            "[::1]:1200",
            "192.0.2.1:2002",
        ] {
            assert!(!net.allows(addr.parse().unwrap()), "{addr}");
        }
    }

    #[test]
    fn never_resolve_names_or_use_public_or_wildcard_routes() {
        assert_eq!(
            address("10.1.1.7").unwrap().port(),
            super::super::usability::DEFAULT_PORT
        );
        assert!(address("127.0.0.1:55").is_ok());
        for value in [
            "localhost",
            "10.1.2.4:0",
            "192.0.2.1:5",
            "1.1.1.1",
            "0.0.0.0",
            "224.1.2.3",
            "::1",
        ] {
            assert!(address(value).is_err(), "{value}");
        }
    }
}
