//! Display choices for foreground shares and JWM-generated relay services.
use super::{
    UNIT_NAME, autostart_host_args, current_remote_dir, invalid_input, systemctl, unit_path,
    unit_text,
};
use crate::picker_ui;
use jwm::remote::RemoteResult;
use jwm::remote::x11_capture::{ActiveMonitor, CaptureArea, active_monitors};
use std::io::{self, Write};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scope<'a> {
    Monitor(&'a ActiveMonitor),
    Switchable,
    Whole,
}

impl Scope<'_> {
    fn row(self, file_drag: bool) -> String {
        match self {
            Self::Monitor(monitor) => picker_ui::monitor_choice(monitor),
            Self::Switchable => {
                "All displays  |  Switch between screens or see the whole desktop".into()
            }
            Self::Whole if file_drag => {
                "Whole desktop  |  All screens in one view · Drag and drop files".into()
            }
            Self::Whole => "Whole desktop  |  One combined view only".into(),
        }
    }

    // Only an explicit Whole selection omits the display argument.
    // A single named monitor stays scoped even if it fills the desktop.
    pub(super) fn host_arg(self, monitors: &[ActiveMonitor]) -> RemoteResult<Option<String>> {
        match self {
            Self::Monitor(monitor) => Ok(Some(format!("--monitor={}", monitor.name))),
            Self::Switchable => {
                crate::all_monitor_grants(
                    &CaptureArea::Root,
                    monitors.iter().map(|m| m.name.clone()).collect(),
                )?;
                Ok(Some("--share-all-monitors".into()))
            }
            Self::Whole => Ok(None),
        }
    }
}

fn initial_scopes(monitors: &[ActiveMonitor], persistent: bool, file_drag: bool) -> Vec<Scope<'_>> {
    let mut choices: Vec<_> = monitors.iter().map(Scope::Monitor).collect();
    if !persistent && (monitors.len() > 1 || (monitors.len() == 1 && file_drag)) {
        choices.push(Scope::Whole);
    }
    // Preserve the existing Home (first screen) and End (switchable)
    // shortcuts when several screens are connected.
    if monitors.len() > 1 {
        choices.push(Scope::Switchable);
    }
    choices
}

pub(super) fn choose_for_share(
    monitors: &[ActiveMonitor],
    persistent: bool,
    file_drag: bool,
) -> RemoteResult<Option<Scope<'_>>> {
    let choices = initial_scopes(monitors, persistent, file_drag);
    match choices.as_slice() {
        [] => Err(invalid_input("No active displays to share.").into()),
        [only] => Ok(Some(*only)),
        _ => {
            let rows: Vec<_> = choices.iter().map(|s| s.row(file_drag)).collect();
            Ok(picker_ui::choose("Choose what to share", &rows)?
                .and_then(|i| choices.get(i).copied()))
        }
    }
}

pub(crate) fn available() -> bool {
    unit_path().is_ok_and(|unit| unit.is_file())
}

// Accept only an exact round trip of our own unit writer. Do not interpret
// arbitrary systemd units, environment substitutions, or shell expressions.
pub(super) fn service_args(text: &str) -> io::Result<Vec<String>> {
    let custom = || {
        invalid_input(
            "This is a custom host service. Change the display options in its ExecStart line instead.",
        )
    };
    let command = text
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))
        .ok_or_else(custom)?;
    let words = command
        .strip_prefix('"')
        .and_then(|line| line.strip_suffix('"'))
        .ok_or_else(custom)?;
    let mut args = Vec::new();
    for word in words.split("\" \"") {
        let mut chars = word.chars();
        let mut value = String::new();
        while let Some(c) = chars.next() {
            if c.is_control() {
                return Err(custom());
            }
            value.push(match c {
                '\\' | '%' | '$' => chars.next().ok_or_else(custom)?,
                _ => c,
            });
        }
        args.push(value);
    }
    let executable = Path::new(args.first().ok_or_else(custom)?);
    // An operator may have retained our header but substituted another
    // program. Permit an installation move and this exact running helper.
    let known = executable
        .file_name()
        .is_some_and(|name| name == "jwm-remote")
        || std::env::current_exe().is_ok_and(|own| own == executable);
    if args.len() < 3
        || !executable.is_absolute()
        || !known
        || args[1] != "host"
        || unit_text(executable, &args[2..]) != text
    {
        return Err(custom());
    }
    Ok(args.split_off(2))
}

fn without_displays(args: &[String]) -> RemoteResult<(Vec<String>, String)> {
    let mut kept = Vec::new();
    let mut words = args.iter();
    let mut policy = "Whole desktop".to_owned();
    while let Some(word) = words.next() {
        let (key, value) = word
            .split_once('=')
            .map_or((word.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--share-all-monitors" => policy = "All displays".to_owned(),
            "--share-root" => policy = "Custom selection".to_owned(),
            "--monitor" | "--share-monitor" => {
                let name = value
                    .or_else(|| words.next().map(String::as_str))
                    .ok_or_else(|| invalid_input("Missing monitor name"))?;
                if key == "--share-monitor" {
                    policy = "Custom selection".to_owned();
                } else if policy == "Whole desktop" {
                    policy = format!("Only {name}");
                }
            }
            "--region" | "--share-region" | "--window" | "--wayland-select" => {
                return Err(invalid_input(
                    "A region or application is shared. Edit its service file manually.",
                )
                .into());
            }
            "--display" => {
                let display = value.or_else(|| words.next().map(String::as_str));
                if display != Some("auto") {
                    return Err(invalid_input(
                        "The display picker requires a host following the current JWM session.",
                    )
                    .into());
                }
                kept.extend(["--display".to_owned(), "auto".to_owned()]);
            }
            _ => kept.push(word.clone()),
        }
    }
    Ok((kept, policy))
}

fn replace_unit(path: &Path, expected: &str, text: &str) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| invalid_input("Missing unit directory"))?,
    )?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    if !path.symlink_metadata()?.is_file() || std::fs::read_to_string(path)? != expected {
        return Err(invalid_input(
            "The service file changed. Reopen Shared displays to review it.",
        ));
    }
    tmp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub(crate) fn choose() -> RemoteResult<()> {
    let path = unit_path()?;
    let original = std::fs::read_to_string(&path)?;
    let args = service_args(&original)?;
    let validated = autostart_host_args(args.clone(), current_remote_dir)?;
    if validated != args || path.with_file_name(format!("{UNIT_NAME}.d")).exists() {
        return Err(invalid_input(
            "This host has custom settings. Edit its service file manually.",
        )
        .into());
    }
    let (mut updated, policy) = without_displays(&args)?;
    let monitors = active_monitors(None)?;
    let mut choices = vec![Scope::Switchable, Scope::Whole];
    choices.extend(monitors.iter().map(Scope::Monitor));
    let mut rows = vec![format!("Keep current sharing settings  |  {policy}")];
    rows.extend(choices.iter().map(|s| s.row(false)));
    let Some(choice) = picker_ui::choose("Shared displays", &rows)? else {
        return Ok(());
    };
    let Some(choice) = choice.checked_sub(1).and_then(|i| choices.get(i)).copied() else {
        return Ok(());
    };
    updated.extend(choice.host_arg(&monitors)?);
    let scope = match choice {
        Scope::Switchable => {
            "Share all screens and the combined desktop. Detect screens at each host start."
                .to_owned()
        }
        Scope::Whole => "The entire desktop, including all monitors, in one view.".to_owned(),
        Scope::Monitor(monitor) => {
            format!(
                "Only {}. Sharing will be unavailable if it is disconnected.",
                monitor.name
            )
        }
    };
    let executable = crate::child::installed_executable()?;
    let updated = unit_text(
        &executable,
        &autostart_host_args(updated, current_remote_dir)?,
    );
    if updated == original {
        return picker_ui::notice("Shared displays", "These settings are already saved.");
    }
    let message = format!(
        "{scope}\n\nRestarting an active host disconnects its viewer. Relay, input and clipboard settings stay the same. Use this sharing helper\n\n{}",
        executable.display()
    );
    if !picker_ui::confirm_action("Change shared displays?", &message, "Apply")? {
        return Ok(());
    }
    // The confirmation may have stayed open through an upgrade or a move.
    // The service must still use the helper the user just reviewed.
    if crate::child::installed_executable()? != executable {
        return Err(invalid_input("The helper moved. Close and reopen Remote Control.").into());
    }
    replace_unit(&path, &original, &updated)?;
    let reload =
        || systemctl(&["daemon-reload"]).and_then(|()| systemctl(&["try-restart", UNIT_NAME]));
    if let Err(error) = reload() {
        replace_unit(&path, &updated, &original)?;
        reload().map_err(|retry| {
            io::Error::other(format!(
                "{error}. Restored the service file, but could not reload it: {retry}"
            ))
        })?;
        return Err(io::Error::other(format!("{error}. Restored the previous settings.")).into());
    }
    picker_ui::notice(
        "Shared displays saved",
        &format!("{scope}\n\nReconnect from your controller. A stopped service stays stopped."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_desktop_requires_an_explicit_foreground_choice() {
        let monitor = |name: &str| ActiveMonitor {
            name: name.into(),
            primary: false,
            origin: (0, 0),
            size: (800, 600),
        };
        let screens = [monitor("DP-1"), monitor("DP-2")];
        let one = &screens[..1];
        let a = Scope::Monitor(&screens[0]);
        let b = Scope::Monitor(&screens[1]);
        assert!(initial_scopes(&[], false, true).is_empty());
        assert_eq!(initial_scopes(one, false, false), [a]);
        assert_eq!(initial_scopes(one, true, true), [a]);
        assert_eq!(initial_scopes(one, false, true), [a, Scope::Whole]);
        assert_eq!(
            initial_scopes(&screens, true, true),
            [a, b, Scope::Switchable]
        );
        for drag in [true, false] {
            assert_eq!(
                initial_scopes(&screens, false, drag),
                [a, b, Scope::Whole, Scope::Switchable]
            );
        }
        assert_eq!(a.host_arg(one).unwrap().as_deref(), Some("--monitor=DP-1"));
        assert_eq!(
            Scope::Switchable.host_arg(&screens).unwrap().as_deref(),
            Some("--share-all-monitors")
        );
        assert_eq!(Scope::Whole.host_arg(&screens).unwrap(), None);
        assert!(Scope::Whole.row(true).contains("Drag and drop files"));
        assert!(!Scope::Whole.row(false).contains("Drag and drop files"));
    }
    #[test]
    fn only_generated_units_can_be_changed_and_unrelated_options_survive() {
        let args = [
            "--relay",
            "home@192.0.2.1:48221",
            "--key-file",
            "/tmp/test key\\%$ \"2\"",
            "--allow-input",
            "--monitor",
            "eDP-1",
            "--share-monitor=DP-2",
            "--share-root",
            "--display",
            "auto",
        ]
        .map(String::from);
        let unit = unit_text(Path::new("/test path/jwm-remote"), &args);
        let parsed = service_args(&unit).unwrap();
        assert_eq!(parsed, args);
        assert!(service_args(&unit.replace("/test path/jwm-remote", "/bin/other")).is_err());
        assert!(service_args(&(unit + "# custom\n")).is_err());
        assert_eq!(
            without_displays(&parsed).unwrap().0,
            [&args[..5], &args[9..]].concat()
        );
        for arg in [
            "--share-region=800x600+0+0",
            "--display=:8",
            "--wayland-select",
            "--region",
        ] {
            assert!(without_displays(&[arg.into()]).is_err());
        }
    }

    #[test]
    fn changed_service_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(UNIT_NAME);
        std::fs::write(&path, "old").unwrap();
        replace_unit(&path, "old", "new").unwrap();
        assert!(replace_unit(&path, "old", "different").is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "new");
    }
}
