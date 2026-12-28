//! Shared backup and restore workflow for the Remote Control hub and CLI.
use super::{
    load_profiles, picker_ui, profile_directory, profile_error, relay_cli, validated_profile,
};
use jwm::remote::RemoteResult;
use jwm::remote::key::load_key_file;
use jwm::remote::profiles::{Connection, MAX_PROFILES, Profile, Store};
use jwm::remote::relay::{self, HostStatus};
use jwm::remote::relay_backup::{Backup, Desktop, check_password};
use jwm::remote::relay_setup::{
    HOSTS_DIR, KeyInstall, RelayConfig, Role, create_config, current_remote_dir,
    default_desktop_key, ensure_private_dir, install_key, load_config, peer_key_path,
    relay_key_path,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

type Groups = BTreeMap<String, Vec<(String, Profile)>>;

fn groups(directory: &Path) -> RemoteResult<Groups> {
    let mut groups = Groups::new();
    for (name, profile) in load_profiles(directory)? {
        if let Connection::Relay { target, .. } = &profile.connection {
            groups
                .entry(target.address().to_owned())
                .or_default()
                .push((name, profile));
        }
    }
    if groups.is_empty() {
        return Err(profile_error("No saved relay connections. Back up from a controller that already lists your desktops.").into());
    }
    Ok(groups)
}

fn collect(dir: &Path, address: &str, profiles: &[(String, Profile)]) -> RemoteResult<Backup> {
    let mut backup = Backup {
        address: address.to_owned(),
        relay_key: Zeroizing::default(),
        desktops: Vec::new(),
    };
    for (name, profile) in profiles {
        let Connection::Relay {
            target,
            relay_key_file,
            key_file,
            ..
        } = &profile.connection
        else {
            return Err(profile_error("Expected a relay connection.").into());
        };
        let access = Zeroizing::new(
            load_key_file(relay_key_file)
                .map_err(|e| io::Error::other(format!("{name}: cannot read relay key ({e})")))?,
        );
        if backup.desktops.is_empty() {
            backup.relay_key = access;
        } else if backup.relay_key != access {
            return Err(profile_error(
                "Saved connections for this relay have different relay keys.",
            )
            .into());
        }
        let path = key_file
            .clone()
            .or_else(|| default_desktop_key(dir, Role::Viewer, target.id()))
            .unwrap_or_else(|| dir.with_extension("key"));
        let key = Zeroizing::new(
            load_key_file(&path)
                .map_err(|e| io::Error::other(format!("{name}: cannot read desktop key ({e})")))?,
        );
        let mut viewer = profile.viewer.clone();
        viewer.display = None;
        viewer.desktop_backend = None;
        viewer.clipboard = false;
        backup.desktops.push(Desktop {
            name: name.clone(),
            id: target.id().to_owned(),
            viewer,
            key,
        });
    }
    backup.validate()?;
    Ok(backup)
}

fn summary(backup: &Backup) -> String {
    let mut text = format!("Relay {}\n", backup.address);
    for desktop in &backup.desktops {
        let permission = if desktop.viewer.view_only {
            "view only"
        } else {
            "request control"
        };
        text.push_str(&format!(
            "{}  ·  {}  ·  {permission}\n",
            desktop.name, desktop.id
        ));
    }
    text
}

/// Reconstruct and validate every profile locally. Never accept a destination
/// path, a command, or clipboard consent from the archive.
fn restore(backup: &Backup, dir: &Path, directory: &Path) -> RemoteResult<usize> {
    backup.validate()?;
    let config = RelayConfig::new(&backup.address, None).map_err(|e| profile_error(&e))?;
    let mut keys = BTreeMap::from([(relay_key_path(dir), backup.relay_key.as_slice())]);
    let mut profiles = Vec::new();
    for desktop in &backup.desktops {
        let path = peer_key_path(dir, &desktop.id);
        keys.insert(path.clone(), desktop.key.as_slice());
        let profile = validated_profile(Profile {
            version: 1,
            connection: Connection::Relay {
                target: config.target(&desktop.id).map_err(|e| profile_error(&e))?,
                relay_key_file: relay_key_path(dir),
                key_file: Some(path),
                prefer_lan: None,
            },
            viewer: desktop.viewer.clone(),
        })?;
        profiles.push((&desktop.name, profile));
    }

    // Hold the profile store lock across preflight and commit. Existing local
    // display, quality and permission choices win on repeated restores.
    let store = Store::init(directory)?;
    let names = store.list()?;
    ensure_private_dir(dir)?;
    ensure_private_dir(&dir.join(HOSTS_DIR))?;
    let current = load_config(dir)?;
    if current
        .as_ref()
        .is_some_and(|c| c.address != config.address)
    {
        return Err(profile_error(
            "This machine has a different default relay. Nothing was replaced.",
        )
        .into());
    }
    for (path, key) in &keys {
        if path.try_exists()? || path.is_symlink() {
            let existing = Zeroizing::new(load_key_file(path)?);
            if existing.as_slice() != *key {
                return Err(io::Error::other(format!(
                    "Different key at {}. Nothing was replaced.",
                    path.display()
                ))
                .into());
            }
        }
    }
    for (name, profile) in &profiles {
        if names.contains(name) && !store.load(name)?.same_relay_identity(profile) {
            return Err(io::Error::other(format!(
                "Connection {name} already points elsewhere. Nothing was replaced."
            ))
            .into());
        }
    }
    profiles.retain(|(name, _)| !names.contains(name));
    if profiles.len() + names.len() > MAX_PROFILES {
        return Err(profile_error("Not enough space in the connection list.").into());
    }

    // Publish only new files. On a write failure remove only files we added.
    let mut created = Vec::new();
    let mut saved = Vec::new();
    let result = (|| -> RemoteResult<()> {
        for (path, key) in keys {
            if install_key(&path, key, false)? == KeyInstall::Created {
                created.push(path);
            }
        }
        for (name, profile) in &profiles {
            store.save(name, profile, false)?;
            saved.push(name.as_str());
        }
        if current.is_none() {
            create_config(dir, &config)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        for name in saved {
            let _ = store.remove(name);
        }
        for path in created {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }
    Ok(profiles.len())
}

fn receipt(backup: &Backup, dir: &Path, added: usize, offline: bool) -> String {
    let mut text = format!(
        "{} saved connections · {added} newly added\n",
        backup.desktops.len()
    );
    if offline {
        text.push_str("Relay check skipped.\n");
    } else {
        // A slow DNS resolver or a sleeping relay must not leave the hub
        // waiting for an entire connection timeout per desktop.
        let deadline = Instant::now() + Duration::from_secs(3);
        let routes: Vec<_> = backup
            .desktops
            .iter()
            .map(|d| {
                format!("{}@{}", d.id, backup.address)
                    .parse()
                    .expect("validated route")
            })
            .collect();
        let key = relay_key_path(dir);
        let (sender, receiver) = std::sync::mpsc::channel();
        if let Err(error) = relay_cli::spawn_setup_check(move || {
            for route in routes {
                if Instant::now() >= deadline {
                    break;
                }
                let result = relay::probe_status(&route, &key);
                let failed = result.is_err();
                if sender.send(result).is_err() || failed {
                    break;
                }
            }
        }) {
            text.push_str(&format!("Saved locally. Relay check skipped. {error}"));
            return text;
        }
        for desktop in &backup.desktops {
            let status = match receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Ok(HostStatus::HostOnline)) => "registered at relay",
                Ok(Ok(HostStatus::Waiting)) => "registered at relay · waiting for a viewer",
                Ok(Ok(HostStatus::Busy)) => "registered at relay · busy",
                Ok(Ok(HostStatus::Free)) => "offline",
                result => {
                    let reason = match result {
                        Ok(Err(e)) => e.to_string(),
                        _ => "check timed out".to_string(),
                    };
                    text.push_str(&format!(
                        "Saved locally. Relay unavailable ({reason}).\nRetry with jwm-remote doctor --relay {}.\n",
                        desktop.id
                    ));
                    break;
                }
            };
            text.push_str(&format!("{}  ·  {status}\n", desktop.name));
        }
    }
    text.push_str("Open a connection in Remote Control to verify its desktop.");
    text
}

pub(super) fn download_dir() -> io::Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| io::Error::other("Missing home directory."))?;
    Ok(dirs::download_dir().unwrap_or_else(|| home.join("Downloads")))
}

fn default_path() -> io::Result<PathBuf> {
    let folder = download_dir()?;
    let time = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    Ok(folder.join(format!("JWM-Remote-{time}.jwmremote")))
}

fn write_backup(backup: &Backup, path: &Path, passphrase: &str) -> RemoteResult<()> {
    if let Some(parent) = path.parent()
        && download_dir().is_ok_and(|folder| folder == parent)
    {
        fs::create_dir_all(parent)?;
    }
    backup.write(path, passphrase)
}

pub(super) fn new_password() -> RemoteResult<Zeroizing<String>> {
    let password = relay_cli::read_secret_line("New passphrase (12+ characters): ")?;
    check_password(&password)?;
    if io::stdin().is_terminal() && relay_cli::read_secret_line("Confirm passphrase: ")? != password
    {
        return Err(profile_error("Passphrases do not match.").into());
    }
    Ok(password)
}

pub(super) fn run_backup(file: Option<PathBuf>, relay: Option<String>) -> RemoteResult<()> {
    let groups = groups(&profile_directory(None)?)?;
    let address = match relay {
        Some(address) => {
            RelayConfig::new(&address, None)
                .map_err(|e| profile_error(&e))?
                .address
        }
        None if groups.len() == 1 => groups.keys().next().unwrap().clone(),
        None => {
            return Err(io::Error::other(format!(
                "Select --relay from {}",
                groups.keys().cloned().collect::<Vec<_>>().join(", ")
            ))
            .into());
        }
    };
    let profiles = groups
        .get(&address)
        .ok_or_else(|| profile_error("No saved connections for this relay."))?;
    let backup = collect(&current_remote_dir()?, &address, profiles)?;
    let file = match file {
        Some(file) => file,
        None => default_path()?,
    };
    eprintln!(
        "{}Keep the passphrase separate from this backup.",
        summary(&backup)
    );
    let password = new_password()?;
    write_backup(&backup, &file, &password)?;
    println!("Saved encrypted backup to {}", file.display());
    Ok(())
}

pub(super) fn run_restore(file: &Path, offline: bool) -> RemoteResult<()> {
    let password = relay_cli::read_secret_line("Backup passphrase: ")?;
    let backup = Backup::read(file, &password)?;
    let dir = current_remote_dir()?;
    let added = restore(&backup, &dir, &profile_directory(None)?)?;
    println!(
        "{}{}",
        summary(&backup),
        receipt(&backup, &dir, added, offline)
    );
    Ok(())
}

pub(super) fn backup_dialog(directory: &Path) -> RemoteResult<()> {
    let groups = groups(directory)?;
    let addresses: Vec<_> = groups.keys().cloned().collect();
    let address = if addresses.len() == 1 {
        &addresses[0]
    } else {
        let Some(index) = picker_ui::choose("Relay to back up", &addresses)? else {
            return Ok(());
        };
        &addresses[index]
    };
    let backup = collect(&current_remote_dir()?, address, &groups[address])?;
    export_dialog(backup)
}

pub(super) fn single_dialog(directory: &Path) -> RemoteResult<()> {
    let groups = groups(directory)?;
    let mut choices = Vec::new();
    let mut rows = Vec::new();
    for (address, profiles) in &groups {
        for entry in profiles {
            let Connection::Relay { target, .. } = &entry.1.connection else {
                continue;
            };
            rows.push(format!("{}  |  {}", entry.0, target.as_str()));
            choices.push((address, entry));
        }
    }
    let Some(index) = picker_ui::choose("Back up one connection", &rows)? else {
        return Ok(());
    };
    let (address, profile) = choices[index];
    export_dialog(collect(
        &current_remote_dir()?,
        address,
        std::slice::from_ref(profile),
    )?)
}

fn export_dialog(backup: Backup) -> RemoteResult<()> {
    let path = default_path()?;
    let message = format!(
        "Choose a passphrase of 12 or more characters.\nAnyone with the file and passphrase can use these keys.\n\n{}\nSave to {}",
        summary(&backup),
        path.display()
    );
    let Some(password) = password_dialog("Back up connections", &message)? else {
        return Ok(());
    };
    write_backup(&backup, &path, &password)?;
    picker_ui::notice(
        "Backup saved",
        &format!(
            "{}\n\nCopy this file to Downloads on the new computer. Open Remote Control and choose Restore connections.\nKeep the passphrase separate from the file.",
            path.display()
        ),
    )
}

pub(super) fn password_dialog(
    title: &str,
    message: &str,
) -> RemoteResult<Option<Zeroizing<String>>> {
    loop {
        let Some(password) = picker_ui::secret_prompt(title, message)? else {
            return Ok(None);
        };
        if let Err(error) = check_password(&password) {
            picker_ui::notice("Choose a longer passphrase", &error.to_string())?;
            continue;
        }
        let Some(second) = picker_ui::secret_prompt(
            "Confirm passphrase",
            "Enter the same passphrase again to create the encrypted file.",
        )?
        else {
            return Ok(None);
        };
        if second != password {
            picker_ui::notice(
                "Passphrases did not match",
                "Try again. No file was written.",
            )?;
            continue;
        }
        return Ok(Some(password));
    }
}

pub(super) fn choose_file(
    title: &str,
    extension: &str,
    prompt: &str,
) -> RemoteResult<Option<PathBuf>> {
    let mut files = Vec::new();
    let mut folders = vec![download_dir()?];
    if let Some(home) = dirs::home_dir() {
        folders.push(dirs::desktop_dir().unwrap_or_else(|| home.join("Desktop")));
        folders.push(home);
    }
    folders.sort();
    folders.dedup();
    for folder in folders {
        let Ok(entries) = fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == extension)
                && entry.file_type().is_ok_and(|t| t.is_file())
                && path
                    .to_str()
                    .is_some_and(|s| s.len() < 960 && !s.chars().any(char::is_control))
            {
                files.push((entry.metadata().and_then(|m| m.modified()).ok(), path));
            }
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    files.truncate(128);
    if !files.is_empty() {
        let mut rows: Vec<_> = files
            .iter()
            .map(|(_, path)| {
                format!(
                    "{}  |  {}",
                    path.file_name().unwrap().to_string_lossy(),
                    path.parent().unwrap().display()
                )
            })
            .collect();
        rows.push(format!(
            "Other file…  |  Enter the path to a .{extension} file"
        ));
        let Some(index) = picker_ui::choose(title, &rows)? else {
            return Ok(None);
        };
        if index < files.len() {
            return Ok(Some(files.swap_remove(index).1));
        }
    }
    Ok(picker_ui::prompt(prompt, "")?
        .filter(|s| !s.is_empty())
        .map(PathBuf::from))
}

pub(super) fn unlock_dialog<T>(
    path: &Path,
    kind: &str,
    read: impl Fn(&Path, &str) -> RemoteResult<T>,
) -> RemoteResult<Option<T>> {
    let message = format!(
        "Enter the passphrase for this {kind}.\nOnly open files from a computer you trust.\n{}",
        path.display()
    );
    loop {
        let Some(password) = picker_ui::secret_prompt(&format!("Unlock {kind}"), &message)? else {
            return Ok(None);
        };
        match read(path, &password) {
            Ok(data) => return Ok(Some(data)),
            Err(error) => {
                if !picker_ui::confirm_action(
                    &format!("Could not unlock {kind}"),
                    &error.to_string(),
                    "Try again",
                )? {
                    return Ok(None);
                }
            }
        }
    }
}

pub(super) fn restore_dialog(directory: &Path) -> RemoteResult<()> {
    let Some(path) = choose_file(
        "Restore connections",
        "jwmremote",
        "Backup file · enter a path or put the file in Downloads",
    )?
    else {
        return Ok(());
    };
    let Some(backup) = unlock_dialog(&path, "backup", Backup::read)? else {
        return Ok(());
    };
    let message = format!(
        "Save connections and check the relay?\nYour desktop and clipboard stay private.\n\n{}",
        summary(&backup)
    );
    if !picker_ui::confirm_action("Restore connections?", &message, "Restore")? {
        return Ok(());
    }
    let dir = current_remote_dir()?;
    let added = restore(&backup, &dir, directory)?;
    picker_ui::notice(
        "Connections restored",
        &receipt(&backup, &dir, added, false),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, profile_from_command};
    use clap::Parser;
    use jwm::remote::quality::StreamQuality;
    use jwm::remote::relay_setup::{desktop_key_path, save_config};
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn sample() -> Backup {
        let viewer = profile_from_command(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "localhost",
                "--view-only",
                "--quality",
                "balanced",
            ])
            .unwrap()
            .command,
        )
        .unwrap()
        .viewer;
        Backup {
            address: "example.org:48221".to_owned(),
            relay_key: Zeroizing::new(vec![1; 32]),
            desktops: ["home", "office"]
                .into_iter()
                .enumerate()
                .map(|(index, id)| Desktop {
                    name: format!("gz-{id}"),
                    id: id.into(),
                    key: Zeroizing::new(vec![index as u8 + 2; 32]),
                    viewer: viewer.clone(),
                })
                .collect(),
        }
    }

    #[test]
    fn validate_before_constructing_file_paths() {
        let mut backup = sample();
        backup.desktops[1].id = "../escape".into();
        assert!(backup.validate().is_err());
        backup.desktops[1].id = "home".into();
        assert!(backup.validate().is_err());
        backup.desktops[1].id = "office".into();
        backup.desktops[1].name = "gz-home".into();
        assert!(backup.validate().is_err());
        backup.desktops[1].name = "gz-office".into();
        backup.desktops[1].viewer.clipboard = true;
        assert!(backup.validate().is_err());
        backup.desktops[1].viewer.clipboard = false;
        backup.desktops[1].viewer.desktop_backend =
            Some(jwm::remote::profiles::DesktopBackend::WaylandDesktop);
        assert!(backup.validate().is_err());
        backup.desktops[1].viewer.desktop_backend = None;
        backup.desktops[1].key = backup.relay_key.clone();
        assert!(backup.validate().is_err());
    }

    #[test]
    fn repeated_restore_keeps_local_overrides_and_enrollment() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("remote");
        let profiles = temp.path().join("profiles");
        ensure_private_dir(&dir).unwrap();
        let config = RelayConfig::new("example.org", Some("this-machine".into())).unwrap();
        save_config(&dir, &config).unwrap();
        install_key(&desktop_key_path(&dir), &[42; 32], false).unwrap();
        let backup = sample();
        assert_eq!(restore(&backup, &dir, &profiles).unwrap(), 2);
        let store = Store::open(&profiles).unwrap();
        let mut profile = store.load("gz-home").unwrap();
        assert!(profile.viewer.view_only);
        assert_eq!(profile.viewer.quality, StreamQuality::Balanced);
        profile.viewer.quality = StreamQuality::Native;
        let Connection::Relay { prefer_lan, .. } = &mut profile.connection else {
            panic!()
        };
        *prefer_lan = Some("10.2.3.4:48221".parse().unwrap());
        store.save("gz-home", &profile, true).unwrap();
        drop(store);
        assert_eq!(restore(&backup, &dir, &profiles).unwrap(), 0);
        assert_eq!(
            Store::open(&profiles).unwrap().load("gz-home").unwrap(),
            profile
        );
        assert_eq!(load_config(&dir).unwrap(), Some(config));
        assert_eq!(
            load_key_file(&desktop_key_path(&dir)).unwrap(),
            vec![42; 32]
        );
        assert_eq!(
            fs::metadata(dir.join("hosts/home.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn late_conflicts_leave_earlier_keys_and_profiles_unwritten() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("remote");
        let profiles = temp.path().join("profiles");
        ensure_private_dir(&dir).unwrap();
        ensure_private_dir(&dir.join(HOSTS_DIR)).unwrap();
        let second = peer_key_path(&dir, "office");
        let backup = sample();
        let check = || {
            assert!(restore(&backup, &dir, &profiles).is_err());
            assert!(!peer_key_path(&dir, "home").exists());
            assert!(!relay_key_path(&dir).exists());
            assert!(!profiles.join("gz-home.json").exists());
            assert!(load_config(&dir).unwrap().is_none());
        };
        install_key(&second, &[78; 32], false).unwrap();
        check();
        assert_eq!(load_key_file(&second).unwrap(), vec![78; 32]);
        fs::remove_file(&second).unwrap();
        symlink(temp.path().join("unrelated"), &second).unwrap();
        check();
        fs::remove_file(&second).unwrap();
        let other = profile_from_command(
            Cli::try_parse_from(["jwm-remote", "ssh", "other"])
                .unwrap()
                .command,
        )
        .unwrap();
        Store::init(&profiles)
            .unwrap()
            .save("gz-office", &other, false)
            .unwrap();
        check();
        assert_eq!(
            Store::open(&profiles).unwrap().load("gz-office").unwrap(),
            other
        );
    }
}
