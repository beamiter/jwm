//! Route ordinary launches to the browser already on this display.
use crate::file_manager_bus::{self, JwmSession, SessionController};
use crate::remote_location::RemoteLocation;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_knowledge::store::Store;
use jwm_markdown::references::{excerpt_id, excerpt_uri, valid_id};
use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    rc::Rc,
};

const DIFFERENT_DISPLAY: glib::ExitCode = glib::ExitCode::new(3);
const WINDOW_LIMIT_REACHED: glib::ExitCode = glib::ExitCode::new(4);
const SESSION_CONFLICT: glib::ExitCode = glib::ExitCode::new(5);
const DIFFERENT_KNOWLEDGE_PROFILE: glib::ExitCode = glib::ExitCode::new(6);
const ANCHOR_REQUEST_CONFLICT: glib::ExitCode = glib::ExitCode::new(7);
// Use new verbs so a primary left running during an upgrade cannot
// mistake a browse-only launch for an instruction to add a source.
const KNOWLEDGE_BROWSE_V2: &str = "--knowledge-browse-v2";
const KNOWLEDGE_ATTACH_V2: &str = "--knowledge-attach-v2";
const ANCHOR_PROTOCOL: &str = "1";
const RECENT_ANCHOR_REQUESTS: usize = 128;

enum LaunchRequest<'a> {
    Open(&'a Path),
    Knowledge {
        path: Option<&'a Path>,
        explicit_source: bool,
        profile: (u64, u64),
    },
    Reveal(&'a Path),
    Remote(RemoteLocation),
    OpenAnchor {
        request_id: &'a str,
        id: &'a str,
        profile: (u64, u64),
    },
    Session {
        pid: u32,
        started: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum LaunchLocation {
    Native(PathBuf),
    Knowledge(Option<PathBuf>),
    Reveal(PathBuf),
    Remote(RemoteLocation),
    OpenAnchor(String),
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
            Self::Knowledge(path) => {
                let browse_only = path.is_none();
                let mut tabs = crate::Tabs::new(path.unwrap_or_else(|| home.to_path_buf()));
                let knowledge = &mut tabs.active_mut().knowledge;
                knowledge.active = true;
                knowledge.browse_only_home = browse_only.then(|| home.to_path_buf());
                crate::open_window_with_tabs(app, tabs, home, special, copy_buffer, None);
            }
            Self::Reveal(path) => {
                reveal(app, &path, home, special, copy_buffer);
            }
            Self::Remote(location) => crate::open_window_with_tabs(
                app,
                crate::Tabs::new_remote(location),
                home,
                special,
                copy_buffer,
                None,
            ),
            Self::OpenAnchor(id) => {
                crate::open_window_for_anchor(app, home, special, copy_buffer, id)
            }
        }
    }
}

fn request(arguments: &[OsString]) -> Option<(LaunchRequest<'_>, &[OsString])> {
    match arguments {
        [path, _, _, _] if Path::new(path).is_absolute() => {
            Some((LaunchRequest::Open(Path::new(path)), &arguments[1..]))
        }
        [verb, path, device, inode, _, _, _]
            if (verb == KNOWLEDGE_BROWSE_V2
                || verb == KNOWLEDGE_ATTACH_V2
                || verb == "--knowledge-browse"
                || verb == "--knowledge-attach"
                || verb == "--knowledge-preview"
                || verb == "--knowledge")
                && Path::new(path).is_absolute() =>
        {
            Some((
                LaunchRequest::Knowledge {
                    path: (verb != KNOWLEDGE_BROWSE_V2).then(|| Path::new(path)),
                    explicit_source: verb == KNOWLEDGE_ATTACH_V2 || verb == "--knowledge-attach",
                    profile: (
                        device.to_str()?.parse().ok()?,
                        inode.to_str()?.parse().ok()?,
                    ),
                },
                &arguments[4..],
            ))
        }
        [verb, path, _, _, _]
            if verb == OsStr::new("--reveal") && Path::new(path).is_absolute() =>
        {
            Some((LaunchRequest::Reveal(Path::new(path)), &arguments[2..]))
        }
        [verb, uri, _, _, _] if verb == OsStr::new("--remote-directory") => {
            let location = RemoteLocation::parse(uri.to_str()?)?.ok()?;
            Some((LaunchRequest::Remote(location), &arguments[2..]))
        }
        [verb, version, request_id, uri, device, inode, _, _, _]
            if verb == OsStr::new("--open-anchor") && version == OsStr::new(ANCHOR_PROTOCOL) =>
        {
            let request_id = request_id.to_str()?;
            if !valid_id(request_id) {
                return None;
            }
            Some((
                LaunchRequest::OpenAnchor {
                    request_id,
                    id: excerpt_id(uri.to_str()?)?,
                    profile: (
                        device.to_str()?.parse().ok()?,
                        inode.to_str()?.parse().ok()?,
                    ),
                },
                &arguments[6..],
            ))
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
    // An inherited FD belongs to this process. A bus receiver cannot reuse
    // it, even when its named Wayland display has the same spelling.
    let local_knowledge = matches!(
        initial,
        LaunchLocation::Knowledge(_) | LaunchLocation::OpenAnchor(_)
    ) && std::env::var_os("WAYLAND_SOCKET").is_some();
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
            LaunchLocation::Knowledge(path) => {
                let Some((device, inode)) = knowledge_profile() else {
                    return glib::ExitCode::FAILURE;
                };
                args.extend([
                    if path.is_some() {
                        KNOWLEDGE_ATTACH_V2
                    } else {
                        KNOWLEDGE_BROWSE_V2
                    }
                    .into(),
                    path.unwrap_or_else(|| home.to_path_buf()).into_os_string(),
                    device.to_string().into(),
                    inode.to_string().into(),
                ]);
            }
            LaunchLocation::Reveal(path) => {
                args.extend([OsString::from("--reveal"), path.into_os_string()]);
            }
            LaunchLocation::Remote(location) => {
                args.extend([OsString::from("--remote-directory"), location.uri().into()]);
            }
            LaunchLocation::OpenAnchor(id) => {
                let Some(uri) = excerpt_uri(&id) else {
                    return glib::ExitCode::FAILURE;
                };
                let Some((device, inode)) = knowledge_profile() else {
                    return glib::ExitCode::FAILURE;
                };
                let request_id = match jwm_knowledge::markdown::new_id() {
                    Ok(id) => id,
                    Err(error) => {
                        eprintln!("Unable to identify the Knowledge launch request: {error}");
                        return glib::ExitCode::FAILURE;
                    }
                };
                args.extend([
                    OsString::from("--open-anchor"),
                    OsString::from(ANCHOR_PROTOCOL),
                    request_id.into(),
                    uri.into(),
                    device.to_string().into(),
                    inode.to_string().into(),
                ]);
            }
        }
    }
    args.extend(scope.iter().cloned());

    let mut flags = gio::ApplicationFlags::HANDLES_COMMAND_LINE;
    if local_knowledge {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    let result = run_on_display(flags, &args, &scope, home, special);
    let result = if !local_knowledge
        && (result == DIFFERENT_DISPLAY
            || result == DIFFERENT_KNOWLEDGE_PROFILE
            || (needs_new_receiver && result == glib::ExitCode::FAILURE))
    {
        // A user session bus can be shared by independent display sessions.
        // A receiver left open during an upgrade can reject a new launch verb.
        // The standalone receiver still validates the display and profile.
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

fn knowledge_source(path: Option<&Path>, explicit_source: bool, home: &Path) -> Option<PathBuf> {
    // Legacy normal launchers sent HOME for both a bare entry and an
    // explicit HOME request. Ambiguity must not enroll the whole directory.
    path.filter(|path| explicit_source || *path != home)
        .map(Path::to_path_buf)
}

fn knowledge_profile() -> Option<(u64, u64)> {
    match Store::profile_witness_from_environment() {
        Ok(profile) => Some(profile),
        Err(error) => {
            eprintln!("Unable to open the private Knowledge profile: {error}");
            None
        }
    }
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
    let accepted_anchors = RefCell::new(VecDeque::<(String, String)>::new());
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
            LaunchRequest::Knowledge {
                path,
                explicit_source,
                profile,
            } => {
                if Store::profile_witness_from_environment().ok() != Some(profile) {
                    return DIFFERENT_KNOWLEDGE_PROFILE;
                }
                if crate::browser_window_count(app) >= crate::WINDOW_LIMIT {
                    return WINDOW_LIMIT_REACHED;
                }
                let source = knowledge_source(path, explicit_source, &home);
                LaunchLocation::Knowledge(source).open(app, &home, &special, &copy_buffer);
            }
            LaunchRequest::Reveal(path) => return reveal(app, path, &home, &special, &copy_buffer),
            LaunchRequest::Remote(location) => {
                if crate::browser_window_count(app) >= crate::WINDOW_LIMIT {
                    return WINDOW_LIMIT_REACHED;
                }
                LaunchLocation::Remote(location).open(app, &home, &special, &copy_buffer);
            }
            LaunchRequest::OpenAnchor {
                request_id,
                id,
                profile,
            } => {
                if Store::profile_witness_from_environment().ok() != Some(profile) {
                    return DIFFERENT_KNOWLEDGE_PROFILE;
                }
                if let Some((_, accepted)) = accepted_anchors
                    .borrow()
                    .iter()
                    .find(|(request, _)| request == request_id)
                {
                    return if accepted == id {
                        glib::ExitCode::SUCCESS
                    } else {
                        ANCHOR_REQUEST_CONFLICT
                    };
                }
                if crate::browser_window_count(app) >= crate::WINDOW_LIMIT {
                    return WINDOW_LIMIT_REACHED;
                }
                {
                    let mut accepted = accepted_anchors.borrow_mut();
                    if accepted.len() == RECENT_ANCHOR_REQUESTS {
                        accepted.pop_front();
                    }
                    accepted.push_back((request_id.to_owned(), id.to_owned()));
                }
                LaunchLocation::OpenAnchor(id.to_owned()).open(app, &home, &special, &copy_buffer);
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
    fn knowledge_wire_scopes_the_launch_and_preserves_native_directory_bytes() {
        let cwd = Path::new("/tmp");
        let relative = OsString::from_vec(b"research-\x80".to_vec());
        let path = cwd.join(&relative);
        assert_eq!(
            crate::launch_directory(cwd, ["--knowledge".into()]).unwrap(),
            LaunchLocation::Knowledge(None)
        );
        assert_eq!(
            crate::launch_directory(cwd, ["--knowledge".into(), relative.clone()]).unwrap(),
            LaunchLocation::Knowledge(Some(path.clone()))
        );
        assert!(
            crate::launch_directory(cwd, ["--knowledge".into(), "one".into(), "two".into()])
                .is_err()
        );
        let mut arguments = [
            "--knowledge".into(),
            path.clone().into_os_string(),
            "17".into(),
            "63".into(),
            "GdkX11Display".into(),
            ":1".into(),
            "".into(),
        ];
        let (
            LaunchRequest::Knowledge {
                path: Some(native),
                explicit_source: false,
                profile,
            },
            scope,
        ) = request(&arguments).unwrap()
        else {
            panic!("expected a scoped Knowledge launch");
        };
        assert_eq!(native, path);
        assert_eq!(profile, (17, 63));
        assert_eq!(scope, &arguments[4..]);
        for (verb, explicit) in [
            ("--knowledge-preview", false),
            ("--knowledge-browse", false),
            ("--knowledge-attach", true),
            (KNOWLEDGE_ATTACH_V2, true),
            (KNOWLEDGE_BROWSE_V2, false),
        ] {
            arguments[0] = verb.into();
            let Some((
                LaunchRequest::Knowledge {
                    path: native,
                    explicit_source,
                    profile: (17, 63),
                },
                scope,
            )) = request(&arguments)
            else {
                panic!("expected a scoped Knowledge launch for {verb}");
            };
            assert_eq!(scope, &arguments[4..]);
            assert_eq!(explicit_source, explicit);
            assert_eq!(
                native,
                (verb != KNOWLEDGE_BROWSE_V2).then_some(path.as_path())
            );
            assert_eq!(
                knowledge_source(native, explicit_source, &path).as_deref(),
                explicit.then_some(path.as_path())
            );
            assert_eq!(
                knowledge_source(native, explicit_source, cwd).as_deref(),
                native
            );
        }
        arguments[1] = relative;
        assert!(request(&arguments).is_none());
        arguments[1] = path.into_os_string();
        arguments[2] = "invalid".into();
        assert!(request(&arguments).is_none());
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

    #[test]
    fn anchor_wire_routes_one_canonical_excerpt_and_a_private_profile() {
        let id = "0123456789abcdef0123456789abcdef";
        let request_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let uri = excerpt_uri(id).unwrap();
        let mut arguments = [
            "--open-anchor".into(),
            ANCHOR_PROTOCOL.into(),
            request_id.into(),
            uri.clone().into(),
            "17".into(),
            "63".into(),
            "GdkWaylandDisplay".into(),
            "wayland-0".into(),
            "/run/user/1000".into(),
        ];
        let (
            LaunchRequest::OpenAnchor {
                request_id: sent,
                id: found,
                profile,
            },
            scope,
        ) = request(&arguments).unwrap()
        else {
            panic!("expected a scoped excerpt request");
        };
        assert_eq!((sent, found, profile), (request_id, id, (17, 63)));
        assert_eq!(scope, &arguments[6..]);
        assert_eq!(
            crate::launch_directory(
                Path::new("/tmp"),
                ["--open-anchor".into(), uri.clone().into()]
            )
            .unwrap(),
            LaunchLocation::OpenAnchor(id.into())
        );
        assert!(request(&arguments[..8]).is_none());
        for invalid in [
            "/tmp/note.md",
            "file:///tmp/note.md",
            "jwm-knowledge:excerpt/broken",
        ] {
            arguments[3] = invalid.into();
            assert!(request(&arguments).is_none());
            assert!(
                crate::launch_directory(
                    Path::new("/tmp"),
                    ["--open-anchor".into(), invalid.into()]
                )
                .is_err()
            );
        }
        arguments[3] = uri.into();
        arguments[2] = "unknown".into();
        assert!(request(&arguments).is_none());
        arguments[2] = request_id.into();
        arguments[1] = "2".into();
        assert!(request(&arguments).is_none());
    }
}
