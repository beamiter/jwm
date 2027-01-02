//! One foreground process per relay guest. Only the invitation key goes in
//! the file. Both ends must already have access to the chosen JWM relay.
use super::{Client, RemoteResult, Request, Response, Role, find, wire};
use crate::RelayArgs;
use crate::phone::{device, terminal};
use jwm::remote::{
    key::load_key_file,
    relay::{
        RelayTarget,
        terminal::{Link, Route},
    },
    relay_setup,
};
use serde::{Deserialize, Serialize};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    flag,
};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::{thread, time::Duration};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Invitation {
    version: u8,
    target: RelayTarget,
    session: String,
    // Informational for the recipient. The host enforces its original grant.
    role: Role,
    session_key: Zeroizing<Vec<u8>>,
}

impl Invitation {
    fn route(&self, key_file: &Path) -> RemoteResult<Route> {
        if self.version != 1
            || self.session.len() != 32
            || !self
                .session
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err("invalid or unsupported shared session invitation".into());
        }
        let relay_key = Zeroizing::new(load_key_file(key_file)?);
        Route::session(&self.target, &relay_key, &self.session_key)
    }
}

// Private to one resolved endpoint. Never reuse this hint across sessions
// or publications, and never cache a link, a grant or an input receipt.
pub(super) struct Routes {
    pinned: Vec<Route>,
    preferred: AtomicUsize,
}

impl Routes {
    pub(super) fn new(pinned: Vec<Route>, hint: Option<usize>) -> Self {
        let preferred = AtomicUsize::new(hint.filter(|&n| n < pinned.len()).unwrap_or(0));
        Self { pinned, preferred }
    }

    pub(super) fn remember(&self, guest: &Guest) {
        self.preferred.store(guest.index, Ordering::Relaxed);
    }
}

pub(super) struct Guest {
    index: usize,
    link: Link,
}

pub(super) fn destination(invite: &Path, key: Option<&Path>) -> RemoteResult<(String, Route)> {
    let invitation: Invitation =
        device::read(invite)?.ok_or("missing shared session invitation")?;
    let key_file = match key {
        Some(file) => file.to_path_buf(),
        None => relay_setup::relay_key_path(&relay_setup::current_remote_dir()?),
    };
    let route = invitation.route(&key_file)?;
    Ok((invitation.session, route))
}

impl Guest {
    pub(super) fn connect(routes: &Routes) -> RemoteResult<Self> {
        let preferred = routes.preferred.load(Ordering::Relaxed);
        let (index, link) = Route::connect_preferred(&routes.pinned, preferred)?;
        Ok(Self { index, link })
    }

    pub(super) fn exchange(&mut self, request: Request) -> RemoteResult<Response> {
        self.link.exchange_record(&request)
    }
}

// Deny by default, including all current and future owner commands. A
// reconnect gets a fresh local socket and must join again before polling.
fn restrict(request: Request, session: &str, grant: Role, joined: bool) -> Option<Request> {
    match (joined, request) {
        (false, Request::Join { id, name, role }) if id == session => Some(Request::Join {
            id,
            name,
            role: role.min(grant),
        }),
        (true, Request::Poll { known }) => Some(Request::Poll {
            known: super::stream::forwarded(known),
        }),
        (true, request @ Request::History { .. }) => Some(request),
        (true, request @ Request::Propose { .. }) if grant >= Role::Propose => Some(request),
        (
            true,
            request @ (Request::Write { .. }
            | Request::WriteSync { .. }
            | Request::Resolve { .. }
            | Request::Focus { .. }),
        ) if grant == Role::Edit => Some(request),
        _ => None,
    }
}

fn grant(app: wire::App, session: &str) -> RemoteResult<Role> {
    let response = Client::connect(app)?.exchange(Request::List)?.result()?;
    let Response::Catalog(catalog) = response else {
        return Err("unexpected session catalog".into());
    };
    catalog
        .sessions
        .into_iter()
        .find(|entry| entry.id == session)
        .map(|entry| entry.role)
        .ok_or_else(|| "session ended".into())
}

/// All remote participants pass the same narrow allowlist. The first
/// successful join attaches a new, independent broker connection.
pub(super) fn forward(
    client: &mut Option<Client>,
    app: wire::App,
    session: &str,
    role: Role,
    request: Request,
) -> RemoteResult<Response> {
    let Some(request) = restrict(request, session, role, client.is_some()) else {
        return Ok(Response::error("operation outside invitation"));
    };
    if let Some(client) = client {
        return client.exchange(request);
    }
    let mut local = Client::connect(app)?;
    let response = local.exchange(request)?;
    if matches!(response, Response::State(_)) {
        *client = Some(local);
    }
    Ok(response)
}

pub(super) fn invite(
    session: String,
    relay: RelayArgs,
    output: PathBuf,
    role: Role,
) -> RemoteResult<()> {
    let (app, session) = find(&session, true)?;
    if role > grant(app, &session)? {
        return Err("invitation exceeds the shared session's role".into());
    }
    let (target, key_file) = terminal::endpoint(&relay)?;
    let invitation = Invitation {
        version: 1,
        target,
        session,
        role,
        session_key: Zeroizing::new(rand::random::<[u8; 32]>().to_vec()),
    };
    let route = invitation.route(&key_file)?;
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        flag::register(signal, stop.clone())?;
    }
    terminal::save_new(&output, &invitation)?;
    eprintln!(
        "已生成 {} 邀请文件 {}。请私下传给已有中继权限的参与者，并保留 600 权限。\n\
         镜像  jwm-remote terminal session mirror --invite <邀请文件> --name <名字>\n\
         协作  jwm-remote terminal session join --invite <邀请文件> --name <名字>\n\
         保持本窗口运行。每个中继 ID 同时限一人连接，按 Ctrl+C 撤销此邀请。",
        role.label(),
        output.display()
    );
    if role == Role::Edit {
        eprintln!("编辑权限允许参与者以当前用户身份执行命令。");
    }
    let session = invitation.session.as_str();
    thread::scope(|scope| {
        // Also release an idle registration if the tab or broker disappears.
        // Each live request is independently authorized by the broker.
        let watchdog = scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                thread::park_timeout(Duration::from_secs(1));
                if !stop.load(Ordering::Acquire) && grant(app, session).is_err() {
                    eprintln!("Shared session is no longer available.");
                    stop.store(true, Ordering::Release);
                }
            }
        });
        let result = route.serve_records(&stop, || {
            let mut client: Option<Client> = None;
            move |request| forward(&mut client, app, session, role, request)
        });
        stop.store(true, Ordering::Release);
        watchdog.thread().unpark();
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn join(id: &str, role: Role) -> Request {
        Request::Join {
            id: id.into(),
            name: "guest".into(),
            role,
        }
    }

    #[test]
    fn guest_must_join_exactly_once_and_cannot_raise_either_role() {
        assert!(restrict(join("other", Role::Edit), "tab", Role::Edit, false).is_none());
        assert!(restrict(join("tab", Role::Edit), "tab", Role::Edit, true).is_none());
        for (requested, granted, expected) in [
            (Role::Edit, Role::Propose, Role::Propose),
            (Role::View, Role::Edit, Role::View),
            (Role::Edit, Role::Edit, Role::Edit),
        ] {
            assert!(matches!(
                restrict(join("tab", requested), "tab", granted, false),
                Some(Request::Join { role, .. }) if role == expected
            ));
        }
    }

    #[test]
    fn no_local_management_and_no_guest_mutations_above_the_grant() {
        let propose = || Request::Propose {
            text: "draft".into(),
            turn: 1,
        };
        let resolve = || Request::Resolve { id: 1 };
        assert!(restrict(Request::List, "tab", Role::Edit, true).is_none());
        for joined in [false, true] {
            use super::super::{Control, pool};
            for action in [
                pool::Action::Inspect,
                pool::Action::Withdraw,
                pool::Action::Publish {
                    peer: "peer".into(),
                    role: Role::Edit,
                },
            ] {
                assert!(
                    restrict(
                        Request::Pool {
                            id: "tab".into(),
                            action
                        },
                        "tab",
                        Role::Edit,
                        joined
                    )
                    .is_none()
                );
            }
            for action in [
                Control::Assign { member: 1 },
                Control::ClearWriter,
                Control::Members,
            ] {
                assert!(
                    restrict(
                        Request::Manage {
                            id: "tab".into(),
                            action
                        },
                        "tab",
                        Role::Edit,
                        joined
                    )
                    .is_none()
                );
            }
            for action in [
                Control::Pause,
                Control::Resume,
                Control::Extend { minutes: 1 },
                Control::Inspect,
                Control::Members,
                Control::Seal { sealed: false },
                Control::Remove { member: 2 },
            ] {
                assert!(
                    restrict(
                        Request::Control {
                            id: "tab".into(),
                            action
                        },
                        "tab",
                        Role::Edit,
                        joined
                    )
                    .is_none()
                );
            }
            assert!(
                restrict(
                    Request::Activity { id: "tab".into() },
                    "tab",
                    Role::Edit,
                    joined
                )
                .is_none()
            );
        }
        assert!(restrict(Request::Stop { id: "tab".into() }, "tab", Role::Edit, true).is_none());
        assert!(restrict(propose(), "tab", Role::Edit, false).is_none());
        assert!(restrict(propose(), "tab", Role::View, true).is_none());
        assert!(restrict(propose(), "tab", Role::Propose, true).is_some());
        assert!(restrict(resolve(), "tab", Role::Propose, true).is_none());
        assert!(restrict(resolve(), "tab", Role::Edit, true).is_some());
        let write = || Request::WriteSync {
            base: "a".repeat(16),
            input: wire::Input::Key {
                key: wire::Key::Enter,
            },
            turn: 1,
            generation: 1,
            alternate: false,
        };
        for role in [Role::View, Role::Propose, Role::Edit] {
            assert!(restrict(write(), "tab", role, false).is_none());
            assert_eq!(
                restrict(write(), "tab", role, true).is_some(),
                role == Role::Edit
            );
        }
        for acquire in [true, false] {
            let focus = || Request::Focus { acquire };
            assert!(restrict(focus(), "tab", Role::Edit, false).is_none());
            assert!(restrict(focus(), "tab", Role::View, true).is_none());
            assert!(restrict(focus(), "tab", Role::Propose, true).is_none());
            assert!(restrict(focus(), "tab", Role::Edit, true).is_some());
        }
    }

    #[test]
    fn private_file_never_contains_relay_credentials_and_cannot_be_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let relay = temp.path().join("relay.key");
        let file = temp.path().join("guest.json");
        fs::write(&relay, "01".repeat(32)).unwrap();
        fs::set_permissions(&relay, fs::Permissions::from_mode(0o600)).unwrap();
        let mut invitation = Invitation {
            version: 1,
            target: "lab@127.0.0.1:48221".parse().unwrap(),
            session: "a".repeat(32),
            role: Role::View,
            session_key: Zeroizing::new(vec![2; 32]),
        };
        invitation.route(&relay).unwrap();
        terminal::save_new(&file, &invitation).unwrap();
        assert!(terminal::save_new(&file, &invitation).is_err());
        let json: serde_json::Value = device::read(&file).unwrap().unwrap();
        assert!(json.get("relay_key").is_none());
        assert_eq!(json.as_object().unwrap().len(), 5);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(device::read::<Invitation>(&file).is_err());
        invitation.version += 1;
        assert!(invitation.route(&relay).is_err());
    }
}
