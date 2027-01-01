//! Native terminal windows only. No shell command, path, title, environment,
//! session restore or injected keystroke is accepted from a browser.
use super::wire::{App, Reply, Start};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Package siblings and the normal desktop install locations. In particular
/// don't search the service's current directory, $PATH or a phone-provided URL.
fn installation(app: App) -> Option<PathBuf> {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned));
    let local = home().map(|p| p.join(".local/bin"));
    [
        sibling,
        local,
        Some("/usr/local/bin".into()),
        Some("/usr/bin".into()),
    ]
    .into_iter()
    .flatten()
    .map(|dir| dir.join(app.name()))
    .find(|path| executable(path))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
}

fn executable(path: &Path) -> bool {
    path.is_absolute()
        && jwm::terminal_prober::is_executable(path)
        && fs::metadata(path).is_ok_and(|m| {
            // A user installation (e.g. npm with umask 002) may grant
            // write to its owner's primary group. Never accept a publicly
            // writable program or a program owned by an unrelated account.
            let user = unsafe { libc::geteuid() };
            let own = m.uid() == user && m.gid() == unsafe { libc::getegid() };
            m.mode() & 0o002 == 0
                && (m.uid() == 0 || m.uid() == user)
                && (m.mode() & 0o020 == 0 || own)
        })
}

pub(super) fn available(apps: &BTreeSet<App>) -> BTreeSet<App> {
    if home().is_none()
        || !matches!(
            std::env::var("JTERM_REMOTE").as_deref(),
            Err(std::env::VarError::NotPresent) | Ok("on")
        )
        || !["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|s| !s.is_empty()))
    {
        return BTreeSet::new();
    }
    apps.iter()
        .copied()
        .filter(|app| installation(*app).is_some())
        .collect()
}

fn program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(name))
        .find(|p| executable(p))
}

fn args(app: App, start: Start, directory: &Path) -> Option<Vec<OsString>> {
    let home = directory.as_os_str().to_owned();
    match start {
        Start::Shell => Some(vec!["--terminal".into(), home]),
        Start::Block | Start::Unified | Start::Chat => {
            if app == App::Aether {
                program("jsh")?;
            }
            let mut args = vec!["--mode".into(), start.name().into(), "--no-restore".into()];
            // GTK treats an explicit working directory as a fresh launch
            // without configured window startup commands.
            if matches!(app, App::Anvil | App::Forge | App::Aether) {
                args.extend(["-d".into(), home]);
            }
            Some(args)
        }
        Start::Codex | Start::Agy => {
            let cli = program(start.name())?;
            Some(vec!["-d".into(), home, "-e".into(), cli.into_os_string()])
        }
    }
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

fn wait_until(child: &mut Child, deadline: Instant) -> io::Result<bool> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

// A terminal started by the login service must outlive a phone disconnect,
// a service update and a pause. Give the app its own transient user unit.
// A lost receipt may mean the window exists. Never start a second copy.
fn managed(program: &Path, args: &[OsString], home: &Path) -> io::Result<u32> {
    let unit = format!("jterm-window-{:032x}.service", rand::random::<u128>());
    let deadline = Instant::now() + Duration::from_millis(1200);
    let mut launch = quiet(&mut Command::new("/usr/bin/systemd-run"))
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--property=NoNewPrivileges=yes",
            "--unit",
            &unit,
            "--working-directory",
        ])
        .arg(home)
        .arg("--")
        .arg(program)
        .args(args)
        .spawn()?;
    if !wait_until(&mut launch, deadline)? {
        return Err(io::ErrorKind::Other.into());
    }
    let mut show = quiet(&mut Command::new("/usr/bin/systemctl"))
        .args(["--user", "show", "-p", "MainPID", "--value", &unit])
        .stdout(Stdio::piped())
        .spawn()?;
    if !wait_until(&mut show, deadline)? {
        return Err(io::ErrorKind::Other.into());
    }
    let output = show.wait_with_output()?;
    std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|p| *p > 1)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

pub(super) fn launch(app: App, start: Start, service: bool) -> Reply {
    let (Some(program), Some(home)) = (installation(app), home()) else {
        return Reply::Unavailable;
    };
    let Some(argv) = args(app, start, &home) else {
        return Reply::Unavailable;
    };
    let pid = if service {
        match managed(&program, &argv, &home) {
            Ok(pid) => pid,
            Err(_) => return Reply::Unconfirmed,
        }
    } else {
        let Ok(mut child) = quiet(&mut Command::new(program))
            .args(argv)
            .current_dir(home)
            .env_remove("NOTIFY_SOCKET")
            .env_remove("JTERM_REMOTE_LABEL")
            .process_group(0)
            .spawn()
        else {
            return Reply::Unavailable;
        };
        let pid = child.id();
        let _ = thread::Builder::new()
            .name("terminal-window".into())
            .spawn(move || {
                let _ = child.wait();
            });
        pid
    };
    Reply::Started { app, pid }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_programs_must_be_absolute_and_executable_by_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("codex");
        fs::write(&file, b"#!/bin/sh\\nexit 0\\n").unwrap();
        for (mode, ok) in [
            (0o775, true),
            (0o755, true),
            (0o777, false),
            (0o644, false),
            (0o655, false),
        ] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(executable(&file), ok, "mode {mode:03o}");
        }
    }

    #[test]
    fn new_window_uses_one_fixed_shell_directory_argument() {
        let directory = Path::new("/tmp/space and 中文");
        assert_eq!(
            args(App::Frost, Start::Shell, directory).unwrap(),
            ["--terminal", "/tmp/space and 中文"]
        );
        for start in [Start::Block, Start::Unified, Start::Chat] {
            assert!(start.integrated());
            for app in [App::Ember, App::Frost] {
                assert_eq!(
                    args(app, start, directory).unwrap(),
                    ["--mode", start.name(), "--no-restore"]
                );
            }
            for app in [App::Anvil, App::Forge] {
                assert_eq!(
                    args(app, start, directory).unwrap(),
                    [
                        "--mode",
                        start.name(),
                        "--no-restore",
                        "-d",
                        "/tmp/space and 中文"
                    ]
                );
            }
        }
        assert!(!executable(Path::new("anvil")));
        assert!(!executable(Path::new("/")));
    }
}
