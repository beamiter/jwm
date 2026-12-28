//! Explicit desktop sharing after enrollment. A one-session host belongs to the
//! stop strip. Only a separate, confirmed choice can install a user service.
use super::displays::Scope;
use super::*;
use crate::access_ui::{Clipboard, CopyPreset, Side};
use crate::child::Foreground;
use crate::phone::lock::LockGuard;
use std::process::Stdio;

#[derive(Default)]
struct Sharing {
    input: bool,
    clipboard: Clipboard,
    lan: Option<std::net::SocketAddrV4>,
    audio: bool,
}

fn desktop_access() -> RemoteResult<Option<Sharing>> {
    let mut access = Sharing::default();
    match picker_ui::choose(
        "Desktop access",
        &[
            "View only  |  Keep keyboard, mouse and clipboard private".to_owned(),
            "Allow control  |  Keyboard and mouse, no clipboard".to_owned(),
            "Control + send copies  |  Keyboard and mouse · Send text and images to the viewer only".to_owned(),
            "Control + copies both ways  |  Keyboard and mouse · Share text and images in both directions".to_owned(),
            "Customize…  |  Input, clipboard, file copies, sound and LAN + relay".to_owned(),
        ],
    )? {
        Some(0) => return Ok(Some(access)),
        Some(1) => {
            return Ok(Some(Sharing {
                input: true,
                ..access
            }));
        }
        Some(index @ (2 | 3)) => {
            let preset = if index == 2 { CopyPreset::FromHost } else { CopyPreset::BothWays };
            return Ok(Some(Sharing {
                input: true,
                clipboard: preset.clipboard(),
                ..access
            }));
        }
        None => return Ok(None),
        _ => {}
    }
    let mut selected = 0;
    loop {
        let rows = [
            format!(
                "Input  |  {}",
                if access.input {
                    "Keyboard and mouse"
                } else {
                    "Off"
                }
            ),
            format!("Clipboard…  |  {}", access.clipboard.summary(Side::Desktop)),
            format!(
                "LAN + relay  |  {}",
                access
                    .lan
                    .map_or_else(|| "Relay only".into(), |a| a.to_string())
            ),
            format!(
                "System sound · {}  |  Includes calls and other apps, never microphone input",
                if access.audio { "ON" } else { "Off" }
            ),
            "Continue…  |  Review access before sharing".into(),
        ];
        let Some(index) = picker_ui::choose_at("Sharing options", &rows, selected)? else {
            return Ok(None);
        };
        selected = index;
        match index {
            0 => access.input = !access.input,
            1 => {
                access.clipboard.choose(Side::Desktop, true)?;
            }
            2 if access.lan.is_some() => access.lan = None,
            2 => {
                let networks = jwm::remote::lan::networks()?;
                let rows = networks
                    .iter()
                    .map(|net| {
                        format!(
                            "{}  |  Allow this LAN on TCP {}",
                            net.source,
                            jwm::remote::usability::DEFAULT_PORT
                        )
                    })
                    .collect::<Vec<_>>();
                if rows.is_empty() {
                    picker_ui::notice(
                        "No private network",
                        "Connect to a trusted LAN to enable this option.",
                    )?;
                } else if let Some(i) = picker_ui::choose("Private LAN", &rows)? {
                    access.lan = Some(std::net::SocketAddrV4::new(
                        networks[i].source,
                        jwm::remote::usability::DEFAULT_PORT,
                    ));
                }
            }
            3 => access.audio = !access.audio,
            _ => return Ok(Some(access)),
        }
    }
}

pub(super) fn offer(dir: &Path, target: &RelayTarget, joined: bool) -> RemoteResult<()> {
    let title = if joined {
        "Desktop joined"
    } else {
        "Share this desktop"
    };
    let relay = relay_key_path(dir);
    let desktop = desktop_key_path(dir);
    let access = Zeroizing::new(load_key_file(&relay)?);
    let key = Zeroizing::new(load_key_file(&desktop)?);
    if access == key {
        return Err(invalid_input("The relay and desktop keys must be different.").into());
    }
    drop((access, key));
    let Some(status) = check_relay(target, &relay)? else {
        return Ok(());
    };
    match status {
        Ok(HostStatus::Free) => {}
        Ok(state) => {
            let reason = match state {
                HostStatus::Waiting => "is online and waiting for a viewer",
                HostStatus::Busy => "is already in a session",
                _ => "is already online",
            };
            return picker_ui::notice(
                title,
                &format!(
                    "{} {reason}.\n\nNo new sharing started. If this is another computer, stop its host before sharing here.",
                    target.id()
                ),
            );
        }
        Err(error) => {
            return picker_ui::notice(
                title,
                &format!(
                    "Settings saved. No new sharing started.\n\n{error}\n\nCheck {} and the relay key, then return to Remote Control → Ctrl+J → Share this desktop.",
                    target.address()
                ),
            );
        }
    }
    let mut choices = vec![
        format!("Done  |  {} · Keep current sharing settings", target.id()),
        "Share one session…  |  Stops on disconnect, JWM lock or Stop sharing".to_owned(),
    ];
    let wayland = crate::wayland_session();
    if !wayland && !displays::available() {
        choices.push("Share after login…  |  Requires JWM X11 · Start now and at login".to_owned());
    }
    let persistent = match picker_ui::choose(title, &choices)? {
        Some(1) => false,
        Some(2) => true,
        _ => return Ok(()),
    };
    if persistent && !jwm::remote::session_env::jwm_desktop(None) {
        return picker_ui::notice(
            "Automatic sharing unavailable",
            "Start Remote Control in a JWM X11 desktop. You can still use Share one session here. Nothing was installed.",
        );
    }
    if persistent && !systemctl_quiet(&["is-active", "--quiet", "graphical-session.target"]) {
        return picker_ui::notice(
            "Automatic sharing unavailable",
            "This login has no active systemd graphical session. Use Share one session instead. Nothing was installed.",
        );
    }
    let Some(Sharing {
        input,
        clipboard,
        lan,
        audio,
    }) = desktop_access()?
    else {
        return Ok(());
    };
    let monitors = crate::desktop_monitors(wayland, None)?;
    let files = clipboard.enabled && clipboard.mode == crate::ClipboardMode::All;
    let drag = input && files && jwm::remote::capabilities::file_drag_enabled();
    let Some(choice) = displays::choose_for_share(&monitors, persistent, drag)? else {
        return Ok(());
    };
    let scope = match choice {
        Scope::Monitor(monitor) => format!("Only {}", monitor.name),
        Scope::Switchable => "All displays with switching and a combined view".to_owned(),
        Scope::Whole => "Whole desktop · All screens in one fixed view".to_owned(),
    };
    let mut args = vec![
        "--relay".to_owned(),
        target.as_str().to_owned(),
        "--relay-key-file".to_owned(),
        path_arg(&relay)?,
        "--key-file".to_owned(),
        path_arg(&desktop)?,
    ];
    args.extend(choice.host_arg(&monitors)?);
    if wayland {
        args.push("--wayland-desktop".to_owned());
    }
    if input {
        args.push("--allow-input".to_owned());
    }
    clipboard.host_args(&mut args);
    if audio {
        args.push("--allow-audio".into());
    }
    if let Some(ip) = lan {
        args.extend(["--lan-listen".into(), ip.to_string()]);
    }
    let access = if input {
        "Control · Keys go to the focused window."
    } else {
        "Keyboard and mouse off"
    };
    let (title, duration, action) = if persistent {
        (
            "Enable automatic sharing?",
            "Starts now and at each JWM X11 login, even while locked.",
            "Enable",
        )
    } else {
        (
            "Share one session?",
            "Stops on disconnect, JWM lock or Stop sharing.",
            "Share",
        )
    };
    let mut message = format!(
        "{duration}\n{scope}\n{access}\n{}\n{}",
        clipboard.summary(Side::Desktop),
        target.as_str()
    );
    if files {
        message.push_str(if drag && choice == Scope::Whole {
            match clipboard.direction {
                crate::ClipboardDirection::Both => "\nDrag files in both directions.",
                crate::ClipboardDirection::ToHost => "\nAccept files dragged from the viewer only.",
                crate::ClipboardDirection::FromHost => "\nDrag files to the viewer only.",
            }
        } else {
            "\nFiles can only be copied and pasted. Drag and drop is off."
        });
    }
    if audio {
        message.push_str("\nAllow listening to system output from all apps, including calls.");
    }
    if wayland {
        if input || clipboard.enabled || audio {
            message.push_str("\nPress Ctrl+Shift+F12 on this computer to confirm within 30 seconds. Esc declines.");
        }
        message.push_str("\nDuring sharing, Ctrl+Shift+F12 stops access.");
    }
    if let Some(ip) = lan {
        message.push_str(&format!(
            "\nAlso listen on {ip}. Set this address in the viewer’s F2 → Network route."
        ));
    }
    if !picker_ui::confirm_action(title, &message, action)? {
        return Ok(());
    }
    let guard = LockGuard::detect()?;
    if persistent {
        let unit = unit_path()?;
        ensure_new_file(&unit)?;
        ensure_new_file(&unit.with_file_name(format!("{UNIT_NAME}.d")))?;
        args.extend(["--display".to_owned(), "auto-single".to_owned()]);
        run_autostart(AutostartAction::Install {
            replace: false,
            no_enable: false,
            host_args: args,
        })?;
        picker_ui::notice(
            "Automatic sharing enabled",
            "Return to Remote Control → Ctrl+J → Turn off background sharing to end access. The desktop keys stay saved.",
        )
    } else {
        args.push("--once".to_owned());
        share_once(target.id(), input, args, guard)
    }
}

fn path_arg(path: &Path) -> io::Result<String> {
    path.to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| invalid_input("Use a UTF-8 configuration path without control characters."))
}

fn managed_service(unit: &Path) -> RemoteResult<String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    const MAX_UNIT_BYTES: u64 = 64 * 1024;

    // Do not follow links or read an arbitrary file while building the menu.
    let custom = || invalid_input("Manage this custom service with systemctl --user.");
    let drop_in = unit.with_file_name(format!("{UNIT_NAME}.d"));
    if !drop_in
        .symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        || !unit.symlink_metadata()?.is_file()
    {
        return Err(custom().into());
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(unit)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(custom().into());
    }
    let mut text = String::new();
    file.take(MAX_UNIT_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_UNIT_BYTES || displays::service_args(&text).is_err() {
        return Err(custom().into());
    }
    Ok(text)
}

pub(super) fn can_remove_service() -> bool {
    unit_path().is_ok_and(|unit| managed_service(&unit).is_ok())
}

pub(super) fn remove_service() -> RemoteResult<()> {
    let unit = unit_path()?;
    let original = managed_service(&unit)?;
    if !picker_ui::confirm_action(
        "Turn off background sharing?",
        "Disconnect any active viewer and remove the automatic desktop service. Your saved keys, connections and phone settings will stay unchanged.",
        "Turn off",
    )? {
        return Ok(());
    }
    if managed_service(&unit)? != original {
        return Err(invalid_input("Service settings changed. Reopen Remote Control.").into());
    }
    run_autostart(AutostartAction::Remove)?;
    picker_ui::notice(
        "Automatic sharing off",
        "The background desktop service was stopped and removed.",
    )
}

fn share_once(id: &str, input: bool, args: Vec<String>, mut guard: LockGuard) -> RemoteResult<()> {
    let executable = crate::child::installed_executable()?;
    let mut window = picker_ui::PhoneWindow::desktop(id, input)?;
    if !window.poll(false, 0, 0)? {
        return Ok(());
    }
    let mut command = Process::new(executable);
    command.arg("host").args(&args).stdin(Stdio::null());
    let progress = crate::child::watch_progress(&mut command)?;
    guard.check()?;
    let mut host = Foreground::spawn(&mut command)?;
    drop(command);
    let mut checked = Instant::now();
    loop {
        if let Some(state) = crate::child::latest_progress(&progress)? {
            window.update_desktop(state)?;
        }
        if !window.poll(false, 0, 0)? {
            return Ok(());
        }
        if checked.elapsed() >= Duration::from_millis(150) {
            guard.check()?;
            checked = Instant::now();
        }
        if let Some(status) = host.try_wait()? {
            if status.success() {
                return Ok(());
            }
            return Err(io::Error::other(format!(
                "Desktop sharing ended ({status}). Check this ID, the relay and the selected display."
            )).into());
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}
