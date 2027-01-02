mod browser;
mod open;
mod picker;
mod status;
use super::super::{Local, Selection, apps};
use super::*;
use crate::RelayArgs;
use clap::{Args, Subcommand};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    flag,
};
use std::io::{self, IsTerminal, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

#[derive(Debug, Args)]
pub(crate) struct Target {
    /// Local session ID or unambiguous prefix (6+ digits).
    #[arg(required_unless_present = "invite", conflicts_with = "invite")]
    session: Option<String>,
    /// Private single-session invitation from the owner.
    #[arg(long)]
    invite: Option<PathBuf>,
    /// Relay access key on this machine, never included in the invitation.
    #[arg(long, requires = "invite")]
    relay_key_file: Option<PathBuf>,
    /// Display name, not a verified identity.
    #[arg(long, default_value = "guest")]
    name: String,
}

#[derive(Debug, Args)]
pub(crate) struct OwnerTarget {
    /// Session ID, unique prefix or source app. Omit for a single share.
    session: Option<String>,
    #[arg(long)]
    json: bool,
}

impl OwnerTarget {
    fn control(self, action: Control) -> RemoteResult<()> {
        status::report(
            &status::Source::find(self.session.as_deref())?,
            action,
            self.json,
        )
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Start a local session broker when no phone broker is running.
    Serve {
        #[arg(long, value_parser = apps, default_value = "all")]
        apps: Selection,
        /// Allow edit shares to send input as the terminal owner.
        #[arg(long)]
        allow_input: bool,
    },
    /// List this user's local panes and shared sessions.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Discover shared sessions, without joining, reading screens or requesting keys.
    Probe {
        #[arg(long)]
        local: bool,
        #[arg(long)]
        json: bool,
        /// Match all terms in session metadata, e.g. "app:frost role:edit is:free".
        #[arg(long, value_parser = browser::filter)]
        filter: Option<String>,
    },
    /// Browse local and paired sessions. Select several to control in separate windows.
    Pool {
        /// Full session IDs or unique prefixes, separated by commas.
        #[arg(long)]
        open: Option<String>,
        /// Terminal for additional windows. Also used as the display name.
        #[arg(long, default_value = "Ember")]
        name: String,
        #[arg(long)]
        local: bool,
        /// Initial search, e.g. "app:frost is:free". With --open every ID must also match.
        #[arg(long, value_parser = browser::filter)]
        filter: Option<String>,
    },
    /// Publish an existing session to the paired device. Defaults to view only.
    Publish {
        session: String,
        #[arg(long, value_enum, default_value = "view")]
        role: Role,
    },
    /// Disconnect all paired mirrors and remove the listing. Local sharing continues.
    Withdraw { session: String },
    /// Make a single local pane a shared session. Edit allows command execution.
    Share {
        pane: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, value_enum, default_value = "propose")]
        role: Role,
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=1440))]
        minutes: u64,
        #[arg(long)]
        json: bool,
    },
    /// Stop this share and all its guests. The original pane keeps running.
    Stop {
        session: String,
        #[arg(long)]
        json: bool,
    },
    /// Serve one encrypted invitation. Use a distinct relay ID for each live
    /// guest. Both sides need their own relay configuration. Ctrl+C revokes.
    Invite {
        session: String,
        #[command(flatten)]
        relay: RelayArgs,
        #[arg(long, short)]
        output: PathBuf,
        #[arg(long, value_enum, default_value = "propose")]
        role: Role,
    },
    /// Join from another terminal tab. Type an idea, Enter proposes, Ctrl+Q exits.
    Join(Target),
    /// Preview and manage one exact pane, as selected by a native tab menu.
    Manage { pane: String },
    #[command(flatten)]
    Owner(OwnerAction),
    /// Mirror a live terminal. Editable sessions forward typing immediately.
    /// Ctrl+N replays recent screens, Ctrl+F searches locally, Ctrl+O shows people and shortcuts, Ctrl+G proposals, Ctrl+T focus, Ctrl+Q detaches.
    Mirror {
        /// Session ID, unique prefix, or app (e.g. frost). Omit to discover.
        #[arg(conflicts_with = "invite")]
        session: Option<String>,
        /// Use a private relay invitation instead of local discovery.
        #[arg(long)]
        invite: Option<PathBuf>,
        #[arg(long, requires = "invite")]
        relay_key_file: Option<PathBuf>,
        /// Pin the short-lived publication route selected by the pool browser.
        #[arg(long, requires = "session", hide = true)]
        pool_slot: Option<String>,
        #[arg(long, default_value = "mirror")]
        name: String,
    },
    /// Read current terminal context, participants, proposals and input turn.
    Snapshot {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        json: bool,
    },
    /// Stream one complete JSON snapshot per change for an agent.
    Watch(Target),
    /// Bidirectional NDJSON. Read live state, propose and edit over one connection.
    Agent(Target),
    #[command(flatten)]
    Interaction(Interaction),
}

// Flatten the groups so the command line stays unchanged. Separate builders
// keep the generated parser small enough for default Rust test threads.
#[derive(Debug, Subcommand)]
pub(crate) enum OwnerAction {
    /// Show local members, focus, proposal count and expiry without printing terminal content.
    Status(OwnerTarget),
    /// Refuse new participants, including reconnects. Existing members stay online.
    Seal(OwnerTarget),
    /// Allow new joins again, including still valid invitations and pool entries.
    Unseal(OwnerTarget),
    /// Disconnect one member of a sealed room. Use the full session ID and connection number from status.
    Remove {
        session: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        member: u64,
        #[arg(long)]
        json: bool,
    },
    /// Reserve input for one online editor, or lift the restriction. Use the full session ID.
    Writer {
        session: String,
        /// Connection number from session status. Never grants a higher role.
        #[arg(long, required_unless_present = "clear", conflicts_with = "clear", value_parser = clap::value_parser!(u64).range(1..))]
        member: Option<u64>,
        /// Allow all editors to take turns again. Paused input remains paused.
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        json: bool,
    },
    /// Suspend input from mirrors and agents. Keep the screen and proposals live.
    Pause(OwnerTarget),
    /// Restore shared input on an edit session. Previous turns stay invalid.
    Resume(OwnerTarget),
    /// Add minutes to a live share. At most 24 hours may remain.
    Extend {
        #[command(flatten)]
        target: OwnerTarget,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=1440))]
        minutes: u64,
    },
    /// Open missing mirrors for the only local share or a specified session.
    Open {
        /// Session ID, unique prefix or source app. Omit for a single share.
        session: Option<String>,
        /// "missing" skips online display names. "all" or a list (ember,forge) always opens new windows.
        #[arg(long, value_parser = open::targets, default_value = "missing")]
        to: open::Targets,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum Interaction {
    /// Add an idea to the board. No input is sent to the terminal.
    #[command(allow_missing_positional = true)]
    Propose {
        #[command(flatten)]
        target: Target,
        text: String,
        /// Turn observed when developing the idea. Defaults to the current turn.
        #[arg(long)]
        turn: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Remove a proposal without sending input. Local owner or edit guest.
    #[command(allow_missing_positional = true)]
    Resolve {
        #[command(flatten)]
        target: Target,
        proposal: u64,
        #[arg(long)]
        json: bool,
    },
    /// Send a single line of text. Only --submit also appends Enter.
    #[command(allow_missing_positional = true)]
    Send {
        #[command(flatten)]
        target: Target,
        text: String,
        #[arg(long)]
        submit: bool,
        /// Input turn in the snapshot reviewed before writing.
        #[arg(long)]
        turn: u64,
        #[arg(long)]
        json: bool,
    },
    /// Send one physical key, e.g. left --ctrl --shift, f12 or b --alt.
    #[command(allow_missing_positional = true)]
    Chord {
        #[command(flatten)]
        target: Target,
        key: String,
        #[arg(long)]
        ctrl: bool,
        #[arg(long)]
        alt: bool,
        #[arg(long)]
        shift: bool,
        #[arg(long)]
        turn: u64,
        #[arg(long)]
        json: bool,
    },
    /// Send one named terminal key, e.g. enter, backspace, up, ctrl_c.
    #[command(allow_missing_positional = true)]
    Key {
        #[command(flatten)]
        target: Target,
        key: String,
        #[arg(long)]
        turn: u64,
        #[arg(long)]
        json: bool,
    },
}

fn serve(apps: Selection, control: bool) -> RemoteResult<()> {
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        flag::register(signal, stop.clone())?;
    }
    let _local = Local::serve(&apps.0, control, stop.clone())?;
    eprintln!(
        "Local terminal broker ready. Use 'jwm-remote terminal session list' in another tab. Ctrl+C to stop."
    );
    while !stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

pub(super) fn line(value: &impl Serialize) -> RemoteResult<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn shared(local: &[(wire::App, Catalog)]) -> impl Iterator<Item = (&wire::Pane, &Summary)> {
    local.iter().flat_map(|(_, catalog)| {
        catalog.sessions.iter().filter_map(|room| {
            catalog
                .panes
                .iter()
                .find(|pane| pane.id == room.pane)
                .map(|pane| (pane, room))
        })
    })
}

fn list(json: bool) -> RemoteResult<()> {
    let mut all = Catalog::default();
    let catalogs = catalogs()?;
    if catalogs.is_empty() {
        return Err(NO_BROKER.into());
    }
    for (_, catalog) in catalogs {
        all.panes.extend(catalog.panes);
        all.sessions.extend(catalog.sessions);
    }
    if json {
        return line(&all);
    }
    println!("本机窗格 · {} 个共享会话", all.sessions.len());
    for pane in &all.panes {
        println!(
            "{}  {:<7}  PID {:<7} #{}  {}  {}",
            pane.id,
            pane.app.name(),
            pane.pid,
            pane.number,
            if pane.writable { "可编辑" } else { "只读" },
            pane.label
        );
        for room in all.sessions.iter().filter(|s| s.pane == pane.id) {
            println!("  ↳ {}  {}  {}", room.id, room.role.label(), room.title);
        }
    }
    println!(
        "共享  jwm-remote terminal session share <窗格 ID>\n加入  jwm-remote terminal session join <会话 ID> --name <名字>"
    );
    Ok(())
}

enum Destination {
    Local(wire::App),
    Relay(relay::Routes),
}

/// Pin the resolved UUID and route. An edited invitation, a new tab in the
/// same app or a second matching prefix cannot redirect a reconnect.
pub(super) struct Endpoint {
    destination: Destination,
    id: String,
    name: String,
}

impl Endpoint {
    pub(super) fn join(&self) -> RemoteResult<(Client, State)> {
        let mut client = match &self.destination {
            Destination::Local(app) => Client::connect(*app)?,
            Destination::Relay(routes) => Client::Guest(Box::new(relay::Guest::connect(routes)?)),
        };
        let request = Request::Join {
            id: self.id.clone(),
            name: self.name.clone(),
            role: Role::Edit,
        };
        let Response::State(state) = client.exchange(request)?.result()? else {
            return Err("unexpected join response".into());
        };
        if state.id != self.id || state.frame.is_none() {
            return Err("missing or mismatched initial frame".into());
        }
        if let (Destination::Relay(routes), Client::Guest(guest)) = (&self.destination, &client) {
            routes.remember(guest);
        }
        Ok((client, state))
    }
}

impl Target {
    fn resolve(self) -> RemoteResult<Endpoint> {
        let (id, destination) = if let Some(path) = self.invite {
            let (id, route) = relay::destination(&path, self.relay_key_file.as_deref())?;
            (
                id,
                Destination::Relay(relay::Routes::new(vec![route], None)),
            )
        } else {
            let (app, id) = find(self.session.as_deref().ok_or("missing session ID")?, true)?;
            (id, Destination::Local(app))
        };
        Ok(Endpoint {
            id,
            destination,
            name: self.name,
        })
    }

    fn join(self) -> RemoteResult<(Client, State)> {
        self.resolve()?.join()
    }

    fn mirror(self) -> RemoteResult<()> {
        let endpoint = picker::interactive(self.resolve())?;
        let (client, state) = picker::interactive(endpoint.join())?;
        viewer::run(client, state, Some(Arc::new(endpoint)))
    }

    fn send(self, input: wire::Input, turn: u64, json: bool) -> RemoteResult<()> {
        if !input.valid() {
            return Err(
                "send one nonempty line of at most 4000 bytes without control characters".into(),
            );
        }
        let (mut client, state) = self.join()?;
        let frame = state.frame.unwrap();
        acknowledge(
            client.exchange(Request::Write {
                input,
                turn,
                generation: frame.generation,
                alternate: frame.alternate,
            })?,
            json,
        )
    }
}

fn acknowledge(response: Response, json: bool) -> RemoteResult<()> {
    let Response::Ok = response.result()? else {
        return Err("unexpected acknowledgment".into());
    };
    if json {
        line(&Response::Ok)
    } else {
        println!("OK");
        Ok(())
    }
}

// A busy response to preview/share comes before any grant is created.
// Retry only that explicit refusal, with the original pane and broker pinned.
// Never replay a transport error, command, key or other side effect.
fn setup_request(app: wire::App, request: impl Fn() -> Request) -> RemoteResult<Response> {
    let start = std::time::Instant::now();
    loop {
        let response = Client::connect(app)?.exchange(request())?;
        if !matches!(&response, Response::Error { message } if message == BUSY)
            || start.elapsed() >= Duration::from_secs(1)
        {
            return response.result();
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn share(
    app: wire::App,
    pane: String,
    title: Option<String>,
    role: Role,
    minutes: u64,
) -> RemoteResult<Summary> {
    let title = title.unwrap_or_else(|| format!("JTerm · {}", &pane[..8]));
    let response = setup_request(app, || Request::Share {
        pane: pane.clone(),
        title: title.clone(),
        role,
        minutes,
    })?;
    let Response::Shared(room) = response else {
        return Err("missing share receipt".into());
    };
    Ok(room)
}

fn receipt(room: &Summary, minutes: u64) {
    println!(
        "已共享 {} · {} · {} 分钟",
        room.title,
        room.role.label(),
        minutes
    );
    println!("镜像  jwm-remote terminal session mirror {}", room.id);
    println!("补齐其余四端  jterm-phone session open {}", room.id);
    println!("查看在线成员  jterm-phone session status {}", room.id);
    println!(
        "协作  jwm-remote terminal session join {} --name <名字>",
        room.id
    );
    println!("结束  jwm-remote terminal session stop {}", room.id);
}

pub(in crate::phone::terminal) fn run(action: Option<Action>) -> RemoteResult<()> {
    if action.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal() {
        return picker::run();
    }
    match action.unwrap_or(Action::List { json: false }) {
        Action::Serve { apps, allow_input } => serve(apps, allow_input),
        Action::List { json } => list(json),
        Action::Probe {
            local,
            json,
            filter,
        } => browser::probe(local, json, filter.as_deref()),
        Action::Pool {
            open,
            name,
            local,
            filter,
        } => match open {
            Some(ids) => browser::open_ids(&name, local, &ids, filter.as_deref()),
            None => browser::browse(&name, local, filter),
        },
        Action::Publish { session, role } => {
            let pair = pool::Pair::required()?;
            browser::publish(&session, role, &pair.peer)
        }
        Action::Withdraw { session } => {
            browser::change(&session, pool::Action::Withdraw)?;
            println!("已从公网共享池撤回，本机共享继续。");
            Ok(())
        }
        Action::Share {
            pane,
            title,
            role,
            minutes,
            json,
        } => {
            let (app, pane) = find(&pane, false)?;
            let room = share(app, pane, title, role, minutes)?;
            if json {
                return line(&room);
            }
            receipt(&room, minutes);
            Ok(())
        }
        Action::Stop { session, json } => {
            let (app, id) = find(&session, true)?;
            acknowledge(Client::connect(app)?.exchange(Request::Stop { id })?, json)
        }
        Action::Invite {
            session,
            relay,
            output,
            role,
        } => relay::invite(session, relay, output, role),
        Action::Join(target) => {
            let (client, state) = target.join()?;
            viewer::run(client, state, None)
        }
        Action::Owner(action) => action.run(),
        Action::Manage { pane } => picker::interactive(picker::manage(&pane)),
        Action::Mirror {
            pool_slot,
            session,
            invite,
            relay_key_file,
            name,
        } => {
            if let Some(slot) = pool_slot {
                return picker::interactive(browser::remote(
                    session.as_deref().ok_or("missing session")?,
                    &slot,
                    &name,
                ));
            }
            if session.is_none()
                && invite.is_none()
                && crate::phone::terminal::APPS
                    .iter()
                    .any(|a| a.name().eq_ignore_ascii_case(&name))
            {
                return picker::interactive(browser::browse(&name, false, None));
            }
            let target = Target {
                session,
                invite,
                relay_key_file,
                name,
            };
            picker::mirror(target)
        }
        Action::Snapshot { target, json } => {
            let (_, state) = target.join()?;
            if json {
                return line(&state);
            }
            println!(
                "{} · {} · turn {} · {}",
                state.title,
                state.role.label(),
                state.turn,
                state.members.join(", ")
            );
            if let Some(focus) = state.focus {
                println!("{} 专注中", focus.holder);
            }
            for row in &state.frame.unwrap().rows {
                println!("{}", row.iter().map(|r| r.0.as_str()).collect::<String>());
            }
            for p in &state.proposals {
                println!("#{}  {}  [turn {}]  {}", p.id, p.author, p.turn, p.text);
            }
            Ok(())
        }
        Action::Watch(target) => {
            let (client, state) = target.join()?;
            agent::watch(client, state)
        }
        Action::Agent(target) => {
            let (client, state) = target.join()?;
            agent::run(client, state)
        }
        Action::Interaction(action) => action.run(),
    }
}

impl OwnerAction {
    fn run(self) -> RemoteResult<()> {
        match self {
            Self::Status(target) => target.control(Control::Inspect),
            Self::Seal(target) => target.control(Control::Seal { sealed: true }),
            Self::Unseal(target) => target.control(Control::Seal { sealed: false }),
            Self::Remove {
                session,
                member,
                json,
            } => {
                if !wire::valid_pane(&session) {
                    return Err("请用 session status --json 核对完整会话 ID 和连接编号".into());
                }
                status::report(
                    &status::Source::find(Some(&session))?,
                    Control::Remove { member },
                    json,
                )
            }
            Self::Writer {
                session,
                member,
                clear,
                json,
            } => {
                if !wire::valid_pane(&session) {
                    return Err("请用 session status --json 核对完整会话 ID 和连接编号".into());
                }
                let action = match (member, clear) {
                    (Some(member), false) => Control::Assign { member },
                    (None, true) => Control::ClearWriter,
                    _ => return Err("请选择 --member 编号 或 --clear".into()),
                };
                status::report(&status::Source::find(Some(&session))?, action, json)
            }
            Self::Pause(target) => target.control(Control::Pause),
            Self::Resume(target) => target.control(Control::Resume),
            Self::Extend { target, minutes } => target.control(Control::Extend { minutes }),
            Self::Open { session, to, json } => open::run(session.as_deref(), to, json),
        }
    }
}

impl Interaction {
    fn run(self) -> RemoteResult<()> {
        match self {
            Self::Propose {
                target,
                text,
                turn,
                json,
            } => {
                let (mut client, state) = target.join()?;
                acknowledge(
                    client.exchange(Request::Propose {
                        text,
                        turn: turn.unwrap_or(state.turn),
                    })?,
                    json,
                )
            }
            Self::Resolve {
                target,
                proposal,
                json,
            } => {
                if let Some(session) = target.session {
                    let (app, id) = find(&session, true)?;
                    acknowledge(
                        Client::connect(app)?.exchange(Request::Dismiss { id, proposal })?,
                        json,
                    )
                } else {
                    let (mut client, _) = target.join()?;
                    acknowledge(client.exchange(Request::Resolve { id: proposal })?, json)
                }
            }
            Self::Send {
                target,
                text,
                submit,
                turn,
                json,
            } => target.send(wire::Input::Text { text, submit }, turn, json),
            Self::Chord {
                target,
                key,
                ctrl,
                alt,
                shift,
                turn,
                json,
            } => {
                if wire::chord_name(&key, shift).is_none() {
                    return Err("use a lowercase physical key such as left, f12 or b".into());
                }
                target.send(
                    wire::Input::Chord {
                        key,
                        ctrl,
                        alt,
                        shift,
                    },
                    turn,
                    json,
                )
            }
            Self::Key {
                target,
                key,
                turn,
                json,
            } => {
                let key = serde_json::from_value(serde_json::Value::String(key))?;
                target.send(wire::Input::Key { key }, turn, json)
            }
        }
    }
}
