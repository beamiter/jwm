//! Route ordinary launches to the browser already on this display.
use crate::file_manager_bus::{self, JwmSession, SessionController};
use crate::remote_location::RemoteLocation;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    rc::Rc,
};

const DIFFERENT_DISPLAY: glib::ExitCode = glib::ExitCode::new(3);
const WINDOW_LIMIT_REACHED: glib::ExitCode = glib::ExitCode::new(4);
const SESSION_CONFLICT: glib::ExitCode = glib::ExitCode::new(5);
const WORKSPACE_RESTORE_FAILED: glib::ExitCode = glib::ExitCode::new(6);

enum LaunchRequest<'a> {
    Open(&'a Path),
    Reveal(&'a Path),
    RestoreWorkspace,
    Remote(RemoteLocation),
    Session { pid: u32, started: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum LaunchLocation {
    Native(PathBuf),
    Reveal(PathBuf),
    RestoreWorkspace,
    Remote(RemoteLocation),
}

impl LaunchLocation {
    pub(super) fn open(
        self,
        app: &gtk::Application,
        home: &Path,
        special: &[(glib::UserDirectory, Option<PathBuf>)],
        copy_buffer: &crate::copy_ui::CopyBuffer,
    ) {
        match self {
            Self::Native(path) => crate::open_window(app, &path, home, special, copy_buffer),
            Self::Reveal(path) => {
                reveal(app, &path, home, special, copy_buffer);
            }
            Self::RestoreWorkspace => {
                crate::session_ui::restore_workspace(app, home, special, copy_buffer, |result| {
                    if let Err(error) = result {
                        eprintln!("{error}");
                    }
                });
            }
            Self::Remote(location) => crate::open_window_with_tabs(
                app,
                crate::Tabs::new_remote(location),
                home,
                special,
                copy_buffer,
                None,
            ),
        }
    }
}

fn request(arguments: &[OsString]) -> Option<(LaunchRequest<'_>, &[OsString])> {
    match arguments {
        [path, _, _, _] if Path::new(path).is_absolute() => {
            Some((LaunchRequest::Open(Path::new(path)), &arguments[1..]))
        }
        [verb, path, _, _, _]
            if verb == OsStr::new("--reveal") && Path::new(path).is_absolute() =>
        {
            Some((LaunchRequest::Reveal(Path::new(path)), &arguments[2..]))
        }
        [verb, _, _, _] if verb == OsStr::new("--restore-workspace") => {
            Some((LaunchRequest::RestoreWorkspace, &arguments[1..]))
        }
        [verb, uri, _, _, _] if verb == OsStr::new("--remote-directory") => {
            let location = RemoteLocation::parse(uri.to_str()?)?.ok()?;
            Some((LaunchRequest::Remote(location), &arguments[2..]))
        }
        [verb, pid, started, _, _, _] if verb == OsStr::new("--jwm-session") => Some((
            LaunchRequest::Session {
                pid: pid.to_str()?.parse().ok()?,
                started: started.to_str()?.parse().ok()?,
            },
            &arguments[3..],
        )),
        _ => None,
    }
}

fn reveal(
    app: &gtk::Application,
    path: &Path,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &crate::copy_ui::CopyBuffer,
) -> glib::ExitCode {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return glib::ExitCode::FAILURE;
    };
    if crate::device_release::is_preparing(parent) {
        eprintln!("The requested item is on a device being detached");
        return glib::ExitCode::FAILURE;
    }
    let target = crate::reveal_windows::find_items(app, &[parent])
        .into_iter()
        .next()
        .flatten();
    if target.is_none() && crate::browser_window_count(app) >= crate::WINDOW_LIMIT {
        return WINDOW_LIMIT_REACHED;
    }
    let request = crate::RevealRequest {
        names: vec![name.to_owned()],
        indexed: None,
        complete: Some(Box::new(|result| {
            if let Err(error) = result {
                eprintln!("Unable to reveal the requested item: {error}");
            }
        })),
        expires: None,
        expected_selection: None,
    };
    if let Some(target) = target {
        target.submit(request, "");
    } else {
        crate::open_window_with_reveal(app, parent, home, special, copy_buffer, Some(request));
    }
    glib::ExitCode::SUCCESS
}

pub(super) fn run(
    initial: LaunchLocation,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    session: Option<JwmSession>,
) -> glib::ExitCode {
    if let Err(error) = gtk::init() {
        eprintln!("Unable to open the JWM Files display: {error}");
        return glib::ExitCode::FAILURE;
    }
    let Some(display) = gdk::Display::default() else {
        return glib::ExitCode::FAILURE;
    };
    let backend = display.type_().name();
    let scope = [
        OsString::from(backend),
        OsString::from(display.name().as_str()),
        if backend == "GdkWaylandDisplay" {
            glib::user_runtime_dir().into_os_string()
        } else {
            OsString::new()
        },
    ];
    let needs_new_receiver = session.is_some() || !matches!(initial, LaunchLocation::Native(_));
    let mut args = vec![OsString::from("jwm-files"), OsString::from("--")];
    if let Some(session) = session {
        let (pid, started) = session.wire_identity();
        args.extend([
            OsString::from("--jwm-session"),
            OsString::from(pid.to_string()),
            OsString::from(started.to_string()),
        ]);
    } else {
        match initial {
            LaunchLocation::Native(path) => args.push(path.into_os_string()),
            LaunchLocation::Reveal(path) => {
                args.extend([OsString::from("--reveal"), path.into_os_string()]);
            }
            LaunchLocation::RestoreWorkspace => {
                args.push(OsString::from("--restore-workspace"));
            }
            LaunchLocation::Remote(location) => {
                args.extend([OsString::from("--remote-directory"), location.uri().into()]);
            }
        }
    }
    args.extend(scope.iter().cloned());

    let flags = gio::ApplicationFlags::HANDLES_COMMAND_LINE;
    let result = run_on_display(flags, &args, &scope, home, special);
    let result = if result == DIFFERENT_DISPLAY
        || (needs_new_receiver && result == glib::ExitCode::FAILURE)
    {
        // A user session bus can be shared by independent display sessions.
        // Older ordinary clients also reject the new session-only verb. The
        // standalone receiver still revalidates its exact session identity.
        run_on_display(
            flags | gio::ApplicationFlags::NON_UNIQUE,
            &args,
            &scope,
            home,
            special,
        )
    } else {
        result
    };
    if result == WINDOW_LIMIT_REACHED {
        eprintln!(
            "JWM Files can open up to {} browser windows.",
            crate::WINDOW_LIMIT
        );
    }
    if result == WORKSPACE_RESTORE_FAILED {
        eprintln!("JWM Files could not restore the saved workspace.");
    }
    result
}

fn run_on_display(
    flags: gio::ApplicationFlags,
    args: &[OsString],
    scope: &[OsString; 3],
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
) -> glib::ExitCode {
    let app = gtk::Application::builder()
        .application_id(crate::APP_ID)
        .flags(flags)
        .build();
    let copy_buffer = crate::copy_ui::CopyBuffer::default();
    let session = Rc::new(RefCell::new(None::<SessionController>));
    app.connect_shutdown({
        let session = session.clone();
        move |_| {
            session.take();
        }
    });
    let (home, special, scope) = (home.to_path_buf(), special.to_vec(), scope.clone());
    let local_restore_failed = Rc::new(Cell::new(false));
    let restore_failed = Rc::clone(&local_restore_failed);
    app.connect_command_line(move |app, command| {
        // The sender resolved relative paths against its own cwd before
        // releasing that directory. GApplication forwards native byte strings.
        let arguments = command.arguments();
        let arguments = arguments.get(1..).unwrap_or_default();
        let arguments = match arguments.split_first() {
            Some((first, rest)) if first == OsStr::new("--") => rest,
            _ => arguments,
        };
        let Some((request, sender_scope)) = request(arguments) else {
            return glib::ExitCode::FAILURE;
        };
        if sender_scope != scope {
            return DIFFERENT_DISPLAY;
        }
        match request {
            LaunchRequest::Open(path) => {
                if crate::browser_window_count(app) >= crate::WINDOW_LIMIT {
                    return WINDOW_LIMIT_REACHED;
                }
                crate::open_window(app, path, &home, &special, &copy_buffer);
            }
            LaunchRequest::Reveal(path) => return reveal(app, path, &home, &special, &copy_buffer),
            LaunchRequest::RestoreWorkspace => {
                let command = command.clone();
                let restore_failed = Rc::clone(&restore_failed);
                crate::session_ui::restore_workspace(
                    app,
                    &home,
                    &special,
                    &copy_buffer,
                    move |result| {
                        if let Err(error) = result {
                            eprintln!("{error}");
                            if command.is_remote() {
                                command.set_exit_code(WORKSPACE_RESTORE_FAILED);
                            } else {
                                // GApplication captures the local exit code before
                                // the asynchronous workspace read finishes.
                                restore_failed.set(true);
                            }
                        }
                    },
                );
            }
            LaunchRequest::Remote(location) => {
                if crate::browser_window_count(app) >= crate::WINDOW_LIMIT {
                    return WINDOW_LIMIT_REACHED;
                }
                LaunchLocation::Remote(location).open(app, &home, &special, &copy_buffer);
            }
            LaunchRequest::Session { pid, started } => {
                let Some(requested) = JwmSession::from_wire(pid, started) else {
                    return glib::ExitCode::FAILURE;
                };
                if let Some(active) = session
                    .borrow()
                    .as_ref()
                    .filter(|active| active.is_active())
                {
                    return if active.matches_session(&requested) {
                        glib::ExitCode::SUCCESS
                    } else {
                        SESSION_CONFLICT
                    };
                }
                drop(session.take());
                session.replace(Some(file_manager_bus::start_session(
                    app,
                    copy_buffer.clone(),
                    home.clone(),
                    special.clone(),
                    requested,
                )));
            }
        }
        glib::ExitCode::SUCCESS
    });
    app.connect_activate(|app| {
        if let Some(window) = app.active_window() {
            window.present();
        }
    });
    let result = app.run_with_args_os(args);
    if local_restore_failed.get() {
        WORKSPACE_RESTORE_FAILED
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    #[test]
    fn ordinary_wire_preserves_native_path_and_three_display_fields() {
        let raw = OsString::from_vec(b"/tmp/folder-%\x80".to_vec());
        let arguments = [raw, "GdkX11Display".into(), ":1".into(), "".into()];
        let (LaunchRequest::Open(path), scope) = request(&arguments).unwrap() else {
            panic!("ordinary wire must retain its directory request");
        };
        assert_eq!(path.as_os_str().as_bytes(), b"/tmp/folder-%\x80");
        assert_eq!(scope, &arguments[1..]);
        assert!(request(&arguments[..3]).is_none());
        assert!(request(&["relative".into(), "backend".into(), ":1".into(), "".into()]).is_none());
    }

    #[test]
    fn reveal_wire_preserves_a_native_item_path() {
        let raw = OsString::from_vec(b"/tmp/folder/recording-%\x80.gif".to_vec());
        let cwd = Path::new("/tmp");
        assert_eq!(
            crate::launch_directory(cwd, ["--reveal".into(), raw.clone()]).unwrap(),
            LaunchLocation::Reveal(PathBuf::from(&raw)),
        );
        let mut arguments = [
            "--reveal".into(),
            raw,
            "GdkX11Display".into(),
            ":1".into(),
            "".into(),
        ];
        let (LaunchRequest::Reveal(path), scope) = request(&arguments).unwrap() else {
            panic!("expected a local item to reveal");
        };
        assert_eq!(
            path.as_os_str().as_bytes(),
            b"/tmp/folder/recording-%\x80.gif"
        );
        assert_eq!(scope, &arguments[2..]);
        arguments[1] = "relative.gif".into();
        assert!(request(&arguments).is_none());
        assert!(crate::launch_directory(cwd, ["--reveal".into()]).is_err());
    }

    #[test]
    fn remote_wire_routes_only_validated_directory_addresses() {
        let mut arguments = [
            "--remote-directory".into(),
            "ssh://alice@host/docs%20and%20notes".into(),
            "GdkX11Display".into(),
            ":1".into(),
            "".into(),
        ];
        let (LaunchRequest::Remote(location), scope) = request(&arguments).unwrap() else {
            panic!("expected a remote directory request");
        };
        assert_eq!(location.uri(), "sftp://alice@host/docs%20and%20notes");
        assert_eq!(scope, &arguments[2..]);
        arguments[1] = "sftp://alice:password@host/".into();
        assert!(request(&arguments).is_none());
        arguments[1] = "/tmp/test".into();
        assert!(request(&arguments).is_none());
    }

    #[test]
    fn session_wire_has_an_explicit_verb_and_separate_identity_fields() {
        let mut arguments: Vec<OsString> = [
            "--jwm-session",
            "42",
            "123456",
            "GdkWaylandDisplay",
            "wayland-0",
            "/run/user/1000",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let (LaunchRequest::Session { pid, started }, scope) = request(&arguments).unwrap() else {
            panic!("session wire must identify its watched process");
        };
        assert_eq!((pid, started), (42, 123456));
        assert_eq!(scope, &arguments[3..]);
        arguments[0] = "--unknown".into();
        assert!(request(&arguments).is_none());
        arguments[0] = "--jwm-session".into();
        arguments[1] = "invalid".into();
        assert!(request(&arguments).is_none());
    }
}
