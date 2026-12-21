//! An awake desktop can wake computers on its own LAN. The browser only
//! sees friendly IDs, never a MAC, IP address, port or arbitrary UDP sender.
use super::{device, session::Reply};
use crate::picker_ui;
use jwm::remote::lan::{Network, networks};
use jwm::remote::{
    RemoteResult,
    relay_setup::{current_remote_dir, ensure_private_dir, validate_id},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Register a network adapter. Select this computer's private interface with --source.
    Add {
        id: String,
        #[arg(long, value_parser = parse_mac)]
        mac: Mac,
        #[arg(long)]
        source: Option<Ipv4Addr>,
    },
    /// List this machine's Wake-on-LAN targets.
    List,
    /// Send a magic packet through the stored private interface.
    Send { id: String },
    /// Remove one target without affecting its saved connection.
    Remove { id: String },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) struct Mac([u8; 6]);

fn parse_mac(input: &str) -> Result<Mac, String> {
    let bad = "Enter a unicast MAC like 02:00:00:00:00:01";
    let parts: Vec<_> = input.split([':', '-']).collect();
    if parts.len() != 6
        || parts
            .iter()
            .any(|p| p.len() != 2 || !p.bytes().all(|n| n.is_ascii_hexdigit()))
    {
        return Err(bad.into());
    }
    let mut bytes = [0; 6];
    for (out, part) in bytes.iter_mut().zip(parts) {
        *out = u8::from_str_radix(part, 16).map_err(|_| bad)?;
    }
    let mac = Mac(bytes);
    if !mac.valid() {
        return Err(bad.into());
    }
    Ok(mac)
}

impl Mac {
    fn valid(self) -> bool {
        self.0 != [0; 6] && self.0[0] & 1 == 0
    }

    fn packet(self) -> [u8; 102] {
        let mut bytes = [255; 102];
        for block in bytes[6..].as_chunks_mut::<6>().0 {
            block.copy_from_slice(&self.0);
        }
        bytes
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    mac: Mac,
    source: Ipv4Addr,
    broadcast: Ipv4Addr,
}

type Targets = BTreeMap<String, Target>;

fn read() -> RemoteResult<Targets> {
    let path = current_remote_dir()?.join("wake.json");
    let targets: Targets = device::read(&path)?.unwrap_or_default();
    if targets.len() > 48
        || targets.iter().any(|(id, t)| {
            validate_id(id).is_err()
                || !t.mac.valid()
                || !t.source.is_private()
                || !t.broadcast.is_private()
        })
    {
        return Err("Check wake.json on the sending desktop.".into());
    }
    Ok(targets)
}

fn change(id: &str, target: Option<Target>) -> RemoteResult<()> {
    validate_id(id)?;
    let dir = current_remote_dir()?;
    ensure_private_dir(&dir)?;
    let lock = std::fs::File::open(&dir)?;
    lock.lock()?;
    let mut targets = read()?;
    if let Some(target) = target {
        if targets.len() >= 48 || targets.contains_key(id) {
            return Err("Remove the old wake target first.".into());
        }
        targets.insert(id.to_owned(), target);
    } else if targets.remove(id).is_none() {
        return Err("No such wake target.".into());
    }
    device::save(&dir.join("wake.json"), &targets, true)
}

fn choose(source: Option<Ipv4Addr>) -> RemoteResult<Network> {
    let mut interfaces = networks()?;
    interfaces.retain(|lan| source.is_none_or(|ip| ip == lan.source));
    match interfaces.as_slice() {
        [one] => Ok(*one),
        [] => Err("No matching private broadcast network is active.".into()),
        _ => Err(
            "Multiple networks. Specify the sending computer's private IPv4 with --source.".into(),
        ),
    }
}

fn send(id: &str) -> RemoteResult<()> {
    let target = *read()?.get(id).ok_or("Wake target unavailable.")?;
    let actual = choose(Some(target.source))?;
    if actual.broadcast != target.broadcast {
        return Err("Network changed. Register this wake target again.".into());
    }
    let sender = UdpSocket::bind(SocketAddrV4::new(actual.source, 0))?;
    sender.set_broadcast(true)?;
    sender.set_ttl(1)?;
    let packet = target.mac.packet();
    if sender.send_to(&packet, SocketAddrV4::new(actual.broadcast, 9))? != packet.len() {
        return Err("Could not send wake packet.".into());
    }
    Ok(())
}

pub(crate) fn run(action: Action) -> RemoteResult<()> {
    match action {
        Action::Add { id, mac, source } => {
            let lan = choose(source)?;
            change(
                &id,
                Some(Target {
                    mac,
                    source: lan.source,
                    broadcast: lan.broadcast,
                }),
            )?;
            println!("Registered {id} on {}.", lan.source);
        }
        Action::Send { id } => {
            send(&id)?;
            println!("Sent wake packet for {id}. Check online status before connecting.");
        }
        Action::Remove { id } => change(&id, None)?,
        Action::List => {
            for (id, target) in read()? {
                println!("{id}  via {}", target.source);
            }
        }
    }
    Ok(())
}

pub(crate) fn targets() -> RemoteResult<Vec<(String, Ipv4Addr)>> {
    Ok(read()?.into_iter().map(|(id, t)| (id, t.source)).collect())
}

pub(crate) fn dialog() -> RemoteResult<()> {
    let targets = targets()?;
    let mut rows: Vec<_> = targets
        .iter()
        .map(|(id, source)| format!("{id}  |  Wake via {source}"))
        .collect();
    rows.push("Add a wake target…  |  MAC address on a trusted local network".into());
    let Some(index) = picker_ui::choose("Wake a computer", &rows)? else {
        return Ok(());
    };
    if let Some((id, _)) = targets.get(index) {
        return manage(id);
    }
    add_dialog()
}

pub(crate) fn manage(id: &str) -> RemoteResult<()> {
    let actions = [
        "Send wake packet".to_owned(),
        "Remove wake target…".to_owned(),
    ];
    match picker_ui::choose(id, &actions)? {
        Some(0) => {
            send(id)?;
            picker_ui::notice(
                "Wake packet sent",
                "Refresh Remote Control to check when the computer is online.",
            )?;
        }
        Some(1) if picker_ui::confirm_action("Remove wake target?", id, "Remove")? => {
            change(id, None)?
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn add_dialog() -> RemoteResult<()> {
    let Some(id) = picker_ui::prompt("Computer ID", "")? else {
        return Ok(());
    };
    validate_id(&id)?;
    let Some(mac) = picker_ui::prompt("Wake-on-LAN MAC · e.g. 02:00:00:00:00:01", "")? else {
        return Ok(());
    };
    let mac = parse_mac(&mac)?;
    let networks = networks()?;
    if networks.is_empty() {
        return Err("Connect this desktop to a private LAN first.".into());
    }
    let rows = networks
        .iter()
        .map(|l| format!("{}  |  Broadcast {}", l.source, l.broadcast))
        .collect::<Vec<_>>();
    let Some(index) = picker_ui::choose("Local network", &rows)? else {
        return Ok(());
    };
    let lan = networks[index];
    if picker_ui::confirm_action(
        "Add wake target?",
        &format!(
            "{id} · via {}\nBrowsers with Wake permission can request a magic packet. Enable Wake-on-LAN on the target first.",
            lan.source
        ),
        "Add",
    )? {
        change(
            &id,
            Some(Target {
                mac,
                source: lan.source,
                broadcast: lan.broadcast,
            }),
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List {},
    Send { id: String },
}

pub(super) fn request(body: &[u8]) -> RemoteResult<Reply> {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    match serde_json::from_slice::<Request>(body) {
        Ok(Request::List {}) => {
            let names: Vec<_> = read()?.into_keys().collect();
            Ok(Reply::Json(serde_json::to_vec(
                &serde_json::json!({"targets": names}),
            )?))
        }
        Ok(Request::Send { id }) => {
            let mut last = LAST.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
                return Ok(Reply::Status(429));
            }
            if send(&id).is_err() {
                return Ok(Reply::Status(422));
            }
            *last = Some(Instant::now());
            Ok(Reply::Status(204))
        }
        Err(_) => Ok(Reply::Status(400)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wake_packet_is_exact_and_cannot_target_multicast_or_supply_addresses() {
        for bad in [
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "01:00:00:00:00:00",
            "cc:aa",
            "02:1:0:1:0:1",
        ] {
            assert!(parse_mac(bad).is_err());
        }
        let mac = parse_mac("02-AC-00-0c-55-ef").unwrap();
        let packet = mac.packet();
        assert_eq!(&packet[..6], &[255; 6]);
        assert!(
            packet[6..]
                .as_chunks::<6>()
                .0
                .iter()
                .all(|part| *part == [2, 172, 0, 12, 85, 239])
        );
        assert!(matches!(
            request(br#"{"op":"send","id":"a","address":"10.1.1.255"}"#).unwrap(),
            Reply::Status(400)
        ));
    }
}
