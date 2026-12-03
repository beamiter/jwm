//! Start the configured desktop terminal from a verified Files location.
use crate::{
    Shared,
    native_path::ADDRESS_URI_LIMIT,
    remote_docker::FileWitness,
    remote_location::{DockerLocation, RemoteLocation},
};
use gtk4::{gio, glib, prelude::*};
use jwm_file_core::{FileIdentity, TerminalChildSetup, TerminalHandoff, TerminalLocator};
use std::{
    cell::Cell,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    time::Duration,
};

const CHILD_FLAG: &str = "--internal-files-terminal-child";
const REMOTE_CHILD_FLAG: &str = "--internal-files-remote-terminal-child";
const VIM_CHILD_FLAG: &str = "--internal-files-docker-vim-child";

pub(super) enum RemoteTerminal {
    Directory(RemoteLocation),
    DockerVim(DockerLocation, FileWitness),
}

struct Launcher {
    program: PathBuf,
    needs_execute_flag: bool,
    safe_path: OsString,
}

fn executable(path: &Path) -> bool {
    path.is_absolute()
        && fs::metadata(path)
            .is_ok_and(|stat| stat.is_file() && stat.permissions().mode() & 0o111 != 0)
}

fn pick_launcher(configured_path: &OsStr) -> io::Result<Launcher> {
    let dirs: Vec<_> = std::env::split_paths(configured_path)
        .filter(|path| path.is_absolute())
        .collect();
    let candidates = [("xdg-terminal-exec", false), ("x-terminal-emulator", true)];
    for (name, needs_execute_flag) in candidates {
        let program = dirs
            .iter()
            .map(|dir| dir.join(name))
            .find(|p| executable(p));
        if let Some(program) = program {
            return Ok(Launcher {
                program,
                needs_execute_flag,
                safe_path: std::env::join_paths(&dirs).map_err(io::Error::other)?,
            });
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no xdg-terminal-exec or x-terminal-emulator is available",
    ))
}

fn launcher_command(launcher: &Launcher) -> Command {
    let mut command = Command::new(&launcher.program);
    command
        .env("PATH", &launcher.safe_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if launcher.needs_execute_flag {
        command.arg("-e");
    }
    command
}

fn spawn_launcher(launcher: &Launcher, helper: &Path, pin: &TerminalHandoff) -> io::Result<Child> {
    let locator = pin.locator();
    let args = [
        locator.owner.to_string(),
        locator.directory.to_string(),
        locator.reply.to_string(),
        locator.expected.device.to_string(),
        locator.expected.inode.to_string(),
    ];
    // The desktop terminal only sees a trusted absolute executable and
    // numeric arguments, never a folder pathname it can re-resolve.
    launcher_command(launcher)
        .arg(helper)
        .arg(CHILD_FLAG)
        .args(args)
        .spawn()
}

pub(super) fn spawn_remote(terminal: RemoteTerminal) -> io::Result<Child> {
    let (flag, location, witness) = match terminal {
        RemoteTerminal::Directory(location) => (REMOTE_CHILD_FLAG, location, None),
        RemoteTerminal::DockerVim(location, witness) => (
            VIM_CHILD_FLAG,
            RemoteLocation::Docker(location),
            Some(witness.encoded()),
        ),
    };
    let uri = location.uri();
    if uri.len() > ADDRESS_URI_LIMIT {
        return Err(bad_request());
    }
    let launcher = pick_launcher(&std::env::var_os("PATH").unwrap_or_default())?;
    launcher_command(&launcher)
        .arg(std::env::current_exe()?)
        .arg(flag)
        // Terminal emulators receive an opaque token without shell metacharacters.
        .arg(glib::base64_encode(uri.as_bytes()).as_str())
        .args(witness)
        .spawn()
}

fn bad_request() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid terminal child arguments",
    )
}

fn field<T: std::str::FromStr>(value: &OsStr) -> io::Result<T> {
    let text = value.to_str().ok_or_else(bad_request)?;
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad_request());
    }
    text.parse().map_err(|_| bad_request())
}

fn parse_locator(args: &[OsString]) -> io::Result<TerminalLocator> {
    let [owner, directory, reply, device, inode] = args else {
        return Err(bad_request());
    };
    Ok(TerminalLocator {
        owner: field(owner)?,
        directory: field(directory)?,
        reply: field(reply)?,
        expected: FileIdentity {
            device: field(device)?,
            inode: field(inode)?,
        },
    })
}

fn configured_shell() -> PathBuf {
    std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|path| executable(path))
        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

fn parse_remote(args: &[OsString]) -> io::Result<RemoteLocation> {
    let [token] = args else {
        return Err(bad_request());
    };
    let token = token.to_str().ok_or_else(bad_request)?;
    if token.len() > ADDRESS_URI_LIMIT.div_ceil(3) * 4
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/=".contains(&byte))
    {
        return Err(bad_request());
    }
    let raw = glib::base64_decode(token);
    if glib::base64_encode(&raw).as_str() != token {
        return Err(bad_request());
    }
    let uri = std::str::from_utf8(&raw).map_err(|_| bad_request())?;
    RemoteLocation::parse(uri)
        .and_then(Result::ok)
        .ok_or_else(bad_request)
}

fn run_remote_child(args: &[OsString]) -> glib::ExitCode {
    let command = parse_remote(args)
        .map_err(|error| error.to_string())
        .and_then(|location| match location {
            RemoteLocation::Sftp { server, path } => {
                crate::remote_ssh::terminal_command(&server, &path)
            }
            RemoteLocation::Docker(location) => crate::remote_docker::terminal_command(&location),
        });
    exec_remote(command)
}

fn vim_child_command(args: &[OsString]) -> Result<Command, String> {
    let [token, witness] = args else {
        return Err(bad_request().to_string());
    };
    let location = parse_remote(std::slice::from_ref(token)).map_err(|error| error.to_string())?;
    let (RemoteLocation::Docker(location), Some(witness)) =
        (location, FileWitness::parse(witness.as_encoded_bytes()))
    else {
        return Err(bad_request().to_string());
    };
    crate::remote_docker::vim_command(&location, witness)
}

fn exec_remote(command: Result<Command, String>) -> glib::ExitCode {
    let error = command.map_or_else(|error| error, |mut client| client.exec().to_string());
    eprintln!("JWM Files could not start the remote terminal: {error}");
    glib::ExitCode::FAILURE
}

/// Recognize before GTK/display initialization so this can be a terminal's child.
pub(super) fn run_if_child() -> Option<glib::ExitCode> {
    let mut arguments = std::env::args_os().skip(1);
    let flag = arguments.next()?;
    if flag == REMOTE_CHILD_FLAG {
        return Some(run_remote_child(&arguments.take(2).collect::<Vec<_>>()));
    }
    if flag == VIM_CHILD_FLAG {
        return Some(exec_remote(vim_child_command(
            &arguments.take(3).collect::<Vec<_>>(),
        )));
    }
    if flag != CHILD_FLAG {
        return None;
    }
    let args: Vec<_> = arguments.take(6).collect();
    let result = (|| -> io::Result<()> {
        let setup = TerminalChildSetup::reopen(parse_locator(&args)?)?;
        // Replace the helper itself: no wrapper keeps handling terminal
        // signals or stands between the interactive shell and job control.
        setup.prepared()?;
        let error = Command::new(configured_shell())
            .current_dir(setup.process_cwd())
            .exec();
        setup.reject_exec();
        Err(error)
    })();
    Some(match result {
        Ok(()) => glib::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("JWM Files could not enter the selected terminal directory: {error}");
            glib::ExitCode::FAILURE
        }
    })
}

pub(super) fn install(window: &gtk4::ApplicationWindow, state: &Shared, status: &gtk4::Label) {
    let action = gio::SimpleAction::new("folder-terminal", None);
    let state = Rc::downgrade(state);
    let status = status.downgrade();
    let pending = Rc::new(Cell::new(false));
    action.connect_activate(move |_, _| {
        let Some((state, status)) = state.upgrade().zip(status.upgrade()) else {
            return;
        };
        let (path, identity, tab) = {
            let browser = state.borrow();
            if browser.pending.is_some() || browser.dialog_open || pending.get() {
                return;
            }
            let Some(identity) = browser.parent.as_ref().map(|parent| parent.identity()) else {
                return;
            };
            (browser.path().clone(), identity, browser.tabs.active_id())
        };
        status.set_text("正在打开此目录的终端…");
        let (send, receive) = futures_channel::oneshot::channel();
        let chosen = path.clone();
        pending.set(true);
        let worker = std::thread::Builder::new()
            .name("jwm-files-terminal-launch".into())
            .spawn(move || {
                let launch = (|| {
                    let search = std::env::var_os("PATH").unwrap_or_default();
                    let launcher = pick_launcher(&search)?;
                    let pin = TerminalHandoff::new(&chosen, identity)?;
                    let child = spawn_launcher(&launcher, &std::env::current_exe()?, &pin)?;
                    Ok::<_, io::Error>((pin, child))
                })();
                match launch {
                    Ok((pin, mut child)) => {
                        let result = pin.wait_for_child(Duration::from_secs(8));
                        let _ = send.send(result);
                        let _ = child.wait();
                    }
                    Err(error) => {
                        let _ = send.send(Err(error));
                    }
                }
            });
        if let Err(error) = worker {
            pending.set(false);
            status.set_text(&format!("无法打开终端：{error}"));
            return;
        }
        let (state, status) = (Rc::downgrade(&state), status.downgrade());
        let pending = pending.clone();
        glib::spawn_future_local(async move {
            let result = receive.await;
            pending.set(false);
            let Some((state, status)) = state.upgrade().zip(status.upgrade()) else {
                return;
            };
            let browser = state.borrow();
            let still_here = browser.tabs.active_id() == tab && browser.path() == &path;
            if browser.pending.is_some() || !still_here {
                return;
            }
            match result {
                Ok(Ok(())) => status.set_text("已在此目录打开终端。"),
                Ok(Err(error)) => status.set_text(&format!("无法打开终端：{error}")),
                Err(_) => status.set_text("终端启动程序未返回结果。"),
            }
        });
    });
    window.add_action(&action);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_terminal_child_accepts_only_bounded_remote_location_tokens() {
        for uri in [
            "sftp://alice%40realm@[::1]:2222/dir%20tree/%27%80%0A",
            "docker://stage+east@build-agent/dir%20tree",
        ] {
            let token = glib::base64_encode(uri.as_bytes());
            let args = [OsString::from(token.as_str())];
            assert_eq!(parse_remote(&args).unwrap().uri(), uri);
        }
        for token in ["", "broken;token", "ZmlsZTovLy90bXAv", "e==="] {
            assert!(parse_remote(&[token.into()]).is_err());
        }
        assert!(parse_remote(&["a".repeat(ADDRESS_URI_LIMIT * 2).into()]).is_err());
        assert!(parse_remote(&["eA==".into(), "extra".into()]).is_err());
    }
}
