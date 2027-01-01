//! Start a foreground share or manage a paired phone's login service.
//! Never open a listener or register while editing permissions.
use super::device::{Browser, SavedPhone};
use super::{DEFAULT_PORT, PhoneArgs, RelayArgs, access, lan_interfaces, public_host};
use crate::picker_ui;
use jwm::remote::RemoteResult;
use jwm::remote::relay::RelayTarget;
use jwm::remote::relay_setup::{
    RelayConfig, RelayRoute, current_remote_dir, load_config, relay_key_path,
};
use jwm::remote::usability::key_metadata;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;

pub(crate) fn share_dialog() -> RemoteResult<()> {
    let saved = current_remote_dir()
        .map(|dir| SavedPhone::list(&dir))
        .unwrap_or_default();
    let automatic = access::read()?;
    let mut choices = saved
        .iter()
        .map(|phone| {
            if let Some(grant) = automatic.as_ref().filter(|a| a.matches(phone)) {
                format!(
                    "Always allowed · {}  |  {} · {}",
                    phone.target.id(),
                    grant.permission(),
                    access::state()
                )
            } else {
                format!("Reopen {}", saved_row(phone))
            }
        })
        .collect::<Vec<_>>();
    if let Some(grant) = &automatic {
        choices.push(format!(
            "Turn off phone access…  |  {} · Keep pairing",
            grant.target
        ));
    } else if !crate::wayland_session() {
        choices.extend(saved.iter().map(|p| {
            format!(
                "Always allow {}…  |  Start at login · {}",
                p.target.id(),
                p.target.address()
            )
        }));
    }
    let first_add = choices.len();
    choices.extend(saved.iter().map(|p| {
        format!(
            "Add browser {}  |  Show code and QR · {}",
            p.target.id(),
            p.target.address()
        )
    }));
    let first_manage = choices.len();
    choices.extend(saved.iter().map(|p| {
        format!(
            "Manage browsers {}  |  Name, permissions or revoke · {}",
            p.target.id(),
            p.target.address()
        )
    }));
    let first_manual = choices.len();
    choices.extend([
        "Trusted Wi-Fi  |  Connect a phone on this private network".to_owned(),
        "Internet relay  |  Scan once and remember this phone until revoked".to_owned(),
        "One-time relay  |  Pair by PIN for one session only".to_owned(),
        "Forget all browsers  |  Revoke a saved relay pairing".to_owned(),
        "Test phone relay…  |  Check the public HTTPS port without sharing the desktop".to_owned(),
    ]);
    let Some(index) = picker_ui::choose("Phone connection", &choices)? else {
        return Ok(());
    };
    if let Some(phone) = saved.get(index) {
        if let Some(grant) = automatic.as_ref().filter(|a| a.matches(phone)) {
            return manage(grant);
        }
        return reopen(phone);
    }
    if (first_add..first_manage).contains(&index) {
        return add_browser(&saved[index - first_add]);
    }
    if (first_manage..first_manual).contains(&index) {
        return manage_browsers(&saved[index - first_manage]);
    }
    if index < first_add {
        if let Some(grant) = &automatic {
            return turn_off(grant);
        }
        return always_allow(&saved[index - saved.len()]);
    }
    let selected = match index - first_manual {
        0 => wifi_dialog()?,
        index @ (1 | 2) => relay_dialog(&[])?.map(|fields| fields.args(index == 1)),
        3 => return forget_dialog(&saved),
        4 => {
            if let Some(fields) = relay_dialog(&saved)? {
                crate::phone_check::dialog(&fields.target, &fields.key, &fields.host)?;
            }
            return Ok(());
        }
        _ => None,
    };
    let Some(mut args) = selected else {
        return Ok(());
    };
    // Pin a single monitor by name so attaching another display cannot
    // automatically broaden this grant. A combined view needs an explicit choice.
    let monitors = crate::desktop_monitors(crate::wayland_session(), None)?;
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
    confirm_share(args, None)
}

pub(super) fn manage(grant: &access::Access) -> RemoteResult<()> {
    let rows = [
        format!(
            "Show phone address  |  {} · {}",
            access::state(),
            grant.permission()
        ),
        "Add browser  |  Show code and QR · Keep existing browsers".to_owned(),
        "Manage browsers  |  List or revoke a browser".to_owned(),
        "Turn off phone access…  |  Disconnect and keep pairing".to_owned(),
    ];
    match picker_ui::choose("Automatic phone access", &rows)? {
        Some(0) => picker_ui::notice("Phone bookmark", &grant.details()?),
        Some(index @ (1 | 2)) => {
            let phone = grant
                .saved_phone()?
                .ok_or("Pairing changed. Check automatic access.")?;
            if index == 1 {
                add_browser(&phone)
            } else {
                manage_browsers(&phone)
            }
        }
        Some(3) => turn_off(grant),
        _ => Ok(()),
    }
}

fn add_browser(phone: &SavedPhone) -> RemoteResult<()> {
    if phone.browsers()?.len() >= super::device::MAX_BROWSERS {
        return picker_ui::notice(
            "Browser limit reached",
            "Revoke a browser under Manage browsers first.",
        );
    }
    let automatic = access::read()?.filter(|a| a.matches(phone));
    let scope = phone.monitor.as_deref().unwrap_or("All screens");
    let mode = automatic
        .as_ref()
        .map(|a| a.permission())
        .unwrap_or("Current sharing permissions");
    if !picker_ui::confirm_action(
        "Add a trusted browser?",
        &format!(
            "{} · {scope} · {mode}\nOpen the link and enter the code or scan within 2 minutes. This browser can return whenever sharing is on, including automatic access. Other browsers pause during pairing.",
            phone.target.id()
        ),
        "Show code",
    )? {
        return Ok(());
    }
    if phone.request_add(true)? {
        return Ok(());
    }
    if automatic.is_some() {
        return Err(
            "Automatic phone access is unavailable. Check the service and try again.".into(),
        );
    }
    let Some(allow_input) = permission(scope, phone.control)? else {
        return Ok(());
    };
    super::run_share(
        PhoneArgs {
            gui: true,
            allow_input,
            ..saved_args(phone)?
        },
        super::Start::AddBrowser,
    )
}

pub(crate) struct PairedBrowser {
    phone: SavedPhone,
    member: Browser,
}

impl PairedBrowser {
    pub fn all() -> RemoteResult<Vec<Self>> {
        let mut list = Vec::new();
        for phone in SavedPhone::list(&current_remote_dir()?) {
            for member in phone.browsers()? {
                list.push(Self {
                    phone: phone.clone(),
                    member,
                });
            }
        }
        Ok(list)
    }

    pub fn row(&self) -> String {
        format!(
            "Browser · {}  |  {} · {}",
            self.member.display_name(),
            self.phone.target.id(),
            browser_access(&self.member)
        )
    }

    pub fn manage(&self) -> RemoteResult<()> {
        manage_member(&self.phone, &self.member)
    }
}

fn browser_access(member: &Browser) -> String {
    if member.control {
        format!("Control · {}", member.permissions.summary())
    } else {
        "View only".into()
    }
}

fn manage_browsers(phone: &SavedPhone) -> RemoteResult<()> {
    let members = phone.browsers()?;
    let rows = members
        .iter()
        .map(|m| format!("{}  |  {} · Manage…", m.display_name(), browser_access(m)))
        .collect::<Vec<_>>();
    let Some(index) = picker_ui::choose("Paired browsers", &rows)? else {
        return Ok(());
    };
    manage_member(phone, &members[index])
}

fn manage_member(phone: &SavedPhone, member: &Browser) -> RemoteResult<()> {
    let actions = [
        format!(
            "Permissions…  |  {} · {}",
            member.display_name(),
            browser_access(member)
        ),
        "Rename browser…  |  Save a local name for this browser".to_owned(),
        "Revoke browser…  |  Remove access for this browser".to_owned(),
    ];
    match picker_ui::choose("Manage browser", &actions)? {
        Some(0) => return super::permissions::edit(phone, member),
        Some(1) => {
            if let Some(label) = picker_ui::prompt("Rename browser", &member.label)? {
                phone.rename(member, label.trim())?;
            }
            return Ok(());
        }
        Some(2) => {}
        _ => return Ok(()),
    }
    if phone.browsers()?.len() == 1 {
        return picker_ui::notice(
            "Last browser",
            "Use Forget all browsers to remove the final browser and turn off automatic access.",
        );
    }
    let id = member.id();
    if picker_ui::confirm_action(
        "Revoke browser?",
        &format!(
            "{} · {id}\nCheck the ID in the phone's connection details. Other browsers will stay paired.",
            phone.target.id()
        ),
        "Revoke",
    )? {
        phone.revoke(&id)?;
    }
    Ok(())
}

fn turn_off(grant: &access::Access) -> RemoteResult<()> {
    if picker_ui::confirm_action(
        "Turn off phone access?",
        &format!(
            "Disconnect {} and stop automatic access at login. The saved pairing will stay on this computer.",
            grant.target
        ),
        "Turn off",
    )? {
        access::disable(grant, false)?;
        picker_ui::notice(
            "Phone access off",
            "Choose Reopen to share manually with the saved phone.",
        )?;
    }
    Ok(())
}

fn always_allow(phone: &SavedPhone) -> RemoteResult<()> {
    let scope = phone.monitor.as_deref().unwrap_or("All screens");
    let Some(control) = permission(scope, phone.control)? else {
        return Ok(());
    };
    let mode = if control {
        "Control · Keys reach the focused window"
    } else {
        "View only"
    };
    if picker_ui::confirm_action(
        "Always allow this phone?",
        &format!(
            "{} · {scope}\n{mode}\nApplies to paired browsers. Starts now and at JWM X11 login. Pauses while locked.\nTurn off in Remote Control → Ctrl+P.",
            phone.target.as_str()
        ),
        "Enable",
    )? {
        access::enable(phone, control, None)?;
        picker_ui::notice(
            "Automatic phone access enabled",
            &format!(
                "Close any previous phone sharing window. Open the bookmark in your paired browser at any time.\n{}",
                phone.bookmark()
            ),
        )?;
    }
    Ok(())
}

fn saved_row(phone: &SavedPhone) -> String {
    let monitor = phone.monitor.as_deref().unwrap_or("All screens");
    format!("{}  |  {monitor} · {}", phone.target.id(), phone.bookmark())
}

fn reopen(phone: &SavedPhone) -> RemoteResult<()> {
    confirm_share(saved_args(phone)?, Some(phone))
}

pub(super) fn saved_args(phone: &SavedPhone) -> RemoteResult<PhoneArgs> {
    if let Some(name) = &phone.monitor
        && !crate::desktop_monitors(crate::wayland_session(), None)?
            .iter()
            .any(|monitor| &monitor.name == name)
    {
        return Err("Saved display unavailable. Connect it again or select Internet relay to pair another display.".into());
    }
    let mut args = relay_args(
        phone.target.clone(),
        relay_key_path(&current_remote_dir()?),
        phone.host.clone(),
    );
    args.remember = true;
    args.monitor = phone.monitor.clone();
    Ok(args)
}

fn permission(scope: &str, can_control: bool) -> RemoteResult<Option<bool>> {
    let mut permissions = vec![format!("View only  |  Share {scope} without input")];
    if can_control {
        permissions.push(format!(
            "Allow control  |  Keys go to the focused window. Show and control {scope}."
        ));
    }
    Ok(
        picker_ui::choose("Phone permissions", &permissions)?
            .map(|index| index == 1 && can_control),
    )
}

fn confirm_share(args: PhoneArgs, saved: Option<&SavedPhone>) -> RemoteResult<()> {
    let scope = args.monitor.as_deref().unwrap_or("all screens");
    let Some(allow_input) = permission(scope, saved.is_none_or(|phone| phone.control))? else {
        return Ok(());
    };
    super::run_share(
        PhoneArgs {
            gui: true,
            allow_input,
            ..args
        },
        if saved.is_some() {
            super::Start::Reopen
        } else {
            super::Start::Manual
        },
    )
}

fn wifi_dialog() -> RemoteResult<Option<PhoneArgs>> {
    Ok(wifi_address("Computer address", &picker_ui::DEFAULT_LABELS)?.map(wifi_args))
}

// Pick before opening any listener. Never interpret text typed into the
// filter as an address, and never fall back to another IP on cancellation.
pub(super) fn wifi_address(
    title: &str,
    labels: &'static picker_ui::DialogLabels,
) -> RemoteResult<Option<Ipv4Addr>> {
    let interfaces = lan_interfaces()?;
    match interfaces.as_slice() {
        [] => Err("Connect this computer to a private network or choose Internet relay.".into()),
        [(ip, _)] => Ok(Some(*ip)),
        _ => {
            let rows = interfaces
                .iter()
                .map(|(ip, name)| {
                    if name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.@".contains(&c))
                    {
                        format!("{ip}  |  {name}")
                    } else {
                        ip.to_string()
                    }
                })
                .collect::<Vec<_>>();
            Ok(labels
                .choose(title, &rows)?
                .map(|index| interfaces[index].0))
        }
    }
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

fn select_target(saved: &[SavedPhone]) -> RemoteResult<Option<RelayTarget>> {
    if !saved.is_empty() {
        let mut rows = saved.iter().map(saved_row).collect::<Vec<_>>();
        rows.push("Enter another relay ID…".to_owned());
        let Some(index) = picker_ui::choose("Select phone relay", &rows)? else {
            return Ok(None);
        };
        if let Some(phone) = saved.get(index) {
            return Ok(Some(phone.target.clone()));
        }
    }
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

fn forget_dialog(saved: &[SavedPhone]) -> RemoteResult<()> {
    let Some(target) = select_target(saved)? else {
        return Ok(());
    };
    if picker_ui::confirm_action(
        "Forget all browsers",
        &format!("Revoke all paired browsers for {}?", target.as_str()),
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

struct RelayFields {
    target: RelayTarget,
    key: PathBuf,
    host: String,
}

impl RelayFields {
    fn args(self, remember: bool) -> PhoneArgs {
        PhoneArgs {
            remember,
            ..relay_args(self.target, self.key, self.host)
        }
    }
}

fn relay_dialog(saved: &[SavedPhone]) -> RemoteResult<Option<RelayFields>> {
    let Some(target) = select_target(saved)? else {
        return Ok(None);
    };
    let key = relay_key_path(&current_remote_dir()?);
    let Some(path) = prompt("Relay key file", key.to_str().unwrap_or_default(), key_file)? else {
        return Ok(None);
    };
    let host = saved
        .iter()
        .find(|p| p.target == target)
        .map(|p| p.host.clone())
        .or_else(|| {
            target
                .address()
                .rsplit_once(':')
                .and_then(|(name, _)| public_host(name).ok())
        })
        .unwrap_or_default();
    let Some(host) = prompt("Public host for the phone", &host, |value| {
        public_host(value.trim()).map_err(|_| {
            "Enter the relay's DNS name or IPv4 address without a port, protocol or path.".into()
        })
    })?
    else {
        return Ok(None);
    };
    Ok(Some(RelayFields {
        target,
        key: path,
        host,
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
