//! One foreground share started from the Remote Control Hub. Resolve the
//! route before consent but never open a listener or register while editing.
use super::{DEFAULT_PORT, PhoneArgs, RelayArgs, lan_addresses, public_host};
use crate::picker_ui;
use jwm::remote::RemoteResult;
use jwm::remote::relay::RelayTarget;
use jwm::remote::relay_setup::{
    RelayConfig, RelayRoute, current_remote_dir, load_config, relay_key_path,
};
use jwm::remote::usability::key_metadata;
use jwm::remote::x11_capture::active_monitors;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;

pub(crate) fn share_dialog() -> RemoteResult<()> {
    let choices = [
        "Trusted Wi-Fi  |  Connect a phone on this private network".to_owned(),
        "Internet relay  |  Scan once and remember this phone until revoked".to_owned(),
        "One-time relay  |  Pair by PIN for one session only".to_owned(),
        "Forget paired phone  |  Revoke a saved relay pairing".to_owned(),
    ];
    let selected = match picker_ui::choose("Phone connection", &choices)? {
        Some(0) => wifi_dialog()?,
        Some(index @ (1 | 2)) => relay_dialog(index == 1)?,
        Some(3) => return forget_dialog(),
        _ => None,
    };
    let Some(mut args) = selected else {
        return Ok(());
    };
    // Pin a single monitor by name so attaching another display cannot
    // automatically broaden this grant. A combined view needs an explicit choice.
    let monitors = active_monitors(None)?;
    let selected = if monitors.len() == 1 {
        0
    } else {
        let mut rows = monitors
            .iter()
            .map(picker_ui::monitor_choice)
            .collect::<Vec<_>>();
        rows.push("Whole desktop  |  All screens in a single view".to_owned());
        let Some(index) = picker_ui::choose("Phone display", &rows)? else {
            return Ok(());
        };
        index
    };
    args.monitor = monitors.get(selected).map(|m| m.name.clone());
    let scope = args.monitor.as_deref().unwrap_or("all screens");
    let permissions = [
        format!("View only  |  Share {scope} without input"),
        format!("Allow control  |  Keys go to the focused window. Show and control {scope}."),
    ];
    let allow_input = match picker_ui::choose("Phone permissions", &permissions)? {
        Some(0) => false,
        Some(1) => true,
        _ => return Ok(()),
    };
    super::run(PhoneArgs {
        gui: true,
        allow_input,
        ..args
    })
}

fn wifi_dialog() -> RemoteResult<Option<PhoneArgs>> {
    let addresses = lan_addresses()?;
    let ip = match addresses.as_slice() {
        [] => {
            return Err(
                "Connect this computer to a private network or choose Internet relay.".into(),
            );
        }
        [ip] => *ip,
        _ => {
            let rows = addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            let Some(index) = picker_ui::choose("Computer address", &rows)? else {
                return Ok(None);
            };
            addresses[index]
        }
    };
    Ok(Some(wifi_args(ip)))
}

fn wifi_args(ip: Ipv4Addr) -> PhoneArgs {
    PhoneArgs {
        listen: Some(SocketAddrV4::new(ip, DEFAULT_PORT)),
        allow_lan: true,
        ..PhoneArgs::default()
    }
}

// Keep earlier fields when a later one needs correction. Cancel at any
// prompt returns to the Hub without using a default route or permission.
fn prompt<T>(
    title: &str,
    initial: &str,
    check: impl Fn(&str) -> RemoteResult<T>,
) -> RemoteResult<Option<T>> {
    let mut value = initial.to_owned();
    while let Some(input) = picker_ui::prompt(title, &value)? {
        match check(&input) {
            Ok(parsed) => return Ok(Some(parsed)),
            Err(error) => picker_ui::notice("Check phone settings", &error.to_string())?,
        }
        value = input;
    }
    Ok(None)
}

fn target_for(value: &str, config: Option<&RelayConfig>) -> RemoteResult<RelayTarget> {
    match value.trim().parse::<RelayRoute>()? {
        RelayRoute::Target(target) => Ok(target),
        RelayRoute::Id(id) => Ok(config
            .ok_or("No default relay available. Enter the phone ID and server as ID@HOST[:PORT].")?
            .target(&id)?),
    }
}

fn key_file(value: &str) -> RemoteResult<PathBuf> {
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err("Enter the full path to the relay key file (relay.key).".into());
    }
    // Check only metadata here. The transport securely opens and validates
    // the actual key after the local user chooses a permission.
    key_metadata(&path, unsafe { libc::geteuid() })
        .map_err(|e| format!("Check the relay key file. {e}"))?;
    Ok(path)
}

fn select_target() -> RemoteResult<Option<RelayTarget>> {
    let dir = current_remote_dir()?;
    // A broken desktop relay configuration must not prevent entering a full
    // phone route or spill the config parser's input into the dialog.
    let config = load_config(&dir).ok().flatten();
    let initial = config
        .as_ref()
        .and_then(|c| c.id.as_ref().map(|id| format!("{id}@{}", c.address)));
    prompt(
        "Phone relay ID or ID@HOST[:PORT]",
        initial.as_deref().unwrap_or_default(),
        |text| target_for(text, config.as_ref()),
    )
}

fn forget_dialog() -> RemoteResult<()> {
    let Some(target) = select_target()? else {
        return Ok(());
    };
    if picker_ui::confirm_action(
        "Forget paired phone",
        &format!("Revoke phone access for {}?", target.as_str()),
        "Forget",
    )? {
        let message = if super::device::forget(&target)? {
            "Phone access revoked. Scan a new QR to pair again."
        } else {
            "No phone has been saved for this relay ID."
        };
        picker_ui::notice("Phone pairing", message)?;
    }
    Ok(())
}

fn relay_dialog(remember: bool) -> RemoteResult<Option<PhoneArgs>> {
    let Some(target) = select_target()? else {
        return Ok(None);
    };
    let key = relay_key_path(&current_remote_dir()?);
    let Some(path) = prompt("Relay key file", key.to_str().unwrap_or_default(), key_file)? else {
        return Ok(None);
    };
    let host = target
        .address()
        .rsplit_once(':')
        .and_then(|(name, _)| public_host(name).ok())
        .unwrap_or_default();
    let Some(host) = prompt("Public host for the phone", &host, |value| {
        public_host(value.trim()).map_err(|_| {
            "Enter the relay's DNS name or IPv4 address without a port, protocol or path.".into()
        })
    })?
    else {
        return Ok(None);
    };
    Ok(Some(PhoneArgs {
        remember,
        ..relay_args(target, path, host)
    }))
}

fn relay_args(target: RelayTarget, key: PathBuf, host: String) -> PhoneArgs {
    PhoneArgs {
        relay: RelayArgs {
            relay: Some(RelayRoute::Target(target)),
            relay_key_file: Some(key),
        },
        public_host: Some(host),
        ..PhoneArgs::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_id_overrides_the_desktop_id_but_an_explicit_route_overrides_both() {
        let config = RelayConfig::new("relay.example.org", Some("office".into())).unwrap();
        assert_eq!(
            target_for("mobile", Some(&config)).unwrap().as_str(),
            "mobile@relay.example.org:48221"
        );
        let explicit = "home@other.example.org:5555";
        assert_eq!(
            target_for(explicit, Some(&config)).unwrap().as_str(),
            explicit
        );
        assert!(target_for("mobile", None).is_err());
        assert!(target_for("bad id", Some(&config)).is_err());
        assert!(key_file("relative.key").is_err());
    }

    #[test]
    fn routes_are_exclusive_and_start_without_input_permission() {
        let ip = Ipv4Addr::new(10, 0, 1, 27);
        let wifi = wifi_args(ip);
        assert!(!wifi.allow_input && wifi.allow_lan);
        assert!(wifi.relay.relay.is_none() && wifi.public_host.is_none());
        assert_eq!(
            super::super::address(&wifi).unwrap(),
            SocketAddrV4::new(ip, DEFAULT_PORT)
        );
        let target = target_for("home@relay.example.org", None).unwrap();
        let args = relay_args(
            target.clone(),
            "/private/relay.key".into(),
            "phone.example.org".into(),
        );
        assert!(!args.allow_input && !args.allow_lan && args.listen.is_none());
        assert_eq!(args.relay.relay, Some(RelayRoute::Target(target)));
        assert_eq!(args.public_host.as_deref(), Some("phone.example.org"));
    }
}
