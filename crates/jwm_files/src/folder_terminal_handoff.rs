//! Launch a terminal from Files with a held native directory, never a shell command string.
use crate::Shared;
use gtk4::{gio, glib, prelude::*};
use jwm_content_core::FileVersion;
use jwm_file_core::{FileIdentity, TerminalChildSetup, TerminalHandoff, TerminalLocator};
use jwm_knowledge::{local_source, notes_member::NotesMemberVersion, text_workspace::NotesLaunch};
use std::{
    cell::Cell,
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs, io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    time::Duration,
};

const CHILD_FLAG: &str = "--internal-files-terminal-child";

struct Launcher {
    program: PathBuf,
    needs_execute_flag: bool,
    safe_path: OsString,
}

pub(super) fn executable(path: &Path) -> bool {
    path.is_absolute()
        && fs::metadata(path)
            .is_ok_and(|stat| stat.is_file() && stat.permissions().mode() & 0o111 != 0)
}

pub(super) fn find_executable(configured_path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(configured_path)
        .filter(|path| path.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| executable(path))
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

fn spawn_launcher(
    launcher: &Launcher,
    helper: &Path,
    pin: &TerminalHandoff,
    payload: &[String],
    configure: impl FnOnce(&mut Command),
) -> io::Result<Child> {
    let locator = pin.locator();
    let args = [
        locator.owner.to_string(),
        locator.directory.to_string(),
        locator.reply.to_string(),
        locator.expected.device.to_string(),
        locator.expected.inode.to_string(),
    ];
    let mut command = Command::new(&launcher.program);
    command
        .env("PATH", &launcher.safe_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if launcher.needs_execute_flag {
        command.arg("-e");
    }
    configure(&mut command);
    // The desktop terminal only sees a trusted absolute executable and
    // encoded arguments. The helper decodes the paths after terminal startup.
    command
        .arg(helper)
        .arg(CHILD_FLAG)
        .args(args)
        .args(payload)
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

fn encode_path(path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    encoded
}

fn decode_path(value: &OsStr) -> io::Result<PathBuf> {
    let text = value.to_str().ok_or_else(bad_request)?;
    if text.is_empty()
        || !text.len().is_multiple_of(2)
        || !text.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(bad_request());
    }
    let mut raw = Vec::with_capacity(text.len() / 2);
    for offset in (0..text.len()).step_by(2) {
        let byte = u8::from_str_radix(&text[offset..offset + 2], 16).map_err(|_| bad_request())?;
        if byte == 0 {
            return Err(bad_request());
        }
        raw.push(byte);
    }
    let path = PathBuf::from(OsString::from_vec(raw));
    if !path.is_absolute() {
        return Err(bad_request());
    }
    Ok(path)
}

/// Verify an editor member under the held root before the terminal helper execs.
/// Vim uses the held parent as cwd and owns normal editing after handoff.
fn vim_member(
    held_root: &Path,
    root: &Path,
    file: &Path,
    verification: NotesMemberVersion,
) -> io::Result<(fs::File, OsString)> {
    let changed = || io::Error::other("the selected notebook or text revision has changed");
    let observed = local_source::root_identity(root).map_err(io::Error::other)?;
    if (observed.device, observed.inode) != verification.root
        || FileVersion::from(&fs::metadata(held_root)?).identity() != verification.root
        || !jwm_knowledge::text_workspace::supports_text(file)
    {
        return Err(changed());
    }
    let relative = file.strip_prefix(root).map_err(|_| bad_request())?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(bad_request());
    }
    let name = relative.file_name().ok_or_else(bad_request)?.to_owned();
    let mut parent = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(held_root)?;
    for part in relative.parent().ok_or_else(bad_request)?.components() {
        parent = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(
                PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()))
                    .join(part.as_os_str()),
            )?;
    }
    let anchored = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(&name);
    for observed in [fs::symlink_metadata(anchored)?, fs::symlink_metadata(file)?] {
        if !observed.is_file()
            || FileVersion::from(&observed).cache_key_bytes() != verification.file
        {
            return Err(changed());
        }
    }
    Ok((parent, name))
}

pub(super) fn launch_vim(
    handoff: NotesLaunch,
    configure: impl FnOnce(&mut Command) + Send + 'static,
) -> io::Result<()> {
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("jwm-files-vim-launch".into())
        .spawn(move || {
            let launch = (|| {
                let search = std::env::var_os("PATH").unwrap_or_default();
                let vim = find_executable(&search, "vim")
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "找不到 Vim 程序。"))?;
                let launcher = pick_launcher(&search)?;
                let (device, inode) = handoff.verification.root;
                let pin = TerminalHandoff::new(&handoff.root, FileIdentity { device, inode })?;
                let payload = [
                    "vim".to_owned(),
                    encode_path(&vim),
                    encode_path(&handoff.root),
                    encode_path(&handoff.file),
                    handoff.verification.encode(),
                ];
                let child = spawn_launcher(
                    &launcher,
                    &std::env::current_exe()?,
                    &pin,
                    &payload,
                    configure,
                )?;
                Ok::<_, io::Error>((pin, child))
            })();
            match launch {
                Ok((pin, mut child)) => {
                    let result = pin.wait_for_child(Duration::from_secs(8)).map_err(|error| {
                        io::Error::other(format!("Vim 启动未确认，文件版本可能已变更：{error}"))
                    });
                    let _ = send.send(result);
                    let _ = child.wait();
                }
                Err(error) => {
                    let _ = send.send(Err(error));
                }
            }
        })?;
    receive.recv().map_err(io::Error::other)?
}

/// Recognize before GTK/display initialization so this can be a terminal's child.
pub(super) fn run_if_child() -> Option<glib::ExitCode> {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next()?.as_os_str() != CHILD_FLAG {
        return None;
    }
    let args: Vec<_> = arguments.take(11).collect();
    let result = (|| -> io::Result<()> {
        let (locator, payload) = args.split_at_checked(5).ok_or_else(bad_request)?;
        let setup = TerminalChildSetup::reopen(parse_locator(locator)?)?;
        // Replace the helper itself so the interactive program owns job control.
        let error = match payload {
            [] => {
                setup.prepared()?;
                Command::new(configured_shell())
                    .current_dir(setup.process_cwd())
                    .exec()
            }
            [mode, program, root, file, version] if mode == "vim" => {
                let selected = (|| {
                    let program = decode_path(program)?;
                    if program.file_name() != Some(OsStr::new("vim")) || !executable(&program) {
                        return Err(bad_request());
                    }
                    let root = decode_path(root)?;
                    let file = decode_path(file)?;
                    let verification = version
                        .to_str()
                        .and_then(NotesMemberVersion::decode)
                        .ok_or_else(bad_request)?;
                    let (parent, name) =
                        vim_member(&setup.process_cwd(), &root, &file, verification)?;
                    Ok::<_, io::Error>((program, parent, name))
                })();
                let (program, parent, name) = match selected {
                    Ok(selected) => selected,
                    Err(error) => {
                        setup.reject_exec();
                        return Err(error);
                    }
                };
                setup.prepared()?;
                Command::new(program)
                    .current_dir(format!("/proc/self/fd/{}", parent.as_raw_fd()))
                    .arg("--")
                    .arg(name)
                    .exec()
            }
            _ => return Err(bad_request()),
        };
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
            if browser.pending.is_some()
                || browser.dialog_open
                || browser.in_knowledge()
                || pending.get()
            {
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
                    let child =
                        spawn_launcher(&launcher, &std::env::current_exe()?, &pin, &[], |_| {})?;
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
    fn vim_member_rechecks_revision_under_held_parent_before_exec() {
        let parent = std::env::temp_dir().join(format!(
            "jwm-files-vim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = parent.join("source");
        let nested = root.join("notes");
        fs::create_dir_all(&nested).unwrap();
        let name = OsString::from_vec(b"--- literal '%\x80.md".to_vec());
        let file = nested.join(&name);
        fs::write(&file, "original revision").unwrap();
        let version = NotesMemberVersion {
            root: FileVersion::from(&fs::metadata(&root).unwrap()).identity(),
            file: FileVersion::from(&fs::metadata(&file).unwrap()).cache_key_bytes(),
        };
        let root_fd = fs::File::open(&root).unwrap();
        let held = PathBuf::from(format!("/proc/self/fd/{}", root_fd.as_raw_fd()));
        assert_eq!(decode_path(OsStr::new(&encode_path(&file))).unwrap(), file);
        assert!(decode_path(OsStr::new("2f00")).is_err());
        assert!(decode_path(OsStr::new("6162")).is_err());

        fs::set_permissions(&nested, fs::Permissions::from_mode(0o100)).unwrap();
        let (pinned, leaf) = vim_member(&held, &root, &file, version).unwrap();
        assert_eq!(leaf, name);
        assert_eq!(
            FileVersion::from(&pinned.metadata().unwrap()).identity(),
            FileVersion::from(&fs::metadata(&nested).unwrap()).identity()
        );
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&file, "same inode, changed revision with different length").unwrap();
        assert!(vim_member(&held, &root, &file, version).is_err());
        let updated = NotesMemberVersion {
            root: FileVersion::from(&fs::metadata(&root).unwrap()).identity(),
            file: FileVersion::from(&fs::metadata(&file).unwrap()).cache_key_bytes(),
        };
        fs::rename(&nested, root.join("original")).unwrap();
        std::os::unix::fs::symlink("original", &nested).unwrap();
        assert!(vim_member(&held, &root, &file, updated).is_err());
        fs::remove_dir_all(&parent).unwrap();
    }
}
