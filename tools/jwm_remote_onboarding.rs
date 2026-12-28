//! Computer setup in Remote Control. The hub, CLI and backup tools share the same
//! credential checks. Neither the file picker nor X properties see secrets.
use super::*;
use crate::{backup, picker_ui};
use std::fs;

#[path = "jwm_remote_desktop_share.rs"]
mod sharing;

const TURN_OFF: &str = "Turn off background sharing…  |  Stop and remove the desktop service";

pub(crate) fn onboarding_dialog(directory: &Path) -> RemoteResult<()> {
    let dir = current_remote_dir()?;
    // A running service can have its own route and absolute key paths.
    // Keep revocation independent of the current desktop's credentials.
    let removable = sharing::can_remove_service();
    let config = match load_config(&dir) {
        Ok(config) => config,
        Err(error) if removable => {
            let choices = [
                "Check relay settings  |  Cannot read relay.toml · New sharing unavailable"
                    .to_owned(),
                TURN_OFF.to_owned(),
            ];
            return match picker_ui::choose("Set up a computer", &choices)? {
                Some(0) => Err(error.into()),
                Some(1) => sharing::remove_service(),
                _ => Ok(()),
            };
        }
        Err(error) => return Err(error.into()),
    };
    let local = config.as_ref().and_then(|c| c.id.as_deref());
    let mut choices = vec![
        "Invite a new desktop…  |  Create an encrypted invitation on this controller".to_owned(),
        "Join as a desktop…  |  Open a .jwminvite file on the new computer".to_owned(),
        "Restore connections…  |  Move viewer access here with a .jwmremote file".to_owned(),
        "Back up one connection…  |  Move just one desktop to another controller".to_owned(),
    ];
    let mut selected = usize::from(!relay_key_path(&dir).is_file());
    if let Some(id) = local {
        selected = choices.len();
        choices.push(format!(
            "Share this desktop…  |  {id} · Choose access and duration"
        ));
    }
    let quick = choices.len();
    if local.is_none() && crate::phone::join::default_relay().is_ok() {
        selected = quick;
    }
    choices.extend([
        "Quick invite…  |  Copy a two-minute code · Requires idle automatic phone access"
            .to_owned(),
        "Join from clipboard   Ctrl+V  |  Use a single-use invitation".to_owned(),
    ]);
    let stop = choices.len();
    if removable {
        choices.push(TURN_OFF.to_owned());
    }
    match picker_ui::choose_with_shortcuts(
        "Set up a computer",
        &choices,
        selected,
        vec![(quick + 1, b'v', "Join   Ctrl+V")],
    )? {
        Some(0) => invite_dialog(&dir, directory, config.as_ref(), false),
        Some(1) => join_dialog(&dir),
        Some(2) => backup::restore_dialog(directory),
        Some(3) => backup::single_dialog(directory),
        Some(index) if index == quick => invite_dialog(&dir, directory, config.as_ref(), true),
        Some(index) if index == quick + 1 => join_clipboard(),
        Some(index) if removable && index == stop => sharing::remove_service(),
        Some(_) => match (config.as_ref(), local) {
            (Some(config), Some(id)) => {
                sharing::offer(&dir, &config.target(id).map_err(invalid_input)?, false)
            }
            _ => Ok(()),
        },
        None => Ok(()),
    }
}

fn prompt_valid(
    title: &str,
    initial: &str,
    validate: impl Fn(&str) -> Result<(), String>,
) -> RemoteResult<Option<String>> {
    let mut initial = initial.to_owned();
    while let Some(value) = picker_ui::prompt(title, &initial)? {
        initial = value.trim().to_owned();
        match validate(&initial) {
            Ok(()) => return Ok(Some(initial)),
            Err(error) => picker_ui::notice("Check the value", &error)?,
        }
    }
    Ok(None)
}

/// Cancellable and deadline-bound, including DNS. Probing never opens a viewer.
fn check_relay(
    target: &RelayTarget,
    key: &Path,
) -> RemoteResult<Option<Result<HostStatus, String>>> {
    let route = target.clone();
    let path = key.to_path_buf();
    let (send, receive) = std::sync::mpsc::channel();
    let _job = spawn_setup_check(move || {
        let _ = send.send(relay::probe_status(&route, &path).map_err(|error| error.to_string()));
    })?;
    let start = Instant::now();
    picker_ui::wait_for(
        "Checking relay",
        &format!(
            "Checking the relay key and desktop ID.\n{}",
            target.as_str()
        ),
        || match receive.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("Relay check stopped.".into()))
            }
            Err(_) if start.elapsed() >= Duration::from_secs(5) => {
                Some(Err("Relay check timed out.".into()))
            }
            Err(_) => None,
        },
    )
}

pub(crate) fn quick_invite(directory: &Path) -> RemoteResult<()> {
    let dir = current_remote_dir()?;
    invite_dialog(&dir, directory, load_config(&dir)?.as_ref(), true)
}

fn invite_dialog(
    dir: &Path,
    directory: &Path,
    config: Option<&RelayConfig>,
    quick: bool,
) -> RemoteResult<()> {
    let address = if let Some(config) = config {
        config.address.clone()
    } else if quick {
        crate::phone::join::default_relay()?
    } else {
        let Some(address) = prompt_valid("Relay address · host or host:port", "", |s| {
            RelayConfig::new(s, None).map(|_| ())
        })?
        else {
            return Ok(());
        };
        address
    };
    let relay_key = relay_key_path(dir);
    let import =
        fs::symlink_metadata(&relay_key).is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
    let key = if import {
        let Some(path) = backup::choose_file(
            "Select the relay server key",
            "key",
            "Private relay.key · enter a path or put the file in Downloads",
        )?
        else {
            return Ok(());
        };
        if !picker_ui::confirm_action(
            "Use this relay key?",
            &format!(
                "Choose only the private access key for {address}.\n{}\n\nCheck it with the relay and save a private copy when the invitation is created.",
                path.display()
            ),
            "Check key",
        )? {
            return Ok(());
        }
        path
    } else {
        relay_key
    };
    // Report key ownership and permission errors before prompting for an ID.
    drop(Zeroizing::new(load_key_file(&key)?));
    let Some(mut plan) = choose_desktop(dir, &address, &key, config, import)? else {
        return Ok(());
    };
    let Some(name) = choose_connection(dir, directory, &mut plan)? else {
        return Ok(());
    };
    if quick {
        use jwm::remote::phone_desktop::PhoneClipboard;
        if !picker_ui::confirm_action(
            "Copy a single-use invitation?",
            &format!(
                "{}\nOnly send to a trusted computer. Anyone with this code can claim the relay and desktop keys within 2 minutes. Phone connections pause until claimed or cancelled.",
                plan.target.as_str()
            ),
            "Copy code",
        )? {
            return Ok(());
        }
        let mut offer = crate::phone::join::Offer::open(plan.target.id())?;
        let invite = plan.issue(dir, directory, None, import)?;
        let mut clipboard = PhoneClipboard::for_local_session(crate::wayland_session())?;
        clipboard.write_private(offer.code.to_string())?;
        let claimed = picker_ui::wait_for(
            "Invitation copied",
            &format!(
                "{name} · 2 minutes · Single use\nSend the clipboard contents privately. On the new computer, copy the code and press Ctrl+V in Remote Control. Esc cancels this invitation."
            ),
            || offer.poll(&invite),
        )?;
        drop(offer);
        drop(clipboard);
        if let Some(result) = claimed {
            result?;
            picker_ui::notice(
                "Invitation claimed",
                "Finish setup and choose desktop sharing permissions on the new computer.",
            )?;
        }
        return Ok(());
    }
    let folder = backup::download_dir()?;
    let time = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let file = folder.join(format!("JWM-Invite-{time}.jwminvite"));
    ensure_new_file(&file)?;
    let Some(password) = backup::password_dialog(
        "Protect invitation",
        &format!(
            "{}\nUse 12 or more characters. This reusable file unlocks both the relay and desktop keys.\nSave to {}",
            plan.target.as_str(),
            file.display(),
        ),
    )?
    else {
        return Ok(());
    };
    fs::create_dir_all(folder)?;
    plan.issue(dir, directory, Some((&file, &password)), import)?;
    drop(password);
    picker_ui::notice(
        "Invitation saved",
        &format!(
            "{}\n\nCopy to Downloads on the new computer. Send the passphrase separately. This file does not expire.\n\nThere, open Remote Control → Ctrl+J → Join as a desktop. Here, choose {name} after sharing starts.",
            file.display()
        ),
    )
}

fn choose_desktop(
    dir: &Path,
    address: &str,
    key: &Path,
    config: Option<&RelayConfig>,
    import: bool,
) -> RemoteResult<Option<InvitePlan>> {
    let mut previous = String::new();
    while let Some(id) = prompt_valid("New desktop ID · e.g. office-pc", &previous, |id| {
        validate_id(id)?;
        if config.and_then(|c| c.id.as_deref()) == Some(id) {
            return Err(
                "This computer already uses that ID. Choose another for the new desktop.".into(),
            );
        }
        Ok(())
    })? {
        previous = id.clone();
        let plan = InvitePlan::prepare(
            &InviteArgs {
                quick: false,
                id: id.clone(),
                name: None,
                relay: Some(address.to_owned()),
                relay_key_file: Some(key.to_path_buf()),
                output: None,
                view_only: true,
                no_profile: false,
            },
            dir,
        )?;
        let Some(check) = check_relay(&plan.target, &plan.relay_key_file)? else {
            return Ok(None);
        };
        match check {
            Ok(HostStatus::Free) => {}
            Ok(_) => {
                picker_ui::notice(
                    "Desktop ID in use",
                    &format!(
                        "A computer is already online as {id}. Give the new desktop a unique ID."
                    ),
                )?;
                continue;
            }
            Err(error) if import || config.is_none() => {
                picker_ui::notice(
                    "Check the relay and key",
                    &format!(
                        "{error}\nCheck the relay address, port and key. No invitation was created."
                    ),
                )?;
                return Ok(None);
            }
            Err(error) => {
                if !picker_ui::confirm_action(
                    "Create an offline invitation?",
                    &format!(
                        "{error}\nCould not check the relay key or ID. Verify them before sharing the file."
                    ),
                    "Continue",
                )? {
                    return Ok(None);
                }
            }
        }
        if peer_key_path(dir, &id).try_exists()?
            && !picker_ui::confirm_action(
                "Reuse this desktop key?",
                &format!(
                    "A key for {id} already exists. Reuse it only for the same desktop. Existing connection settings will be kept."
                ),
                "Reuse key",
            )?
        {
            return Ok(None);
        }
        return Ok(Some(plan));
    }
    Ok(None)
}

/// Give immediate feedback on collisions before the passphrase prompts.
/// The same check is repeated under the store lock when saving.
fn choose_connection(
    dir: &Path,
    directory: &Path,
    plan: &mut InvitePlan,
) -> RemoteResult<Option<String>> {
    let profiles = crate::load_profiles(directory)?;
    let expected = invite_profile(
        &plan.target,
        &relay_key_path(dir),
        &peer_key_path(dir, plan.target.id()),
        true,
    )?;
    let existing = |name: &str| profiles.iter().find(|(n, _)| n == name).map(|(_, p)| p);
    let Some(name) = prompt_valid(
        "Connection name on this computer",
        plan.name.as_deref().unwrap_or_default(),
        |s| {
            validate_name(s).map_err(|e| e.to_string())?;
            if existing(s).is_some_and(|p| !p.same_relay_identity(&expected)) {
                return Err(
                    "That name is used by another connection. Choose a different local name."
                        .into(),
                );
            }
            Ok(())
        },
    )?
    else {
        return Ok(None);
    };
    plan.view_only = if let Some(profile) = existing(&name) {
        profile.viewer.view_only
    } else {
        let Some(mode) = picker_ui::choose(
            "How to connect",
            &[
                "View only  |  Save a connection without input or clipboard".to_owned(),
                "Request control  |  The new desktop must also allow input".to_owned(),
            ],
        )?
        else {
            return Ok(None);
        };
        mode == 0
    };
    plan.name = Some(name.clone());
    Ok(Some(name))
}

fn join_dialog(dir: &Path) -> RemoteResult<()> {
    let Some(file) = backup::choose_file(
        "Join as a desktop",
        "jwminvite",
        "Invitation · enter a path or put the .jwminvite in Downloads",
    )?
    else {
        return Ok(());
    };
    let Some(invite) = backup::unlock_dialog(&file, "invitation", Invite::read)? else {
        return Ok(());
    };
    if !picker_ui::confirm_action(
        "Join this desktop?",
        &format!(
            "Desktop ID   {}\nRelay   {}\n\nTrust this controller and save its keys? Joining checks the relay. You choose separately whether to share.",
            invite.target.id(),
            invite.target.address(),
        ),
        "Join",
    )? {
        return Ok(());
    }
    enroll(dir, &invite, false)?;
    sharing::offer(dir, &invite.target, true)
}

/// Read only after an explicit Join action, never on a background Hub probe.
pub(crate) fn join_clipboard() -> RemoteResult<()> {
    let code = Zeroizing::new(
        jwm::remote::phone_desktop::PhoneClipboard::for_local_session(crate::wayland_session())?
            .read_text()?
            .ok_or("Copy the single-use invitation first. Use Ctrl+J for an encrypted file.")?,
    );
    let ticket = crate::phone::join::Ticket::parse(code.trim())?;
    drop(code);
    if !picker_ui::confirm_action(
        "Join from clipboard?",
        &format!(
            "Desktop ID   {}\nController   {}\nUse this invitation only from a trusted controller. Save its keys here? Sharing is a separate choice.",
            ticket.id,
            ticket.endpoint()
        ),
        "Join",
    )? {
        return Ok(());
    }
    let (send, receive) = std::sync::mpsc::channel();
    let _job = spawn_setup_check(move || {
        let _ = send.send(ticket.redeem());
    })?;
    let start = Instant::now();
    let Some(result) = picker_ui::wait_for(
        "Joining computer",
        "Checking the invitation and controller certificate…",
        || match receive.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("Invitation check stopped.".into()))
            }
            Err(_) if start.elapsed() >= Duration::from_secs(12) => {
                Some(Err("Invitation timed out.".into()))
            }
            Err(_) => None,
        },
    )?
    else {
        return Ok(());
    };
    let invite = result?;
    let dir = current_remote_dir()?;
    enroll(&dir, &invite, false)?;
    sharing::offer(&dir, &invite.target, true)
}
