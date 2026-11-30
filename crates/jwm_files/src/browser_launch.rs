//! Route ordinary local launches to the browser already on this display.
use crate::file_manager_bus::{self, JwmSession, SessionController};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    rc::Rc,
};

const DIFFERENT_DISPLAY: glib::ExitCode = glib::ExitCode::new(3);
const WINDOW_LIMIT_REACHED: glib::ExitCode = glib::ExitCode::new(4);
const SESSION_CONFLICT: glib::ExitCode = glib::ExitCode::new(5);

enum LaunchRequest<'a> {
    Open(&'a Path),
    Session { pid: u32, started: u64 },
}

fn request(arguments: &[OsString]) -> Option<(LaunchRequest<'_>, &[OsString])> {
    match arguments {
        [path, _, _, _] if Path::new(path).is_absolute() => {
            Some((LaunchRequest::Open(Path::new(path)), &arguments[1..]))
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

pub(super) fn run(
    initial: PathBuf,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>); 2],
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
    let session_request = session.is_some();
    let mut args = vec![OsString::from("jwm-files"), OsString::from("--")];
    if let Some(session) = session {
        let (pid, started) = session.wire_identity();
        args.extend([
            OsString::from("--jwm-session"),
            OsString::from(pid.to_string()),
            OsString::from(started.to_string()),
        ]);
    } else {
        args.push(initial.into_os_string());
    }
    args.extend(scope.iter().cloned());

    let flags = gio::ApplicationFlags::HANDLES_COMMAND_LINE;
    let result = run_on_display(flags, &args, &scope, home, special);
    let result =
        if result == DIFFERENT_DISPLAY || (session_request && result == glib::ExitCode::FAILURE) {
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
    result
}

fn run_on_display(
    flags: gio::ApplicationFlags,
    args: &[OsString],
    scope: &[OsString; 3],
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>); 2],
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
    let (home, special, scope) = (home.to_path_buf(), special.clone(), scope.clone());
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
    app.run_with_args_os(args)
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
