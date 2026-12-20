//! Find the X display of the user's running JWM session.
//!
//! A host started over SSH has no `DISPLAY`, and the right value is not
//! guessable: a gdm session on the second VT is `:1` with its cookie under
//! `/run/user/<uid>/gdm/Xauthority`. The running window manager already has
//! both in its environment, and the same user may read it.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, GetPropertyReply, Window};

/// Process name of the window manager whose session is shared.
const SESSION_PROCESS: &str = "jwm";

/// Display settings of one running JWM session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionDisplay {
    pub display: String,
    pub xauthority: Option<OsString>,
    pub pid: u32,
}

/// The current user's JWM X11 session; the longest-running one when several
/// exist, since a nested test instance is always started later.
pub fn discover() -> io::Result<SessionDisplay> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    discover_in(Path::new("/proc"), uid)
}

/// Find the one JWM X11 desktop suitable for unattended sharing. Unlike a
/// manual connection, a login service must never guess between displays.
pub fn discover_single() -> io::Result<SessionDisplay> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    discover_single_in(Path::new("/proc"), uid)
}

/// Check JWM's live EWMH identity using the selected display's X authority.
/// A session name in the environment can survive a window manager change.
pub fn jwm_desktop(display: Option<&str>) -> bool {
    let Ok((conn, index)) = xbar_core::x11_connection::connect(display) else {
        return false;
    };
    let Some(screen) = conn.setup().roots.get(index) else {
        return false;
    };
    let atom = |name: &[u8]| {
        let id = conn.intern_atom(true, name).ok()?.reply().ok()?.atom;
        (id != x11rb::NONE).then_some(id)
    };
    let (Some(check), Some(name), Some(utf8)) = (
        atom(b"_NET_SUPPORTING_WM_CHECK"),
        atom(b"_NET_WM_NAME"),
        atom(b"UTF8_STRING"),
    ) else {
        return false;
    };
    // A single 32-bit unit is enough for either a window ID or "jwm".
    let property = |window: Window, key: Atom, kind: Atom| {
        conn.get_property(false, window, key, kind, 0, 1)
            .ok()?
            .reply()
            .ok()
    };
    let supporting = |window| supporting_window(&property(window, check, AtomEnum::WINDOW.into())?);
    let Some(wm) = supporting(screen.root) else {
        return false;
    };
    wm != screen.root
        && supporting(wm) == Some(wm)
        && property(wm, name, utf8).is_some_and(|reply| is_jwm_name(&reply, utf8))
}

fn supporting_window(reply: &GetPropertyReply) -> Option<Window> {
    if reply.type_ != u32::from(AtomEnum::WINDOW)
        || reply.value_len != 1
        || reply.bytes_after != 0
        || reply.value.len() != 4
    {
        return None;
    }
    reply.value32()?.next().filter(|&id| id != x11rb::NONE)
}

fn is_jwm_name(reply: &GetPropertyReply, utf8: Atom) -> bool {
    reply.type_ == utf8
        && reply.format == 8
        && reply.bytes_after == 0
        && reply.value_len as usize == SESSION_PROCESS.len()
        && reply.value == SESSION_PROCESS.as_bytes()
}

fn discover_in(proc_root: &Path, uid: u32) -> io::Result<SessionDisplay> {
    sessions_in(proc_root, uid)?
        .into_iter()
        .next()
        .map(|(_, session)| session)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no running JWM X11 session of this user was found; pass --display",
            )
        })
}

fn discover_single_in(proc_root: &Path, uid: u32) -> io::Result<SessionDisplay> {
    let mut sessions = sessions_in(proc_root, uid)?.into_iter();
    let (_, first) = sessions.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no JWM X11 desktop is running for this user. Sign in to JWM on X11 first.",
        )
    })?;
    if sessions.any(|(_, session)| session.display != first.display) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Multiple JWM X11 displays are running. Use one-time sharing on the intended desktop or keep only one JWM X11 session open.",
        ));
    }
    Ok(first)
}

fn sessions_in(proc_root: &Path, uid: u32) -> io::Result<Vec<(u64, SessionDisplay)>> {
    let mut found: Vec<(u64, SessionDisplay)> = Vec::new();
    for entry in fs::read_dir(proc_root)? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let directory = entry.path();
        // Processes come and go during the scan; any unreadable one is skipped.
        let Ok(metadata) = fs::metadata(&directory) else {
            continue;
        };
        if metadata.uid() != uid {
            continue;
        }
        let Ok(comm) = fs::read_to_string(directory.join("comm")) else {
            continue;
        };
        if comm.trim_end() != SESSION_PROCESS {
            continue;
        }
        let Ok(environ) = fs::read(directory.join("environ")) else {
            continue;
        };
        let Some((display, xauthority)) = x11_session_from_environ(&environ) else {
            continue;
        };
        let started = fs::read_to_string(directory.join("stat"))
            .ok()
            .and_then(|stat| start_time(&stat))
            .unwrap_or(u64::MAX);
        found.push((
            started,
            SessionDisplay {
                display,
                xauthority,
                pid,
            },
        ));
    }
    found.sort_by_key(|(started, session)| (*started, session.pid));
    Ok(found)
}

/// `DISPLAY` and `XAUTHORITY` from a NUL-separated environment block, or
/// `None` for a session that is not an X11 one.
fn x11_session_from_environ(environ: &[u8]) -> Option<(String, Option<OsString>)> {
    let mut display = None;
    let mut xauthority = None;
    for variable in environ.split(|&byte| byte == 0) {
        if let Some(value) = variable.strip_prefix(b"DISPLAY=") {
            display = std::str::from_utf8(value).ok().map(str::to_owned);
        } else if let Some(value) = variable.strip_prefix(b"XAUTHORITY=") {
            xauthority = Some(OsString::from_vec(value.to_vec()));
        } else if let Some(value) = variable.strip_prefix(b"XDG_SESSION_TYPE=")
            && value.eq_ignore_ascii_case(b"wayland")
        {
            // Its DISPLAY, if any, is Xwayland, not the desktop JWM draws.
            return None;
        }
    }
    let display = display.filter(|value| !value.trim().is_empty())?;
    Some((display, xauthority.filter(|value| !value.is_empty())))
}

/// Field 22 of `/proc/<pid>/stat`, read after the parenthesised name, which
/// may itself contain spaces and parentheses.
fn start_time(stat: &str) -> Option<u64> {
    let (_, after_name) = stat.rsplit_once(')')?;
    after_name.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_proc() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "jwm-remote-proc-test-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    fn process(root: &Path, pid: u32, comm: &str, started: u64, environ: &[&str]) {
        let directory = root.join(pid.to_string());
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("comm"), format!("{comm}\n")).unwrap();
        fs::write(
            directory.join("stat"),
            format!("{pid} ({comm}) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 {started} 0"),
        )
        .unwrap();
        let mut block = Vec::new();
        for variable in environ {
            block.extend_from_slice(variable.as_bytes());
            block.push(0);
        }
        fs::write(directory.join("environ"), block).unwrap();
    }

    fn current_uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    #[test]
    fn the_longest_running_jwm_session_is_shared() {
        let root = fake_proc();
        process(&root, 900, "bash", 10, &["DISPLAY=:7"]);
        // A nested test instance started later on another display.
        process(&root, 4400, "jwm", 900, &["DISPLAY=:91"]);
        process(
            &root,
            4353,
            "jwm",
            300,
            &[
                "HOME=/home/u",
                "DISPLAY=:1",
                "XAUTHORITY=/run/user/1000/gdm/Xauthority",
            ],
        );
        fs::write(root.join("self"), "not a pid").unwrap();
        let session = discover_in(&root, current_uid()).unwrap();
        assert_eq!(
            session,
            SessionDisplay {
                display: ":1".into(),
                xauthority: Some("/run/user/1000/gdm/Xauthority".into()),
                pid: 4353,
            }
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_sharing_never_guesses_between_displays() {
        let root = fake_proc();
        process(&root, 71, "jwm", 10, &["DISPLAY=:1"]);
        process(&root, 72, "jwm", 20, &["DISPLAY=:2"]);
        let error = discover_single_in(&root, current_uid()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("one-time sharing"), "{error}");
        assert_eq!(discover_in(&root, current_uid()).unwrap().display, ":1");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_processes_on_one_display_keep_the_oldest_session_and_its_cookie() {
        let root = fake_proc();
        process(&root, 11, "jwm", 20, &["DISPLAY=:5", "XAUTHORITY=/new"]);
        process(&root, 23, "jwm", 10, &["DISPLAY=:5", "XAUTHORITY=/old"]);
        process(
            &root,
            99,
            "jwm",
            1,
            &["DISPLAY=:4", "XDG_SESSION_TYPE=Wayland"],
        );
        process(&root, 91, "jwm-tool", 2, &["DISPLAY=:3"]);
        process(&root, 92, "jwm", 3, &["DISPLAY= "]);
        let session = discover_single_in(&root, current_uid()).unwrap();
        assert_eq!(session, discover_in(&root, current_uid()).unwrap());
        assert_eq!(session.display, ":5");
        assert_eq!(session.pid, 23);
        assert_eq!(session.xauthority, Some("/old".into()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn other_users_and_wayland_sessions_are_not_shared() {
        let root = fake_proc();
        process(
            &root,
            10,
            "jwm",
            1,
            &["DISPLAY=:0", "XDG_SESSION_TYPE=wayland"],
        );
        process(&root, 11, "jwm", 2, &["XAUTHORITY=/x"]);
        let error = discover_in(&root, current_uid()).unwrap_err();
        assert!(error.to_string().contains("pass --display"), "{error}");
        let error = discover_single_in(&root, current_uid()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!error.to_string().contains("--display"));
        // Only the owner's processes count.
        process(&root, 12, "jwm", 3, &["DISPLAY=:2"]);
        assert!(discover_in(&root, current_uid().wrapping_add(1)).is_err());
        assert!(discover_single_in(&root, current_uid().wrapping_add(1)).is_err());
        assert_eq!(discover_single_in(&root, current_uid()).unwrap().pid, 12);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn supporting_window_requires_exactly_one_nonzero_window_id() {
        let mut reply = GetPropertyReply {
            type_: AtomEnum::WINDOW.into(),
            format: 32,
            value_len: 1,
            value: 42u32.to_ne_bytes().to_vec(),
            ..Default::default()
        };
        assert_eq!(supporting_window(&reply), Some(42));
        reply.bytes_after = 4;
        assert_eq!(supporting_window(&reply), None);
        reply.bytes_after = 0;
        reply.format = 8;
        assert_eq!(supporting_window(&reply), None);
        reply.format = 32;
        reply.type_ = AtomEnum::CARDINAL.into();
        assert_eq!(supporting_window(&reply), None);
        reply.type_ = AtomEnum::WINDOW.into();
        reply.value = 0u32.to_ne_bytes().to_vec();
        assert_eq!(supporting_window(&reply), None);
    }

    #[test]
    fn wm_name_requires_exact_utf8_property() {
        let utf8 = 123;
        let mut reply = GetPropertyReply {
            type_: utf8,
            format: 8,
            value_len: 3,
            value: b"jwm".to_vec(),
            ..Default::default()
        };
        assert!(is_jwm_name(&reply, utf8));
        reply.bytes_after = 1;
        assert!(!is_jwm_name(&reply, utf8));
        reply.bytes_after = 0;
        reply.type_ = AtomEnum::STRING.into();
        assert!(!is_jwm_name(&reply, utf8));
        reply.type_ = utf8;
        reply.format = 16;
        assert!(!is_jwm_name(&reply, utf8));
        reply.format = 8;
        reply.value = b"JWM".to_vec();
        assert!(!is_jwm_name(&reply, utf8));
        reply.value = b"jwmx".to_vec();
        reply.value_len = 4;
        assert!(!is_jwm_name(&reply, utf8));
    }

    #[test]
    fn start_time_skips_a_name_with_spaces_and_parentheses() {
        let stat = "77 (jwm (test) x) S 1 77 77 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 4242 0";
        assert_eq!(start_time(stat), Some(4242));
        assert_eq!(start_time("garbage"), None);
    }
}
