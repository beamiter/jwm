//! One live pane, many independent readers. The phone retains its own grant,
//! view and sequence space. Only same-UID local commands can create a room.
//! Each invitation proxies a single participant, never a phone or broker API.
mod agent;
mod cli;
mod pool;
mod relay;
mod server;
mod stream;
mod ui;
mod viewer;

use super::{Directory, wire};
use jwm::remote::RemoteResult;
use serde::{Deserialize, Serialize};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

pub(crate) use cli::Action;
pub(super) use cli::run;
pub(super) use server::Server;

const BUSY: &str = "terminal busy, refresh the session";
const NO_BROKER: &str = "no session broker. Run 'jwm-remote terminal session serve' or use a session-capable phone broker";
const MAX_PEOPLE: usize = 32;
const MAX_PROPOSALS: usize = 32;
const MAX_DRAFTS_BYTES: usize = 32 * 1024;

#[derive(
    Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    /// Watch the live screen, history and proposals.
    View,
    /// Also contribute ideas. Proposals never write to the terminal.
    Propose,
    /// Additionally send input as the terminal owner and resolve proposals.
    Edit,
}

impl Role {
    fn label(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Propose => "propose",
            Self::Edit => "edit",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    id: String,
    pane: String,
    title: String,
    role: Role,
}

#[derive(Default, Serialize, Deserialize)]
struct Catalog {
    panes: Vec<wire::Pane>,
    sessions: Vec<Summary>,
    // Older clients ignore extra catalog fields. Do not change the public
    // "session list --json" output when combining catalogs on the client.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_activity: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_controls: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_admission: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_writer: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionInfo {
    member: u64,
    name: String,
    role: Role,
    focused: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    sealed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer: Option<u64>,
    connections: Vec<ConnectionInfo>,
}

/// Local owner metadata only. Never copy a grid, proposal body or credentials
/// into a status report. A lookup does not join the room or acquire a turn.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Activity {
    id: String,
    members: Vec<String>,
    focus: Option<String>,
    proposal_count: usize,
    remaining_seconds: Option<u64>,
    // Only negotiated owner requests include this field. Legacy readers
    // use a strict Activity schema, including while input is paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_paused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission: Option<Admission>,
}

impl Activity {
    fn valid(&self) -> bool {
        wire::valid_pane(&self.id)
            && self.members.len() <= MAX_PEOPLE
            && self.members.iter().all(|n| label(n, 48))
            && self.focus.as_ref().is_none_or(|f| self.members.contains(f))
            && self.admission.as_ref().is_none_or(|a| {
                let mut last = 0;
                let mut focus = None;
                a.connections.len() == self.members.len()
                    && a.connections.iter().zip(&self.members).all(|(c, name)| {
                        let in_order = c.member > last;
                        last = c.member;
                        in_order
                            && c.name == *name
                            && (!c.focused
                                || (c.role == Role::Edit && focus.replace(&c.name).is_none()))
                    })
                    && focus == self.focus.as_ref()
                    && a.writer.is_none_or(|id| {
                        a.connections
                            .iter()
                            .any(|c| c.member == id && c.role == Role::Edit)
                            && a.connections.iter().all(|c| !c.focused || c.member == id)
                    })
            })
            && self.proposal_count <= MAX_PROPOSALS
            && self.remaining_seconds.is_none_or(|n| n <= 86400)
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Proposal {
    id: u64,
    author: String,
    text: String,
    turn: u64,
}

// `holder` is only a display name. The broker derives `mine` from the
// connection itself, including when several people use the same name.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Focus {
    holder: String,
    mine: bool,
}

// A persistent client may opt in to its own connection number and the
// current writer. Never send the owner's full roster to a participant.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Presence {
    member: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer: Option<Writer>,
    paused: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Writer {
    member: u64,
    name: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    id: String,
    title: String,
    role: Role,
    members: Vec<String>,
    proposals: Vec<Proposal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focus: Option<Focus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    presence: Option<Presence>,
    // Optimistic concurrency for a whole input admission, independent of PTY output.
    turn: u64,
    frame: Option<wire::Frame>,
}

fn label(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(wire::unsafe_character)
}

fn draft(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= wire::MAX_INPUT_TEXT
        && text
            .chars()
            .all(|c| matches!(c, '\n' | '\t') || !wire::unsafe_character(c))
}

// Shared writes use the terminal's existing named-key and chord encoders.
// Phone-only actions remain outside the collaboration protocol.
fn shared_input(input: &wire::Input) -> bool {
    matches!(
        input,
        wire::Input::Text { .. } | wire::Input::Key { .. } | wire::Input::Chord { .. }
    ) && input.valid()
}

impl State {
    fn valid(&self) -> bool {
        wire::valid_pane(&self.id)
            && label(&self.title, 96)
            && self.frame.as_ref().is_none_or(wire::Frame::valid)
            && self.members.len() <= MAX_PEOPLE
            && self.members.iter().all(|n| label(n, 48))
            && self.focus.as_ref().is_none_or(|f| {
                self.members.contains(&f.holder) && (!f.mine || self.role == Role::Edit)
            })
            && self.presence.as_ref().is_none_or(|p| {
                let writable = self.frame.as_ref().is_some_and(|f| f.writable);
                p.member > 0
                    && !(p.paused && writable)
                    && p.writer.as_ref().is_none_or(|w| {
                        w.member > 0
                            && self.members.contains(&w.name)
                            && if w.member == p.member {
                                self.role == Role::Edit
                            } else {
                                !writable && !self.focus.as_ref().is_some_and(|f| f.mine)
                            }
                    })
            })
            && self.proposals.len() <= MAX_PROPOSALS
            && self.proposals.iter().map(|p| p.text.len()).sum::<usize>() <= MAX_DRAFTS_BYTES
            && self
                .proposals
                .iter()
                .all(|p| label(&p.author, 48) && draft(&p.text))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Inspect,
    Members,
    Seal { sealed: bool },
    Remove { member: u64 },
    Assign { member: u64 },
    ClearWriter,
    Pause,
    Resume,
    Extend { minutes: u64 },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List,
    // Same-UID owner request. Neither relay nor phone can issue it.
    Pool {
        id: String,
        action: pool::Action,
    },
    Activity {
        id: String,
    },
    Control {
        id: String,
        action: Control,
    },
    // Only sent after has_writer in Catalog. The original Control response
    // remains byte-compatible with clients using a strict admission schema.
    Manage {
        id: String,
        action: Control,
    },
    Preview {
        pane: String,
    },
    Dismiss {
        id: String,
        proposal: u64,
    },
    Share {
        pane: String,
        title: String,
        role: Role,
        minutes: u64,
    },
    Stop {
        id: String,
    },
    Join {
        id: String,
        name: String,
        role: Role,
    },
    Poll {
        known: String,
    },
    History {
        cursor: String,
    },
    Propose {
        text: String,
        turn: u64,
    },
    Resolve {
        id: u64,
    },
    Focus {
        acquire: bool,
    },
    // Only after the v2 poll probe. The same write gate is used for
    // both requests. A combined receipt may include the new projection.
    WriteSync {
        base: String,
        input: wire::Input,
        turn: u64,
        generation: u32,
        alternate: bool,
    },
    Write {
        input: wire::Input,
        turn: u64,
        generation: u32,
        alternate: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
    Pool { status_info: pool::Status },
    Catalog(Catalog),
    Activity(Activity),
    Preview { frame: wire::Frame },
    Shared(Summary),
    State(State),
    Update(stream::Update),
    History(wire::HistoryPage),
    Unchanged,
    Busy,
    Ok,
    Error { message: String },
}

impl Response {
    fn error(message: &str) -> Self {
        Self::Error {
            message: message.to_owned(),
        }
    }

    fn result(self) -> RemoteResult<Self> {
        match self {
            Self::Error { message } => Err(message.into()),
            Self::Busy => Err(BUSY.into()),
            response => Ok(response),
        }
    }
}

fn socket_path(app: wire::App) -> RemoteResult<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or("missing XDG_RUNTIME_DIR")?);
    if !dir.is_absolute() {
        return Err("XDG_RUNTIME_DIR must be absolute".into());
    }
    jwm::remote::relay_setup::ensure_private_dir(&dir)?;
    let dir = dir.join(wire::SOCKET_DIR);
    jwm::remote::relay_setup::ensure_private_dir(&dir)?;
    Ok(dir.join(format!("{}.sessions", app.name())))
}

enum Client {
    Local(UnixStream),
    Guest(Box<relay::Guest>),
}

impl Client {
    fn connect(app: wire::App) -> RemoteResult<Self> {
        let stream = UnixStream::connect(socket_path(app)?)?;
        if wire::peer(&stream)?.0 != unsafe { libc::geteuid() } {
            return Err("unexpected session broker owner".into());
        }
        let timeout = Some(Duration::from_secs(5));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        Ok(Self::Local(stream))
    }

    fn exchange(&mut self, request: Request) -> RemoteResult<Response> {
        let sync = matches!(request, Request::WriteSync { .. });
        let incremental =
            sync || matches!(&request, Request::Poll { known } if stream::negotiated(known, self));
        let writing = sync || matches!(request, Request::Write { .. });
        let result = match self {
            Client::Local(stream) => wire::send(stream, &request, wire::MAX_REQUEST)
                .and_then(|_| wire::receive(stream, wire::MAX_REPLY))
                .map_err(Into::into),
            Client::Guest(link) => link.exchange(request),
        };
        let response = match result {
            Err(_) if writing => {
                return Err(
                    "input unconfirmed, check the live pane before doing anything else".into(),
                );
            }
            other => other?,
        };
        let valid = match &response {
            Response::Activity(info) => info.valid(),
            Response::History(page) => page.valid(),
            Response::Preview { frame } => frame.valid(),
            Response::State(state) => state.valid(),
            // The relay host only forwards the patch. The reader validates
            // the complete reconstructed State before using it.
            Response::Update(_) => incremental,
            Response::Error { message } => label(message, 512),
            _ => true,
        };
        if !valid {
            return Err("invalid session response".into());
        }
        Ok(response)
    }
}

fn catalogs() -> RemoteResult<Vec<(wire::App, Catalog)>> {
    let mut catalogs = Vec::new();
    for app in super::APPS {
        let mut client = match Client::connect(app) {
            Ok(client) => client,
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                }) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let Response::Catalog(catalog) = client.exchange(Request::List)?.result()? else {
            return Err("unexpected catalog response".into());
        };
        catalogs.push((app, catalog));
    }
    Ok(catalogs)
}

fn find(id: &str, shared: bool) -> RemoteResult<(wire::App, String)> {
    if !(6..=32).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("use a pane or session ID (at least six hex digits)".into());
    }
    let mut found = None;
    let catalogs = catalogs()?;
    if catalogs.is_empty() {
        return Err(NO_BROKER.into());
    }
    for (app, catalog) in catalogs {
        let ids: Vec<_> = if shared {
            catalog.sessions.into_iter().map(|s| s.id).collect()
        } else {
            catalog.panes.into_iter().map(|p| p.id).collect()
        };
        for candidate in ids {
            if candidate.starts_with(id) && found.replace((app, candidate)).is_some() {
                return Err("ambiguous ID, use the full identifier".into());
            }
        }
    }
    found.ok_or_else(|| "pane or session no longer available".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_focus_keeps_ordinary_snapshots_compatible_and_rejects_invalid_holders() {
        let legacy = serde_json::json!({
            "id": "1".repeat(32), "title": "test", "role": "edit",
            "members": ["Ember"], "turn": 1, "proposals": [], "frame": null,
        });
        let mut state: State = serde_json::from_value(legacy.clone()).unwrap();
        assert!(state.valid());
        assert_eq!(serde_json::to_value(&state).unwrap(), legacy);
        state.focus = Some(Focus {
            holder: "Ember".into(),
            mine: true,
        });
        assert!(state.valid());
        state.role = Role::Propose;
        assert!(!state.valid());
        state.focus.as_mut().unwrap().mine = false;
        assert!(state.valid());
        state.members.clear();
        assert!(!state.valid());
    }

    #[test]
    fn proposals_are_bounded_plain_text_even_on_a_remote_board() {
        assert!(draft("先写测试。\n\tThen act."));
        assert!(draft(&"a".repeat(wire::MAX_INPUT_TEXT)));
        assert!(!draft(&"a".repeat(wire::MAX_INPUT_TEXT + 1)));
        for value in [" ", "\t\n", "a\rhidden", "a\x1b[2J", "a\u{202e}reversed"] {
            assert!(!draft(value));
            assert!(!label(value, 96));
        }
    }

    #[test]
    fn one_shot_and_relay_commands_resolve_the_same_arguments() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            crate::Cli::try_parse_from(
                ["jwm-remote", "terminal", "session"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        for args in [
            &["propose", "abcdef", "idea"][..],
            &["propose", "--invite", "x", "idea"],
            &["send", "abcdef", "text", "--turn", "2"],
            &["key", "--invite", "x", "enter", "--turn", "0"],
            &["resolve", "--invite", "x", "1"],
            &["agent", "--invite", "x", "--name", "review"],
            &["manage", "0123456789abcdef0123456789abcdef"],
            &[
                "writer",
                "0123456789abcdef0123456789abcdef",
                "--member",
                "1",
            ],
            &["writer", "0123456789abcdef0123456789abcdef", "--clear"],
            &["pause", "frost"],
            &["resume"],
            &["extend", "abcdef", "--minutes", "30"],
            &["chord", "abcdef", "left", "--shift", "--turn", "2"],
            &["chord", "--invite", "x", "f4", "--ctrl", "--turn", "2"],
            &["mirror"],
            &["mirror", "frost", "--name", "Ember"],
            &["mirror", "--invite", "invitation.json"],
        ] {
            assert!(parse(args).is_ok(), "{args:?}");
        }
        for args in [
            &["send", "abcdef", "text"][..],
            &["send", "--invite", "x", "text"],
            &["agent", "abcdef", "--invite", "x"],
            &["mirror", "frost", "--invite", "x"],
            &["mirror", "--relay-key-file", "key"],
            &["manage"],
            &["writer", "abcdef"],
            &["writer", "abcdef", "--member", "0"],
            &["writer", "abcdef", "--member", "1", "--clear"],
            &["extend", "--minutes", "0"],
            &["extend", "--minutes", "1441"],
            &["chord", "abcdef", "left", "--shift"],
            &["pause", "--invite", "x"],
            &["propose", "idea"],
            &["share", "abcdef", "--minutes", "0"],
            &["share", "abcdef", "--minutes", "1441"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
}
